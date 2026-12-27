//! `/api/berkas`: port `BerkasController` untuk daftar, jenis dokumen, store, show, update, destroy, dan bulk.
//!
//! Belum dipindah (tetap di Laravel): `quick-share`. `export-pdf` ada di `onlyoffice.rs`, lewat
//! ONLYOFFICE Document Server. `upload-from-url` ada di `berkas_upload_url.rs`.
//!
//! Pengawas dan konsultan pengawas melihat berkas miliknya plus berkas berjudul yang diaktifkan
//! di pengaturan (`AppSetting::applyPengawasSharedBerkasJudulFilter`, lihat `shared_clause`).
//!
//! Berkas kontrak satu sumber (mirror konsolidasi, migrasi 0033): berkas dengan `kontrak_id`
//! tersimpan sekali pada pekerjaan primernya (`pekerjaan_id`), lalu tampil di daftar kontrak
//! (`?kontrak_id=`) dan sebagai mirror (`mirror=true`) di daftar/detail pekerjaan anggota lain
//! dari kontrak itu (utama `tbl_kontrak.id_pekerjaan` dan pivot `kontrak_pekerjaan`). Baris
//! tidak pernah diduplikat per pekerjaan. Berkas lama `kontrak_id` NULL berperilaku seperti
//! sebelumnya (`sumber="pekerjaan"`).

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    time::Duration,
};

use axum::{
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use shared::ApiError;
use sqlx::{MySql, MySqlPool, QueryBuilder, Row};

use crate::{
    access, changes,
    format::iso8601_utc,
    foto, kompres_pdf, kontrak,
    lookup::carbon_json,
    media::{self, internal},
    pagination, penerima, require_auth, AppState,
};

const COLLECTION: &str = "berkas/dokumen";
const MODEL: &str = "App\\Models\\Berkas";
const ROLE_PRIVILEGED: &[&str] = &["admin", "manager", "super-admin", "operator"];
const ROLE_FIELD: &[&str] = &["pengawas", "konsultan_pengawas"];

const SELECT_BERKAS: &str = "SELECT CAST(id AS SIGNED) AS id, CAST(pekerjaan_id AS SIGNED) AS pekerjaan_id, \
     CAST(kontrak_id AS SIGNED) AS kontrak_id, jenis_dokumen, CAST(uploaded_by AS SIGNED) AS uploaded_by, \
     created_at, updated_at FROM tbl_berkas";

/// Kolom yang bisa diubah lewat update, urut tetap untuk audit.
const COLUMNS: &[&str] = &["pekerjaan_id", "kontrak_id", "jenis_dokumen", "uploaded_by"];

/// Baris `tbl_berkas`.
#[derive(Debug, Clone, PartialEq)]
pub struct BerkasRow {
    pub id: i64,
    pub pekerjaan_id: i64,
    /// Kontrak pemilik berkas (mirror satu sumber); `None` untuk berkas pekerjaan biasa
    /// dan semua berkas existing sebelum migrasi 0033.
    pub kontrak_id: Option<i64>,
    pub jenis_dokumen: String,
    pub uploaded_by: Option<i64>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

fn map_row(r: &sqlx::mysql::MySqlRow) -> Result<BerkasRow, sqlx::Error> {
    Ok(BerkasRow {
        id: r.try_get("id")?,
        pekerjaan_id: r.try_get("pekerjaan_id")?,
        kontrak_id: r.try_get("kontrak_id")?,
        jenis_dokumen: r.try_get("jenis_dokumen")?,
        uploaded_by: r.try_get("uploaded_by")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

/// `dari_kontrak` pada resource: berkas terikat ke satu kontrak.
fn dari_kontrak(kontrak_id: Option<i64>) -> bool {
    kontrak_id.is_some()
}

/// `sumber` pada resource: `"kontrak"` bila terikat kontrak, selain itu `"pekerjaan"`.
fn sumber(kontrak_id: Option<i64>) -> &'static str {
    if kontrak_id.is_some() {
        "kontrak"
    } else {
        "pekerjaan"
    }
}

/// Penanda `mirror` kontekstual untuk daftar/detail satu pekerjaan: baris yang
/// pekerjaan primernya bukan pekerjaan yang diminta adalah mirror dari kontrak.
/// Tanpa konteks pekerjaan (daftar global, daftar kontrak, show) selalu `false`.
fn is_mirror(row_pekerjaan_id: i64, requested_pekerjaan_id: Option<i64>) -> bool {
    requested_pekerjaan_id.is_some_and(|pid| pid != row_pekerjaan_id)
}

/// Klausa berkas satu kontrak: berkas berkontrak itu ATAU berkas pekerjaan
/// anggotanya (utama `id_pekerjaan` + pivot). Satu baris hanya muncul sekali
/// karena ini satu `WHERE` pada `tbl_berkas`, bukan `UNION`. Tiga bind, semuanya
/// id kontrak yang sama.
fn kontrak_clause() -> &'static str {
    "(kontrak_id = ? \
      OR pekerjaan_id IN (SELECT id_pekerjaan FROM tbl_kontrak \
                          WHERE id = ? AND id_pekerjaan IS NOT NULL AND id_pekerjaan <> 0) \
      OR pekerjaan_id IN (SELECT pekerjaan_id FROM kontrak_pekerjaan WHERE kontrak_id = ?))"
}

/// Klausa berkas satu pekerjaan plus mirror kontraknya: berkas milik pekerjaan
/// itu ATAU berkas berkontrak dari kontrak yang memuat pekerjaan itu (utama
/// atau pivot). Tiga bind, semuanya id pekerjaan yang sama.
pub(crate) fn pekerjaan_mirror_clause() -> &'static str {
    "(pekerjaan_id = ? \
      OR (kontrak_id IS NOT NULL AND kontrak_id IN \
          (SELECT id FROM tbl_kontrak WHERE id_pekerjaan = ? \
           UNION SELECT kontrak_id FROM kontrak_pekerjaan WHERE pekerjaan_id = ?)))"
}

/// Subquery id kontrak yang memuat satu pekerjaan (utama atau pivot).
/// Dua bind, keduanya id pekerjaan yang sama.
fn kontrak_dari_pekerjaan_sql() -> &'static str {
    "(SELECT id FROM tbl_kontrak WHERE id_pekerjaan = ? \
      UNION SELECT kontrak_id FROM kontrak_pekerjaan WHERE pekerjaan_id = ?)"
}

/// Klausa lingkup berkas buku kontrak konsolidasi: berkas milik pekerjaan
/// tujuan, mirror kontraknya, ATAU milik pekerjaan lain yang anggota
/// kontrak yang sama dengan pekerjaan tujuan (utama maupun pivot), supaya
/// susunan konsolidasi memuat berkas semua pekerjaan terkait — misalnya
/// Gambar di berkas masing-masing pekerjaan — tidak terpisah per pekerjaan.
/// Berkas pekerjaan di luar kontrak itu tetap di luar lingkup. Tujuh bind,
/// semuanya id pekerjaan tujuan. Daftar berkas pekerjaan biasa tidak
/// memakai klausa ini; lingkupnya tetap `pekerjaan_mirror_clause`.
fn lingkup_buku_kontrak_clause() -> String {
    let kontrak = kontrak_dari_pekerjaan_sql();
    format!(
        "(pekerjaan_id = ? \
          OR (kontrak_id IS NOT NULL AND kontrak_id IN {kontrak}) \
          OR pekerjaan_id IN ( \
              SELECT kp.pekerjaan_id FROM kontrak_pekerjaan kp \
              WHERE kp.kontrak_id IN {kontrak} \
              UNION SELECT k.id_pekerjaan FROM tbl_kontrak k \
              WHERE k.id IN {kontrak} \
                AND k.id_pekerjaan IS NOT NULL AND k.id_pekerjaan <> 0))"
    )
}

/// Satu berkas beserta media pertamanya, hanya bila berkas itu dalam
/// lingkup buku kontrak pekerjaan yang diminta: milik pekerjaan itu,
/// mirror kontraknya, atau milik pekerjaan anggota kontrak yang sama
/// (konsolidasi). Dipakai gabung buku kontrak server-side supaya klien
/// tidak bisa mencomot berkas pekerjaan di luar kontrak itu lewat
/// `berkas_id`. `None` berarti tidak ditemukan dalam lingkup itu, atau
/// berkas tidak punya media.
pub(crate) async fn berkas_dalam_lingkup_pekerjaan(
    pool: &MySqlPool,
    pekerjaan_id: i64,
    berkas_id: i64,
) -> Result<Option<(BerkasRow, media::MediaInfo)>, ApiError> {
    let sql = format!(
        "{SELECT_BERKAS} WHERE id = ? AND {}",
        lingkup_buku_kontrak_clause()
    );
    let mut query = sqlx::query(&sql).bind(berkas_id);
    for _ in 0..7 {
        query = query.bind(pekerjaan_id);
    }
    let row = query.fetch_optional(pool).await.map_err(internal)?;
    let Some(row) = row else { return Ok(None) };
    let row = map_row(&row).map_err(internal)?;
    let media = media::first_media(pool, MODEL, row.id as u64, COLLECTION)
        .await
        .map_err(internal)?;
    Ok(media.map(|m| (row, m)))
}

/// Satu berkas beserta media pertamanya, hanya bila berkas itu milik
/// kontrak yang diminta (`tbl_berkas.kontrak_id`) atau milik pekerjaan
/// anggota kontrak itu (utama `id_pekerjaan` maupun pivot
/// `kontrak_pekerjaan`) — klausa yang sama dengan daftar berkas kontrak
/// (`kontrak_clause`). Dipakai gabung buku kontrak berbasis kontrak supaya
/// klien tidak bisa mencomot berkas kontrak lain lewat `berkas_id`.
/// `None` berarti tidak ditemukan dalam lingkup itu, atau berkas tidak
/// punya media.
pub(crate) async fn berkas_dalam_lingkup_kontrak(
    pool: &MySqlPool,
    kontrak_id: i64,
    berkas_id: i64,
) -> Result<Option<(BerkasRow, media::MediaInfo)>, ApiError> {
    let sql = format!("{SELECT_BERKAS} WHERE id = ? AND {}", kontrak_clause());
    let row = sqlx::query(&sql)
        .bind(berkas_id)
        .bind(kontrak_id)
        .bind(kontrak_id)
        .bind(kontrak_id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
    let Some(row) = row else { return Ok(None) };
    let row = map_row(&row).map_err(internal)?;
    let media = media::first_media(pool, MODEL, row.id as u64, COLLECTION)
        .await
        .map_err(internal)?;
    Ok(media.map(|m| (row, m)))
}

/// Pekerjaan primer untuk berkas shared satu kontrak: pekerjaan utama
/// kontrak (`id_pekerjaan`) bila anggota yang valid, selain itu anggota
/// pivot pertama. `None` bila kontrak tidak punya anggota valid sama
/// sekali. Baris shared hanya butuh satu `pekerjaan_id` primer karena
/// `kontrak_id`-nya yang membuat berkas tampil di halaman kontrak dan
/// sebagai mirror di semua pekerjaan anggota.
fn pilih_pekerjaan_primer(utama_valid: Option<i64>, pivot: &[i64]) -> Option<i64> {
    utama_valid.or_else(|| pivot.first().copied())
}

/// Validasi kontrak tujuan buku kontrak dan tentukan pekerjaan primernya:
/// kontrak harus ada dan punya minimal satu pekerjaan anggota yang valid
/// (utama yang benar-benar ada di `tbl_pekerjaan`, atau pivot — pivot
/// dijamin FK). Mengembalikan id pekerjaan primer untuk baris shared.
pub(crate) async fn pekerjaan_primer_kontrak(
    pool: &MySqlPool,
    kontrak_id: i64,
) -> Result<i64, ApiError> {
    let utama: Option<Option<i64>> =
        sqlx::query_scalar("SELECT CAST(id_pekerjaan AS SIGNED) FROM tbl_kontrak WHERE id = ?")
            .bind(kontrak_id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    let Some(utama) = utama else {
        let mut errs = BTreeMap::new();
        foto::add(
            &mut errs,
            "kontrak_id",
            "Kontrak yang dipilih tidak ditemukan.".into(),
        );
        return Err(ApiError::validation("The given data was invalid.", errs));
    };
    // `id_pekerjaan` tidak punya FK, jadi pekerjaan utama hanya dihitung
    // anggota valid bila baris pekerjaannya benar-benar ada.
    let utama_valid = match utama.filter(|p| *p != 0) {
        Some(p) => {
            let ada: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tbl_pekerjaan WHERE id = ?")
                .bind(p)
                .fetch_one(pool)
                .await
                .map_err(internal)?;
            (ada > 0).then_some(p)
        }
        None => None,
    };
    let pivot: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(kp.pekerjaan_id AS SIGNED) FROM kontrak_pekerjaan kp \
         JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
         WHERE kp.kontrak_id = ? ORDER BY kp.pekerjaan_id",
    )
    .bind(kontrak_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    pilih_pekerjaan_primer(utama_valid, &pivot).ok_or_else(|| {
        let mut errs = BTreeMap::new();
        foto::add(
            &mut errs,
            "kontrak_id",
            "Kontrak ini belum punya pekerjaan anggota.".into(),
        );
        ApiError::validation("The given data was invalid.", errs)
    })
}

pub(crate) async fn find_row<'e, E>(exec: E, id: i64) -> Result<Option<BerkasRow>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = MySql>,
{
    let sql = format!("{SELECT_BERKAS} WHERE id = ?");
    let row = sqlx::query(&sql).bind(id).fetch_optional(exec).await?;
    row.as_ref().map(map_row).transpose()
}

fn col_json(row: &BerkasRow, col: &str) -> Value {
    match col {
        "pekerjaan_id" => json!(row.pekerjaan_id),
        "kontrak_id" => json!(row.kontrak_id),
        "jenis_dokumen" => json!(row.jenis_dokumen),
        "uploaded_by" => json!(row.uploaded_by),
        _ => Value::Null,
    }
}

/// `getAttributes()` untuk audit `created` dan `deleted`.
pub(crate) fn attributes(row: &BerkasRow) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("id".into(), json!(row.id));
    for col in COLUMNS {
        m.insert((*col).into(), col_json(row, col));
    }
    m.insert("created_at".into(), carbon_json(row.created_at));
    m.insert("updated_at".into(), carbon_json(row.updated_at));
    m
}

/// Preload `id -> {id, nama_paket}` pekerjaan untuk sekumpulan berkas,
/// satu query per chunk 1.000 id. Id yang tidak ditemukan tidak ada di map.
async fn pekerjaan_map(
    pool: &MySqlPool,
    rows: &[BerkasRow],
) -> Result<HashMap<i64, Value>, ApiError> {
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<i64> = rows
        .iter()
        .map(|r| r.pekerjaan_id)
        .filter(|id| seen.insert(*id))
        .collect();
    let mut out = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(1000) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id, nama_paket FROM tbl_pekerjaan WHERE id IN ({placeholders})"
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(*id);
        }
        for r in q.fetch_all(pool).await.map_err(internal)? {
            let id: i64 = r.try_get("id").map_err(internal)?;
            out.insert(
                id,
                json!({
                    "id": id,
                    "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(internal)?,
                }),
            );
        }
    }
    Ok(out)
}

