//! Unsync dan abaikan sub kegiatan SIPD (tabel `tbl_sipd_sync_abaikan`).
//!
//! Sync SIPD menawarkan sub kegiatan SIPD sebagai baris buat baru/perbarui
//! Program Kegiatan (`tbl_kegiatan`). Sub kegiatan yang tidak relevan untuk
//! arumanis perlu bisa dikeluarkan dari daftar itu secara permanen:
//!
//! - **Abaikan** (POST tanpa `kegiatan_id`): catat `id_sub_bl` +
//!   `tahun_anggaran` ke daftar abaikan; sync berikutnya tidak menawarkan
//!   baris itu lagi. Idempoten.
//! - **Unsync** (POST dengan `kegiatan_id`): hapus kegiatan hasil sync dan
//!   catat abaikan dalam satu transaksi. Ditolak 422, tanpa menghapus atau
//!   mencatat apa pun, bila kegiatan masih terhubung dengan pekerjaan atau
//!   pemetaan role kegiatan (lihat `kegiatan_write::pastikan_kegiatan_bisa_dihapus`).
//! - **Tampilkan lagi** (DELETE `/{id}`): batalkan abaikan; baris kembali
//!   ditawarkan pada sync berikutnya.
//!
//! Keterhubungan kegiatan dengan sub kegiatan SIPD dinilai dengan tiga jalur
//! yang sama seperti pencocokan frontend (`matchKegiatanForSipd` di
//! arumanis): `sipd_id_sub_bl` cocok, atau kode sub kegiatan cocok
//! (`kode_sub_giat` kegiatan atau salah satu `kode_rekening`), atau nama sub
//! kegiatan + tahun anggaran cocok dan hanya ada satu kegiatan seperti itu.
//! Jalur nama perlu ada karena kegiatan lama hasil pencocokan nama belum
//! tentu menyimpan `sipd_id_sub_bl`/`kode_sub_giat`.
//!
//! Guard bidang mencerminkan tulis kegiatan sync SIPD
//! (`kegiatan_write::guard_tulis_kegiatan`): non-admin wajib ditugaskan
//! bidang dan hanya mengabaikan/meng-unsync sub kegiatan bidangnya, admin
//! bebas. Untuk unsync, bidang kegiatan tersimpan yang menentukan; body
//! hanya membuktikan bidang bila kegiatan lama belum terpetakan. Untuk
//! abaikan murni dan batal abaikan, bidang diturunkan dari
//! `kode_sub_giat` + `sub_bidang` snapshot (kode 1.03 butuh sub bidang
//! Air Minum/Sanitasi untuk terpetakan ke AMS).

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

use crate::{
    changes,
    kegiatan_write::{
        attributes, bidang_kegiatan_tersimpan, guard_tulis_kegiatan, pastikan_kegiatan_bisa_dihapus,
    },
    require_auth,
    validation::Errors,
    AppState,
};

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn parse_body(body: &Bytes) -> Value {
    serde_json::from_slice(body).unwrap_or(Value::Null)
}

/// Input abaikan/unsync yang sudah divalidasi.
#[derive(Debug, PartialEq)]
pub struct AbaikanInput {
    pub id_sub_bl: i64,
    pub tahun_anggaran: String,
    pub kode_sub_giat: Option<String>,
    pub nama_sub_kegiatan: Option<String>,
    pub sub_bidang: Option<String>,
    pub kegiatan_id: Option<i64>,
}

