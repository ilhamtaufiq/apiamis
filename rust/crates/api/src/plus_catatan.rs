//! Catatan lapangan per paket pekerjaan untuk **arumanis+**.
//!
//! Berbeda dari `catatan` (catatan pribadi user, `/api/catatan`) dan kolom
//! tunggal `tbl_pekerjaan.catatan`: di sini tiap paket punya riwayat catatan
//! dari banyak penulis, tersimpan di `catatan_pekerjaan` (migrasi
//! `0025_catatan_pekerjaan`).
//!
//! - `GET /api/plus/pekerjaan/{id}/catatan` — 50 catatan terbaru, terbaru dulu.
//! - `POST /api/plus/pekerjaan/{id}/catatan` — tambah catatan, body `{"isi": …}`.
//!
//! Akses ter-scope per bidang sama seperti detail paket (`plus::pekerjaan_detail`):
//! admin semua bidang, user lain hanya bidang penugasannya, belum ditugaskan
//! 403, paket bidang lain 403, paket tidak ada 404.

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};

use crate::{bidang::BidangAccess, AppState};

/// Batas panjang satu catatan lapangan, dalam karakter.
pub const ISI_MAKS: usize = 2_000;
/// Jumlah catatan terbanyak yang dikirim pada `GET`.
const BATAS: u64 = 50;

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn cek_isi(isi: &str) -> Result<String, ApiError> {
    let bersih = isi.trim().to_string();
    if bersih.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Isi catatan wajib diisi.",
        ));
    }
    if bersih.chars().count() > ISI_MAKS {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Catatan maksimal {ISI_MAKS} karakter."),
        ));
    }
    Ok(bersih)
}

/// Paket harus ada dan bidangnya (`COALESCE(tbl_pekerjaan.bidang_id,
/// tbl_kegiatan.bidang_id)`, pola `plus::pekerjaan_detail`) harus dalam akses
/// user. Paket tidak ada 404, di luar akses 403.
async fn pastikan_akses_paket(
    pool: &MySqlPool,
    id: u64,
    access: &BidangAccess,
) -> Result<(), ApiError> {
    let bidang_row = sqlx::query(
        "SELECT CAST(COALESCE(p.bidang_id, k.bidang_id) AS SIGNED) AS bidang_id \
         FROM tbl_pekerjaan p LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
         WHERE p.id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    let Some(bidang_row) = bidang_row else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Pekerjaan tidak ditemukan",
        ));
    };
    let bidang_id: Option<i64> = bidang_row.try_get("bidang_id").map_err(internal)?;
    if !access.allows_id(bidang_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Anda tidak memiliki akses ke bidang paket pekerjaan ini.",
        ));
    }
    Ok(())
}

const SELECT_CATATAN: &str = "SELECT CAST(c.id AS UNSIGNED) AS id, c.isi, \
     COALESCE(u.name, '') AS penulis, CAST(c.created_at AS DATETIME) AS dibuat_pada \
     FROM catatan_pekerjaan c LEFT JOIN users u ON u.id = c.user_id";

fn catatan_json(r: &sqlx::mysql::MySqlRow) -> Result<Value, sqlx::Error> {
    Ok(json!({
        "id": r.try_get::<u64, _>("id")?,
        "isi": r.try_get::<String, _>("isi")?,
        "penulis": r.try_get::<String, _>("penulis")?,
        "dibuat_pada": r.try_get::<Option<chrono::NaiveDateTime>, _>("dibuat_pada")?
            .map(|t| t.format("%Y-%m-%dT%H:%M:%S").to_string()),
    }))
}

/// `GET /api/plus/pekerjaan/{id}/catatan` — catatan lapangan paket, terbaru dulu.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let (_actor, access) = crate::bidang::require_bidang_access(&state, &headers).await?;
    pastikan_akses_paket(&state.pool, id, &access).await?;

    let rows = sqlx::query(&format!(
        "{SELECT_CATATAN} WHERE c.pekerjaan_id = ? \
         ORDER BY c.created_at DESC, c.id DESC LIMIT ?"
    ))
    .bind(id)
    .bind(BATAS)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    let data = rows
        .iter()
        .map(catatan_json)
        .collect::<Result<Vec<_>, _>>()
        .map_err(internal)?;
    Ok(Json(json!({ "data": data })).into_response())
}

/// `POST /api/plus/pekerjaan/{id}/catatan` — tambah catatan lapangan paket.
pub async fn store(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let (actor, access) = crate::bidang::require_bidang_access(&state, &headers).await?;
    pastikan_akses_paket(&state.pool, id, &access).await?;
    let isi = cek_isi(body["isi"].as_str().unwrap_or(""))?;

    let hasil = sqlx::query(
        "INSERT INTO catatan_pekerjaan (pekerjaan_id, user_id, isi, created_at, updated_at) \
         VALUES (?, ?, ?, NOW(), NOW())",
    )
    .bind(id)
    .bind(actor.user_id)
    .bind(&isi)
    .execute(&state.pool)
    .await
    .map_err(internal)?;

    // Baca ulang baris tersimpan supaya `penulis`/`dibuat_pada` persis seperti GET.
    let row = sqlx::query(&format!("{SELECT_CATATAN} WHERE c.id = ?"))
        .bind(hasil.last_insert_id())
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("catatan baru tidak ditemukan setelah disimpan"))?;
    let data = catatan_json(&row).map_err(internal)?;
    Ok((StatusCode::CREATED, Json(json!({ "data": data }))).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isi_di_trim_dan_kosong_ditolak() {
        assert_eq!(cek_isi("  cor beton selesai  ").unwrap(), "cor beton selesai");
        assert_eq!(
            cek_isi("   ").unwrap_err().status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(cek_isi("").is_err());
    }

    #[test]
    fn isi_maksimal_2000_karakter() {
        assert!(cek_isi(&"a".repeat(ISI_MAKS)).is_ok());
        assert_eq!(
            cek_isi(&"a".repeat(ISI_MAKS + 1)).unwrap_err().status,
            StatusCode::UNPROCESSABLE_ENTITY
        );
        // Dihitung per karakter, bukan byte.
        assert!(cek_isi(&"é".repeat(ISI_MAKS)).is_ok());
        assert!(cek_isi(&"é".repeat(ISI_MAKS + 1)).is_err());
    }
}