/// Preload `id -> {id, name, email}` uploader untuk sekumpulan berkas,
/// satu query per chunk 1.000 id. Id yang tidak ditemukan tidak ada di map.
async fn uploader_map(
    pool: &MySqlPool,
    rows: &[BerkasRow],
) -> Result<HashMap<i64, Value>, ApiError> {
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.uploaded_by)
        .filter(|id| seen.insert(*id))
        .collect();
    let mut out = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(1000) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id, name, email FROM users WHERE id IN ({placeholders})"
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(*id);
        }
        for r in q.fetch_all(pool).await.map_err(internal)? {
            let id: i64 = r.try_get("id").map_err(internal)?;
            out.insert(
                id,
                json!({
                    "id": id,
                    "name": r.try_get::<Option<String>, _>("name").map_err(internal)?,
                    "email": r.try_get::<Option<String>, _>("email").map_err(internal)?,
                }),
            );
        }
    }
    Ok(out)
}

/// `BerkasResource`. `uploader` hanya ada bila relasi dimuat (daftar dan store, bukan show dan update).
/// Field aditif mirror satu sumber: `kontrak_id`, `dari_kontrak`, `mirror` (kontekstual,
/// di sini selalu `false`), dan `sumber`. Field lama utuh.
pub(crate) async fn resource(
    pool: &MySqlPool,
    app_url: &str,
    row: &BerkasRow,
    with_uploader: bool,
) -> Result<Value, ApiError> {
    resource_mirror(pool, app_url, row, with_uploader, false).await
}

/// `BerkasResource` dengan penanda `mirror` eksplisit untuk konteks satu pekerjaan
/// (daftar `?pekerjaan_id=`, relasi berkas pada detail/media pekerjaan).
pub(crate) async fn resource_mirror(
    pool: &MySqlPool,
    app_url: &str,
    row: &BerkasRow,
    with_uploader: bool,
    mirror: bool,
) -> Result<Value, ApiError> {
    Ok(resources_mirror(
        pool,
        app_url,
        std::slice::from_ref(row),
        with_uploader,
        true,
        &[mirror],
    )
    .await?
    .pop()
    .unwrap_or(Value::Null))
}

/// `BerkasResource` untuk daftar berkas: media pertama, pekerjaan, dan
/// uploader di-preload batch (`IN (...)`), bukan tiga query per berkas.
/// `mirrors` sejajar dengan `rows`. Bila `with_pekerjaan` false, field
/// `pekerjaan` tidak dimuat sama sekali (relasi nested pada detail) dan
/// query pekerjaannya tidak dijalankan. Bentuk, urutan item, dan nilai
/// null sama dengan `resource_mirror` per baris.
pub(crate) async fn resources_mirror(
    pool: &MySqlPool,
    app_url: &str,
    rows: &[BerkasRow],
    with_uploader: bool,
    with_pekerjaan: bool,
    mirrors: &[bool],
) -> Result<Vec<Value>, ApiError> {
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let base = app_url.trim_end_matches('/');
    let berkas_ids: Vec<u64> = rows.iter().map(|r| r.id as u64).collect();
    let media_map = media::first_media_map(pool, MODEL, &berkas_ids, COLLECTION)
        .await
        .map_err(internal)?;
    let pekerjaan = if with_pekerjaan {
        pekerjaan_map(pool, rows).await?
    } else {
        HashMap::new()
    };
    let uploader = if with_uploader {
        uploader_map(pool, rows).await?
    } else {
        HashMap::new()
    };

    let mut data = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let media = media_map.get(&(row.id as u64));
        // `getFirstMediaUrl` mengembalikan string kosong bila tidak ada media.
        let berkas_url = media
            .map(|m| format!("{base}/storage/{}/{}", m.id, m.file_name))
            .unwrap_or_default();

        let mut out = Map::new();
        out.insert("id".into(), json!(row.id));
        out.insert("jenis_dokumen".into(), json!(row.jenis_dokumen));
        out.insert("pekerjaan_id".into(), json!(row.pekerjaan_id));
        out.insert("kontrak_id".into(), json!(row.kontrak_id));
        out.insert("dari_kontrak".into(), json!(dari_kontrak(row.kontrak_id)));
        out.insert(
            "mirror".into(),
            json!(mirrors.get(i).copied().unwrap_or(false)),
        );
        out.insert("sumber".into(), json!(sumber(row.kontrak_id)));
        out.insert("uploaded_by".into(), json!(row.uploaded_by));
        out.insert("berkas_url".into(), json!(berkas_url));
        out.insert(
            "file_name".into(),
            json!(media.map(|m| m.file_name.clone())),
        );
        out.insert("original_name".into(), json!(media.map(|m| m.name.clone())));
        out.insert(
            "mime_type".into(),
            json!(media.map(|m| m.mime_type.clone())),
        );
        out.insert("size".into(), json!(media.map(|m| m.size)));
        out.insert("media_id".into(), json!(media.map(|m| m.id)));
        if with_pekerjaan {
            out.insert(
                "pekerjaan".into(),
                pekerjaan
                    .get(&row.pekerjaan_id)
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
        if with_uploader {
            out.insert(
                "uploader".into(),
                row.uploaded_by
                    .and_then(|id| uploader.get(&id).cloned())
                    .unwrap_or(Value::Null),
            );
        }
        out.insert("created_at".into(), iso8601_utc(row.created_at));
        out.insert("updated_at".into(), iso8601_utc(row.updated_at));
        data.push(Value::Object(out));
    }
    Ok(data)
}

/// `(int)` PHP untuk string: awalan angka, selain itu 0.
fn php_intval(s: &str) -> i64 {
    let t = s.trim_start();
    let end = t
        .char_indices()
        .find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+'))))
        .map_or(t.len(), |(i, _)| i);
    t[..end].parse().unwrap_or(0)
}

/// Judul berkas yang bisa dibuka ke role lapangan, dengan kunci setting (urut seperti Laravel).
const JUDUL_KEYS: &[(&str, &str)] = &[
    ("RAB", "pengawas_berkas_show_rab"),
    ("GAMBAR", "pengawas_berkas_show_gambar"),
    ("NEGO", "pengawas_berkas_show_nego"),
];

/// `AppSetting::PENGAWAS_BERKAS_JUDUL_ALIASES`.
const JUDUL_ALIASES: &[(&str, &[&str])] = &[
    ("RAB", &["rab", "r.a.b", "r a b"]),
    ("GAMBAR", &["gambar", "gbr", "g.b.r", "g b r", "drawing"]),
    (
        "NEGO",
        &[
            "nego",
            "negosiasi",
            "negos",
            "hasil nego",
            "hasil negosiasi",
        ],
    ),
];

/// `AppSetting::pengawasVisibleBerkasJuduls()`: judul yang settingnya bernilai `1`.
/// Setting yang tidak ada (default `0`) atau bernilai NULL tidak terlihat.
async fn visible_titles(pool: &MySqlPool) -> Result<Vec<&'static str>, ApiError> {
    let mut out = Vec::new();
    for (judul, key) in JUDUL_KEYS {
        let value: Option<Option<String>> = sqlx::query_scalar(
            "SELECT CAST(`value` AS CHAR) FROM app_settings WHERE `key` = ? ORDER BY id LIMIT 1",
        )
        .bind(key)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
        if matches!(value, Some(Some(ref v)) if v == "1") {
            out.push(*judul);
        }
    }
    Ok(out)
}

