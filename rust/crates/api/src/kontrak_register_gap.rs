//! Celah register addendum: register dokumen bertipe ADD/Addendum yang belum punya addendum.
//!
//! Deteksi per-register: register ADD kedua dan seterusnya pada kontrak yang
//! sudah punya addendum tetap terdeteksi selama register itu sendiri belum
//! tertaut addendum dan nomornya belum dipakai addendum kontrak tersebut.
//! Register lampiran bentukan sistem (`attachment_type` terisi) bukan gap.
//!
//! `POST /api/kontrak-addendums/register-gaps/{register_id}/notify-pengawas`
//! mengirim notifikasi in-app (tabel `notifications`, modul `notify`) ke user
//! pengawas yang terassign (`user_pekerjaan`) ke pekerjaan kontrak terkait,
//! termasuk lewat pivot `kontrak_pekerjaan`.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
    Json,
};
use chrono::NaiveDate;
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};

use crate::{
    format::number_like_php,
    kontrak::{self},
    kontrak_addendum::{actor, authorize_admin, authorize_view_kontrak, find_kontrak},
    AppState,
};

/// Kode tipe dokumen yang dihitung sebagai addendum: Add pengadaan
/// langsung, alias lama, dan Add-T tender/seleksi.
const TYPE_CODES: [&str; 3] = ["add", "addendum", "add-t"];

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// `normalizeNomor`: trim, lalu spasi berurutan jadi satu spasi, lalu huruf besar.
fn normalize_nomor(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.to_uppercase()
}

fn fmt_date(d: Option<NaiveDate>) -> Value {
    d.map_or(Value::Null, |d| json!(d.format("%Y-%m-%d").to_string()))
}

