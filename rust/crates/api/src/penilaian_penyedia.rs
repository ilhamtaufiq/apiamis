//! Penilaian penyedia oleh PPK (`GET /api/penilaian-penyedia`).
//!
//! Data diambil dari dashboard publik INAPROC "Rincian Penilaian Penyedia oleh Instansi" (Metabase).
//! Server mengambil data itu paling sering sekali per jam lalu menyimpannya di memori. Nama paket Arumanis
//! dicocokkan dengan nama paket INAPROC setelah dinormalisasi (huruf kecil, tanda baca dihapus, spasi dirapikan).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::Row;

use crate::{desa::internal, require_auth, AppState};

const BASE: &str = "https://analytics.inaproc.id/api/public/dashboard";
const DASHBOARD_UUID: &str = "c208eb7b-ff10-4797-929d-c420fc7f26ae";
const DASHCARD_ID: &str = "4873";
const CARD_ID: &str = "4466";
const INSTANSI: &str = "Pemerintah Daerah Kab. Cianjur";
const TTL: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Debug, PartialEq)]
pub struct BarisInaproc {
    pub nama_paket: String,
    pub kode_paket: String,
    pub nama_satker: String,
    pub status: String,
    pub skor: Option<f64>,
    pub tanggal: Option<String>,
}

#[derive(Clone)]
struct Simpanan {
    diambil: Instant,
    diambil_pada: String,
    baris: Vec<BarisInaproc>,
}

static CACHE: Mutex<Option<HashMap<String, Simpanan>>> = Mutex::new(None);

#[derive(Deserialize)]
pub struct FilterIndex {
    pub tahun: Option<String>,
    /// `belum`, `sudah`, `tidak_ditemukan`, atau kosong untuk semua.
    pub status: Option<String>,
    pub refresh: Option<bool>,
}

/// Normalisasi nama paket untuk pencocokan: huruf kecil, selain huruf dan angka menjadi spasi, spasi dirapikan.
pub fn normalisasi_nama(teks: &str) -> String {
    let bersih: String = teks
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    bersih.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Status satu paket dari semua baris INAPROC yang cocok dengan namanya. Ada yang sudah dinilai berarti sudah.
pub fn tentukan_status(cocok: &[&BarisInaproc]) -> &'static str {
    if cocok.is_empty() {
        return "tidak_ditemukan";
    }
    if cocok.iter().any(|b| b.status.eq_ignore_ascii_case("Sudah Dinilai")) {
        "sudah_dinilai"
    } else {
        "belum_dinilai"
    }
}

fn teks(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn parameter_id(params: &[Value], slug: &str) -> Result<String, String> {
    params
        .iter()
        .find(|p| p.get("slug").and_then(Value::as_str) == Some(slug))
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("parameter {slug} tidak ditemukan di dashboard INAPROC"))
}

/// Mengambil baris penilaian untuk satu tahun anggaran dari INAPROC.
async fn ambil_dari_inaproc(tahun: &str) -> Result<Vec<BarisInaproc>, String> {
    let client = crate::procurement_spse::client();

    let dashboard: Value = client
        .get(format!("{BASE}/{DASHBOARD_UUID}"))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    let params = dashboard
        .get("parameters")
        .and_then(Value::as_array)
        .ok_or_else(|| "dashboard INAPROC tidak punya parameter".to_string())?;
    let id_tahun = parameter_id(params, "tahun_anggaran")?;
    let id_instansi = parameter_id(params, "nama_instansi")?;

    let filter = json!([
        { "id": id_tahun, "type": "string/=", "value": [tahun] },
        { "id": id_instansi, "type": "string/=", "value": [INSTANSI] },
    ]);
    let url = format!("{BASE}/{DASHBOARD_UUID}/dashcard/{DASHCARD_ID}/card/{CARD_ID}");
    let hasil: Value = client
        .get(url)
        .query(&[("parameters", filter.to_string())])
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;

    let data = hasil.get("data").ok_or_else(|| "respons INAPROC tanpa data".to_string())?;
    let kolom: Vec<&str> = data
        .get("cols")
        .and_then(Value::as_array)
        .map(|cols| cols.iter().map(|c| c.get("name").and_then(Value::as_str).unwrap_or("")).collect())
        .unwrap_or_default();
    let indeks = |nama: &str| kolom.iter().position(|k| *k == nama);

    let (Some(i_paket), Some(i_kode), Some(i_satker), Some(i_status), Some(i_skor), Some(i_tgl)) = (
        indeks("nama_paket"),
        indeks("kode_paket"),
        indeks("nama_satker"),
        indeks("status_penilaian"),
        indeks("skor_penilaian"),
        indeks("tanggal_penilaian"),
    ) else {
        return Err("kolom penilaian INAPROC berubah".to_string());
    };

    let baris = data.get("rows").and_then(Value::as_array).cloned().unwrap_or_default();
    Ok(baris
        .iter()
        .filter_map(|r| r.as_array())
        .map(|r| BarisInaproc {
            nama_paket: teks(r.get(i_paket)),
            kode_paket: teks(r.get(i_kode)),
            nama_satker: teks(r.get(i_satker)),
            status: teks(r.get(i_status)),
            skor: r.get(i_skor).and_then(Value::as_f64),
            tanggal: Some(teks(r.get(i_tgl))).filter(|s| !s.is_empty()),
        })
        .filter(|b| !b.nama_paket.is_empty())
        .collect())
}