/// `AppSetting::pengawasBerkasJudulAliases`.
fn judul_aliases(judul: &str) -> Vec<String> {
    let key = judul.trim().to_uppercase();
    match JUDUL_ALIASES.iter().find(|(k, _)| *k == key) {
        Some((_, list)) => list.iter().map(|a| a.to_string()).collect(),
        None => vec![judul.trim().to_lowercase()],
    }
}

/// `AppSetting::compactBerkasJudul`: huruf kecil dan hanya alfanumerik ASCII.
fn compact_judul(value: &str) -> String {
    value
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

/// Port `applyPengawasSharedBerkasJudulFilter`: jenis dokumen cocok dengan salah satu alias
/// (tepat, awalan dengan spasi, `-`, `_`, `.`), atau dengan bentuk kompak tanpa pemisah.
/// Tanpa judul aktif, klausa `1 = 0` (tidak ada berkas bersama).
fn shared_clause(titles: &[&str]) -> (String, Vec<String>) {
    const TRIMMED: &str = "LOWER(TRIM(jenis_dokumen))";
    const COMPACT: &str = "LOWER(REPLACE(REPLACE(REPLACE(REPLACE(REPLACE(TRIM(jenis_dokumen), ' ', ''), '.', ''), '-', ''), '_', ''), '/', ''))";
    let mut parts: Vec<String> = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    for title in titles {
        for alias in judul_aliases(title) {
            let alias = alias.trim().to_lowercase();
            if alias.is_empty() {
                continue;
            }
            let compact = compact_judul(&alias);
            let mut part = format!(
                "({TRIMMED} = ? OR {TRIMMED} LIKE ? OR {TRIMMED} LIKE ? OR {TRIMMED} LIKE ? OR {TRIMMED} LIKE ?"
            );
            binds.extend([
                alias.clone(),
                format!("{alias} %"),
                format!("{alias}-%"),
                format!("{alias}_%"),
                format!("{alias}.%"),
            ]);
            if !compact.is_empty() {
                part.push_str(&format!(" OR {COMPACT} = ? OR {COMPACT} LIKE ?"));
                binds.push(compact.clone());
                binds.push(format!("{compact}%"));
            }
            part.push(')');
            parts.push(part);
        }
    }
    if parts.is_empty() {
        ("1 = 0".into(), Vec::new())
    } else {
        (format!("({})", parts.join(" OR ")), binds)
    }
}

/// Otorisasi tulis: `Pekerjaan::userCanAccess` (sama dengan T31 untuk pekerjaan).
async fn ensure_scope(state: &AppState, actor: u64, pekerjaan_id: i64) -> Result<(), ApiError> {
    let roles = auth::login::roles_of(&state.pool, actor)
        .await
        .map_err(internal)?;
    foto::ensure_access(state, actor, &roles, Some(pekerjaan_id)).await
}

pub(crate) async fn ensure_pekerjaan_exists(pool: &MySqlPool, id: i64) -> Result<(), ApiError> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tbl_pekerjaan WHERE id = ?")
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(internal)?;
    if n > 0 {
        return Ok(());
    }
    let mut errs = BTreeMap::new();
    foto::add(
        &mut errs,
        "pekerjaan_id",
        "The selected pekerjaan id is invalid.".into(),
    );
    Err(ApiError::validation("The given data was invalid.", errs))
}

/// Field `kontrak_id` dari form multipart, mengikuti pola presence existing:
/// tidak dikirim -> `None` (tidak diubah), dikirim kosong/null -> `Some(None)`
/// (kosongkan), nilai angka -> `Some(Some(id))`, selain itu galat validasi.
fn kontrak_field(presence: foto::Presence<'_>) -> Result<Option<Option<i64>>, String> {
    match presence {
        foto::Presence::Absent => Ok(None),
        foto::Presence::Null => Ok(Some(None)),
        foto::Presence::Value(v) => {
            let v = v.trim();
            if v.is_empty() || v.eq_ignore_ascii_case("null") {
                Ok(Some(None))
            } else {
                match v.parse::<i64>() {
                    Ok(n) => Ok(Some(Some(n))),
                    Err(_) => Err("The kontrak id field must be an integer.".into()),
                }
            }
        }
    }
}

/// Pekerjaan anggota satu kontrak: utama (`id_pekerjaan`, bila terisi) dan pivot.
async fn kontrak_member_ids(pool: &MySqlPool, kontrak_id: i64) -> Result<Vec<i64>, ApiError> {
    let mut ids: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(pekerjaan_id AS SIGNED) FROM kontrak_pekerjaan WHERE kontrak_id = ? ORDER BY pekerjaan_id",
    )
    .bind(kontrak_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let utama: Option<Option<i64>> =
        sqlx::query_scalar("SELECT CAST(id_pekerjaan AS SIGNED) FROM tbl_kontrak WHERE id = ?")
            .bind(kontrak_id)
            .fetch_optional(pool)
            .await
            .map_err(internal)?;
    if let Some(Some(p)) = utama {
        if p != 0 && !ids.contains(&p) {
            ids.push(p);
        }
    }
    Ok(ids)
}

/// Validasi pasangan kontrak-pekerjaan untuk upload/update manual: kontrak harus
/// ada dan pekerjaan harus anggota kontrak itu (utama atau pivot).
async fn validate_kontrak_member(
    pool: &MySqlPool,
    kontrak_id: i64,
    pekerjaan_id: i64,
) -> Result<(), ApiError> {
    let ada: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tbl_kontrak WHERE id = ?")
        .bind(kontrak_id)
        .fetch_one(pool)
        .await
        .map_err(internal)?;
    if ada == 0 {
        let mut errs = BTreeMap::new();
        foto::add(
            &mut errs,
            "kontrak_id",
            "Kontrak yang dipilih tidak ditemukan.".into(),
        );
        return Err(ApiError::validation("The given data was invalid.", errs));
    }
    if kontrak_member_ids(pool, kontrak_id)
        .await?
        .contains(&pekerjaan_id)
    {
        return Ok(());
    }
    let mut errs = BTreeMap::new();
    foto::add(
        &mut errs,
        "kontrak_id",
        "Pekerjaan ini bukan anggota kontrak yang dipilih.".into(),
    );
    Err(ApiError::validation("The given data was invalid.", errs))
}

/// Otorisasi satu berkas (show/update/destroy/bulk): berhak atas pekerjaan primer,
/// atau — bila berkas terikat kontrak — atas salah satu pekerjaan anggota kontrak
/// itu. Bukan anggota tetap ditolak seperti sebelumnya.
pub(crate) async fn ensure_berkas_scope(
    state: &AppState,
    actor: u64,
    row: &BerkasRow,
) -> Result<(), ApiError> {
    let roles = auth::login::roles_of(&state.pool, actor)
        .await
        .map_err(internal)?;
    if access::user_can_access(&state.pool, actor, &roles, row.pekerjaan_id as u64)
        .await
        .map_err(internal)?
    {
        return Ok(());
    }
    if let Some(kontrak_id) = row.kontrak_id {
        for pid in kontrak_member_ids(&state.pool, kontrak_id).await? {
            if pid != row.pekerjaan_id
                && access::user_can_access(&state.pool, actor, &roles, pid as u64)
                    .await
                    .map_err(internal)?
            {
                return Ok(());
            }
        }
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "Anda tidak memiliki akses untuk pekerjaan ini",
    ))
}

/// Resolusi kontrak untuk impor SPSE: kontrak dengan `kode_paket` persis sama
/// (exact match) yang memuat pekerjaan ter-mapping sebagai anggota (utama atau
/// pivot). Tidak ketemu atau pekerjaan bukan anggota -> `None`, impor tetap
/// jalan sebagai berkas pekerjaan biasa. `kontrak_id` dari klien tidak dipakai.
pub(crate) async fn resolve_kontrak_id<'e, E>(
    exec: E,
    kode_paket: &str,
    pekerjaan_id: i64,
) -> Result<Option<i64>, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = MySql>,
{
    let kode = kode_paket.trim();
    if kode.is_empty() {
        return Ok(None);
    }
    sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_kontrak WHERE kode_paket = ? \
         AND (id_pekerjaan = ? OR id IN (SELECT kontrak_id FROM kontrak_pekerjaan WHERE pekerjaan_id = ?)) \
         ORDER BY id LIMIT 1",
    )
    .bind(kode)
    .bind(pekerjaan_id)
    .bind(pekerjaan_id)
    .fetch_optional(exec)
    .await
}

// ---------------------------------------------------------------------------
// Daftar dan jenis dokumen
// ---------------------------------------------------------------------------