/// Item celah (satu register) beserta data kontrak, pekerjaan, penyedia, dan pengawas.
///
/// Semua kandidat dimuat batch: kontrak `IN (...)`, hitungan addendum
/// `GROUP BY kontrak_id`, nomor terpakai lewat satu JOIN register-addendum
/// (perbandingan nomor tetap di SQL supaya collation sama seperti query per
/// register sebelumnya), lalu pekerjaan utama + pengawas, pekerjaan pivot,
/// dan penyedia masing-masing satu query `IN (...)` per chunk. Sebelumnya
/// ±7 query per kandidat tanpa paginasi. Urutan dan bentuk hasil sama.
pub(crate) async fn gap_items(pool: &MySqlPool) -> Result<Vec<(i64, Value)>, ApiError> {
    let type_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_document_types WHERE LOWER(TRIM(code)) IN ('add', 'addendum', 'add-t') ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    if type_ids.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = vec!["?"; type_ids.len()].join(", ");
    let sql = format!(
        "SELECT CAST(r.id AS SIGNED), r.nomor, r.tanggal, r.description, CAST(r.nilai AS DOUBLE), \
         CAST(r.kontrak_id AS SIGNED), t.code, t.name \
         FROM tbl_document_registers r LEFT JOIN tbl_document_types t ON t.id = r.type_id \
         WHERE r.type_id IN ({placeholders}) AND r.addendum_id IS NULL \
         AND (r.attachment_type IS NULL OR r.attachment_type = '') \
         ORDER BY r.tanggal DESC, r.id DESC"
    );
    let mut q = sqlx::query(&sql);
    for id in &type_ids {
        q = q.bind(id);
    }
    let registers = q.fetch_all(pool).await.map_err(internal)?;

    struct Kandidat {
        register_id: i64,
        nomor: String,
        tanggal: Option<NaiveDate>,
        description: Option<String>,
        nilai: Option<f64>,
        kontrak_id: i64,
        type_code: Option<String>,
        type_name: Option<String>,
    }
    let mut kandidat: Vec<Kandidat> = Vec::with_capacity(registers.len());
    for r in &registers {
        kandidat.push(Kandidat {
            register_id: r.try_get(0).map_err(internal)?,
            nomor: r.try_get(1).map_err(internal)?,
            tanggal: r.try_get(2).map_err(internal)?,
            description: r.try_get(3).map_err(internal)?,
            nilai: r.try_get(4).map_err(internal)?,
            kontrak_id: r.try_get(5).map_err(internal)?,
            type_code: r.try_get(6).map_err(internal)?,
            type_name: r.try_get(7).map_err(internal)?,
        });
    }
    if kandidat.is_empty() {
        return Ok(Vec::new());
    }

    let mut kontrak_ids: Vec<i64> = kandidat.iter().map(|k| k.kontrak_id).collect();
    kontrak_ids.sort_unstable();
    kontrak_ids.dedup();
    let kontrak_map = kontrak::find_rows_many(pool, &kontrak_ids).await?;

    // Hitungan addendum per kontrak.
    let mut addendum_count: HashMap<i64, i64> = HashMap::new();
    for chunk in kontrak_ids.chunks(1000) {
        let sql = format!(
            "SELECT CAST(kontrak_id AS SIGNED) AS kontrak_id, COUNT(*) AS total \
             FROM tbl_kontrak_addendums WHERE kontrak_id IN ({}) GROUP BY kontrak_id",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            addendum_count.insert(
                r.try_get::<i64, _>("kontrak_id").map_err(internal)?,
                r.try_get::<i64, _>("total").map_err(internal)?,
            );
        }
    }

    // Register yang nomornya sudah dipakai addendum kontraknya (bukan gap).
    // Per-register: kontrak boleh sudah punya addendum lain (register ADD
    // kedua tetap gap). Perbandingan nomor di SQL, sama seperti sebelumnya.
    let register_ids: Vec<i64> = kandidat.iter().map(|k| k.register_id).collect();
    let mut nomor_terpakai: HashSet<i64> = HashSet::new();
    for chunk in register_ids.chunks(1000) {
        let sql = format!(
            "SELECT CAST(r.id AS SIGNED) AS register_id FROM tbl_document_registers r \
             JOIN tbl_kontrak_addendums a ON a.kontrak_id = r.kontrak_id \
             AND a.nomor_addendum = r.nomor WHERE r.id IN ({})",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            nomor_terpakai.insert(r.try_get::<i64, _>("register_id").map_err(internal)?);
        }
    }

    // Pekerjaan utama (id_pekerjaan) + pengawasnya.
    let utama_ids: Vec<i64> = kontrak_map
        .values()
        .filter_map(|k| k.id_pekerjaan)
        .collect();
    let mut utama_map: HashMap<i64, (Value, Option<i64>)> = HashMap::new();
    for chunk in utama_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT CAST(p.id AS SIGNED) AS id, p.nama_paket, p.kode_rekening, \
             CAST(p.pengawas_id AS SIGNED) AS pengawas_id FROM tbl_pekerjaan p \
             WHERE p.id IN ({})",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let id: i64 = r.try_get("id").map_err(internal)?;
            utama_map.insert(
                id,
                (
                    json!({
                        "id": id,
                        "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(internal)?,
                        "kode_rekening": r.try_get::<Option<String>, _>("kode_rekening").map_err(internal)?,
                    }),
                    r.try_get::<Option<i64>, _>("pengawas_id").map_err(internal)?,
                ),
            );
        }
    }
    let pengawas_ids: Vec<i64> = utama_map.values().filter_map(|(_, pw)| *pw).collect();
    let mut pengawas_map: HashMap<i64, Value> = HashMap::new();
    for chunk in pengawas_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id, nama FROM pengawas WHERE id IN ({})",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let id: i64 = r.try_get("id").map_err(internal)?;
            pengawas_map.insert(
                id,
                json!({
                    "id": id,
                    "nama": r.try_get::<Option<String>, _>("nama").map_err(internal)?,
                }),
            );
        }
    }

    // Pekerjaan pivot per kontrak, urut id.
    let mut pivot_map: HashMap<i64, Vec<Value>> = HashMap::new();
    for chunk in kontrak_ids.chunks(1000) {
        let sql = format!(
            "SELECT CAST(kp.kontrak_id AS SIGNED) AS kontrak_id, CAST(p.id AS SIGNED) AS id, \
             p.nama_paket, p.kode_rekening FROM kontrak_pekerjaan kp \
             JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
             WHERE kp.kontrak_id IN ({}) ORDER BY kp.kontrak_id, p.id",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let kid: i64 = r.try_get("kontrak_id").map_err(internal)?;
            pivot_map.entry(kid).or_default().push(json!({
                "id": r.try_get::<i64, _>("id").map_err(internal)?,
                "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(internal)?,
                "kode_rekening": r.try_get::<Option<String>, _>("kode_rekening").map_err(internal)?,
            }));
        }
    }

    // Penyedia semua kontrak kandidat.
    let penyedia_ids: Vec<i64> = kontrak_map
        .values()
        .filter_map(|k| k.id_penyedia)
        .collect();
    let mut penyedia_map: HashMap<i64, Value> = HashMap::new();
    for chunk in penyedia_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id, nama FROM tbl_penyedia WHERE id IN ({})",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let id: i64 = r.try_get("id").map_err(internal)?;
            penyedia_map.insert(
                id,
                json!({
                    "id": id,
                    "nama": r.try_get::<Option<String>, _>("nama").map_err(internal)?,
                }),
            );
        }
    }

    let mut out = Vec::new();
    for k in kandidat {
        let Some(kontrak) = kontrak_map.get(&k.kontrak_id) else {
            continue;
        };
        if normalize_nomor(&k.nomor).is_empty() {
            continue;
        }
        if nomor_terpakai.contains(&k.register_id) {
            continue;
        }
        let pekerjaan = kontrak
            .id_pekerjaan
            .and_then(|pid| utama_map.get(&pid));
        out.push((
            k.register_id,
            json!({
                "register_id": k.register_id,
                "nomor_register": k.nomor,
                "tanggal_register": fmt_date(k.tanggal),
                "type_code": k.type_code,
                "type_name": k.type_name,
                "description": k.description,
                "nilai": k.nilai.map_or(Value::Null, number_like_php),
                "kontrak_id": k.kontrak_id,
                "addendum_id": Value::Null,
                "addendum_count": addendum_count.get(&k.kontrak_id).copied().unwrap_or(0),
                "pekerjaan": pekerjaan.map(|(summary, _)| summary.clone()).unwrap_or(Value::Null),
                "pekerjaans": pivot_map.get(&k.kontrak_id).cloned().unwrap_or_default(),
                "penyedia": kontrak
                    .id_penyedia
                    .and_then(|id| penyedia_map.get(&id).cloned())
                    .unwrap_or(Value::Null),
                "pengawas": pekerjaan
                    .and_then(|(_, pw)| *pw)
                    .and_then(|pw| pengawas_map.get(&pw).cloned())
                    .unwrap_or(Value::Null),
            }),
        ));
    }
    Ok(out)
}

