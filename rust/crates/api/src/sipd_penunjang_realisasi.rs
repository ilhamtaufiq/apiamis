//! Tracking realisasi belanja Penunjang SIPD Renja (tabel
//! `tbl_sipd_penunjang_realisasi`), diinput manual oleh user per baris
//! rincian. Kunci baris sama dengan tautan SIPD: `id_sub_bl` +
//! `id_rinci_sub_bl` dari cache SIPD. Kolom snapshot menyimpan akun,
//! uraian, dan pagu baris saat input supaya riwayat tetap terbaca bila
//! cache SIPD berubah pada sync berikutnya.
//!
//! Klasifikasi Penunjang/Fisik/Konsultan ada di frontend (rincian-view);
//! backend tidak memvalidasi kategori baris karena sumber rincian adalah
//! cache SIPD di luar apiamis. Realisasi boleh melewati pagu rincian
//! (perubahan anggaran), jadi tidak ada batas atas nominal.

use std::collections::HashMap;

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{mysql::MySqlRow, MySqlPool, Row};

use crate::{require_auth, validation::Errors, AppState};

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn parse_body(body: &Bytes) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

/// Input realisasi yang sudah divalidasi.
#[derive(Debug, PartialEq)]
pub struct RealisasiInput {
    pub id_sub_bl: i64,
    pub id_rinci_sub_bl: i64,
    pub tanggal: String,
    pub nominal: i64,
    pub keterangan: String,
    pub nomor_bukti: Option<String>,
    pub snapshot_kode_akun: Option<String>,
    pub snapshot_nama_akun: Option<String>,
    pub snapshot_uraian: Option<String>,
    pub snapshot_pagu: Option<i64>,
}

fn teks_opsional(input: &Value, field: &str, maks: usize, e: &mut Errors) -> Option<String> {
    let raw = match input.get(field) {
        None | Some(Value::Null) => return None,
        Some(Value::String(s)) => s.trim().to_string(),
        Some(_) => {
            e.add(field, format!("Kolom {field} harus berupa teks."));
            return None;
        }
    };
    if raw.is_empty() {
        return None;
    }
    if raw.chars().count() > maks {
        e.add(field, format!("Kolom {field} maksimal {maks} karakter."));
        return None;
    }
    Some(raw)
}