/// Berkas satu pekerjaan (urut id) plus mirror berkas kontrak dari kontrak yang
/// memuat pekerjaan itu, untuk relasi `berkas` pada detail/media pekerjaan.
/// Pemakai hitung (checklist/register/statistik) tidak memakai fungsi ini —
/// mereka query `tbl_berkas` per pekerjaan primer sendiri, jadi tidak ada
/// penghitungan ganda dari mirror.
pub(crate) async fn rows_for_pekerjaan(
    pool: &MySqlPool,
    pekerjaan_id: i64,
) -> Result<Vec<BerkasRow>, ApiError> {
    let sql = format!(
        "{SELECT_BERKAS} WHERE {} ORDER BY id",
        pekerjaan_mirror_clause()
    );
    sqlx::query(&sql)
        .bind(pekerjaan_id)
        .bind(pekerjaan_id)
        .bind(pekerjaan_id)
        .fetch_all(pool)
        .await
        .map_err(internal)?
        .iter()
        .map(map_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(internal)
}

/// `BerkasResource` dengan `uploader`, tanpa `pekerjaan` (sama dengan relasi yang dimuat pada detail),
/// untuk sekumpulan berkas sekaligus. `mirrors` sejajar dengan `rows` dan
/// menandai baris mirror kontrak untuk pekerjaan yang sedang dibuka.
/// Query pekerjaan tidak dijalankan karena hasilnya memang tidak dikirim.
pub(crate) async fn nested_resources(
    pool: &MySqlPool,
    app_url: &str,
    rows: &[BerkasRow],
    mirrors: &[bool],
) -> Result<Vec<Value>, ApiError> {
    resources_mirror(pool, app_url, rows, true, false, mirrors).await
}

/// Berkas terlihat untuk pengawas: milik sendiri, atau berjudul bersama yang aktif (sama dengan daftar).
pub(crate) async fn visible_to_field(
    pool: &MySqlPool,
    actor: u64,
    row: &BerkasRow,
) -> Result<bool, ApiError> {
    if row.uploaded_by == Some(actor as i64) {
        return Ok(true);
    }
    let titles = visible_titles(pool).await?;
    if titles.is_empty() {
        return Ok(false);
    }
    let (shared, shared_binds) = shared_clause(&titles);
    let sql = format!("SELECT COUNT(*) FROM tbl_berkas WHERE id = ? AND ({shared})");
    let mut q = sqlx::query_scalar::<_, i64>(&sql).bind(row.id);
    for b in &shared_binds {
        q = q.bind(b);
    }
    Ok(q.fetch_one(pool).await.map_err(internal)? > 0)
}

/// `GET /api/berkas`.
///
/// Tanpa filter pekerjaan/kontrak daftar global tidak berubah. `?kontrak_id={id}`
/// adalah rumah berkas kontrak: berkas berkontrak itu plus berkas pekerjaan
/// anggotanya, tanpa duplikat, `mirror=false` untuk semua; user harus berhak
/// atas kontrak menurut aturan detail kontrak (`ensure_kontrak_readable`).
/// `?pekerjaan_id={id}` memuat berkas pekerjaan itu plus mirror berkas kontrak
/// dari kontrak yang memuat pekerjaan itu (`mirror=true` untuk baris yang
/// pekerjaan primernya lain); akses ke pekerjaan yang diminta seperti sebelumnya.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let roles = auth::login::roles_of(&state.pool, user.user_id)
        .await
        .map_err(internal)?;
    let names: Vec<&str> = roles.iter().map(|(_, n)| n.as_str()).collect();
    let privileged = names.iter().any(|n| ROLE_PRIVILEGED.contains(n));
    let field = names.iter().any(|n| ROLE_FIELD.contains(n));

    let kontrak_id = query
        .get("kontrak_id")
        .filter(|v| !v.trim().is_empty())
        .map(|v| php_intval(v));
    let pekerjaan_id = query.get("pekerjaan_id").map(|v| php_intval(v));
    if let Some(kid) = kontrak_id {
        let krow = kontrak::find_row(&state.pool, kid)
            .await
            .map_err(internal)?
            .ok_or_else(ApiError::not_found)?;
        kontrak::ensure_kontrak_readable(&state, user.user_id, &krow).await?;
    }

    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<String> = Vec::new();
    // T36: role selain pengawas dibatasi ke pekerjaan yang bisa diakses (`byUserRole()`).
    // Pengawas tetap memakai aturan milik sendiri + judul bersama (lintas pekerjaan, sesuai Laravel).
    // Daftar kontrak sudah digerbang hak atas kontrak, jadi scope per pekerjaan
    // primer tidak diterapkan di sana (berkas anggota lain tetap tampil).
    // Daftar satu pekerjaan: gerbangnya akses ke pekerjaan yang diminta, bukan
    // ke pekerjaan primer baris mirror.
    if kontrak_id.is_none() && !field {
        let scope = access::restriction(user.user_id, &roles, "sp");
        match pekerjaan_id {
            Some(pid) => {
                if !scope.sql.is_empty() {
                    clauses.push(format!(
                        "? IN (SELECT sp.id FROM tbl_pekerjaan sp WHERE 1=1{})",
                        scope.sql
                    ));
                    binds.push(pid.to_string());
                    binds.extend(scope.binds.iter().map(u64::to_string));
                }
            }
            None => {
                clauses.push(format!(
                    "pekerjaan_id IN (SELECT sp.id FROM tbl_pekerjaan sp WHERE 1=1{})",
                    scope.sql
                ));
                binds.extend(scope.binds.iter().map(u64::to_string));
            }
        }
    }
    if query
        .get("tahun")
        .is_some_and(|v| !v.is_empty() && v != "0")
    {
        clauses.push("pekerjaan_id IN (SELECT pk.id FROM tbl_pekerjaan pk JOIN tbl_kegiatan k ON k.id = pk.kegiatan_id WHERE k.tahun_anggaran = ?)".into());
        binds.push(query["tahun"].clone());
    }
    if let Some(kid) = kontrak_id {
        clauses.push(kontrak_clause().into());
        binds.extend([kid.to_string(), kid.to_string(), kid.to_string()]);
    }
    if let Some(pid) = pekerjaan_id {
        clauses.push(pekerjaan_mirror_clause().into());
        binds.extend([pid.to_string(), pid.to_string(), pid.to_string()]);
    }
    if let Some(search) = query.get("search").filter(|v| !v.is_empty()) {
        // Cocokkan jenis dokumen atau nama berkas yang diunggah (tabel media).
        clauses.push(
            "(jenis_dokumen LIKE ? OR id IN (SELECT model_id FROM media WHERE model_type = ? AND (name LIKE ? OR file_name LIKE ?)))"
                .into(),
        );
        let like = format!("%{search}%");
        binds.push(like.clone());
        binds.push(MODEL.to_string());
        binds.push(like.clone());
        binds.push(like);
    }
    let wants_own = query
        .get("mine")
        .is_some_and(|v| penerima::request_boolean(v))
        || query.get("uploaded_by").is_some_and(|v| v == "me");
    // Role lapangan murni selalu dibatasi ke milik sendiri + berkas bersama.
    let force_field = field && !privileged;
    if wants_own || force_field {
        // Laravel: where(uploaded_by = me) OR (judul bersama); bersama hanya untuk role lapangan.
        let shared = if field {
            visible_titles(&state.pool).await?
        } else {
            Vec::new()
        };
        if shared.is_empty() {
            clauses.push("uploaded_by = ?".into());
            binds.push(user.user_id.to_string());
        } else {
            let (sql, sbinds) = shared_clause(&shared);
            clauses.push(format!("(uploaded_by = ? OR {sql})"));
            binds.push(user.user_id.to_string());
            binds.extend(sbinds);
        }
    } else if let Some(u) = query.get("uploaded_by").filter(|v| !v.is_empty()) {
        clauses.push("uploaded_by = ?".into());
        binds.push(php_intval(u).to_string());
    }

    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    let per_page =
        php_intval(query.get("per_page").map(String::as_str).unwrap_or("20")).clamp(1, 100) as u64;
    let page = query
        .get("page")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(1);

    let total: i64 = {
        let count_sql = format!("SELECT COUNT(*) FROM tbl_berkas{where_sql}");
        let mut q = sqlx::query_scalar::<_, i64>(&count_sql);
        for b in &binds {
            q = q.bind(b);
        }
        q.fetch_one(&state.pool).await.map_err(internal)?
    };
    let sql = format!("{SELECT_BERKAS}{where_sql} ORDER BY id DESC LIMIT ? OFFSET ?");
    let mut q = sqlx::query(&sql);
    for b in &binds {
        q = q.bind(b);
    }
    let rows = q
        .bind(per_page)
        .bind((page - 1) * per_page)
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?
        .iter()
        .map(map_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(internal)?;
    // Daftar kontrak adalah rumahnya (`mirror=false`); mirror hanya
    // kontekstual pada daftar satu pekerjaan.
    let mirrors: Vec<bool> = rows
        .iter()
        .map(|row| kontrak_id.is_none() && is_mirror(row.pekerjaan_id, pekerjaan_id))
        .collect();
    let data = resources_mirror(&state.pool, &state.app_url, &rows, true, true, &mirrors).await?;
    // Total ukuran berkas (field aditif `meta.total_size`): jumlah ukuran
    // media pertama tiap berkas dalam lingkup yang diminta, tanpa
    // dipengaruhi pencarian dan pagination. Untuk satu pekerjaan hanya
    // berkas milik pekerjaan itu sendiri yang dihitung — mirror dari
    // kontrak lain tidak ikut, supaya total antarpekerjaan anggota tidak
    // dobel. Untuk satu kontrak: berkas kontrak itu plus berkas pekerjaan
    // anggotanya, satu baris sekali, sama dengan lingkup daftarnya.
    let total_size = match (kontrak_id, pekerjaan_id) {
        (Some(kid), _) => Some(total_size_kontrak(&state.pool, kid).await?),
        (None, Some(pid)) => Some(total_size_pekerjaan(&state.pool, pid).await?),
        (None, None) => None,
    };
    // Paginator Laravel tanpa `withQueryString()`: tautan hanya membawa `page`.
    let base = format!("{}/api/berkas", state.app_url.trim_end_matches('/'));
    let mut body = pagination::paginate_with_query(
        data,
        total as u64,
        pagination::PageParams { page, per_page },
        &base,
        "",
    );
    if let Some(total_size) = total_size {
        if let Some(meta) = body.get_mut("meta").and_then(|m| m.as_object_mut()) {
            meta.insert("total_size".into(), json!(total_size));
        }
    }
    Ok(Json(body).into_response())
}

/// SQL total ukuran berkas milik satu pekerjaan: media pertama tiap berkas
/// (yang sama dengan `size` pada resource), hanya `pekerjaan_id` pekerjaan
/// itu sendiri. Tiga bind: model, koleksi, id pekerjaan.
fn sql_total_size_pekerjaan() -> &'static str {
    "SELECT CAST(COALESCE(SUM(m.size), 0) AS SIGNED) FROM tbl_berkas b \
     JOIN media m ON m.id = (SELECT m2.id FROM media m2 \
         WHERE m2.model_type = ? AND m2.model_id = b.id AND m2.collection_name = ? \
         ORDER BY m2.order_column, m2.id LIMIT 1) \
     WHERE b.pekerjaan_id = ?"
}

/// SQL total ukuran berkas satu kontrak: lingkup yang sama dengan daftar
/// berkas kontrak (`kontrak_clause`), satu baris sekali. Lima bind: model,
/// koleksi, lalu tiga id kontrak.
fn sql_total_size_kontrak() -> String {
    format!(
        "SELECT CAST(COALESCE(SUM(m.size), 0) AS SIGNED) FROM tbl_berkas b \
         JOIN media m ON m.id = (SELECT m2.id FROM media m2 \
             WHERE m2.model_type = ? AND m2.model_id = b.id AND m2.collection_name = ? \
             ORDER BY m2.order_column, m2.id LIMIT 1) \
         WHERE {}",
        kontrak_clause()
    )
}

async fn total_size_pekerjaan(pool: &MySqlPool, pekerjaan_id: i64) -> Result<i64, ApiError> {
    sqlx::query_scalar(sql_total_size_pekerjaan())
        .bind(MODEL)
        .bind(COLLECTION)
        .bind(pekerjaan_id)
        .fetch_one(pool)
        .await
        .map_err(internal)
}

async fn total_size_kontrak(pool: &MySqlPool, kontrak_id: i64) -> Result<i64, ApiError> {
    sqlx::query_scalar(&sql_total_size_kontrak())
        .bind(MODEL)
        .bind(COLLECTION)
        .bind(kontrak_id)
        .bind(kontrak_id)
        .bind(kontrak_id)
        .fetch_one(pool)
        .await
        .map_err(internal)
}

/// `GET /api/berkas/jenis-dokumen`: nilai `jenis_dokumen` yang berbeda, dipangkas, diurutkan.
pub async fn jenis_dokumen(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    // MySQL 8 menolak ORDER BY pada kolom yang tidak ada di SELECT saat DISTINCT (error 3065),
    // jadi urutannya memakai alias dari SELECT.
    let values: Vec<String> = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT CAST(jenis_dokumen AS CHAR) AS jenis FROM tbl_berkas \
         WHERE jenis_dokumen IS NOT NULL AND jenis_dokumen <> '' ORDER BY jenis",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?
    .into_iter()
    .map(|v: String| v.trim().to_string())
    .filter(|v| !v.is_empty())
    .collect();
    Ok(Json(json!({ "data": values })).into_response())
}

// ---------------------------------------------------------------------------
// Tampil, simpan, ubah, hapus
// ---------------------------------------------------------------------------

fn parse_id(raw: &str) -> Result<i64, ApiError> {
    raw.parse().map_err(|_| ApiError::not_found())
}

