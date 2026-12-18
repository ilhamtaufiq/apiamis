//! `GET /api/plus/kontrak` — daftar kontrak untuk halaman **arumanis+**.
//!
//! Satu request: daftar kontrak TA berjalan (nomor SPK, penyedia, nilai, tanggal,
//! jumlah paket & bidang, jumlah addendum) plus total nilai untuk filter aktif.
//!
//! Tahun anggaran kontrak diambil dari `id_kegiatan`; bila kosong (data impor lama)
//! jatuh ke tahun kegiatan paket di pivot `kontrak_pekerjaan`.
//!
//! Akses ter-scope per bidang: admin semua, user lain hanya kontrak yang punya
//! paket di bidang penugasannya, `?bidang=` di luar izin 403, belum ditugaskan 403.

use std::collections::HashMap;

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate, Utc};
use serde_json::json;
use shared::ApiError;
use sqlx::Row;

use crate::{
    dashboard::{rows, Bind},
    AppState,
};

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Tahun kontrak: `id_kegiatan`, fallback tahun kegiatan paket di pivot.
const TAHUN_KONTRAK: &str = "COALESCE(\
     (SELECT kg.tahun_anggaran FROM tbl_kegiatan kg WHERE kg.id = k.id_kegiatan), \
     (SELECT MAX(kg2.tahun_anggaran) FROM kontrak_pekerjaan kp2 \
        JOIN tbl_pekerjaan p2 ON p2.id = kp2.pekerjaan_id \
        JOIN tbl_kegiatan kg2 ON kg2.id = p2.kegiatan_id \
      WHERE kp2.kontrak_id = k.id))";

const PER_PAGE: i64 = 20;

