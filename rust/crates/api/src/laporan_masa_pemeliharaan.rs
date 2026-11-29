//! Rekap masa pemeliharaan per paket pekerjaan (`GET /api/laporan/masa-pemeliharaan`).
//!
//! Sumber tanggal adalah register dokumen BASTP (berita acara serah terima pekerjaan) pada kontrak paket.
//! Akhir masa pemeliharaan = tanggal BASTP + `kontrak_masa_pemeliharaan_hari`, sama dengan dokumen kontrak
//! (`masa_pemeliharaan_dari_bastp`). Pengaturan dibaca lewat `kontrak_document::load_settings`, jadi nilai
//! default dan validasinya ikut yang sudah dipakai dokumen.

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, NaiveDate, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};

use crate::{kontrak_document, require_auth, AppState};

/// Filter tahun anggaran. Tahun dari header aplikasi dikirim sebagai `tahun`; tanpa nilai, semua tahun.
#[derive(Deserialize)]
pub struct FilterTahun {
    pub tahun: Option<String>,
}

/// Paket dengan BASTP, dibatasi tahun anggaran kegiatan (sama dengan daftar pekerjaan).
const SQL_BASTP: &str = "SELECT CAST(k.id AS SIGNED) AS kontrak_id, k.kode_paket, CAST(p.id AS SIGNED) AS pekerjaan_id, p.nama_paket, r.nomor, r.tanggal \
     FROM tbl_document_registers r \
     JOIN tbl_document_types t ON t.id = r.type_id AND UPPER(t.code) = 'BASTP' \
     JOIN tbl_kontrak k ON k.id = r.kontrak_id \
     JOIN (SELECT kontrak_id, pekerjaan_id FROM kontrak_pekerjaan UNION SELECT id, id_pekerjaan FROM tbl_kontrak WHERE id_pekerjaan IS NOT NULL) kp ON kp.kontrak_id = k.id \
     JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
     JOIN tbl_kegiatan kg ON kg.id = p.kegiatan_id \
     WHERE r.tanggal IS NOT NULL AND (? IS NULL OR kg.tahun_anggaran = ?) \
     ORDER BY r.tanggal, k.id, p.nama_paket, r.id";

/// Satu baris hasil query BASTP: kontrak, paket di dalamnya, dan dokumen BASTP-nya.
#[derive(Clone, Debug, PartialEq)]
pub struct BarisBastp {
    pub kontrak_id: i64,
    pub kode_kontrak: Option<String>,
    pub pekerjaan_id: i64,
    pub nama_paket: Option<String>,
    pub nomor: Option<String>,
    pub tanggal: NaiveDate,
}

/// Satu kontrak dengan BASTP terbaru dan semua paket di dalamnya (konsolidasi bisa banyak paket).
#[derive(Clone, Debug, PartialEq)]
pub struct KelompokKontrak {
    pub kontrak_id: i64,
    pub kode_kontrak: Option<String>,
    pub nomor: Option<String>,
    pub tanggal: NaiveDate,
    pub paket: Vec<(i64, String)>,
}

/// Kelompokkan baris per kontrak. BASTP yang dipakai adalah yang tanggalnya paling baru (baris terakhir menang).
/// Paket di dalam kontrak dikumpulkan tanpa duplikat, urutan kemunculan dipertahankan.
pub fn kelompokkan_per_kontrak(baris: &[BarisBastp]) -> Vec<KelompokKontrak> {
    let mut indeks: std::collections::HashMap<i64, usize> = std::collections::HashMap::new();
    let mut hasil: Vec<KelompokKontrak> = Vec::new();
    for b in baris {
        let i = match indeks.get(&b.kontrak_id) {
            Some(&i) => i,
            None => {
                indeks.insert(b.kontrak_id, hasil.len());
                hasil.push(KelompokKontrak {
                    kontrak_id: b.kontrak_id,
                    kode_kontrak: None,
                    nomor: None,
                    tanggal: b.tanggal,
                    paket: Vec::new(),
                });
                hasil.len() - 1
            }
        };
        let k = &mut hasil[i];
        k.kode_kontrak = b.kode_kontrak.clone();
        k.nomor = b.nomor.clone();
        k.tanggal = b.tanggal;
        let nama = b.nama_paket.clone().unwrap_or_default();
        if !k.paket.iter().any(|(id, _)| *id == b.pekerjaan_id) {
            k.paket.push((b.pekerjaan_id, nama));
        }
    }
    hasil
}