/// `GET /api/berkas/{id}`.
pub async fn show(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let row = find_row(&state.pool, parse_id(&id)?)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    let roles = auth::login::roles_of(&state.pool, user.user_id)
        .await
        .map_err(internal)?;
    let names: Vec<&str> = roles.iter().map(|(_, n)| n.as_str()).collect();
    let privileged = names.iter().any(|n| ROLE_PRIVILEGED.contains(n));
    let field = names.iter().any(|n| ROLE_FIELD.contains(n));
    if field && !privileged {
        // Role lapangan: aturan milik sendiri + judul bersama tetap berlaku,
        // termasuk untuk berkas kontrak.
        if !visible_to_field(&state.pool, user.user_id, &row).await? {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "Anda tidak memiliki akses untuk berkas ini",
            ));
        }
    } else {
        ensure_berkas_scope(&state, user.user_id, &row).await?;
    }
    let data = resource(&state.pool, &state.app_url, &row, false).await?;
    Ok(Json(json!({ "data": data })).into_response())
}

/// `POST /api/berkas` (multipart): `pekerjaan_id`, `jenis_dokumen`, `file`, dan
/// `kontrak_id` opsional (berkas kontrak satu sumber; pekerjaan harus anggota kontrak).
pub async fn store(
    State(state): State<AppState>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let mut raw = foto::read_form(multipart).await?;
    let mut errs = BTreeMap::new();

    let pekerjaan_id = match raw.presence("pekerjaan_id") {
        foto::Presence::Absent | foto::Presence::Null => {
            foto::add(
                &mut errs,
                "pekerjaan_id",
                "The pekerjaan id field is required.".into(),
            );
            None
        }
        foto::Presence::Value(v) => match v.parse::<i64>() {
            Ok(n) => Some(n),
            Err(_) => {
                foto::add(
                    &mut errs,
                    "pekerjaan_id",
                    "The selected pekerjaan id is invalid.".into(),
                );
                None
            }
        },
    };
    let jenis = match raw.presence("jenis_dokumen") {
        foto::Presence::Absent | foto::Presence::Null => {
            foto::add(
                &mut errs,
                "jenis_dokumen",
                "The jenis dokumen field is required.".into(),
            );
            None
        }
        foto::Presence::Value(v) if v.chars().count() > 255 => {
            foto::add(
                &mut errs,
                "jenis_dokumen",
                "The jenis dokumen field must not be greater than 255 characters.".into(),
            );
            None
        }
        foto::Presence::Value(v) => Some(v.to_string()),
    };
    // `kontrak_id` opsional: berkas kontrak satu sumber. Kosong/null = berkas
    // pekerjaan biasa.
    let kontrak_id = match kontrak_field(raw.presence("kontrak_id")) {
        Ok(v) => v.flatten(),
        Err(msg) => {
            foto::add(&mut errs, "kontrak_id", msg);
            None
        }
    };
    let upload = raw.file.take();
    match &upload {
        None => foto::add(&mut errs, "file", "The file field is required.".into()),
        Some(u) if u.bytes.len() > media::MAX_FILE_BYTES => foto::add(
            &mut errs,
            "file",
            "The file field must not be greater than 51200 kilobytes.".into(),
        ),
        Some(_) => {}
    }
    let (Some(pekerjaan_id), Some(jenis), Some(upload)) = (pekerjaan_id, jenis, upload) else {
        return Err(ApiError::validation("The given data was invalid.", errs));
    };
    if !errs.is_empty() {
        return Err(ApiError::validation("The given data was invalid.", errs));
    }
    ensure_pekerjaan_exists(&state.pool, pekerjaan_id).await?;
    ensure_scope(&state, user.user_id, pekerjaan_id).await?;
    if let Some(kid) = kontrak_id {
        validate_kontrak_member(&state.pool, kid, pekerjaan_id).await?;
    }

    let data = simpan_berkas_baru(
        &state,
        &headers,
        user.user_id,
        pekerjaan_id,
        kontrak_id,
        &jenis,
        &upload,
    )
    .await?;
    Ok(Json(json!({ "data": data })).into_response())
}

/// Simpan satu berkas baru: baris `tbl_berkas`, log perubahan, dan media terlampir,
/// dalam satu transaksi. Dipakai `store` dan simpan hasil buku kontrak; validasi
/// ukuran dan otorisasi adalah tanggung jawab pemanggil.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn simpan_berkas_baru(
    state: &AppState,
    headers: &HeaderMap,
    user_id: u64,
    pekerjaan_id: i64,
    kontrak_id: Option<i64>,
    jenis: &str,
    upload: &media::Upload,
) -> Result<Value, ApiError> {
    let url = format!("{}/api/berkas", state.app_url.trim_end_matches('/'));
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let id = sqlx::query(
        "INSERT INTO tbl_berkas (pekerjaan_id, kontrak_id, jenis_dokumen, uploaded_by, created_at, updated_at) VALUES (?, ?, ?, ?, NOW(), NOW())",
    )
    .bind(pekerjaan_id)
    .bind(kontrak_id)
    .bind(jenis)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?
    .last_insert_id() as i64;
    let row = find_row(&mut *tx, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("berkas baru tidak terbaca"))?;
    changes::log(
        &mut tx,
        headers,
        user_id,
        &changes::BERKAS,
        "created",
        id,
        None,
        Some(attributes(&row)),
        Some(pekerjaan_id),
        &url,
    )
    .await?;
    let mime = media::mime_for_name(&upload.original_name);
    let stored = media::attach(&mut tx, MODEL, id as u64, COLLECTION, upload, mime, false).await?;
    if let Err(e) = tx.commit().await {
        media::remove_dirs(&[stored.dir]).await;
        return Err(internal(e));
    }

    resource(&state.pool, &state.app_url, &row, true).await
}

/// SQL baris shared lama yang ditimpa buat ulang: jenis yang sama,
/// `kontrak_id` yang sama, bukan baris yang baru disimpan. Baris lama
/// `kontrak_id` NULL tidak pernah cocok (`kontrak_id = ?` bernilai NULL),
/// jadi buku kontrak lama tanpa kontrak tidak diubah dan tidak dihapus.
fn sql_shared_lama() -> &'static str {
    "SELECT CAST(id AS SIGNED) FROM tbl_berkas \
     WHERE jenis_dokumen = ? AND kontrak_id = ? AND id <> ? ORDER BY id"
}

/// SQL salinan lama per pekerjaan yang dibersihkan saat konversi ke berkas
/// shared (cover kontrak): jenis yang sama, `kontrak_id` NULL, milik salah
/// satu pekerjaan anggota kontrak, bukan baris yang baru disimpan. Baris
/// shared milik kontrak lain (`kontrak_id` terisi) tidak pernah cocok.
/// Bind berurutan: jenis, id tiap pekerjaan anggota, id baris baru.
fn sql_salinan_lama(jumlah_pekerjaan: usize) -> String {
    let placeholders = vec!["?"; jumlah_pekerjaan].join(", ");
    format!(
        "SELECT CAST(id AS SIGNED) FROM tbl_berkas \
         WHERE jenis_dokumen = ? AND kontrak_id IS NULL \
         AND pekerjaan_id IN ({placeholders}) AND id <> ? ORDER BY id"
    )
}

/// Simpan berkas shared satu kontrak (satu baris, `kontrak_id` terisi,
/// `pekerjaan_id` pekerjaan primer anggota) sekaligus menimpa shared lama
/// kontrak yang sama: sesudah baris baru dan media-nya tersimpan, shared
/// lama berjenis sama pada kontrak itu dihapus beserta media-nya, dalam
/// satu transaksi yang sama. Bila simpan baru gagal di titik mana pun,
/// transaksi rollback dan shared lama tetap utuh; direktori media lama
/// hanya dihapus sesudah commit. Dipakai simpan buku kontrak berbasis
/// kontrak di semua jalur (simpan, buat-simpan, simpan-preview) dan simpan
/// cover kontrak; validasi ukuran dan otorisasi adalah tanggung jawab
/// pemanggil.
///
/// `salinan_lama_pekerjaan_ids` hanya diisi jalur cover: salinan lama
/// berjenis sama dengan `kontrak_id` NULL milik pekerjaan-pekerjaan itu
/// ikut dibersihkan dalam transaksi yang sama, supaya konversi dari
/// salinan per pekerjaan ke shared tidak menyisakan berkas dobel. Jalur
/// buku kontrak mengisinya kosong, sehingga buku kontrak lama tanpa
/// `kontrak_id` tetap tidak diubah dan tidak dihapus.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn simpan_berkas_shared_kontrak(
    state: &AppState,
    headers: &HeaderMap,
    user_id: u64,
    pekerjaan_primer: i64,
    kontrak_id: i64,
    jenis: &str,
    upload: &media::Upload,
    salinan_lama_pekerjaan_ids: &[i64],
) -> Result<Value, ApiError> {
    let url = format!("{}/api/berkas", state.app_url.trim_end_matches('/'));
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let id = sqlx::query(
        "INSERT INTO tbl_berkas (pekerjaan_id, kontrak_id, jenis_dokumen, uploaded_by, created_at, updated_at) VALUES (?, ?, ?, ?, NOW(), NOW())",
    )
    .bind(pekerjaan_primer)
    .bind(kontrak_id)
    .bind(jenis)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?
    .last_insert_id() as i64;
    let row = find_row(&mut *tx, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| internal("berkas baru tidak terbaca"))?;
    changes::log(
        &mut tx,
        headers,
        user_id,
        &changes::BERKAS,
        "created",
        id,
        None,
        Some(attributes(&row)),
        Some(pekerjaan_primer),
        &url,
    )
    .await?;
    let mime = media::mime_for_name(&upload.original_name);
    let stored = media::attach(&mut tx, MODEL, id as u64, COLLECTION, upload, mime, false).await?;

    // Timpa shared lama kontrak yang sama. Baris baru sudah ada di
    // transaksi ini, jadi `id <> ?` menjaga baris baru tidak ikut terhapus.
    // Kegagalan di sini rollback seluruh transaksi (shared lama utuh) dan
    // file media baru yang sudah tertulis dibersihkan.
    let timpa = async {
        let mut lama: Vec<i64> = sqlx::query_scalar(sql_shared_lama())
            .bind(jenis)
            .bind(kontrak_id)
            .bind(id)
            .fetch_all(&mut *tx)
            .await
            .map_err(internal)?;
        if !salinan_lama_pekerjaan_ids.is_empty() {
            let sql = sql_salinan_lama(salinan_lama_pekerjaan_ids.len());
            let mut query = sqlx::query_scalar::<_, i64>(&sql).bind(jenis);
            for pekerjaan_id in salinan_lama_pekerjaan_ids {
                query = query.bind(pekerjaan_id);
            }
            let salinan: Vec<i64> = query.bind(id).fetch_all(&mut *tx).await.map_err(internal)?;
            lama.extend(salinan);
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        for lama_id in lama {
            let lama_row = find_row(&mut *tx, lama_id)
                .await
                .map_err(internal)?
                .ok_or_else(ApiError::not_found)?;
            dirs.extend(delete_in_tx(&mut tx, headers, user_id, &lama_row, &url).await?);
        }
        Ok::<Vec<PathBuf>, ApiError>(dirs)
    }
    .await;
    let dirs = match timpa {
        Ok(dirs) => dirs,
        Err(e) => {
            media::remove_dirs(&[stored.dir]).await;
            return Err(e);
        }
    };
    if let Err(e) = tx.commit().await {
        media::remove_dirs(&[stored.dir]).await;
        return Err(internal(e));
    }
    media::remove_dirs(&dirs).await;

    resource(&state.pool, &state.app_url, &row, true).await
}

/// `PUT` dan `PATCH /api/berkas/{id}`. Field yang tidak dikirim tidak diubah.
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    update_impl(state, headers, id, multipart, false).await
}

