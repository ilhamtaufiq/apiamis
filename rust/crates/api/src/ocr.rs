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
//!
//! `POST /api/ocr/tesseract` — OCR lokal memakai binary tesseract native di server,
//! sebagai jalur cadangan saat layanan VLM mati/sibuk. Body multipart:
//! - `mode` (wajib): `dokumen` (bahasa `ind+eng`, maks 10 berkas) atau `watermark`
//!   (bahasa `eng`, maks 13 berkas). Selain itu ditolak 422.
//! - `file` (berulang): gambar JPEG/PNG, tiap berkas maks 10 MiB.
//! - `psm` (berulang, opsional): sejajar urutan `file`; nilai `3`, `6`, atau `11`.
//!   Tanpa `psm`, bawaan `dokumen` = `3` dan `watermark` = `6`.
//!
//! Respons: `{ mode, hasil: [{ teks, ms }, ...], ms }`, urutan `hasil` sama dengan
//! urutan `file`. Gambar diteruskan ke tesseract lewat stdin dan tidak disimpan ke disk.
//! Nama binary dari env `TESSERACT_BIN` (bawaan `tesseract`); binary tidak ada → 503.
//! Perlindungan sama seperti ekstrak VLM: maks 2 batch bersamaan secara global
//! (semafor sendiri, terpisah dari VLM) dan maks 10 permintaan per 5 menit per user
//! (kunci rate terpisah); kelebihan ditolak 429 (tidak diantrekan).

use std::process::Stdio;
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
use tokio::io::AsyncWriteExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{media, ratelimit::Limiter, require_auth, AppState};

/// Batas body: berkas 10 MB + ruang bagian multipart lain.
pub const BODY_LIMIT: usize = media::MAX_FILE_BYTES + 1024 * 1024;

/// Batas body tesseract: 64 MiB. Batas teoritis batch (13 berkas × 10 MiB) tidak
/// dipakai sebagai batas body karena semua berkas ditampung di memori; 64 MiB cukup
/// untuk batch wajar (scan dokumen 10 halaman atau 13 foto watermark terkompres)
/// dan membatasi pemakaian memori per permintaan. Batas per berkas tetap 10 MiB.
pub const TESSERACT_BODY_LIMIT: usize = 64 * 1024 * 1024;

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
fn cek_rate_kunci(limiter: &Limiter, kunci: &str) -> Result<(), ApiError> {
    limiter.hit(kunci, RATE_MAKS, RATE_JENDELA).map_err(|detik| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "terlalu banyak permintaan OCR (maks {RATE_MAKS} per 5 menit), coba lagi dalam {detik} detik"
            ),
        )
    })
}

fn cek_rate(limiter: &Limiter, user_id: u64) -> Result<(), ApiError> {
    cek_rate_kunci(limiter, &format!("ocr:{user_id}"))
}

/// Rate limit tesseract per user; kunci terpisah dari VLM supaya jalur cadangan
/// tidak ikut terblokir kuota VLM (dan sebaliknya). Satu hit per permintaan batch.
fn cek_rate_tesseract(limiter: &Limiter, user_id: u64) -> Result<(), ApiError> {
    cek_rate_kunci(limiter, &format!("ocr-tesseract:{user_id}"))
}

// --- OCR tesseract lokal ---

/// Berkas maksimum per permintaan mode `dokumen`.
const MAKS_FILE_DOKUMEN: usize = 10;
/// Berkas maksimum per permintaan mode `watermark`.
const MAKS_FILE_WATERMARK: usize = 13;
/// Ukuran maksimum tiap berkas tesseract (10 MiB).
const MAKS_FILE_BYTES: usize = 10 * 1024 * 1024;
/// Timeout tesseract per gambar mode `dokumen` (halaman A4 padat bisa lambat).
const TIMEOUT_DOKUMEN: Duration = Duration::from_secs(60);
/// Timeout tesseract per gambar mode `watermark` (potongan teks kecil).
const TIMEOUT_WATERMARK: Duration = Duration::from_secs(30);

/// Normalisasi `mode` dari form. `None` = tidak dikenal/kosong (handler balas 422);
/// mode wajib, jadi kosong tidak diberi bawaan seperti `jenis` ekstrak.
fn normalisasi_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_lowercase().as_str() {
        "dokumen" => Some("dokumen"),
        "watermark" => Some("watermark"),
        _ => None,
    }
}