/// Bilangan bulat JSON (angka atau teks angka). Pecahan ditolak.
fn bilangan_bulat(input: &Value, field: &str) -> Option<i64> {
    match input.get(field) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Validasi body buat/ubah. `dengan_kunci` true untuk POST (kunci baris
/// wajib), false untuk PUT (kunci baris tidak berubah, snapshot lama
/// dipertahankan). Mengembalikan 422 dengan error per kolom.
pub fn validasi_input(input: &Value, dengan_kunci: bool) -> Result<RealisasiInput, ApiError> {
    let mut e = Errors::default();

    let mut id_sub_bl = 0;
    let mut id_rinci_sub_bl = 0;
    if dengan_kunci {
        for (field, tujuan) in [
            ("id_sub_bl", &mut id_sub_bl),
            ("id_rinci_sub_bl", &mut id_rinci_sub_bl),
        ] {
            match bilangan_bulat(input, field) {
                Some(v) if v > 0 => *tujuan = v,
                _ => e.add(
                    field,
                    format!("Kolom {field} wajib berupa bilangan bulat positif."),
                ),
            }
        }
    }

    let tanggal = match input.get("tanggal").and_then(Value::as_str).map(str::trim) {
        Some(t) if !t.is_empty() => match chrono::NaiveDate::parse_from_str(t, "%Y-%m-%d") {
            Ok(d) if d.format("%Y-%m-%d").to_string() == t => t.to_string(),
            _ => {
                e.add(
                    "tanggal",
                    "Kolom tanggal harus tanggal valid format YYYY-MM-DD.",
                );
                String::new()
            }
        },
        _ => {
            e.add("tanggal", "Kolom tanggal wajib diisi.");
            String::new()
        }
    };

    let nominal = match bilangan_bulat(input, "nominal") {
        Some(v) if v > 0 => v,
        _ => {
            e.add(
                "nominal",
                "Kolom nominal wajib berupa bilangan bulat rupiah lebih dari 0.",
            );
            0
        }
    };

    let keterangan = match input
        .get("keterangan")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        Some(t) if !t.is_empty() => {
            if t.chars().count() > 2000 {
                e.add("keterangan", "Kolom keterangan maksimal 2000 karakter.");
            }
            t.to_string()
        }
        _ => {
            e.add("keterangan", "Kolom keterangan wajib diisi.");
            String::new()
        }
    };

    let nomor_bukti = teks_opsional(input, "nomor_bukti", 255, &mut e);
    let snapshot_kode_akun = teks_opsional(input, "snapshot_kode_akun", 64, &mut e);
    let snapshot_nama_akun = teks_opsional(input, "snapshot_nama_akun", 255, &mut e);
    let snapshot_uraian = teks_opsional(input, "snapshot_uraian", 2000, &mut e);
    let snapshot_pagu = match input.get("snapshot_pagu") {
        None | Some(Value::Null) => None,
        Some(_) => match bilangan_bulat(input, "snapshot_pagu") {
            Some(v) if v >= 0 => Some(v),
            _ => {
                e.add(
                    "snapshot_pagu",
                    "Kolom snapshot_pagu harus bilangan bulat minimal 0.",
                );
                None
            }
        },
    };

    e.finish()?;
    Ok(RealisasiInput {
        id_sub_bl,
        id_rinci_sub_bl,
        tanggal,
        nominal,
        keterangan,
        nomor_bukti,
        snapshot_kode_akun,
        snapshot_nama_akun,
        snapshot_uraian,
        snapshot_pagu,
    })
}

const SELECT_KOLOM: &str = "SELECT CAST(r.id AS SIGNED) AS id, CAST(r.id_sub_bl AS SIGNED) AS id_sub_bl, \
    CAST(r.id_rinci_sub_bl AS SIGNED) AS id_rinci_sub_bl, DATE_FORMAT(r.tanggal, '%Y-%m-%d') AS tanggal, \
    CAST(r.nominal AS SIGNED) AS nominal, r.keterangan, r.nomor_bukti, \
    r.snapshot_kode_akun, r.snapshot_nama_akun, r.snapshot_uraian, \
    CAST(r.snapshot_pagu AS SIGNED) AS snapshot_pagu, CAST(r.created_by AS SIGNED) AS created_by, \
    u.name AS created_by_nama, CAST(r.created_at AS DATETIME) AS created_at, \
    CAST(r.updated_at AS DATETIME) AS updated_at \
    FROM tbl_sipd_penunjang_realisasi r LEFT JOIN users u ON u.id = r.created_by";

fn baris_json(r: &MySqlRow) -> Result<Value, ApiError> {
    let waktu = |kolom: &str| -> Result<Value, ApiError> {
        Ok(
            match r
                .try_get::<Option<chrono::NaiveDateTime>, _>(kolom)
                .map_err(internal)?
            {
                Some(t) => json!(t.format("%Y-%m-%dT%H:%M:%S").to_string()),
                None => Value::Null,
            },
        )
    };
    Ok(json!({
        "id": r.try_get::<i64, _>("id").map_err(internal)?,
        "id_sub_bl": r.try_get::<i64, _>("id_sub_bl").map_err(internal)?,
        "id_rinci_sub_bl": r.try_get::<i64, _>("id_rinci_sub_bl").map_err(internal)?,
        "tanggal": r.try_get::<String, _>("tanggal").map_err(internal)?,
        "nominal": r.try_get::<i64, _>("nominal").map_err(internal)?,
        "keterangan": r.try_get::<String, _>("keterangan").map_err(internal)?,
        "nomor_bukti": r.try_get::<Option<String>, _>("nomor_bukti").map_err(internal)?,
        "snapshot_kode_akun": r.try_get::<Option<String>, _>("snapshot_kode_akun").map_err(internal)?,
        "snapshot_nama_akun": r.try_get::<Option<String>, _>("snapshot_nama_akun").map_err(internal)?,
        "snapshot_uraian": r.try_get::<Option<String>, _>("snapshot_uraian").map_err(internal)?,
        "snapshot_pagu": r.try_get::<Option<i64>, _>("snapshot_pagu").map_err(internal)?,
        "created_by": r.try_get::<Option<i64>, _>("created_by").map_err(internal)?,
        "created_by_nama": r.try_get::<Option<String>, _>("created_by_nama").map_err(internal)?,
        "created_at": waktu("created_at")?,
        "updated_at": waktu("updated_at")?,
    }))
}

async fn ambil_satu(pool: &MySqlPool, id: u64) -> Result<Option<Value>, ApiError> {
    let sql = format!("{SELECT_KOLOM} WHERE r.id = ?");
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    row.as_ref().map(baris_json).transpose()
}

/// `GET /api/sipd-penunjang-realisasi?id_sub_bl=`: semua entri realisasi
/// satu sub kegiatan, urut tanggal lalu id.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let id_sub_bl: i64 = query
        .get("id_sub_bl")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    if id_sub_bl <= 0 {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "message": "id_sub_bl wajib diisi" })),
        )
            .into_response());
    }
    let sql = format!("{SELECT_KOLOM} WHERE r.id_sub_bl = ? ORDER BY r.tanggal, r.id");
    let rows = sqlx::query(&sql)
        .bind(id_sub_bl)
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?;
    let data = rows.iter().map(baris_json).collect::<Result<Vec<_>, _>>()?;
    Ok(Json(json!({ "data": data })).into_response())
}