/// Jenis dokumen berkas untuk cover kontrak yang dibuat dari halaman kontrak.
pub(crate) const JENIS_COVER_KONTRAK: &str = "Cover Kontrak";

/// Simpan cover kontrak sebagai satu berkas shared terikat kontrak
/// (`kontrak_id` terisi, `pekerjaan_id` anggota primer id terkecil), yang
/// tampil di halaman kontrak dan tab Berkas tiap pekerjaan anggota.
/// Generate ulang menimpa cover shared lama kontrak yang sama dan, dalam
/// transaksi yang sama, membersihkan salinan cover lama per pekerjaan
/// (`kontrak_id` NULL milik anggota kontrak ini) supaya konversi dari
/// salinan per pekerjaan tidak menyisakan cover dobel. Data existing tidak
/// berubah sebelum generate ulang, dan cover shared milik kontrak lain
/// tidak disentuh. Scope semua pekerjaan anggota diperiksa dulu seperti
/// sebelumnya.
///
/// Mengembalikan jumlah pekerjaan anggota yang kini ter-cover beserta galat
/// bila ada: simpan shared bersifat atomik, jadi sukses berarti semua
/// anggota ter-cover dan gagal berarti tidak ada yang berubah (cover lama
/// tetap utuh), bukan hasil sebagian.
pub(crate) async fn simpan_cover_kontrak(
    state: &AppState,
    headers: &HeaderMap,
    actor: u64,
    kontrak_id: i64,
    pekerjaan_ids: &[i64],
    nama_berkas: &str,
    bytes: Vec<u8>,
) -> (usize, Option<ApiError>) {
    for &pekerjaan_id in pekerjaan_ids {
        if let Err(e) = ensure_scope(state, actor, pekerjaan_id).await {
            return (0, Some(e));
        }
    }
    let Some(&pekerjaan_primer) = pekerjaan_ids.iter().min() else {
        return (0, None);
    };
    let upload = media::Upload {
        original_name: nama_berkas.to_string(),
        bytes,
    };
    match simpan_berkas_shared_kontrak(
        state,
        headers,
        actor,
        pekerjaan_primer,
        kontrak_id,
        JENIS_COVER_KONTRAK,
        &upload,
        pekerjaan_ids,
    )
    .await
    {
        Ok(_) => (pekerjaan_ids.len(), None),
        Err(e) => (0, Some(e)),
    }
}

/// `POST /api/berkas/{id}` dengan `_method=PUT` (method spoofing Laravel).
pub async fn update_post(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    update_impl(state, headers, id, multipart, true).await
}

async fn update_impl(
    state: AppState,
    headers: HeaderMap,
    id: String,
    multipart: Multipart,
    require_method_override: bool,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let id = parse_id(&id)?;
    let current = find_row(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    ensure_berkas_scope(&state, user.user_id, &current).await?;

    let mut raw = foto::read_form(multipart).await?;
    if require_method_override && raw.presence("_method") != foto::Presence::Value("PUT") {
        return Err(ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "The POST method is not supported for this route. Supported methods: GET, HEAD, PUT, PATCH, DELETE.",
        ));
    }
    let mut errs = BTreeMap::new();
    let pekerjaan_new: Option<i64> = match raw.presence("pekerjaan_id") {
        foto::Presence::Absent => None,
        foto::Presence::Null => {
            foto::add(
                &mut errs,
                "pekerjaan_id",
                "The pekerjaan id must not be null.".into(),
            );
            None
        }
        foto::Presence::Value(v) => match v.parse::<i64>() {
            Ok(n) => Some(n),
            Err(_) => {
                foto::add(
                    &mut errs,
                    "pekerjaan_id",
                    "The selected pekerjaan id is invalid.".into(),
                );
                None
            }
        },
    };
    let jenis_new: Option<String> = match raw.presence("jenis_dokumen") {
        foto::Presence::Absent => None,
        foto::Presence::Null => {
            foto::add(
                &mut errs,
                "jenis_dokumen",
                "The jenis dokumen must not be null.".into(),
            );
            None
        }
        foto::Presence::Value(v) if v.chars().count() > 255 => {
            foto::add(
                &mut errs,
                "jenis_dokumen",
                "The jenis dokumen field must not be greater than 255 characters.".into(),
            );
            None
        }
        foto::Presence::Value(v) => Some(v.to_string()),
    };
    // `kontrak_id`: tidak dikirim = tidak diubah, kosong/null eksplisit =
    // kosongkan, nilai = pasang/ganti kontrak (divalidasi di bawah).
    let kontrak_new: Option<Option<i64>> = match kontrak_field(raw.presence("kontrak_id")) {
        Ok(v) => v,
        Err(msg) => {
            foto::add(&mut errs, "kontrak_id", msg);
            None
        }
    };
    let upload = raw.file.take();
    if let Some(u) = &upload {
        if u.bytes.len() > media::MAX_FILE_BYTES {
            foto::add(
                &mut errs,
                "file",
                "The file field must not be greater than 51200 kilobytes.".into(),
            );
        }
    }
    if !errs.is_empty() {
        return Err(ApiError::validation("The given data was invalid.", errs));
    }
    if let Some(p) = pekerjaan_new {
        ensure_pekerjaan_exists(&state.pool, p).await?;
        ensure_scope(&state, user.user_id, p).await?;
    }

    let mut next = current.clone();
    if let Some(p) = pekerjaan_new {
        next.pekerjaan_id = p;
    }
    if let Some(k) = kontrak_new {
        next.kontrak_id = k;
    }
    if let Some(j) = jenis_new {
        next.jenis_dokumen = j;
    }
    // Pasangan kontrak-pekerjaan berubah dan kontrak terpasang: validasi sama
    // dengan store (kontrak ada, pekerjaan efektif anggota, user berhak atas
    // pekerjaan efektif). Mengosongkan kontrak dan mengirim nilai yang sama
    // tidak divalidasi ulang, supaya anggota kontrak lain tetap bisa mengubah
    // field lain berkas mirror.
    let pasangan_berubah =
        next.kontrak_id != current.kontrak_id || next.pekerjaan_id != current.pekerjaan_id;
    if pasangan_berubah {
        if let Some(kid) = next.kontrak_id {
            ensure_scope(&state, user.user_id, next.pekerjaan_id).await?;
            validate_kontrak_member(&state.pool, kid, next.pekerjaan_id).await?;
        }
    }
    let changed: Vec<&str> = COLUMNS
        .iter()
        .copied()
        .filter(|c| col_json(&current, c) != col_json(&next, c))
        .collect();

    let url = format!("{}/api/berkas/{id}", state.app_url.trim_end_matches('/'));
    let mut tx = state.pool.begin().await.map_err(internal)?;
    if !changed.is_empty() {
        let mut qb = QueryBuilder::<MySql>::new("UPDATE tbl_berkas SET ");
        for (i, col) in changed.iter().enumerate() {
            if i > 0 {
                qb.push(", ");
            }
            qb.push(*col).push(" = ");
            match *col {
                "pekerjaan_id" => {
                    qb.push_bind(next.pekerjaan_id);
                }
                "kontrak_id" => {
                    qb.push_bind(next.kontrak_id);
                }
                _ => {
                    qb.push_bind(next.jenis_dokumen.clone());
                }
            }
        }
        qb.push(", updated_at = NOW() WHERE id = ").push_bind(id);
        qb.build().execute(&mut *tx).await.map_err(internal)?;
        let after = find_row(&mut *tx, id)
            .await
            .map_err(internal)?
            .ok_or_else(|| internal("berkas hilang saat update"))?;
        let mut old = Map::new();
        let mut new = Map::new();
        for col in &changed {
            old.insert((*col).into(), col_json(&current, col));
            new.insert((*col).into(), col_json(&after, col));
        }
        old.insert("updated_at".into(), carbon_json(current.updated_at));
        new.insert("updated_at".into(), carbon_json(after.updated_at));
        changes::log(
            &mut tx,
            &headers,
            user.user_id,
            &changes::BERKAS,
            "updated",
            id,
            Some(old),
            Some(new),
            Some(next.pekerjaan_id),
            &url,
        )
        .await?;
    }

    // Berkas lama dihapus dulu, lalu berkas baru disimpan (clearMediaCollection, lalu addMedia).
    let mut obsolete: Vec<PathBuf> = Vec::new();
    let mut created_dir = None;
    if let Some(up) = &upload {
        obsolete = media::delete_collection(&mut tx, MODEL, id as u64, COLLECTION, None).await?;
        let mime = media::mime_for_name(&up.original_name);
        created_dir = Some(
            media::attach(&mut tx, MODEL, id as u64, COLLECTION, up, mime, false)
                .await?
                .dir,
        );
    }
    if let Err(e) = tx.commit().await {
        if let Some(dir) = created_dir {
            media::remove_dirs(&[dir]).await;
        }
        return Err(internal(e));
    }
    media::remove_dirs(&obsolete).await;

    let row = find_row(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    let data = resource(&state.pool, &state.app_url, &row, false).await?;
    Ok(Json(json!({ "data": data })).into_response())
}

/// Antre semaphore kompres untuk klik eksplisit: cukup lama untuk kompres
/// lain yang hampir selesai, cukup singkat agar user tidak menunggu tanpa
/// kepastian. Lewat itu ditolak 429.
const ANTRE_KOMPRES_BERKAS: Duration = Duration::from_secs(30);

/// Nama unggahan untuk media hasil kompres, supaya `media.name`
/// (nama asli tanpa ekstensi) dan nama file di disk tidak berubah.
fn nama_asli_terkompres(media: &media::MediaInfo) -> String {
    if media.name.trim().is_empty() {
        media.file_name.clone()
    } else {
        format!("{}.pdf", media.name)
    }
}

/// Media yang dibaca saat kompres mulai masih media yang sama saat akan
/// diganti: id, nama file, dan ukuran tercatat tidak berubah.
fn media_masih_sama(awal: &media::MediaInfo, sekarang: &media::MediaInfo) -> bool {
    awal.id == sekarang.id && awal.file_name == sekarang.file_name && awal.size == sekarang.size
}

/// Respons kompres yang tidak mengganti file asli: status, ukuran, dan
/// alasan, dengan resource berkas yang tidak berubah.
fn respons_tidak_diganti(
    data: Value,
    ukuran_awal: usize,
    ukuran_hasil: Option<usize>,
    alasan: String,
) -> Response {
    Json(json!({
        "data": data,
        "kompres": {
            "status": "tidak_diganti",
            "ukuran_awal": ukuran_awal,
            "ukuran_akhir": ukuran_awal,
            "ukuran_hasil": ukuran_hasil,
            "hemat_byte": 0,
            "hemat_persen": 0,
            "alasan": alasan,
        },
    }))
    .into_response()
}

/// SQL media pertama satu berkas yang dikunci `FOR UPDATE`.
///
/// Satu backslash di akhir baris adalah line-continuation string Rust:
/// backslash dan spasi awal baris berikutnya dibuang dari nilai string.
/// Backslash ganda justru mengirim satu backslash literal ke MySQL dan
/// query gagal syntax error 1064 (bug produksi 2026-12-26); test regresi
/// di bawah menjaga const ini bebas karakter backslash.
const SQL_MEDIA_TERKUNCI: &str = "SELECT CAST(id AS UNSIGNED) AS id, file_name, name, \
     COALESCE(mime_type, '') AS mime_type, CAST(size AS UNSIGNED) AS size \
     FROM media WHERE model_type = ? AND model_id = ? AND collection_name = ? \
     ORDER BY order_column, id LIMIT 1 FOR UPDATE";

/// Media pertama satu berkas di dalam transaksi, dikunci `FOR UPDATE`
/// supaya pemeriksaan race dan penggantian tidak disela update lain.
async fn media_terkunci(
    tx: &mut sqlx::Transaction<'_, MySql>,
    berkas_id: i64,
) -> Result<Option<media::MediaInfo>, ApiError> {
    let row = sqlx::query(SQL_MEDIA_TERKUNCI)
        .bind(MODEL)
        .bind(berkas_id as u64)
        .bind(COLLECTION)
        .fetch_optional(&mut **tx)
        .await
        .map_err(internal)?;
    row.map(|r| -> Result<media::MediaInfo, sqlx::Error> {
        Ok(media::MediaInfo {
            id: r.try_get("id")?,
            file_name: r.try_get("file_name")?,
            name: r.try_get("name")?,
            mime_type: r.try_get("mime_type")?,
            size: r.try_get("size")?,
        })
    })
    .transpose()
    .map_err(internal)
}

/// Ganti file berkas dengan hasil kompres dalam satu transaksi: baris
/// berkas dan media lama dikunci, media yang tercatat dipastikan masih
/// sama seperti saat kompres mulai (bila berubah, konflik dan tidak ada
/// yang ditimpa), media baru disimpan, media lama dihapus dari tabel,
/// audit ditulis, lalu commit; direktori media lama baru dihapus sesudah
/// commit. Jenis dokumen, pekerjaan, kontrak, nama asli, dan nama file
/// dipertahankan; `media_id`/URL berubah.
#[allow(clippy::too_many_arguments)]
async fn timpa_dengan_hasil_kompres(
    state: &AppState,
    headers: &HeaderMap,
    user_id: u64,
    row_awal: &BerkasRow,
    media_awal: &media::MediaInfo,
    hasil: Vec<u8>,
    hemat_persen: f64,
) -> Result<(), ApiError> {
    let id = row_awal.id;
    let ukuran_awal = media_awal.size;
    let ukuran_akhir = hasil.len();
    let url = format!(
        "{}/api/berkas/{id}/kompres",
        state.app_url.trim_end_matches('/')
    );
    let mut tx = state.pool.begin().await.map_err(internal)?;

    let kerja = async {
        // Kunci baris berkas; hilang berarti barusan dihapus orang lain.
        let sql = format!("{SELECT_BERKAS} WHERE id = ? FOR UPDATE");
        let terkunci = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(internal)?;
        let Some(terkunci) = terkunci else {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "Berkas berubah saat kompres berjalan, file asli tidak diganti. Muat ulang daftar berkas lalu coba lagi.",
            ));
        };
        let row = map_row(&terkunci).map_err(internal)?;
        // Izin diperiksa ulang pada baris terkunci: hak bisa berubah
        // selama kompres berjalan.
        ensure_berkas_scope(state, user_id, &row).await?;
        let media_sekarang = media_terkunci(&mut tx, id).await?;
        let Some(media_sekarang) = media_sekarang else {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "Berkas berubah saat kompres berjalan, file asli tidak diganti. Muat ulang daftar berkas lalu coba lagi.",
            ));
        };
        if !media_masih_sama(media_awal, &media_sekarang) {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "Berkas berubah saat kompres berjalan, file asli tidak diganti. Muat ulang daftar berkas lalu coba lagi.",
            ));
        }

        let upload = media::Upload {
            original_name: nama_asli_terkompres(media_awal),
            bytes: hasil,
        };
        let stored = media::attach_named(
            &mut tx,
            MODEL,
            id as u64,
            COLLECTION,
            &upload,
            "application/pdf",
            false,
            Some(media_awal.file_name.clone()),
        )
        .await?;
        let created_dir = stored.dir.clone();
        let sesudah_attach = async {
            let obsolete =
                media::delete_collection(&mut tx, MODEL, id as u64, COLLECTION, Some(stored.media_id))
                    .await?;
            sqlx::query("UPDATE tbl_berkas SET updated_at = NOW() WHERE id = ?")
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(internal)?;
            let after = find_row(&mut *tx, id)
                .await
                .map_err(internal)?
                .ok_or_else(|| internal("berkas hilang saat kompres"))?;
            let mut old = Map::new();
            old.insert("ukuran".into(), json!(ukuran_awal));
            old.insert("media_id".into(), json!(media_awal.id));
            old.insert("updated_at".into(), carbon_json(row.updated_at));
            let mut new = Map::new();
            new.insert("ukuran".into(), json!(ukuran_akhir));
            new.insert("ukuran_awal".into(), json!(ukuran_awal));
            new.insert("hemat_persen".into(), json!(hemat_persen));
            new.insert("preset".into(), json!("less"));
            new.insert("media_id".into(), json!(stored.media_id));
            new.insert("updated_at".into(), carbon_json(after.updated_at));
            changes::log(
                &mut tx,
                headers,
                user_id,
                &changes::BERKAS,
                "updated",
                id,
                Some(old),
                Some(new),
                Some(row.pekerjaan_id),
                &url,
            )
            .await?;
            Ok::<Vec<PathBuf>, ApiError>(obsolete)
        }
        .await;
        match sesudah_attach {
            Ok(obsolete) => Ok((obsolete, created_dir)),
            Err(e) => {
                media::remove_dirs(&[created_dir]).await;
                Err(e)
            }
        }
    }
    .await;

    let (obsolete, created_dir) = kerja?;
    if let Err(e) = tx.commit().await {
        media::remove_dirs(&[created_dir]).await;
        return Err(internal(e));
    }
    media::remove_dirs(&obsolete).await;
    Ok(())
}

