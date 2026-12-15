//! `POST /api/ocr/ekstrak` — kirim gambar ke layanan VLM lokal (`qwen-vl`, llama.cpp OpenAI-compatible)
//! lalu balikan field terstruktur.
//!
//! Layanan VLM berjalan di arumanis-host sebagai kontainer `qwen-vl` (lihat skill `arumanis-ocr-service`),
//! dijangkau lewat jaringan docker `coolify` dengan nama `http://qwen-vl:8080`. Alamat bisa dioverride
//! lewat env `OCR_BASE_URL`.
//!
//! Body multipart:
//! - `file` (wajib): gambar JPEG/PNG
//! - `jenis` (opsional): `teks` (kosong = teks) untuk OCR biasa, `spk` untuk dokumen kontrak,
//!   `nego` untuk transkrip baris tabel negosiasi/RAB. Selain itu ditolak 422.
//!
//! Respons: `{ jenis, fields, raw, ms, terpotong }`. `fields` = `null` bila model tidak balas
//! JSON valid (untuk `spk`: hanya 7 kunci dikenal, nilai string|null). `terpotong` = true bila
//! model berhenti karena batas token (`finish_reason == "length"`), supaya pemotongan tidak diam-diam.
//!
//! Perlindungan: maks 2 panggilan VLM bersamaan secara global dan maks 10 panggilan per
//! 5 menit per user; kelebihan ditolak 429 (tidak diantrekan).

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::{
    extract::{Multipart, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Map, Value};
use shared::ApiError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{media, ratelimit::Limiter, require_auth, AppState};

/// Batas body: berkas 10 MB + ruang bagian multipart lain.
pub const BODY_LIMIT: usize = media::MAX_FILE_BYTES + 1024 * 1024;

/// Panggilan VLM bersamaan maksimum (global, semua user).
const MAKS_KONKURENSI: usize = 2;
/// Panggilan maksimum per user dalam satu jendela rate limit.
const RATE_MAKS: usize = 10;
/// Jendela rate limit per user.
const RATE_JENDELA: Duration = Duration::from_secs(5 * 60);

/// Kunci `fields` yang dikenal untuk jenis `spk`; kunci lain dari model dibuang.
const SPK_KEYS: [&str; 7] = [
    "nomor_spk",
    "tanggal_spk",
    "nilai_kontrak",
    "pelaksana",
    "waktu_pelaksanaan",
    "lokasi",
    "sumber_dana",
];

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn base_url() -> String {
    std::env::var("OCR_BASE_URL").unwrap_or_else(|_| "http://qwen-vl:8080".to_string())
}

/// Normalisasi `jenis` dari form. `None` = tidak dikenal (handler balas 422).
fn normalisasi_jenis(raw: &str) -> Option<&'static str> {
    match raw.trim().to_lowercase().as_str() {
        "" | "teks" => Some("teks"),
        "spk" => Some("spk"),
        "nego" => Some("nego"),
        _ => None,
    }
}

/// Batas token keluaran per jenis. Transkrip (`teks`/`nego`) bisa panjang; `spk` hanya
/// JSON 7 field. Batas lama 700 memotong transkrip tabel diam-diam.
fn max_tokens(jenis: &str) -> u32 {
    match jenis {
        "spk" => 1000,
        _ => 2000,
    }
}

/// Instruksi per jenis dokumen. Kalimat "null bila tidak terbaca" wajib: tanpa itu model mengarang
/// nilai untuk kolom yang terpotong/kosong.
fn prompt(jenis: &str) -> &'static str {
    match jenis {
        "spk" => "Baca dokumen kontrak/SPK pada gambar. Jawab HANYA JSON tanpa penjelasan dengan kunci: \
                 nomor_spk, tanggal_spk, nilai_kontrak, pelaksana, waktu_pelaksanaan, lokasi, sumber_dana. \
                 Salin persis seperti tertulis; null bila tidak terbaca.",
        // Transkrip apa adanya: parsing baris tabel dilakukan frontend dengan parser nego
        // yang sudah ada, jadi model tidak boleh menafsir/menghitung ulang angka.
        "nego" => "Transkripsikan tabel pada gambar apa adanya, satu baris tabel per baris teks. \
                   Pisahkan kolom dalam satu baris dengan spasi. Salin semua angka persis seperti \
                   tertulis, termasuk pemisah ribuan dan desimalnya; jangan menghitung, membulatkan, \
                   atau mengubah format angka. Jangan menambah penjelasan, judul, atau baris kosong.",
        _ => "Tuliskan semua teks yang terlihat pada gambar, persis apa adanya, satu baris per baris. \
              Jangan menambah penjelasan.",
    }
}