/// `GET /api/plus/kontrak?tahun=2026&search=…&bidang=AMS&page=1`
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let (_actor, access) = crate::bidang::require_bidang_access(&state, &headers).await?;

    let tahun = query
        .get("tahun")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| Utc::now().year().to_string());
    let page = query
        .get("page")
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(1);

    let mut where_parts = vec![format!("{TAHUN_KONTRAK} = ?")];
    let mut binds: Vec<Bind> = vec![Bind::Text(tahun.clone())];

    if let Some(term) = query
        .get("search")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let like = format!("%{term}%");
        where_parts.push(
            "(k.spk LIKE ? OR py.nama LIKE ? \
              OR k.id IN (SELECT kp3.kontrak_id FROM kontrak_pekerjaan kp3 \
                            JOIN tbl_pekerjaan p3 ON p3.id = kp3.pekerjaan_id \
                           WHERE p3.nama_paket LIKE ?))"
                .into(),
        );
        binds.extend([
            Bind::Text(like.clone()),
            Bind::Text(like.clone()),
            Bind::Text(like),
        ]);
    }

    if let Some(kode) = query
        .get("bidang")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        where_parts.push(
            "EXISTS (SELECT 1 FROM kontrak_pekerjaan kp4 \
               JOIN tbl_pekerjaan p4 ON p4.id = kp4.pekerjaan_id \
               LEFT JOIN tbl_kegiatan kg4 ON kg4.id = p4.kegiatan_id \
               JOIN bidang b4 ON b4.id = COALESCE(p4.bidang_id, kg4.bidang_id) \
              WHERE kp4.kontrak_id = k.id AND b4.kode = ?)"
                .into(),
        );
        binds.push(Bind::Text(kode.to_string()));
        // `?bidang=` di luar penugasan ditolak 403 (admin bebas).
        access.check_kode(kode)?;
    }

    // Scoping non-admin: kontrak hanya tampil bila punya paket (pivot
    // `kontrak_pekerjaan` atau `id_pekerjaan` langsung) di bidang penugasan.
    if !access.is_admin {
        let placeholders = vec!["?"; access.bidangs.len()].join(",");
        where_parts.push(format!(
            "EXISTS (SELECT 1 FROM tbl_pekerjaan px \
               LEFT JOIN tbl_kegiatan kgx ON kgx.id = px.kegiatan_id \
              WHERE (px.id = k.id_pekerjaan \
                     OR px.id IN (SELECT kpx.pekerjaan_id FROM kontrak_pekerjaan kpx \
                                   WHERE kpx.kontrak_id = k.id)) \
                AND COALESCE(px.bidang_id, kgx.bidang_id) IN ({placeholders}))"
        ));
        binds.extend(access.ids().into_iter().map(Bind::Int));
    }

    let where_sql = format!(" WHERE {}", where_parts.join(" AND "));

    let count_sql = format!(
        "SELECT COUNT(*) AS total, \
         CAST(COALESCE(SUM(CAST(k.nilai_kontrak AS DOUBLE)), 0) AS DOUBLE) AS nilai \
         FROM tbl_kontrak k LEFT JOIN tbl_penyedia py ON py.id = k.id_penyedia{where_sql}"
    );
    let ringkas = rows(&state.pool, &count_sql, &binds).await.map_err(internal)?;
    let total: i64 = ringkas
        .first()
        .and_then(|r| r.try_get::<i64, _>("total").ok())
        .unwrap_or(0);
    let nilai: f64 = ringkas
        .first()
        .and_then(|r| r.try_get::<Option<f64>, _>("nilai").ok().flatten())
        .unwrap_or(0.0);

    // Label bidang & hitungan paket untuk non-admin hanya dari bidangnya,
    // supaya kontrak lintas bidang tidak membocorkan bidang lain.
    let (join_frag, join_binds, paket_expr) = if access.is_admin {
        (String::new(), Vec::new(), "kp.pekerjaan_id")
    } else {
        let placeholders = vec!["?"; access.bidangs.len()].join(",");
        (
            format!(" AND b.id IN ({placeholders})"),
            access.ids().into_iter().map(Bind::Int).collect::<Vec<_>>(),
            "CASE WHEN b.id IS NOT NULL THEN kp.pekerjaan_id END",
        )
    };
    let list_sql = format!(
        "SELECT CAST(k.id AS SIGNED) AS id, COALESCE(NULLIF(k.spk, ''), '-') AS spk, \
         k.tgl_spk, k.tgl_selesai, CAST(COALESCE(k.nilai_kontrak, 0) AS DOUBLE) AS nilai, \
         COALESCE(NULLIF(py.nama, ''), '-') AS penyedia, \
         CAST(COUNT(DISTINCT {paket_expr}) AS SIGNED) AS paket, \
         COALESCE(MIN(b.kode), '-') AS bidang, \
         CAST((SELECT COUNT(*) FROM tbl_kontrak_addendums a WHERE a.kontrak_id = k.id) AS SIGNED) AS addendum, \
         CAST(COALESCE((SELECT a2.nilai_kontrak_sesudah FROM tbl_kontrak_addendums a2 \
            WHERE a2.kontrak_id = k.id AND a2.status = 'disetujui' AND a2.nilai_kontrak_sesudah IS NOT NULL \
            ORDER BY a2.addendum_ke DESC, a2.id DESC LIMIT 1), k.nilai_kontrak) AS DOUBLE) AS nilai_berjalan, \
         COALESCE((SELECT a3.tgl_selesai_sesudah FROM tbl_kontrak_addendums a3 \
            WHERE a3.kontrak_id = k.id AND a3.status = 'disetujui' AND a3.tgl_selesai_sesudah IS NOT NULL \
            ORDER BY a3.addendum_ke DESC, a3.id DESC LIMIT 1), k.tgl_selesai) AS tgl_selesai_berjalan \
         FROM tbl_kontrak k \
         LEFT JOIN tbl_penyedia py ON py.id = k.id_penyedia \
         LEFT JOIN kontrak_pekerjaan kp ON kp.kontrak_id = k.id \
         LEFT JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
         LEFT JOIN tbl_kegiatan kg ON kg.id = p.kegiatan_id \
         LEFT JOIN bidang b ON b.id = COALESCE(p.bidang_id, kg.bidang_id){join_frag}{where_sql} \
         GROUP BY k.id, k.spk, k.tgl_spk, k.tgl_selesai, k.nilai_kontrak, py.nama \
         ORDER BY k.tgl_spk IS NULL, k.tgl_spk DESC, k.id DESC \
         LIMIT ? OFFSET ?"
    );
    // Bind join muncul sebelum bind WHERE di teks SQL.
    let mut list_binds = join_binds;
    list_binds.extend(binds.clone());
    list_binds.push(Bind::Int(PER_PAGE));
    list_binds.push(Bind::Int((page - 1) * PER_PAGE));
    let list = rows(&state.pool, &list_sql, &list_binds)
        .await
        .map_err(internal)?;

    let data: Vec<serde_json::Value> = list
        .iter()
        .map(|r| {
            json!({
                "id": r.try_get::<i64, _>("id").unwrap_or(0),
                "spk": r.try_get::<String, _>("spk").unwrap_or_default(),
                "penyedia": r.try_get::<String, _>("penyedia").unwrap_or_default(),
                "tgl_spk": r.try_get::<Option<NaiveDate>, _>("tgl_spk").ok().flatten().map(|d| d.to_string()),
                "tgl_selesai": r.try_get::<Option<NaiveDate>, _>("tgl_selesai").ok().flatten().map(|d| d.to_string()),
                "nilai": r.try_get::<Option<f64>, _>("nilai").ok().flatten().unwrap_or(0.0),
                "paket": r.try_get::<i64, _>("paket").unwrap_or(0),
                "bidang": r.try_get::<String, _>("bidang").unwrap_or_default(),
                "addendum": r.try_get::<i64, _>("addendum").unwrap_or(0),
                "nilai_berjalan": r.try_get::<Option<f64>, _>("nilai_berjalan").ok().flatten(),
                "tgl_selesai_berjalan": r.try_get::<Option<NaiveDate>, _>("tgl_selesai_berjalan").ok().flatten().map(|d| d.to_string()),
            })
        })
        .collect();

    Ok(Json(json!({
        "tahun": tahun,
        "page": page,
        "per_page": PER_PAGE,
        "total": total,
        "last_page": if total == 0 { 1 } else { (total + PER_PAGE - 1) / PER_PAGE },
        "nilai": nilai,
        "data": data,
    }))
    .into_response())
}