/// `POST /api/berkas/{id}/kompres`: kompres PDF satu berkas dengan preset
/// `less` yang sama dengan buku kontrak, lalu timpa file aslinya bila
/// hematnya minimal 5%. Izin mengikuti edit berkas
/// (`ensure_berkas_scope`). PDF bertanda tangan digital dan PDF
/// terkunci/terenkripsi ditolak agar tanda tangan dan enkripsinya tidak
/// rusak; kegagalan kompres, hasil tidak cukup hemat, dan ukuran di bawah
/// ambang tidak mengubah file asli dan dijawab status `tidak_diganti`.
/// Kompres lain yang sedang berjalan diantre maksimal 30 detik, lewat itu
/// 429. Route panjang 300 detik (lihat `lib.rs`).
pub async fn kompres(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let id = parse_id(&id)?;
    let row = find_row(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    ensure_berkas_scope(&state, user.user_id, &row).await?;

    let media = media::first_media(&state.pool, MODEL, id as u64, COLLECTION)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Berkas ini tidak memiliki file yang bisa dikompres.",
            )
        })?;
    let isi = tokio::fs::read(media::media_dir(media.id).join(&media.file_name))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "File berkas tidak ditemukan di penyimpanan, kompres dibatalkan.",
            )
        })?;
    let ukuran_awal = isi.len();

    if !kompres_pdf::adalah_pdf(&isi) || media.mime_type != "application/pdf" {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Hanya berkas PDF yang bisa dikompres.",
        ));
    }
    if ukuran_awal <= kompres_pdf::AMBANG_KOMPRES_BYTES {
        let data = resource(&state.pool, &state.app_url, &row, false).await?;
        return Ok(respons_tidak_diganti(
            data,
            ukuran_awal,
            None,
            "Ukuran berkas sudah 1 MiB atau di bawahnya, tidak perlu dikompres.".into(),
        ));
    }
    if kompres_pdf::pdf_bertanda_tangan(&isi) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Berkas ini bertanda tangan digital, jadi tidak dikompres agar tanda tangannya tidak batal.",
        ));
    }
    if kompres_pdf::pdf_terenkripsi(&isi) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Berkas ini terkunci atau terenkripsi, jadi tidak bisa dikompres. File asli tidak diubah.",
        ));
    }

    let hasil = kompres_pdf::kompres_dengan_antre(isi, ANTRE_KOMPRES_BERKAS)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "Kompres lain sedang berjalan. Tunggu sebentar lalu coba lagi.",
            )
        })?;
    let hasil = match hasil {
        Ok(hasil) if kompres_pdf::adalah_pdf(&hasil) => hasil,
        Ok(_) => {
            let data = resource(&state.pool, &state.app_url, &row, false).await?;
            return Ok(respons_tidak_diganti(
                data,
                ukuran_awal,
                None,
                "Hasil kompres tidak valid, file asli tidak diubah.".into(),
            ));
        }
        Err(alasan) => {
            let data = resource(&state.pool, &state.app_url, &row, false).await?;
            return Ok(respons_tidak_diganti(
                data,
                ukuran_awal,
                None,
                format!("Kompres gagal, file asli tidak diubah: {alasan}"),
            ));
        }
    };

    let ukuran_hasil = hasil.len();
    let Some(hemat_persen) = kompres_pdf::hemat_persen_cukup(ukuran_awal, ukuran_hasil) else {
        let data = resource(&state.pool, &state.app_url, &row, false).await?;
        let alasan = if ukuran_hasil >= ukuran_awal {
            "Hasil kompres tidak lebih kecil dari file asli, file asli tidak diganti.".to_string()
        } else {
            format!(
                "Hematnya di bawah {}%, file asli tidak diganti agar kualitasnya tetap.",
                kompres_pdf::HEMAT_MINIMUM_PERSEN
            )
        };
        return Ok(respons_tidak_diganti(
            data,
            ukuran_awal,
            Some(ukuran_hasil),
            alasan,
        ));
    };

    timpa_dengan_hasil_kompres(
        &state,
        &headers,
        user.user_id,
        &row,
        &media,
        hasil,
        hemat_persen,
    )
    .await?;

    let row = find_row(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    let data = resource(&state.pool, &state.app_url, &row, false).await?;
    Ok(Json(json!({
        "data": data,
        "kompres": {
            "status": "terkompres",
            "ukuran_awal": ukuran_awal,
            "ukuran_akhir": ukuran_hasil,
            "ukuran_hasil": ukuran_hasil,
            "hemat_byte": ukuran_awal - ukuran_hasil,
            "hemat_persen": hemat_persen,
        },
    }))
    .into_response())
}