/// Buang pagar markdown ```json … ``` yang kadang ditambahkan model.
fn bersihkan(content: &str) -> &str {
    let t = content.trim();
    let t = t
        .strip_prefix("```json")
        .or_else(|| t.strip_prefix("```"))
        .unwrap_or(t);
    t.trim().trim_end_matches("```").trim()
}

/// `fields` dari teks bersih model.
///
/// Untuk `spk` skemanya divalidasi: JSON bukan objek / tidak valid → `null`; selain itu
/// objek berisi tepat 7 kunci dikenal (kunci asing dibuang, kunci hilang → `null`),
/// nilai string dipertahankan, angka dikonversi ke string, tipe lain → `null`.
/// Jenis lain mempertahankan perilaku lama: hasil parse JSON apa adanya, `null` bila gagal.
fn validasi_fields(jenis: &str, bersih: &str) -> Value {
    let parsed: Value = serde_json::from_str(bersih).unwrap_or(Value::Null);
    if jenis != "spk" {
        return parsed;
    }
    let Some(obj) = parsed.as_object() else {
        return Value::Null;
    };
    let mut fields = Map::new();
    for key in SPK_KEYS {
        let nilai = match obj.get(key) {
            Some(Value::String(s)) => Value::String(s.clone()),
            Some(Value::Number(n)) => Value::String(n.to_string()),
            _ => Value::Null,
        };
        fields.insert(key.to_string(), nilai);
    }
    Value::Object(fields)
}

/// True bila model berhenti karena batas token, bukan karena selesai.
fn terpotong(hasil: &Value) -> bool {
    hasil["choices"][0]["finish_reason"].as_str() == Some("length")
}

/// Semafor global pembatas panggilan VLM bersamaan.
fn semafor() -> Arc<Semaphore> {
    static SEMAFOR: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEMAFOR
        .get_or_init(|| Arc::new(Semaphore::new(MAKS_KONKURENSI)))
        .clone()
}

/// Ambil izin konkurensi tanpa antre; penuh → 429.
fn coba_izin(sem: Arc<Semaphore>) -> Result<OwnedSemaphorePermit, ApiError> {
    sem.try_acquire_owned().map_err(|_| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "layanan OCR sedang sibuk, coba lagi sebentar lagi",
        )
    })
}

/// Rate limit per user memakai limiter bersama AppState; kelebihan → 429.
fn cek_rate(limiter: &Limiter, user_id: u64) -> Result<(), ApiError> {
    limiter
        .hit(&format!("ocr:{user_id}"), RATE_MAKS, RATE_JENDELA)
        .map_err(|detik| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                format!(
                    "terlalu banyak permintaan OCR (maks {RATE_MAKS} per 5 menit), coba lagi dalam {detik} detik"
                ),
            )
        })
}