/// Berkas maksimum untuk mode yang sudah ternormalisasi.
fn maks_file(mode: &str) -> usize {
    match mode {
        "watermark" => MAKS_FILE_WATERMARK,
        _ => MAKS_FILE_DOKUMEN,
    }
}

/// Bahasa tesseract per mode.
fn bahasa(mode: &str) -> &'static str {
    match mode {
        "watermark" => "eng",
        _ => "ind+eng",
    }
}

/// PSM bawaan per mode bila form tidak mengirim `psm`.
fn psm_bawaan(mode: &str) -> &'static str {
    match mode {
        "watermark" => "6",
        _ => "3",
    }
}

/// Timeout per gambar per mode.
fn timeout_gambar(mode: &str) -> Duration {
    match mode {
        "watermark" => TIMEOUT_WATERMARK,
        _ => TIMEOUT_DOKUMEN,
    }
}

/// Nilai `psm` yang diizinkan: `3` auto, `6` single block, `11` sparse.
fn normalisasi_psm(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "3" => Some("3"),
        "6" => Some("6"),
        "11" => Some("11"),
        _ => None,
    }
}

/// Jumlah berkas harus 1..=maks mode; selain itu 422.
fn validasi_jumlah_file(mode: &str, jumlah: usize) -> Result<(), ApiError> {
    let maks = maks_file(mode);
    if jumlah == 0 {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "berkas wajib ada",
        ));
    }
    if jumlah > maks {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("berkas mode {mode} maks {maks}"),
        ));
    }
    Ok(())
}

/// Susun PSM per berkas: tanpa `psm` semua memakai bawaan mode; bila ada, jumlahnya
/// harus sama dengan jumlah berkas dan tiap nilai harus diizinkan. Selain itu 422.
fn susun_psm(
    mode: &str,
    psm_raw: &[String],
    jumlah_file: usize,
) -> Result<Vec<&'static str>, ApiError> {
    if psm_raw.is_empty() {
        return Ok(vec![psm_bawaan(mode); jumlah_file]);
    }
    if psm_raw.len() != jumlah_file {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "jumlah psm harus sama dengan jumlah berkas",
        ));
    }
    psm_raw
        .iter()
        .map(|raw| {
            normalisasi_psm(raw).ok_or_else(|| {
                ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "psm harus salah satu dari: 3, 6, 11",
                )
            })
        })
        .collect()
}

/// Argumen perintah tesseract: gambar dari stdin, teks ke stdout.
fn argumen_tesseract(bahasa: &str, psm: &str) -> Vec<String> {
    vec![
        "stdin".to_string(),
        "stdout".to_string(),
        "-l".to_string(),
        bahasa.to_string(),
        "--psm".to_string(),
        psm.to_string(),
    ]
}

/// Nama/path binary tesseract dari env `TESSERACT_BIN`, bawaan `tesseract`.
fn tesseract_bin() -> String {
    std::env::var("TESSERACT_BIN").unwrap_or_else(|_| "tesseract".to_string())
}

/// Semafor global pembatas batch tesseract bersamaan. Terpisah dari semafor VLM:
/// tesseract adalah jalur cadangan, jadi panggilan VLM yang sibuk tidak boleh
/// ikut memblokirnya.
fn semafor_tesseract() -> Arc<Semaphore> {
    static SEMAFOR: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEMAFOR
        .get_or_init(|| Arc::new(Semaphore::new(MAKS_KONKURENSI)))
        .clone()
}