/// Hapus media dan baris satu berkas beserta audit `deleted`. Mengembalikan direktori berkas.
async fn delete_in_tx(
    tx: &mut sqlx::Transaction<'_, MySql>,
    headers: &HeaderMap,
    actor: u64,
    row: &BerkasRow,
    url: &str,
) -> Result<Vec<PathBuf>, ApiError> {
    let dirs = media::delete_collection(tx, MODEL, row.id as u64, COLLECTION, None).await?;
    sqlx::query("DELETE FROM tbl_berkas WHERE id = ?")
        .bind(row.id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    changes::log(
        tx,
        headers,
        actor,
        &changes::BERKAS,
        "deleted",
        row.id,
        Some(attributes(row)),
        None,
        Some(row.pekerjaan_id),
        url,
    )
    .await?;
    Ok(dirs)
}

/// `DELETE /api/berkas/{id}`.
pub async fn destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let id = parse_id(&id)?;
    let row = find_row(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    ensure_berkas_scope(&state, user.user_id, &row).await?;
    let url = format!("{}/api/berkas/{id}", state.app_url.trim_end_matches('/'));
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let dirs = delete_in_tx(&mut tx, &headers, user.user_id, &row, &url).await?;
    tx.commit().await.map_err(internal)?;
    media::remove_dirs(&dirs).await;
    Ok(Json(json!({ "message": "Berkas deleted successfully" })).into_response())
}

/// `DELETE /api/berkas/bulk` dengan body `{"ids": [...]}`.
pub async fn bulk_destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let ids = foto::parse_ids(&body)?;
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!("{SELECT_BERKAS} WHERE id IN ({placeholders}) ORDER BY id");
    let mut q = sqlx::query(&sql);
    for id in &ids {
        q = q.bind(id);
    }
    let rows = q
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?
        .iter()
        .map(map_row)
        .collect::<Result<Vec<_>, _>>()
        .map_err(internal)?;
    if rows.is_empty() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Berkas tidak ditemukan",
        ));
    }
    for row in &rows {
        ensure_berkas_scope(&state, user.user_id, row).await?;
    }
    let url = format!("{}/api/berkas/bulk", state.app_url.trim_end_matches('/'));
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let mut dirs = Vec::new();
    for row in &rows {
        dirs.extend(delete_in_tx(&mut tx, &headers, user.user_id, row, &url).await?);
    }
    tx.commit().await.map_err(internal)?;
    media::remove_dirs(&dirs).await;
    let deleted = rows.len();
    Ok(Json(json!({
        "message": format!("{deleted} berkas dihapus"),
        "deleted": deleted,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_clause_binds_match_placeholders() {
        let (sql, binds) = shared_clause(&["RAB", "GAMBAR"]);
        assert_eq!(sql.matches('?').count(), binds.len());
        assert!(binds.contains(&"r.a.b".to_string()));
        assert!(binds.contains(&"gbr".to_string()));
        assert!(
            binds.contains(&"gbr%".to_string()),
            "bentuk kompak untuk alias gbr"
        );
        let (empty, none) = shared_clause(&[]);
        assert_eq!(empty, "1 = 0");
        assert!(none.is_empty());
    }

    #[test]
    fn compact_and_aliases_follow_laravel() {
        assert_eq!(compact_judul("G.B.R"), "gbr");
        assert_eq!(compact_judul(" g b r "), "gbr");
        assert_eq!(judul_aliases("rab"), vec!["rab", "r.a.b", "r a b"]);
        assert_eq!(judul_aliases("Lain"), vec!["lain"]);
    }

    #[test]
    fn penanda_sumber_dan_mirror() {
        assert!(!dari_kontrak(None));
        assert!(dari_kontrak(Some(7)));
        assert_eq!(sumber(None), "pekerjaan");
        assert_eq!(sumber(Some(7)), "kontrak");
        // Mirror hanya kontekstual: baris pekerjaan lain pada daftar satu pekerjaan.
        assert!(is_mirror(10, Some(11)));
        assert!(!is_mirror(10, Some(10)));
        assert!(!is_mirror(10, None));
    }

    #[test]
    fn klausa_kontrak_dan_mirror_memakai_utama_dan_pivot() {
        for clause in [kontrak_clause(), pekerjaan_mirror_clause()] {
            assert_eq!(clause.matches('?').count(), 3, "{clause}");
            assert!(clause.contains("kontrak_pekerjaan"), "{clause}");
            assert!(clause.contains("tbl_kontrak"), "{clause}");
        }
        assert!(kontrak_clause().contains("kontrak_id = ?"));
        assert!(pekerjaan_mirror_clause().contains("pekerjaan_id = ?"));
        assert!(pekerjaan_mirror_clause().contains("kontrak_id IS NOT NULL"));
    }

    #[test]
    fn klausa_lingkup_buku_kontrak_memuat_anggota_kontrak_sama() {
        let clause = lingkup_buku_kontrak_clause();
        // Tujuh bind id pekerjaan tujuan: milik sendiri, mirror kontrak
        // (2), anggota pivot kontrak yang sama (2), pekerjaan utama
        // kontrak yang sama (2).
        assert_eq!(clause.matches('?').count(), 7, "{clause}");
        assert!(clause.contains("pekerjaan_id = ?"), "{clause}");
        assert!(clause.contains("kontrak_id IS NOT NULL"), "{clause}");
        // Berkas pekerjaan anggota lain pada kontrak yang sama ikut,
        // lewat pivot maupun pekerjaan utama kontrak.
        assert!(
            clause.contains("SELECT kp.pekerjaan_id FROM kontrak_pekerjaan kp"),
            "{clause}"
        );
        assert!(
            clause.contains("SELECT k.id_pekerjaan FROM tbl_kontrak k"),
            "{clause}"
        );
        // Lingkupnya dibatasi kontrak pekerjaan tujuan, bukan semua kontrak.
        assert_eq!(
            clause
                .matches("UNION SELECT kontrak_id FROM kontrak_pekerjaan")
                .count(),
            3,
            "{clause}"
        );
    }

    #[test]
    fn primer_kontrak_utama_valid_lalu_pivot_pertama() {
        // Utama valid menang, walau juga ada di pivot.
        assert_eq!(pilih_pekerjaan_primer(Some(10), &[10, 11]), Some(10));
        assert_eq!(pilih_pekerjaan_primer(Some(10), &[11]), Some(10));
        // Utama kosong/tidak valid: anggota pivot pertama.
        assert_eq!(pilih_pekerjaan_primer(None, &[11, 12]), Some(11));
        // Tanpa anggota valid: tidak ada primer, kontrak ditolak.
        assert_eq!(pilih_pekerjaan_primer(None, &[]), None);
    }

    #[test]
    fn sql_timpa_shared_hanya_kontrak_yang_sama() {
        let sql = sql_shared_lama();
        // Jenis sama, kontrak sama, bukan baris baru.
        assert!(sql.contains("jenis_dokumen = ?"), "{sql}");
        assert!(sql.contains("kontrak_id = ?"), "{sql}");
        assert!(sql.contains("id <> ?"), "{sql}");
        assert_eq!(sql.matches('?').count(), 3, "{sql}");
        // Baris lama kontrak_id NULL tidak pernah cocok dengan `= ?`,
        // jadi tidak ada klausa yang menyentuhnya.
        assert!(!sql.contains("IS NULL"), "{sql}");
    }

    #[test]
    fn sql_bersih_salinan_cover_hanya_null_milik_anggota() {
        let sql = sql_salinan_lama(3);
        // Jenis sama, hanya salinan lama tanpa kontrak, hanya milik
        // pekerjaan anggota yang diberikan, bukan baris baru.
        assert!(sql.contains("jenis_dokumen = ?"), "{sql}");
        assert!(sql.contains("kontrak_id IS NULL"), "{sql}");
        assert!(sql.contains("pekerjaan_id IN (?, ?, ?)"), "{sql}");
        assert!(sql.contains("id <> ?"), "{sql}");
        // Bind: jenis + 3 pekerjaan anggota + id baris baru.
        assert_eq!(sql.matches('?').count(), 5, "{sql}");
        // Shared milik kontrak lain tidak pernah cocok: tidak ada klausa
        // kontrak_id terisi yang bisa menyentuhnya.
        assert!(!sql.contains("kontrak_id ="), "{sql}");
        assert_eq!(sql_salinan_lama(1).matches('?').count(), 3);
    }

    #[test]
    fn kontrak_field_presence() {
        assert_eq!(kontrak_field(foto::Presence::Absent), Ok(None));
        assert_eq!(kontrak_field(foto::Presence::Null), Ok(Some(None)));
        assert_eq!(kontrak_field(foto::Presence::Value("")), Ok(Some(None)));
        assert_eq!(kontrak_field(foto::Presence::Value("null")), Ok(Some(None)));
        assert_eq!(
            kontrak_field(foto::Presence::Value(" 42 ")),
            Ok(Some(Some(42)))
        );
        assert!(kontrak_field(foto::Presence::Value("abc")).is_err());
    }

    #[test]
    fn php_intval_reads_leading_digits() {
        assert_eq!(php_intval("25"), 25);
        assert_eq!(php_intval("abc"), 0);
        assert_eq!(php_intval("12abc"), 12);
        assert_eq!(php_intval(" -3"), -3);
        assert_eq!(php_intval(""), 0);
    }
    #[test]
    fn sql_total_size_pekerjaan_tanpa_mirror() {
        let sql = sql_total_size_pekerjaan();
        // Hanya berkas milik pekerjaan itu sendiri; mirror kontrak lain
        // (klausa kontrak) tidak ikut dihitung.
        assert!(sql.contains("b.pekerjaan_id = ?"), "{sql}");
        assert!(!sql.contains("kontrak_id"), "{sql}");
        assert_eq!(sql.matches('?').count(), 3, "{sql}");
    }

    #[test]
    fn sql_total_size_kontrak_satu_lingkup_daftar() {
        let sql = sql_total_size_kontrak();
        assert!(sql.contains("kontrak_id = ?"), "{sql}");
        assert!(sql.contains("kontrak_pekerjaan"), "{sql}");
        // Bind: model + koleksi + tiga id kontrak.
        assert_eq!(sql.matches('?').count(), 5, "{sql}");
    }

    #[test]
    fn sql_media_terkunci_tanpa_backslash_literal() {
        // Regresi bug produksi 2026-12-26: backslash ganda di akhir baris
        // string mengirim backslash literal ke MySQL (syntax error 1064)
        // dan tahap timpa kompres selalu gagal.
        assert!(!SQL_MEDIA_TERKUNCI.contains('\\'), "{SQL_MEDIA_TERKUNCI}");
        assert!(
            SQL_MEDIA_TERKUNCI.contains("FOR UPDATE"),
            "{SQL_MEDIA_TERKUNCI}"
        );
        assert_eq!(
            SQL_MEDIA_TERKUNCI.matches('?').count(),
            3,
            "{SQL_MEDIA_TERKUNCI}"
        );
    }

    #[test]
    fn nama_dan_media_terkompres_dijaga() {
        let media = media::MediaInfo {
            id: 7,
            file_name: "scan-spk.pdf".into(),
            name: "Scan SPK".into(),
            mime_type: "application/pdf".into(),
            size: 2_000_000,
        };
        assert_eq!(nama_asli_terkompres(&media), "Scan SPK.pdf");
        let tanpa_nama = media::MediaInfo {
            name: String::new(),
            ..media.clone()
        };
        assert_eq!(nama_asli_terkompres(&tanpa_nama), "scan-spk.pdf");

        assert!(media_masih_sama(&media, &media.clone()));
        let diganti = media::MediaInfo {
            id: 8,
            ..media.clone()
        };
        assert!(!media_masih_sama(&media, &diganti));
        let berubah_ukuran = media::MediaInfo {
            size: 1_000_000,
            ..media.clone()
        };
        assert!(!media_masih_sama(&media, &berubah_ukuran));
    }
}