fn bilangan_bulat(input: &Value, field: &str) -> Option<i64> {
    match input.get(field) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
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

/// Validasi body POST. Mengembalikan 422 dengan error per kolom.
pub fn validasi_input(input: &Value) -> Result<AbaikanInput, ApiError> {
    let mut e = Errors::default();

    let id_sub_bl = match bilangan_bulat(input, "id_sub_bl") {
        Some(v) if v > 0 => v,
        _ => {
            e.add(
                "id_sub_bl",
                "Kolom id_sub_bl wajib berupa bilangan bulat positif.",
            );
            0
        }
    };

    // Tahun diterima sebagai teks atau angka, disimpan sebagai teks seperti
    // tbl_kegiatan.tahun_anggaran.
    let tahun_anggaran = match input.get("tahun_anggaran") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => {
            e.add("tahun_anggaran", "Kolom tahun_anggaran wajib diisi.");
            String::new()
        }
    };
    if tahun_anggaran.chars().count() > 50 {
        e.add(
            "tahun_anggaran",
            "Kolom tahun_anggaran maksimal 50 karakter.",
        );
    }

    let kode_sub_giat = teks_opsional(input, "kode_sub_giat", 64, &mut e);
    let nama_sub_kegiatan = teks_opsional(input, "nama_sub_kegiatan", 255, &mut e);
    let sub_bidang = teks_opsional(input, "sub_bidang", 255, &mut e);

    let kegiatan_id = match input.get("kegiatan_id") {
        None | Some(Value::Null) => None,
        Some(_) => match bilangan_bulat(input, "kegiatan_id") {
            Some(v) if v > 0 => Some(v),
            _ => {
                e.add(
                    "kegiatan_id",
                    "Kolom kegiatan_id harus berupa bilangan bulat positif.",
                );
                None
            }
        },
    };

    e.finish()?;
    Ok(AbaikanInput {
        id_sub_bl,
        tahun_anggaran,
        kode_sub_giat,
        nama_sub_kegiatan,
        sub_bidang,
        kegiatan_id,
    })
}

/// Normalisasi nama untuk jalur pencocokan nama, mengikuti
/// `normalizeSyncText` frontend (huruf kecil, spasi tunggal). Diakritik
/// tidak dilipat di sini; nama sub kegiatan SIPD tidak memakainya.
fn normalisasi_nama(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Apakah kegiatan terbukti terhubung ke sub kegiatan SIPD ini, lewat jalur
/// sipd_id atau kode. Jalur nama dinilai terpisah karena butuh hitungan
/// keunikan dari database.
pub fn terhubung_lewat_id_atau_kode(
    sipd_id_sub_bl_kegiatan: Option<i64>,
    kode_sub_giat_kegiatan: Option<&str>,
    kode_rekening_kegiatan: &[String],
    id_sub_bl: i64,
    kode_sub_giat: Option<&str>,
) -> bool {
    if sipd_id_sub_bl_kegiatan == Some(id_sub_bl) {
        return true;
    }
    let Some(kode) = kode_sub_giat.map(str::trim).filter(|k| !k.is_empty()) else {
        return false;
    };
    if kode_sub_giat_kegiatan.map(str::trim) == Some(kode) {
        return true;
    }
    kode_rekening_kegiatan.iter().any(|r| r.trim() == kode)
}

const SELECT_KOLOM: &str =
    "SELECT CAST(id AS SIGNED) AS id, CAST(id_sub_bl AS SIGNED) AS id_sub_bl, \
    tahun_anggaran, kode_sub_giat, nama_sub_kegiatan, sub_bidang, \
    CAST(created_by AS SIGNED) AS created_by, \
    CAST(created_at AS DATETIME) AS created_at, CAST(updated_at AS DATETIME) AS updated_at \
    FROM tbl_sipd_sync_abaikan";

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
        "tahun_anggaran": r.try_get::<String, _>("tahun_anggaran").map_err(internal)?,
        "kode_sub_giat": r.try_get::<Option<String>, _>("kode_sub_giat").map_err(internal)?,
        "nama_sub_kegiatan": r.try_get::<Option<String>, _>("nama_sub_kegiatan").map_err(internal)?,
        "sub_bidang": r.try_get::<Option<String>, _>("sub_bidang").map_err(internal)?,
        "created_by": r.try_get::<Option<i64>, _>("created_by").map_err(internal)?,
        "created_at": waktu("created_at")?,
        "updated_at": waktu("updated_at")?,
    }))
}

async fn ambil_per_kunci(
    pool: &MySqlPool,
    id_sub_bl: i64,
    tahun_anggaran: &str,
) -> Result<Option<Value>, ApiError> {
    let sql = format!("{SELECT_KOLOM} WHERE id_sub_bl = ? AND tahun_anggaran = ?");
    let row = sqlx::query(&sql)
        .bind(id_sub_bl)
        .bind(tahun_anggaran)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    row.as_ref().map(baris_json).transpose()
}