/// Jalankan tesseract untuk satu gambar: bytes lewat stdin, teks dari stdout,
/// tanpa menyimpan berkas ke disk. Proses dibunuh saat timeout.
async fn jalankan_tesseract(
    bin: &str,
    bytes: &[u8],
    bahasa: &str,
    psm: &str,
    batas: Duration,
) -> Result<String, ApiError> {
    let mut child = tokio::process::Command::new(bin)
        .args(argumen_tesseract(bahasa, psm))
        // Satu thread OpenMP per proses: tanpa batas, tesseract membuka thread
        // sebanyak core host dan saling berebut di bawah kuota CPU kontainer
        // (terukur di VM 1,5 CPU: halaman A4 180 dpi ind+eng >90 detik tanpa
        // batas, median 9,2 detik dengan batas 1). Konkurensi batch sudah
        // dibatasi semafor, jadi paralelisme antarpermintaan tetap ada.
        .env("OMP_THREAD_LIMIT", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| {
            // Binary tidak ada/gagal dijalankan: pesan jelas tanpa membocorkan path.
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "layanan OCR tesseract tidak tersedia di server",
            )
        })?;

    // Tulis stdin di task terpisah supaya tidak deadlock bila stdout/stderr penuh
    // selagi gambar besar masih ditulis.
    let mut stdin = child.stdin.take().expect("stdin tesseract ter-pipe");
    let gambar = bytes.to_vec();
    let tulis = tokio::spawn(async move {
        let _ = stdin.write_all(&gambar).await;
        let _ = stdin.shutdown().await;
    });

    // Timeout: future wait_with_output dibuang, child ikut dibuang dan
    // kill_on_drop membunuh prosesnya.
    let output = match tokio::time::timeout(batas, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => {
            tulis.abort();
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                format!("OCR tesseract gagal dijalankan: {e}"),
            ));
        }
        Err(_) => {
            tulis.abort();
            return Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "OCR tesseract melebihi batas waktu",
            ));
        }
    };
    let _ = tulis.await;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let ringkasan: String = stderr.trim().chars().take(200).collect();
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            if ringkasan.is_empty() {
                "OCR tesseract gagal".to_string()
            } else {
                format!("OCR tesseract gagal: {ringkasan}")
            },
        ));
    }

    // Tesseract menutup keluaran dengan form feed; buang whitespace ekor.
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_string())
}