/// Data INAPROC dari simpanan bila masih baru. Bila gagal diambil ulang, simpanan lama tetap dipakai.
async fn baris_inaproc(tahun: &str, paksa: bool) -> Result<Simpanan, ApiError> {
    let ada = {
        let kunci = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        kunci.as_ref().and_then(|m| m.get(tahun).cloned())
    };
    if let Some(s) = &ada {
        if !paksa && s.diambil.elapsed() < TTL {
            return Ok(s.clone());
        }
    }

    match ambil_dari_inaproc(tahun).await {
        Ok(baris) => {
            let baru = Simpanan {
                diambil: Instant::now(),
                diambil_pada: Utc::now().to_rfc3339(),
                baris,
            };
            let mut kunci = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            kunci.get_or_insert_with(HashMap::new).insert(tahun.to_string(), baru.clone());
            Ok(baru)
        }
        Err(e) => match ada {
            Some(lama) => {
                tracing::warn!("penilaian penyedia: pakai data lama, ambil ulang gagal: {e}");
                Ok(lama)
            }
            None => Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "Data penilaian dari INAPROC belum bisa diambil. Coba lagi beberapa saat.",
            )),
        },
    }
}

/// `GET /api/penilaian-penyedia?tahun=&status=&refresh=`. Membandingkan paket Arumanis dengan data INAPROC.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FilterIndex>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;

    let tahun = q
        .tahun
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| Utc::now().year().to_string());
    let status_filter = q.status.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(s) = &status_filter {
        if !["belum", "sudah", "tidak_ditemukan"].contains(&s.as_str()) {
            return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "Status tidak dikenal."));
        }
    }

    let simpanan = baris_inaproc(&tahun, q.refresh.unwrap_or(false)).await?;

    let paket = sqlx::query(
        "SELECT CAST(p.id AS SIGNED) AS id, p.nama_paket AS nama \
         FROM tbl_pekerjaan p INNER JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
         WHERE k.tahun_anggaran = ? AND (p.status IS NULL OR p.status != 'canceled') \
         ORDER BY p.nama_paket",
    )
    .bind(&tahun)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let mut indeks: HashMap<String, Vec<&BarisInaproc>> = HashMap::new();
    for b in &simpanan.baris {
        indeks.entry(normalisasi_nama(&b.nama_paket)).or_default().push(b);
    }

    let mut cocok_kunci: HashSet<String> = HashSet::new();
    let mut ringkasan = [0i64; 3]; // belum, sudah, tidak_ditemukan
    let mut data = Vec::new();
    for r in &paket {
        let id: i64 = r.try_get("id").map_err(internal)?;
        let nama: String = r.try_get("nama").map_err(internal)?;
        let kunci = normalisasi_nama(&nama);
        let cocok = indeks.get(&kunci).cloned().unwrap_or_default();
        if !cocok.is_empty() {
            cocok_kunci.insert(kunci);
        }
        let status = tentukan_status(&cocok);
        match status {
            "belum_dinilai" => ringkasan[0] += 1,
            "sudah_dinilai" => ringkasan[1] += 1,
            _ => ringkasan[2] += 1,
        }
        if let Some(f) = &status_filter {
            let cocok_filter = match f.as_str() {
                "belum" => status == "belum_dinilai",
                "sudah" => status == "sudah_dinilai",
                _ => status == "tidak_ditemukan",
            };
            if !cocok_filter {
                continue;
            }
        }
        let rujukan = cocok
            .iter()
            .find(|b| b.status.eq_ignore_ascii_case("Sudah Dinilai"))
            .or(cocok.first())
            .copied();
        data.push(json!({
            "pekerjaan_id": id,
            "nama_paket": nama,
            "status": status,
            "skor": rujukan.and_then(|b| b.skor),
            "tanggal_penilaian": rujukan.and_then(|b| b.tanggal.clone()),
            "nama_satker": rujukan.map(|b| b.nama_satker.clone()),
            "kode_paket": rujukan.map(|b| b.kode_paket.clone()),
        }));
    }

    let hanya_inaproc = simpanan
        .baris
        .iter()
        .map(|b| normalisasi_nama(&b.nama_paket))
        .collect::<HashSet<_>>()
        .difference(&cocok_kunci)
        .count();

    Ok(Json(json!({
        "tahun": tahun,
        "sumber": "INAPROC · Rincian Penilaian Penyedia oleh Instansi",
        "diambil_pada": simpanan.diambil_pada,
        "ringkasan": {
            "pekerjaan_total": paket.len(),
            "belum_dinilai": ringkasan[0],
            "sudah_dinilai": ringkasan[1],
            "tidak_ditemukan": ringkasan[2],
            "hanya_di_inaproc": hanya_inaproc,
        },
        "data": data,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn baris(nama: &str, status: &str) -> BarisInaproc {
        BarisInaproc {
            nama_paket: nama.into(),
            kode_paket: "1".into(),
            nama_satker: "DINAS".into(),
            status: status.into(),
            skor: None,
            tanggal: None,
        }
    }

    #[test]
    fn normalisasi_abaikan_tanda_baca_dan_spasi() {
        assert_eq!(
            normalisasi_nama("Pembangunan TPT RW. 10 dan 13 Desa Ciranjang Kec.Ciranjang.."),
            normalisasi_nama("Pembangunan  TPT RW 10 dan 13 Desa Ciranjang Kec Ciranjang")
        );
    }

    #[test]
    fn status_sudah_mengalahkan_belum() {
        let a = baris("X", "Belum Dinilai");
        let b = baris("X", "Sudah Dinilai");
        assert_eq!(tentukan_status(&[&a, &b]), "sudah_dinilai");
        assert_eq!(tentukan_status(&[&a]), "belum_dinilai");
        assert_eq!(tentukan_status(&[]), "tidak_ditemukan");
    }
}