/// Catat abaikan (upsert pada kunci unik id_sub_bl + tahun_anggaran).
/// Snapshot lama dipertahankan bila panggilan ulang tidak membawa nilai baru.
async fn catat_abaikan<'e, E>(exec: E, input: &AbaikanInput, user_id: u64) -> Result<(), ApiError>
where
    E: sqlx::Executor<'e, Database = sqlx::MySql>,
{
    sqlx::query(
        "INSERT INTO tbl_sipd_sync_abaikan \
         (id_sub_bl, tahun_anggaran, kode_sub_giat, nama_sub_kegiatan, sub_bidang, \
          created_by, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, NOW(), NOW()) \
         ON DUPLICATE KEY UPDATE \
          kode_sub_giat = COALESCE(VALUES(kode_sub_giat), kode_sub_giat), \
          nama_sub_kegiatan = COALESCE(VALUES(nama_sub_kegiatan), nama_sub_kegiatan), \
          sub_bidang = COALESCE(VALUES(sub_bidang), sub_bidang), \
          updated_at = NOW()",
    )
    .bind(input.id_sub_bl)
    .bind(&input.tahun_anggaran)
    .bind(&input.kode_sub_giat)
    .bind(&input.nama_sub_kegiatan)
    .bind(&input.sub_bidang)
    .bind(user_id)
    .execute(exec)
    .await
    .map_err(internal)?;
    Ok(())
}

/// Body pembukti bidang untuk guard: kode sub kegiatan + sub bidang.
fn body_bidang(kode_sub_giat: Option<&str>, sub_bidang: Option<&str>) -> Value {
    json!({
        "kode_sub_giat": kode_sub_giat,
        "sub_bidang": sub_bidang,
    })
}

/// `GET /api/sipd-sync-abaikan?tahun=YYYY`: daftar abaikan, opsional
/// disaring satu tahun anggaran.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let tahun = query
        .get("tahun")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let rows = match &tahun {
        Some(tahun) => {
            let sql = format!("{SELECT_KOLOM} WHERE tahun_anggaran = ? ORDER BY id_sub_bl, id");
            sqlx::query(&sql)
                .bind(tahun)
                .fetch_all(&state.pool)
                .await
                .map_err(internal)?
        }
        None => {
            let sql = format!("{SELECT_KOLOM} ORDER BY tahun_anggaran, id_sub_bl, id");
            sqlx::query(&sql)
                .fetch_all(&state.pool)
                .await
                .map_err(internal)?
        }
    };
    let data = rows.iter().map(baris_json).collect::<Result<Vec<_>, _>>()?;
    Ok(Json(json!({ "data": data })).into_response())
}