/// `GET /api/sipd-penunjang-realisasi/ringkasan`: agregat realisasi per
/// baris rincian lintas sub kegiatan untuk menu Penunjang. Baris yatim
/// (rincian tidak lagi ada di cache SIPD) tetap dikembalikan apa adanya;
/// frontend yang menyaringnya dari daftar aktif.
pub async fn ringkasan(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let rows = sqlx::query(
        "SELECT CAST(id_sub_bl AS SIGNED) AS id_sub_bl, \
         CAST(id_rinci_sub_bl AS SIGNED) AS id_rinci_sub_bl, \
         CAST(SUM(nominal) AS SIGNED) AS total_nominal, \
         CAST(COUNT(*) AS SIGNED) AS jumlah_entri, \
         DATE_FORMAT(MAX(tanggal), '%Y-%m-%d') AS tanggal_terakhir \
         FROM tbl_sipd_penunjang_realisasi \
         GROUP BY id_sub_bl, id_rinci_sub_bl ORDER BY id_sub_bl, id_rinci_sub_bl",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let mut data = Vec::with_capacity(rows.len());
    for r in &rows {
        data.push(json!({
            "id_sub_bl": r.try_get::<i64, _>("id_sub_bl").map_err(internal)?,
            "id_rinci_sub_bl": r.try_get::<i64, _>("id_rinci_sub_bl").map_err(internal)?,
            "total_nominal": r.try_get::<i64, _>("total_nominal").map_err(internal)?,
            "jumlah_entri": r.try_get::<i64, _>("jumlah_entri").map_err(internal)?,
            "tanggal_terakhir": r.try_get::<Option<String>, _>("tanggal_terakhir").map_err(internal)?,
        }));
    }
    Ok(Json(json!({ "data": data })).into_response())
}

/// `POST /api/sipd-penunjang-realisasi`: tambah entri realisasi.
pub async fn store(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let input = validasi_input(&parse_body(&body), true)?;
    let hasil = sqlx::query(
        "INSERT INTO tbl_sipd_penunjang_realisasi \
         (id_sub_bl, id_rinci_sub_bl, tanggal, nominal, keterangan, nomor_bukti, \
          snapshot_kode_akun, snapshot_nama_akun, snapshot_uraian, snapshot_pagu, \
          created_by, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NOW(), NOW())",
    )
    .bind(input.id_sub_bl)
    .bind(input.id_rinci_sub_bl)
    .bind(&input.tanggal)
    .bind(input.nominal)
    .bind(&input.keterangan)
    .bind(&input.nomor_bukti)
    .bind(&input.snapshot_kode_akun)
    .bind(&input.snapshot_nama_akun)
    .bind(&input.snapshot_uraian)
    .bind(input.snapshot_pagu)
    .bind(user.user_id)
    .execute(&state.pool)
    .await
    .map_err(internal)?;
    let data = ambil_satu(&state.pool, hasil.last_insert_id()).await?;
    Ok((StatusCode::CREATED, Json(json!({ "data": data }))).into_response())
}

/// `PUT /api/sipd-penunjang-realisasi/{id}`: ubah tanggal, nominal,
/// keterangan, dan nomor bukti. Kunci baris dan snapshot tidak berubah.
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    if id == 0 {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Entri realisasi tidak ditemukan.",
        ));
    }
    let input = validasi_input(&parse_body(&body), false)?;
    let hasil = sqlx::query(
        "UPDATE tbl_sipd_penunjang_realisasi \
         SET tanggal = ?, nominal = ?, keterangan = ?, nomor_bukti = ?, updated_at = NOW() \
         WHERE id = ?",
    )
    .bind(&input.tanggal)
    .bind(input.nominal)
    .bind(&input.keterangan)
    .bind(&input.nomor_bukti)
    .bind(id)
    .execute(&state.pool)
    .await
    .map_err(internal)?;
    if hasil.rows_affected() == 0 && ambil_satu(&state.pool, id).await?.is_none() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Entri realisasi tidak ditemukan.",
        ));
    }
    let data = ambil_satu(&state.pool, id).await?;
    Ok(Json(json!({ "data": data })).into_response())
}