/// Akhir masa pemeliharaan dari tanggal BASTP dan lama masa dalam hari.
pub fn akhir_masa(bastp: NaiveDate, masa_hari: i64) -> NaiveDate {
    bastp + Duration::days(masa_hari)
}

/// Status relatif terhadap `hari_ini`: masa yang belum lewat tanggal akhirnya masih berjalan.
pub fn status_masa(akhir: NaiveDate, hari_ini: NaiveDate) -> &'static str {
    if akhir >= hari_ini {
        "berjalan"
    } else {
        "berakhir"
    }
}

/// Paket aktif tahun ini yang tidak punya BASTP ber-nomor. Urutan mengikuti `semua` (nama paket).
pub fn belum_bastp_bernomor(semua: &[(i64, String)], bernomor: &std::collections::HashSet<i64>) -> Vec<(i64, String)> {
    semua
        .iter()
        .filter(|(id, _)| !bernomor.contains(id))
        .cloned()
        .collect()
}

const SQL_PAKET_AKTIF: &str = "SELECT CAST(p.id AS SIGNED) AS id, p.nama_paket \
     FROM tbl_pekerjaan p JOIN tbl_kegiatan kg ON kg.id = p.kegiatan_id \
     WHERE (? IS NULL OR kg.tahun_anggaran = ?) AND (p.status IS NULL OR p.status != 'canceled') \
     ORDER BY p.nama_paket";

const SQL_BASTP_BERNOMOR: &str = "SELECT DISTINCT CAST(kp.pekerjaan_id AS SIGNED) AS pekerjaan_id \
     FROM tbl_document_registers r \
     JOIN tbl_document_types t ON t.id = r.type_id AND UPPER(t.code) = 'BASTP' \
     JOIN (SELECT kontrak_id, pekerjaan_id FROM kontrak_pekerjaan UNION SELECT id, id_pekerjaan FROM tbl_kontrak WHERE id_pekerjaan IS NOT NULL) kp ON kp.kontrak_id = r.kontrak_id \
     WHERE r.nomor IS NOT NULL AND TRIM(r.nomor) != ''";

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// `GET /api/laporan/masa-pemeliharaan`. Tanpa parameter; satu baris per paket yang punya BASTP.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(filter): Query<FilterTahun>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let tahun = filter.tahun.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    let settings = kontrak_document::load_settings(&state.pool).await?;
    let masa = settings.masa_pemeliharaan_hari;
    let hari_ini = Utc::now().date_naive();
    let rows = rekap(&state.pool, masa, hari_ini, tahun.as_deref()).await.map_err(internal)?;
    let belum = belum_bastp(&state.pool, tahun.as_deref()).await.map_err(internal)?;
    Ok(Json(json!({
        "tahun": tahun,
        "masa_pemeliharaan_hari": masa,
        "data": rows,
        "belum_bastp": belum.iter().map(|(id, nama)| json!({ "pekerjaan_id": id, "nama_paket": nama })).collect::<Vec<_>>(),
    }))
    .into_response())
}

async fn belum_bastp(pool: &MySqlPool, tahun: Option<&str>) -> Result<Vec<(i64, String)>, sqlx::Error> {
    let semua: Vec<(i64, String)> = sqlx::query(SQL_PAKET_AKTIF)
        .bind(tahun)
        .bind(tahun)
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| Ok((r.try_get::<i64, _>("id")?, r.try_get::<Option<String>, _>("nama_paket")?.unwrap_or_default())))
        .collect::<Result<_, sqlx::Error>>()?;
    let bernomor: std::collections::HashSet<i64> = sqlx::query(SQL_BASTP_BERNOMOR)
        .fetch_all(pool)
        .await?
        .iter()
        .map(|r| r.try_get::<i64, _>("pekerjaan_id"))
        .collect::<Result<_, _>>()?;
    Ok(belum_bastp_bernomor(&semua, &bernomor))
}