fn payload(items: Vec<Value>) -> Value {
    json!({
        "total": items.len(),
        "items": items,
        "type_codes": TYPE_CODES,
    })
}

/// `GET /api/kontrak-addendums/register-gaps`: admin.
pub async fn register_gaps(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;
    let items = gap_items(&state.pool)
        .await?
        .into_iter()
        .map(|(_, v)| v)
        .collect();
    Ok(Json(payload(items)).into_response())
}

/// `GET /api/kontrak/{id}/addendum-register-gaps`: celah untuk satu kontrak, sesuai akses kontrak.
pub async fn register_gaps_for_kontrak(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let k = find_kontrak(&state.pool, id).await?;
    authorize_view_kontrak(&state, &a, &k).await?;
    let items: Vec<Value> = gap_items(&state.pool)
        .await?
        .into_iter()
        .filter(|(_, v)| v["kontrak_id"] == json!(id))
        .map(|(_, v)| v)
        .collect();
    Ok(Json(payload(items)).into_response())
}


/// `POST /api/kontrak-addendums/register-gaps/{register_id}/notify-pengawas`:
/// admin menginstruksikan pengawas terassign melengkapi addendum dari gap ini
/// lewat notifikasi in-app. Penerima: user ber-role pengawas/konsultan
/// pengawas/TFL yang terassign (`user_pekerjaan`) ke pekerjaan kontrak,
/// termasuk paket pivot konsolidasi. Tanpa penerima, 422 dengan pesan jelas.
pub async fn notify_pengawas(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(register_id): Path<String>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;
    let register_id: i64 = register_id
        .parse()
        .map_err(|_| ApiError::not_found())?;

    let gap = gap_items(&state.pool)
        .await?
        .into_iter()
        .find(|(id, _)| *id == register_id)
        .map(|(_, v)| v)
        .ok_or_else(ApiError::not_found)?;
    let kontrak_id = gap["kontrak_id"].as_i64().unwrap_or(0);
    let nomor = gap["nomor_register"].as_str().unwrap_or("-").to_string();

    let penerima: Vec<u64> = sqlx::query_scalar(
        "SELECT DISTINCT u.id FROM users u \
         JOIN user_pekerjaan up ON up.user_id = u.id \
         JOIN model_has_roles mr ON mr.model_id = u.id \
           AND mr.model_type = 'App\\\\Models\\\\User' \
         JOIN roles r ON r.id = mr.role_id \
           AND LOWER(r.name) IN ('pengawas', 'konsultan_pengawas', 'tfl') \
         WHERE up.pekerjaan_id IN ( \
           SELECT id_pekerjaan FROM tbl_kontrak WHERE id = ? AND id_pekerjaan IS NOT NULL \
           UNION SELECT pekerjaan_id FROM kontrak_pekerjaan WHERE kontrak_id = ?) \
         ORDER BY u.id",
    )
    .bind(kontrak_id)
    .bind(kontrak_id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    if penerima.is_empty() {
        return Err(ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "Tidak ada pengawas yang terassign ke pekerjaan kontrak ini; assign pengawas terlebih dahulu",
        ));
    }

    let mut tx = state.pool.begin().await.map_err(internal)?;
    crate::notify::to_users(
        &mut tx,
        &penerima,
        "Lengkapi Addendum Kontrak",
        &format!(
            "Nomor addendum {nomor} sudah terbit di register dokumen, tetapi detail addendumnya belum dibuat. Mohon lengkapi pengajuan addendum untuk kontrak terkait."
        ),
        Some("/kontrak-addendums?status=perlu_dilengkapi"),
        "warning",
    )
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;

    Ok(Json(json!({
        "message": "Instruksi melengkapi addendum terkirim ke pengawas terassign",
        "register_id": register_id,
        "kontrak_id": kontrak_id,
        "notified_user_ids": penerima,
    }))
    .into_response())
}