/// `POST /api/sipd-sync-abaikan`: abaikan saja, atau unsync bila
/// `kegiatan_id` diisi (hapus kegiatan + abaikan satu transaksi).
pub async fn store(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let input = validasi_input(&parse_body(&body))?;

    let Some(kegiatan_id) = input.kegiatan_id else {
        // Abaikan murni: bidang diturunkan dari kode + sub bidang body,
        // sama seperti membuat kegiatan dari sync SIPD.
        guard_tulis_kegiatan(
            &state.pool,
            user.user_id,
            None,
            &body_bidang(input.kode_sub_giat.as_deref(), input.sub_bidang.as_deref()),
        )
        .await?;
        let sudah_ada = ambil_per_kunci(&state.pool, input.id_sub_bl, &input.tahun_anggaran)
            .await?
            .is_some();
        catat_abaikan(&state.pool, &input, user.user_id).await?;
        let data = ambil_per_kunci(&state.pool, input.id_sub_bl, &input.tahun_anggaran).await?;
        let status = if sudah_ada {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        return Ok((
            status,
            Json(json!({
                "data": data,
                "message": "Sub kegiatan diabaikan dan tidak ditawarkan lagi pada sync SIPD berikutnya.",
            })),
        )
            .into_response());
    };

    // Unsync: kegiatan harus ada, terhubung ke sub kegiatan ini, milik
    // bidang user, dan bersih dari pekerjaan/pemetaan role.
    let kegiatan_id_u64 = kegiatan_id as u64;
    let row = sqlx::query(
        "SELECT CAST(sipd_id_sub_bl AS SIGNED) AS sipd_id_sub_bl, kode_sub_giat, \
         CAST(kode_rekening AS CHAR) AS kode_rekening, nama_sub_kegiatan, \
         tahun_anggaran, sub_bidang \
         FROM tbl_kegiatan WHERE id = ?",
    )
    .bind(kegiatan_id_u64)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?
    .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Kegiatan tidak ditemukan."))?;
    let sipd_id_kegiatan: Option<i64> = row.try_get("sipd_id_sub_bl").map_err(internal)?;
    let kode_kegiatan: Option<String> = row.try_get("kode_sub_giat").map_err(internal)?;
    let kode_rekening: Vec<String> = row
        .try_get::<Option<String>, _>("kode_rekening")
        .map_err(internal)?
        .and_then(|s| serde_json::from_str::<Vec<Value>>(&s).ok())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let nama_kegiatan: Option<String> = row.try_get("nama_sub_kegiatan").map_err(internal)?;
    let tahun_kegiatan: Option<String> = row.try_get("tahun_anggaran").map_err(internal)?;
    let sub_bidang_kegiatan: Option<String> = row.try_get("sub_bidang").map_err(internal)?;

    let tersimpan = bidang_kegiatan_tersimpan(&state.pool, kegiatan_id_u64).await?;
    // Bidang tersimpan yang menentukan; body hanya membuktikan bidang untuk
    // kegiatan lama yang belum terpetakan, supaya body tidak bisa dipakai
    // mengklaim bidang lain atas kegiatan bidang orang lain.
    let guard_body = if tersimpan.is_some() {
        json!({})
    } else {
        body_bidang(
            input.kode_sub_giat.as_deref().or(kode_kegiatan.as_deref()),
            input
                .sub_bidang
                .as_deref()
                .or(sub_bidang_kegiatan.as_deref()),
        )
    };
    guard_tulis_kegiatan(&state.pool, user.user_id, tersimpan, &guard_body).await?;

    let mut terhubung = terhubung_lewat_id_atau_kode(
        sipd_id_kegiatan,
        kode_kegiatan.as_deref(),
        &kode_rekening,
        input.id_sub_bl,
        input.kode_sub_giat.as_deref(),
    );
    if !terhubung {
        // Jalur nama: nama sub kegiatan + tahun sama persis (ternormalisasi)
        // dan kegiatan itu satu-satunya dengan nama + tahun tersebut.
        if let (Some(nama_input), Some(nama_keg)) =
            (input.nama_sub_kegiatan.as_deref(), nama_kegiatan.as_deref())
        {
            let tahun_cocok = tahun_kegiatan
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| t == input.tahun_anggaran);
            if tahun_cocok && normalisasi_nama(nama_input) == normalisasi_nama(nama_keg) {
                let sejenis: Vec<(i64, Option<String>)> = sqlx::query_as(
                    "SELECT CAST(id AS SIGNED), nama_sub_kegiatan FROM tbl_kegiatan \
                     WHERE tahun_anggaran = ?",
                )
                .bind(&input.tahun_anggaran)
                .fetch_all(&state.pool)
                .await
                .map_err(internal)?;
                let cocok: Vec<i64> = sejenis
                    .into_iter()
                    .filter(|(_, nama)| {
                        nama.as_deref()
                            .is_some_and(|n| normalisasi_nama(n) == normalisasi_nama(nama_input))
                    })
                    .map(|(id, _)| id)
                    .collect();
                terhubung = cocok == vec![kegiatan_id];
            }
        }
    }
    if !terhubung {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Kegiatan ini tidak terhubung dengan sub kegiatan SIPD tersebut, \
             jadi tidak dapat di-unsync dari baris ini.",
        ));
    }

    // Ditolak sebelum menulis apa pun bila masih ada relasi.
    pastikan_kegiatan_bisa_dihapus(&state.pool, kegiatan_id_u64).await?;

    let before = attributes(&state.pool, kegiatan_id_u64)
        .await?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Kegiatan tidak ditemukan."))?;
    let url = format!(
        "{}/api/kegiatan/{kegiatan_id_u64}",
        state.app_url.trim_end_matches('/')
    );
    let mut tx = state.pool.begin().await.map_err(internal)?;
    sqlx::query("DELETE FROM tbl_kegiatan WHERE id = ?")
        .bind(kegiatan_id_u64)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    catat_abaikan(&mut *tx, &input, user.user_id).await?;
    changes::log_linked(
        &mut tx,
        &headers,
        user.user_id,
        &changes::KEGIATAN,
        "deleted",
        kegiatan_id,
        Some(before),
        None,
        Some(format!("/kegiatan/{kegiatan_id_u64}/edit")),
        &url,
    )
    .await?;
    tx.commit().await.map_err(internal)?;

    let data = ambil_per_kunci(&state.pool, input.id_sub_bl, &input.tahun_anggaran).await?;
    Ok(Json(json!({
        "data": data,
        "message": "Kegiatan hasil sync dihapus dari arumanis dan sub kegiatan ini diabaikan pada sync SIPD berikutnya.",
    }))
    .into_response())
}