pub async fn tesseract(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;

    let mut mode_raw = String::new();
    let mut files: Vec<Vec<u8>> = Vec::new();
    let mut psm_raw: Vec<String> = Vec::new();

    while let Some(field) = multipart.next_field().await.map_err(internal)? {
        match field.name() {
            Some("mode") => {
                mode_raw = field.text().await.map_err(internal)?;
            }
            Some("file") => {
                files.push(field.bytes().await.map_err(internal)?.to_vec());
            }
            Some("psm") => {
                psm_raw.push(field.text().await.map_err(internal)?);
            }
            _ => {}
        }
    }

    let mode = normalisasi_mode(&mode_raw).ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "mode harus salah satu dari: dokumen, watermark",
        )
    })?;
    validasi_jumlah_file(mode, files.len())?;
    let psm = susun_psm(mode, &psm_raw, files.len())?;
    for (i, bytes) in files.iter().enumerate() {
        let ke = i + 1;
        if bytes.is_empty() {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("berkas ke-{ke} kosong"),
            ));
        }
        if bytes.len() > MAKS_FILE_BYTES {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("berkas ke-{ke} melebihi 10 MiB"),
            ));
        }
        if media::image_mime(bytes).is_none() {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("berkas ke-{ke} bukan gambar JPEG/PNG"),
            ));
        }
    }

    // Izin konkurensi dulu, baru rate limit, seperti ekstrak: penolakan 429
    // (sibuk maupun rate) tidak menghabiskan kuota rate user. Satu hit rate
    // per permintaan batch. Izin dipegang sampai seluruh batch selesai.
    let _izin = coba_izin(semafor_tesseract())?;
    cek_rate_tesseract(&state.limiter, user.user_id)?;

    let bin = tesseract_bin();
    let started = std::time::Instant::now();
    let mut hasil = Vec::with_capacity(files.len());
    // Berurutan per gambar: satu batch tidak memperebutkan CPU dengan dirinya
    // sendiri, dan urutan hasil sama dengan urutan berkas.
    for (bytes, psm) in files.iter().zip(psm.iter()) {
        let mulai = std::time::Instant::now();
        let teks = jalankan_tesseract(&bin, bytes, bahasa(mode), psm, timeout_gambar(mode)).await?;
        hasil.push(json!({
            "teks": teks,
            "ms": mulai.elapsed().as_millis() as u64,
        }));
    }

    Ok(Json(json!({
        "mode": mode,
        "hasil": hasil,
        "ms": started.elapsed().as_millis() as u64,
    }))
    .into_response())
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

    #[test]
    fn mode_dikenal_dan_tidak() {
        assert_eq!(normalisasi_mode("dokumen"), Some("dokumen"));
        assert_eq!(normalisasi_mode(" Watermark "), Some("watermark"));
        // Mode wajib: kosong tidak diberi bawaan.
        assert_eq!(normalisasi_mode(""), None);
        assert_eq!(normalisasi_mode("teks"), None);
        assert_eq!(normalisasi_mode("dokumen2"), None);
    }

    #[test]
    fn bahasa_psm_bawaan_dan_timeout_per_mode() {
        assert_eq!(bahasa("dokumen"), "ind+eng");
        assert_eq!(bahasa("watermark"), "eng");
        assert_eq!(psm_bawaan("dokumen"), "3");
        assert_eq!(psm_bawaan("watermark"), "6");
        assert_eq!(timeout_gambar("dokumen"), Duration::from_secs(60));
        assert_eq!(timeout_gambar("watermark"), Duration::from_secs(30));
    }

    #[test]
    fn jumlah_file_per_mode() {
        assert_eq!(maks_file("dokumen"), 10);
        assert_eq!(maks_file("watermark"), 13);
        for (mode, maks) in [("dokumen", 10), ("watermark", 13)] {
            let err = validasi_jumlah_file(mode, 0).unwrap_err();
            assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(validasi_jumlah_file(mode, 1).is_ok());
            assert!(validasi_jumlah_file(mode, maks).is_ok());
            let err = validasi_jumlah_file(mode, maks + 1).unwrap_err();
            assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[test]
    fn psm_dikenal_dan_tidak() {
        assert_eq!(normalisasi_psm("3"), Some("3"));
        assert_eq!(normalisasi_psm(" 6 "), Some("6"));
        assert_eq!(normalisasi_psm("11"), Some("11"));
        assert_eq!(normalisasi_psm(""), None);
        assert_eq!(normalisasi_psm("4"), None);
        assert_eq!(normalisasi_psm("auto"), None);
    }

    #[test]
    fn susun_psm_bawaan_sejajar_dan_tolak() {
        // Tanpa psm: semua berkas memakai bawaan mode.
        assert_eq!(susun_psm("dokumen", &[], 3).unwrap(), ["3", "3", "3"]);
        assert_eq!(susun_psm("watermark", &[], 2).unwrap(), ["6", "6"]);
        // Sejajar urutan berkas.
        let raw = vec!["11".to_string(), "3".to_string()];
        assert_eq!(susun_psm("dokumen", &raw, 2).unwrap(), ["11", "3"]);
        // Jumlah tidak sama dengan jumlah berkas → 422.
        let err = susun_psm("dokumen", &raw, 3).unwrap_err();
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        let err = susun_psm("watermark", &["6".to_string()], 2).unwrap_err();
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        // Nilai tidak diizinkan → 422.
        let err = susun_psm("dokumen", &["7".to_string()], 1).unwrap_err();
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn argumen_perintah_tesseract() {
        assert_eq!(
            argumen_tesseract("ind+eng", "3"),
            ["stdin", "stdout", "-l", "ind+eng", "--psm", "3"]
        );
        assert_eq!(
            argumen_tesseract("eng", "11"),
            ["stdin", "stdout", "-l", "eng", "--psm", "11"]
        );
    }

    #[test]
    fn rate_limit_tesseract_terpisah_dari_vlm() {
        let limiter = Limiter::default();
        for _ in 0..RATE_MAKS {
            assert!(cek_rate_tesseract(&limiter, 7).is_ok());
        }
        let err = cek_rate_tesseract(&limiter, 7).unwrap_err();
        assert_eq!(err.status, StatusCode::TOO_MANY_REQUESTS);
        // Kuota VLM user yang sama tidak ikut habis, user lain tidak terblokir.
        assert!(cek_rate(&limiter, 7).is_ok());
        assert!(cek_rate_tesseract(&limiter, 8).is_ok());
    }

    #[test]
    fn konkurensi_tesseract_dibatasi_tanpa_antre() {
        let sem = semafor_tesseract();
        let izin1 = coba_izin(sem.clone()).unwrap();
        let _izin2 = coba_izin(sem.clone()).unwrap();
        let err = coba_izin(sem.clone()).unwrap_err();
        assert_eq!(err.status, StatusCode::TOO_MANY_REQUESTS);
        drop(izin1);
        assert!(coba_izin(sem).is_ok());
    }

    #[tokio::test]
    async fn binary_tidak_ada_503_tanpa_path() {
        let err = jalankan_tesseract(
            "tesseract-yang-pasti-tidak-ada-xyz",
            b"\xff\xd8\xff",
            "ind+eng",
            "3",
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(err.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            err.message,
            "layanan OCR tesseract tidak tersedia di server"
        );
    }
}