pub async fn ekstrak(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;

    let mut file: Option<Vec<u8>> = None;
    let mut jenis_raw = String::new();

    while let Some(field) = multipart.next_field().await.map_err(internal)? {
        match field.name() {
            Some("file") => {
                file = Some(field.bytes().await.map_err(internal)?.to_vec());
            }
            Some("jenis") => {
                jenis_raw = field.text().await.map_err(internal)?;
            }
            _ => {}
        }
    }

    let jenis = normalisasi_jenis(&jenis_raw).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "jenis harus salah satu dari: teks, spk, nego",
        )
    })?;

    let bytes =
        file.ok_or_else(|| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "berkas wajib ada"))?;
    if bytes.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "berkas kosong",
        ));
    }
    let mime = media::image_mime(&bytes).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "berkas bukan gambar JPEG/PNG",
        )
    })?;

    // Izin konkurensi dulu, baru rate limit: penolakan 429 (sibuk maupun rate)
    // tidak menghabiskan kuota rate user. Izin dipegang sampai panggilan VLM selesai.
    let _izin = coba_izin(semafor())?;
    cek_rate(&state.limiter, user.user_id)?;

    let body = json!({
        "temperature": 0.1,
        "max_tokens": max_tokens(jenis),
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": prompt(jenis) },
                { "type": "image_url", "image_url": {
                    "url": format!("data:{mime};base64,{}", B64.encode(&bytes))
                }}
            ]
        }]
    });

    let started = std::time::Instant::now();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(internal)?;
    let resp = client
        .post(format!(
            "{}/v1/chat/completions",
            base_url().trim_end_matches('/')
        ))
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                format!("layanan OCR tidak terjangkau: {e}"),
            )
        })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let teks = resp.text().await.unwrap_or_default();
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!(
                "layanan OCR menolak: {status} {}",
                teks.chars().take(200).collect::<String>()
            ),
        ));
    }
    let hasil: Value = resp.json().await.map_err(internal)?;
    let content = hasil["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let ms = started.elapsed().as_millis() as u64;
    let bersih = bersihkan(&content);

    Ok(Json(json!({
        "jenis": jenis,
        "fields": validasi_fields(jenis, bersih),
        "raw": bersih,
        "ms": ms,
        "terpotong": terpotong(&hasil),
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_json_fence() {
        assert_eq!(bersihkan("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(bersihkan("{\"a\":1}"), "{\"a\":1}");
    }

    #[test]
    fn jenis_dikenal_dan_tidak() {
        assert_eq!(normalisasi_jenis(""), Some("teks"));
        assert_eq!(normalisasi_jenis("teks"), Some("teks"));
        assert_eq!(normalisasi_jenis(" SPK "), Some("spk"));
        assert_eq!(normalisasi_jenis("Nego"), Some("nego"));
        assert_eq!(normalisasi_jenis("ktp"), None);
        assert_eq!(normalisasi_jenis("spk2"), None);
    }

    #[test]
    fn prompt_dan_max_tokens_per_jenis() {
        assert!(prompt("nego").contains("satu baris tabel per baris"));
        assert!(prompt("nego").contains("angka persis"));
        assert!(prompt("spk").contains("nomor_spk"));
        assert!(prompt("teks").contains("semua teks"));
        assert_eq!(max_tokens("teks"), 2000);
        assert_eq!(max_tokens("nego"), 2000);
        assert_eq!(max_tokens("spk"), 1000);
    }

    #[test]
    fn fields_spk_hanya_kunci_dikenal_string_atau_null() {
        let fields = validasi_fields(
            "spk",
            r#"{"nomor_spk":"001/SPK/2026","nilai_kontrak":150000000,"pelaksana":null,
                "lokasi":true,"sumber_dana":{"x":1},"kunci_asing":"buang"}"#,
        );
        let obj = fields.as_object().unwrap();
        assert_eq!(obj.len(), SPK_KEYS.len());
        assert_eq!(obj["nomor_spk"], json!("001/SPK/2026"));
        // Angka dikonversi string, tipe lain dan kunci hilang jadi null.
        assert_eq!(obj["nilai_kontrak"], json!("150000000"));
        assert_eq!(obj["pelaksana"], Value::Null);
        assert_eq!(obj["lokasi"], Value::Null);
        assert_eq!(obj["sumber_dana"], Value::Null);
        assert_eq!(obj["tanggal_spk"], Value::Null);
        assert!(!obj.contains_key("kunci_asing"));
    }

    #[test]
    fn fields_spk_json_tidak_valid_atau_bukan_objek_null() {
        assert_eq!(validasi_fields("spk", "bukan json"), Value::Null);
        assert_eq!(validasi_fields("spk", "[1,2]"), Value::Null);
        assert_eq!(validasi_fields("spk", "\"teks\""), Value::Null);
        assert_eq!(validasi_fields("spk", "null"), Value::Null);
    }

    #[test]
    fn fields_jenis_lain_perilaku_lama() {
        assert_eq!(validasi_fields("teks", "halo dunia"), Value::Null);
        assert_eq!(validasi_fields("nego", "1 Semen 50.000"), Value::Null);
        assert_eq!(validasi_fields("teks", "{\"a\":1}"), json!({"a": 1}));
    }

    #[test]
    fn terpotong_dari_finish_reason() {
        assert!(terpotong(&json!({"choices":[{"finish_reason":"length"}]})));
        assert!(!terpotong(&json!({"choices":[{"finish_reason":"stop"}]})));
        assert!(!terpotong(&json!({})));
    }

    #[test]
    fn rate_limit_per_user() {
        let limiter = Limiter::default();
        for _ in 0..RATE_MAKS {
            assert!(cek_rate(&limiter, 7).is_ok());
        }
        let err = cek_rate(&limiter, 7).unwrap_err();
        assert_eq!(err.status, StatusCode::TOO_MANY_REQUESTS);
        // User lain tidak ikut terblokir.
        assert!(cek_rate(&limiter, 8).is_ok());
    }

    #[test]
    fn konkurensi_dibatasi_tanpa_antre() {
        let sem = Arc::new(Semaphore::new(MAKS_KONKURENSI));
        let izin1 = coba_izin(sem.clone()).unwrap();
        let _izin2 = coba_izin(sem.clone()).unwrap();
        let err = coba_izin(sem.clone()).unwrap_err();
        assert_eq!(err.status, StatusCode::TOO_MANY_REQUESTS);
        drop(izin1);
        assert!(coba_izin(sem).is_ok());
    }
}