async fn rekap(
    pool: &MySqlPool,
    masa: i64,
    hari_ini: NaiveDate,
    tahun: Option<&str>,
) -> Result<Vec<Value>, sqlx::Error> {
    let rows = sqlx::query(SQL_BASTP).bind(tahun).bind(tahun).fetch_all(pool).await?;
    let mut baris = Vec::with_capacity(rows.len());
    for r in &rows {
        baris.push(BarisBastp {
            kontrak_id: r.try_get("kontrak_id")?,
            kode_kontrak: r.try_get("kode_paket")?,
            pekerjaan_id: r.try_get("pekerjaan_id")?,
            nama_paket: r.try_get("nama_paket")?,
            nomor: r.try_get("nomor")?,
            tanggal: r.try_get("tanggal")?,
        });
    }
    kelompokkan_per_kontrak(&baris)
        .into_iter()
        .map(|k| {
            let akhir = akhir_masa(k.tanggal, masa);
            Ok(json!({
                "kontrak_id": k.kontrak_id,
                "kode_kontrak": k.kode_kontrak,
                "nomor_bastp": k.nomor,
                "tanggal_bastp": k.tanggal.format("%Y-%m-%d").to_string(),
                "tanggal_akhir": akhir.format("%Y-%m-%d").to_string(),
                "status": status_masa(akhir, hari_ini),
                "paket": k.paket.iter().map(|(id, nama)| json!({ "pekerjaan_id": id, "nama_paket": nama })).collect::<Vec<_>>(),
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tgl_parse(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn tgl(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    #[test]
    fn kelompokkan_satu_kontrak_banyak_paket() {
        let b = |k: i64, p: i64, nomor: &str, tgl: &str| BarisBastp {
            kontrak_id: k,
            kode_kontrak: Some(format!("K{k}")),
            pekerjaan_id: p,
            nama_paket: Some(format!("P{p}")),
            nomor: Some(nomor.into()),
            tanggal: tgl_parse(tgl),
        };
        let hasil = kelompokkan_per_kontrak(&[
            b(1, 10, "lama", "2026-01-01"),
            b(1, 11, "baru", "2026-03-01"),
            b(2, 20, "x", "2026-02-01"),
        ]);
        assert_eq!(hasil.len(), 2);
        assert_eq!(hasil[0].nomor.as_deref(), Some("baru"), "BASTP terbaru dipakai");
        assert_eq!(hasil[0].paket.len(), 2, "kedua paket konsolidasi ada di satu kontrak");
    }

    #[test]
    fn belum_bastp_hanya_paket_tanpa_nomor() {
        let semua = vec![(1, "A".to_string()), (2, "B".to_string()), (3, "C".to_string())];
        let bernomor: std::collections::HashSet<i64> = [2].into_iter().collect();
        let belum = belum_bastp_bernomor(&semua, &bernomor);
        assert_eq!(belum, vec![(1, "A".to_string()), (3, "C".to_string())]);
    }

    #[test]
    fn akhir_masa_menambah_hari_dari_bastp() {
        assert_eq!(akhir_masa(tgl("2026-01-10"), 180), tgl("2026-07-09"));
        assert_eq!(akhir_masa(tgl("2026-01-10"), 0), tgl("2026-01-10"));
    }

    #[test]
    fn status_berjalan_sampai_hari_akhir_termasuk() {
        let akhir = tgl("2026-07-09");
        assert_eq!(status_masa(akhir, tgl("2026-07-09")), "berjalan");
        assert_eq!(status_masa(akhir, tgl("2026-07-10")), "berakhir");
    }
}