/// `DELETE /api/sipd-sync-abaikan/{id}`: batalkan abaikan (tampilkan lagi).
pub async fn destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let sql = format!("{SELECT_KOLOM} WHERE id = ?");
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                "Catatan abaikan sub kegiatan tidak ditemukan.",
            )
        })?;
    let kode: Option<String> = row.try_get("kode_sub_giat").map_err(internal)?;
    let sub_bidang: Option<String> = row.try_get("sub_bidang").map_err(internal)?;
    guard_tulis_kegiatan(
        &state.pool,
        user.user_id,
        None,
        &body_bidang(kode.as_deref(), sub_bidang.as_deref()),
    )
    .await?;
    sqlx::query("DELETE FROM tbl_sipd_sync_abaikan WHERE id = ?")
        .bind(id)
        .execute(&state.pool)
        .await
        .map_err(internal)?;
    Ok(Json(json!({
        "data": null,
        "message": "Sub kegiatan ditampilkan lagi pada sync SIPD berikutnya.",
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_abaikan_dan_unsync_valid() {
        let abaikan = validasi_input(&json!({
            "id_sub_bl": 123,
            "tahun_anggaran": "2026",
            "kode_sub_giat": "1.03.03.2.01.0022",
            "nama_sub_kegiatan": "Operasi dan Pemeliharaan SPAM",
            "sub_bidang": "Air Minum",
        }))
        .unwrap();
        assert_eq!(abaikan.kegiatan_id, None);
        assert_eq!(abaikan.tahun_anggaran, "2026");

        let unsync = validasi_input(&json!({
            "id_sub_bl": "123",
            "tahun_anggaran": 2026,
            "kegiatan_id": 45,
        }))
        .unwrap();
        assert_eq!(unsync.id_sub_bl, 123);
        assert_eq!(unsync.tahun_anggaran, "2026");
        assert_eq!(unsync.kegiatan_id, Some(45));
    }

    #[test]
    fn input_tidak_valid_ditolak() {
        for body in [
            json!({ "tahun_anggaran": "2026" }),
            json!({ "id_sub_bl": 0, "tahun_anggaran": "2026" }),
            json!({ "id_sub_bl": 1.5, "tahun_anggaran": "2026" }),
            json!({ "id_sub_bl": 123 }),
            json!({ "id_sub_bl": 123, "tahun_anggaran": "  " }),
            json!({ "id_sub_bl": 123, "tahun_anggaran": "2026", "kegiatan_id": 0 }),
            json!({ "id_sub_bl": 123, "tahun_anggaran": "2026", "kegiatan_id": "abc" }),
            json!({ "id_sub_bl": 123, "tahun_anggaran": "2026", "kode_sub_giat": 5 }),
        ] {
            let err = validasi_input(&body).unwrap_err();
            assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
    }

    #[test]
    fn keterhubungan_lewat_sipd_id_dan_kode() {
        // sipd_id cocok, kode tidak perlu.
        assert!(terhubung_lewat_id_atau_kode(
            Some(123),
            None,
            &[],
            123,
            None
        ));
        // sipd_id beda dan kode beda: tidak terhubung.
        assert!(!terhubung_lewat_id_atau_kode(
            Some(999),
            Some("1.04.02.2.01.0001"),
            &[],
            123,
            Some("1.03.03.2.01.0022")
        ));
        // Kode kegiatan cocok.
        assert!(terhubung_lewat_id_atau_kode(
            None,
            Some("1.03.03.2.01.0022"),
            &[],
            123,
            Some("1.03.03.2.01.0022")
        ));
        // Kode ada di daftar kode_rekening.
        assert!(terhubung_lewat_id_atau_kode(
            None,
            None,
            &["5.2.02".to_string(), "1.03.03.2.01.0022".to_string()],
            123,
            Some("1.03.03.2.01.0022")
        ));
        // Tanpa kode di body, jalur kode tidak membuktikan apa pun.
        assert!(!terhubung_lewat_id_atau_kode(
            None,
            Some("1.03.03.2.01.0022"),
            &[],
            123,
            None
        ));
    }

    #[test]
    fn normalisasi_nama_menyamakan_spasi_dan_huruf() {
        assert_eq!(
            normalisasi_nama("  Operasi   dan Pemeliharaan SPAM "),
            "operasi dan pemeliharaan spam"
        );
    }
}