/// `DELETE /api/sipd-penunjang-realisasi/{id}`: hapus entri realisasi.
pub async fn destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let hasil = sqlx::query("DELETE FROM tbl_sipd_penunjang_realisasi WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;
    if hasil.rows_affected() == 0 {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Entri realisasi tidak ditemukan.",
        ));
    }
    Ok(Json(json!({ "data": null })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body_valid() -> Value {
        json!({
            "id_sub_bl": 123,
            "id_rinci_sub_bl": 456,
            "tanggal": "2026-12-23",
            "nominal": 1500000,
            "keterangan": "Makan minum rapat koordinasi",
            "nomor_bukti": "SP2D/001",
            "snapshot_kode_akun": "5.1.02.01.01.0052",
            "snapshot_nama_akun": "Belanja Makanan dan Minuman Rapat",
            "snapshot_uraian": "Rapat koordinasi",
            "snapshot_pagu": 10000000
        })
    }

    #[test]
    fn input_valid_diterima_dan_dibersihkan() {
        let mut body = body_valid();
        body["keterangan"] = json!("  Makan minum rapat  ");
        body["nomor_bukti"] = json!("  ");
        let hasil = validasi_input(&body, true).unwrap();
        assert_eq!(hasil.id_sub_bl, 123);
        assert_eq!(hasil.nominal, 1_500_000);
        assert_eq!(hasil.keterangan, "Makan minum rapat");
        assert_eq!(hasil.nomor_bukti, None);
        assert_eq!(hasil.snapshot_pagu, Some(10_000_000));
    }

    #[test]
    fn nominal_pecahan_nol_dan_negatif_ditolak() {
        for nominal in [json!(1.5), json!(0), json!(-100), json!("abc"), Value::Null] {
            let mut body = body_valid();
            body["nominal"] = nominal;
            let err = validasi_input(&body, true).unwrap_err();
            assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[test]
    fn tanggal_tidak_valid_dan_keterangan_kosong_ditolak() {
        for (field, nilai) in [
            ("tanggal", json!("2026-02-30")),
            ("tanggal", json!("23-12-2026")),
            ("tanggal", json!("")),
            ("keterangan", json!("   ")),
            ("keterangan", Value::Null),
        ] {
            let mut body = body_valid();
            body[field] = nilai;
            assert!(validasi_input(&body, true).is_err(), "{field}");
        }
    }

    #[test]
    fn kunci_baris_wajib_positif_saat_buat() {
        for field in ["id_sub_bl", "id_rinci_sub_bl"] {
            let mut body = body_valid();
            body[field] = json!(0);
            assert!(validasi_input(&body, true).is_err(), "{field}");
            // PUT tidak menuntut kunci baris.
            assert!(validasi_input(&body, false).is_ok(), "{field}");
        }
    }

    #[test]
    fn snapshot_pagu_negatif_ditolak_kosong_boleh() {
        let mut body = body_valid();
        body["snapshot_pagu"] = json!(-1);
        assert!(validasi_input(&body, true).is_err());
        body["snapshot_pagu"] = Value::Null;
        assert_eq!(validasi_input(&body, true).unwrap().snapshot_pagu, None);
    }
}
