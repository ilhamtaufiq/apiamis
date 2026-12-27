//! `GET /api/pekerjaan/document-register` (`PekerjaanController@documentRegister`).
//!
//! Laravel tidak memakai Resource di sini. Setiap paket dikirim sebagai model `Pekerjaan` mentah dengan
//! relasi dari `documentRegisterEagerLoads()`, sehingga bentuk JSON disusun dari:
//! - kolom tabel (urutan kolom `SELECT *`), dengan cast dari `$casts` model,
//! - `withCount(['foto', 'penerima'])` sebagai `foto_count` dan `penerima_count`,
//! - relasi dengan nama metode sebagai kuncinya: `kontrak`, `kegiatan`, `beritaAcara`, `output`, `berkas`.
//!
//! Kontrak memuat `pivot` (kolom `kontrak_pekerjaan`), `penyedia`, dan `registers` (masing-masing dengan `type`).
//! Tidak ada `addendum` di respons ini karena Laravel tidak memuatnya.
//!
//! Catatan paritas (daftar lengkap ada di laporan):
//! - Datetime: `Carbon::toJSON()` (carbon 3.11.4, `Converter::toISOString`) memakai UTC dengan
//!   `YYYY-MM-DDTHH:MM:SS.ffffffZ`, dan `date` cast memakai awal hari di zona aplikasi. Zona aplikasi
//!   `config/app.php` adalah UTC, jadi bentuk `.000000Z` cocok untuk kolom `datetime` dan `date`.
//! - Paket konsolidasi tambahan (berbagi kontrak dengan paket di halaman, di luar halaman) hanya
//!   ditampilkan untuk admin dan super-admin. Ini berbeda dari Laravel, yang menampilkannya ke semua
//!   pengguna. Paket tambahan tidak memakai filter request, seperti Laravel.
//! - Laravel tidak memakai `ORDER BY`. Di sini paket diurutkan `p.id`, dan relasi berurutan `id`.
//!   Ini celah yang tidak bisa ditutup: urutan Laravel tidak deterministik.
//! - `per_page`: 0 atau kosong memakai `Model::$perPage` (15), seperti `paginate()`. Negatif selain -1
//!   tidak dibatasi (semua baris), dengan `last_page` 1 dan `from`/`to` mengikuti rumus Laravel.
//! - Kolom JSON (`array` cast) memakai `json_decode(..., true)` dengan urutan kunci dipertahankan, lalu
//!   objek yang kuncinya 0..n-1 berurutan menjadi list, seperti `json_encode` PHP.

use std::collections::{BTreeSet, HashMap};
use std::fmt;

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};
use shared::ApiError;
use sqlx::{mysql::MySqlRow, MySqlPool, Row};

use crate::{
    access,
    format::number_like_php,
    kegiatan_write,
    lookup::{carbon_json, document_type_json, DocumentTypeRow},
    require_auth, AppState,
};

/// `$request->get('per_page', 20)` di controller (nilai saat parameter tidak dikirim).
const PER_PAGE_DEFAULT: i64 = 20;
/// `Model::$perPage` (Pekerjaan tidak menimpanya). Dipakai `paginate()` bila nilai falsy (0).
const PER_PAGE_MODEL: i64 = 15;
pub(crate) const PHP_TRIM: &[char] = &[' ', '\t', '\n', '\r', '\0', '\x0B'];

/// `Pekerjaan::has('kontrak')`: relasi belongsToMany lewat `kontrak_pekerjaan` (bukan `id_pekerjaan`).
const HAS_KONTRAK: &str = "EXISTS (SELECT 1 FROM kontrak_pekerjaan hkp INNER JOIN tbl_kontrak hk \
     ON hk.id = hkp.kontrak_id WHERE hkp.pekerjaan_id = p.id)";

/// Tipe kolom untuk pembacaan dan cast Eloquent.
#[derive(Clone, Copy)]
pub(crate) enum K {
    /// Integer (cast `integer` atau kolom tanpa cast).
    Int,
    /// `boolean` dari tinyint.
    Bool,
    /// String apa adanya.
    Txt,
    /// Angka desimal dari cast `float` atau `decimal` (dibaca sebagai DOUBLE).
    Flt,
    /// String dari kolom `decimal` tanpa cast numerik (`decimal:2` menjadi "12.00").
    Chr,
    /// Cast `date` (Carbon, tengah malam UTC).
    Date,
    /// Cast `datetime` atau timestamp Eloquent.
    Ts,
    /// Cast `array` dari kolom JSON atau longtext berisi JSON.
    Json,
}

pub(crate) const PEKERJAAN_COLS: &[(&str, K)] = &[
    ("id", K::Int),
    ("kode_rekening", K::Txt),
    ("nama_paket", K::Txt),
    ("kecamatan_id", K::Int),
    ("desa_id", K::Int),
    ("kegiatan_id", K::Int),
    ("pagu", K::Flt),
    ("is_konsultan", K::Bool),
    ("status", K::Txt),
    ("catatan", K::Txt),
    ("created_at", K::Ts),
    ("updated_at", K::Ts),
    ("pengawas_id", K::Int),
    ("pendamping_id", K::Int),
];

pub(crate) const KONTRAK_COLS: &[(&str, K)] = &[
    ("id", K::Int),
    ("id_kegiatan", K::Int),
    ("id_pekerjaan", K::Int),
    ("id_penyedia", K::Int),
    ("kode_rup", K::Txt),
    ("kode_paket", K::Txt),
    ("nomor_penawaran", K::Txt),
    ("tanggal_penawaran", K::Date),
    ("nilai_kontrak", K::Flt),
    ("tgl_sppbj", K::Date),
    ("tgl_spk", K::Date),
    ("tgl_spmk", K::Date),
    ("tgl_selesai", K::Date),
    ("sppbj", K::Txt),
    ("spk", K::Txt),
    ("spmk", K::Txt),
    ("spse_sppbj_id", K::Txt),
    ("spse_spk_id", K::Txt),
    ("spse_rekanan_id", K::Txt),
    ("spse_pushed_at", K::Ts),
    ("spse_push_log", K::Json),
    ("created_at", K::Ts),
    ("updated_at", K::Ts),
];

pub(crate) const PENYEDIA_COLS: &[(&str, K)] = &[
    ("id", K::Int),
    ("nama", K::Txt),
    ("direktur", K::Txt),
    ("no_akta", K::Txt),
    ("notaris", K::Txt),
    ("tanggal_akta", K::Date),
    ("alamat", K::Txt),
    ("npwp", K::Txt),
    ("bank", K::Txt),
    ("norek", K::Txt),
    ("created_at", K::Ts),
    ("updated_at", K::Ts),
];

const REGISTER_COLS: &[(&str, K)] = &[
    ("id", K::Int),
    ("kontrak_id", K::Int),
    ("type_id", K::Int),
    ("addendum_id", K::Int),
    ("attachment_type", K::Txt),
    ("nomor", K::Txt),
    ("tanggal", K::Date),
    ("sequence_number", K::Int),
    ("year", K::Int),
    ("description", K::Txt),
    ("nilai", K::Flt),
    ("created_at", K::Ts),
    ("updated_at", K::Ts),
];

const BERITA_COLS: &[(&str, K)] = &[
    ("id", K::Int),
    ("pekerjaan_id", K::Int),
    ("data", K::Json),
    ("created_at", K::Ts),
    ("updated_at", K::Ts),
];

/// Relasi `output` memakai `select` terbatas di Laravel, sehingga urutan kolomnya mengikuti daftar itu.
const OUTPUT_COLS: &[(&str, K)] = &[
    ("id", K::Int),
    ("pekerjaan_id", K::Int),
    ("komponen", K::Txt),
    ("volume", K::Chr),
    ("satuan", K::Txt),
    ("penerima_is_optional", K::Bool),
];

const BERKAS_COLS: &[(&str, K)] = &[
    ("id", K::Int),
    ("pekerjaan_id", K::Int),
    ("jenis_dokumen", K::Txt),
];

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// `filled()` Laravel untuk string: tidak kosong setelah `trim()` PHP.
fn filled(v: &str) -> bool {
    !v.trim_matches(PHP_TRIM).is_empty()
}

/// `(int)` PHP untuk string: awalan angka desimal, selain itu 0.
fn php_int(s: &str) -> i64 {
    let t = s.trim_start();
    let (sign, digits) = match t.as_bytes().first() {
        Some(b'-') => (-1, &t[1..]),
        Some(b'+') => (1, &t[1..]),
        _ => (1, t),
    };
    let num: String = digits.chars().take_while(|c| c.is_ascii_digit()).collect();
    num.parse::<i64>().map(|v| sign * v).unwrap_or(0)
}

/// `empty()` PHP untuk nilai hasil `json_decode`.
fn php_empty(v: &Value) -> bool {
    match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f == 0.0),
        Value::String(s) => s.is_empty() || s == "0",
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

/// JSON seperti `json_decode($s, true)` PHP: objek menyimpan urutan kunci (serde_json tanpa
/// `preserve_order` menyimpan kunci terurut abjad, sehingga urutan tidak bisa dibaca dari `Value`).
enum PhpJson {
    Scalar(Value),
    Array(Vec<PhpJson>),
    Object(Vec<(String, PhpJson)>),
}

impl<'de> Deserialize<'de> for PhpJson {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = PhpJson;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("nilai JSON")
            }

            fn visit_unit<E>(self) -> Result<PhpJson, E> {
                Ok(PhpJson::Scalar(Value::Null))
            }
            fn visit_bool<E>(self, v: bool) -> Result<PhpJson, E> {
                Ok(PhpJson::Scalar(Value::Bool(v)))
            }
            fn visit_i64<E>(self, v: i64) -> Result<PhpJson, E> {
                Ok(PhpJson::Scalar(json!(v)))
            }
            fn visit_u64<E>(self, v: u64) -> Result<PhpJson, E> {
                Ok(PhpJson::Scalar(json!(v)))
            }
            fn visit_f64<E>(self, v: f64) -> Result<PhpJson, E> {
                Ok(PhpJson::Scalar(json!(v)))
            }
            fn visit_str<E>(self, v: &str) -> Result<PhpJson, E> {
                Ok(PhpJson::Scalar(Value::String(v.to_string())))
            }
            fn visit_string<E>(self, v: String) -> Result<PhpJson, E> {
                Ok(PhpJson::Scalar(Value::String(v)))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<PhpJson, A::Error> {
                let mut out = Vec::new();
                while let Some(v) = seq.next_element::<PhpJson>()? {
                    out.push(v);
                }
                Ok(PhpJson::Array(out))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PhpJson, A::Error> {
                // Kunci ganda: PHP mempertahankan posisi kunci pertama dan nilai terakhir.
                let mut entries: Vec<(String, PhpJson)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, PhpJson>()? {
                    match entries.iter_mut().find(|(ek, _)| *ek == k) {
                        Some(e) => e.1 = v,
                        None => entries.push((k, v)),
                    }
                }
                Ok(PhpJson::Object(entries))
            }
        }
        d.deserialize_any(V)
    }
}

impl PhpJson {
    /// Nilai PHP sebelum `json_encode`. Objek kosong menjadi `[]`. Objek yang kuncinya tepat
    /// `"0"`, `"1"`, ... berurutan menjadi list, karena `json_encode` PHP menulis array dengan kunci
    /// 0..n-1 berurutan sebagai list. Kunci seperti `"00"` atau `"-0"` tetap string.
    fn into_value(self) -> Value {
        match self {
            PhpJson::Scalar(v) => v,
            PhpJson::Array(a) => Value::Array(a.into_iter().map(PhpJson::into_value).collect()),
            PhpJson::Object(entries) => {
                let is_list = entries
                    .iter()
                    .enumerate()
                    .all(|(i, (k, _))| *k == i.to_string());
                if is_list {
                    Value::Array(entries.into_iter().map(|(_, v)| v.into_value()).collect())
                } else {
                    Value::Object(
                        entries
                            .into_iter()
                            .map(|(k, v)| (k, v.into_value()))
                            .collect(),
                    )
                }
            }
        }
    }
}

/// Kolom dengan cast `array`: `Json::decode` (`json_decode`), null bila kosong atau tidak valid.
fn json_column(raw: Option<String>) -> Value {
    raw.and_then(|s| serde_json::from_str::<PhpJson>(&s).ok())
        .map_or(Value::Null, PhpJson::into_value)
}

/// Cast `date` Laravel: Carbon tengah malam UTC.
fn date_json(d: Option<NaiveDate>) -> Value {
    match d {
        Some(d) => json!(format!("{}T00:00:00.000000Z", d.format("%Y-%m-%d"))),
        None => Value::Null,
    }
}

/// Daftar kolom `SELECT` dengan cast yang sesuai tipe. `alias` kosong berarti tanpa prefiks.
pub(crate) fn select_list(alias: &str, cols: &[(&str, K)]) -> String {
    let p = if alias.is_empty() {
        String::new()
    } else {
        format!("{alias}.")
    };
    cols.iter()
        .map(|(c, k)| match k {
            K::Int | K::Bool => format!("CAST({p}{c} AS SIGNED) AS {c}"),
            K::Flt => format!("CAST({p}{c} AS DOUBLE) AS {c}"),
            K::Chr | K::Json => format!("CAST({p}{c} AS CHAR) AS {c}"),
            K::Txt | K::Date | K::Ts => format!("{p}{c}"),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Membaca baris menjadi atribut JSON, dengan cast Eloquent per kolom.
pub(crate) fn read(r: &MySqlRow, cols: &[(&str, K)]) -> Result<Map<String, Value>, sqlx::Error> {
    let mut m = Map::new();
    for (c, k) in cols {
        let v = match k {
            K::Int => json!(r.try_get::<Option<i64>, _>(*c)?),
            K::Bool => r
                .try_get::<Option<i64>, _>(*c)?
                .map_or(Value::Null, |v| json!(v != 0)),
            K::Txt | K::Chr => json!(r.try_get::<Option<String>, _>(*c)?),
            K::Flt => r
                .try_get::<Option<f64>, _>(*c)?
                .map_or(Value::Null, number_like_php),
            K::Date => date_json(r.try_get::<Option<NaiveDate>, _>(*c)?),
            K::Ts => carbon_json(r.try_get::<Option<DateTime<Utc>>, _>(*c)?),
            K::Json => json_column(r.try_get::<Option<String>, _>(*c)?),
        };
        m.insert((*c).to_string(), v);
    }
    Ok(m)
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// Filter `search` dan `tahun` dari `documentRegister`, dengan urutan bind yang sama dengan SQL.
fn filters(query: &HashMap<String, String>) -> (String, Vec<String>) {
    let mut sql = String::new();
    let mut binds = Vec::new();
    // TrimStrings Laravel: nilai dipangkas dulu. `tahun` yang dikirim tapi kosong memakai tahun
    // berjalan (UTC, zona aplikasi). Kalau `tahun` tidak dikirim sama sekali, tidak ada filter tahun.
    let tahun = match query.get("tahun") {
        None => None,
        Some(v) => {
            let t = v.trim_matches(PHP_TRIM);
            if t.is_empty() {
                use chrono::Datelike;
                Some(Utc::now().year().to_string())
            } else {
                Some(t.to_string())
            }
        }
    };
    if let Some(t) = tahun {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM tbl_kegiatan fg WHERE fg.id = p.kegiatan_id AND fg.tahun_anggaran = ?)",
        );
        binds.push(t);
    }
    if let Some(s) = query.get("search").map(|v| v.trim_matches(PHP_TRIM)).filter(|v| !v.is_empty()) {
        let like = format!("%{s}%");
        sql.push_str(
            " AND (p.nama_paket LIKE ? OR p.kode_rekening LIKE ? OR EXISTS (SELECT 1 FROM kontrak_pekerjaan skp \
             INNER JOIN tbl_kontrak sk ON sk.id = skp.kontrak_id WHERE skp.pekerjaan_id = p.id AND (\
             sk.sppbj LIKE ? OR sk.spk LIKE ? OR sk.spmk LIKE ? \
             OR EXISTS (SELECT 1 FROM tbl_penyedia spy WHERE spy.id = sk.id_penyedia AND spy.nama LIKE ?) \
             OR EXISTS (SELECT 1 FROM tbl_document_registers sr WHERE sr.kontrak_id = sk.id \
             AND (sr.nomor LIKE ? OR sr.description LIKE ?)))))",
        );
        binds.extend((0..8).map(|_| like.clone()));
    }
    (sql, binds)
}

/// Jumlah paket dan ringkasan `spk_missing`, `spmk_missing`, `pho_completed` atas seluruh hasil filter.
async fn summary(pool: &MySqlPool, where_sql: &str, binds: &[String]) -> Result<Value, ApiError> {
    let sql = format!(
        "SELECT CAST(p.id AS SIGNED) AS id, k.spk, k.spmk, CAST(ba.data AS CHAR) AS data \
         FROM tbl_pekerjaan p INNER JOIN kontrak_pekerjaan kp ON kp.pekerjaan_id = p.id \
         INNER JOIN tbl_kontrak k ON k.id = kp.kontrak_id \
         LEFT JOIN tbl_berita_acara ba ON ba.pekerjaan_id = p.id{where_sql}"
    );
    let mut q = sqlx::query(&sql);
    for b in binds {
        q = q.bind(b);
    }
    let rows = q.fetch_all(pool).await.map_err(internal)?;

    // (ada spk terisi, ada spmk terisi, ada serah terima pertama)
    let mut flags: HashMap<i64, (bool, bool, bool)> = HashMap::new();
    for r in &rows {
        let id: i64 = r.try_get("id").map_err(internal)?;
        let e = flags.entry(id).or_insert((false, false, false));
        let spk: Option<String> = r.try_get("spk").map_err(internal)?;
        let spmk: Option<String> = r.try_get("spmk").map_err(internal)?;
        e.0 |= spk.as_deref().is_some_and(filled);
        e.1 |= spmk.as_deref().is_some_and(filled);
        let data: Option<String> = r.try_get("data").map_err(internal)?;
        if let Some(Value::Object(m)) = data.and_then(|d| serde_json::from_str::<Value>(&d).ok()) {
            if m.get("serah_terima_pertama").is_some_and(|v| !php_empty(v)) {
                e.2 = true;
            }
        }
    }
    let total = flags.len() as i64;
    let spk_ok = flags.values().filter(|f| f.0).count() as i64;
    let spmk_ok = flags.values().filter(|f| f.1).count() as i64;
    let pho = flags.values().filter(|f| f.2).count() as i64;
    Ok(json!({
        "spk_missing": total - spk_ok,
        "spmk_missing": total - spmk_ok,
        "pho_completed": pho,
    }))
}

/// Atribut paket (dengan `foto_count` dan `penerima_count`) untuk setiap baris di `where_sql`.
async fn fetch_rows(
    pool: &MySqlPool,
    where_sql: &str,
    binds: &[String],
    page: Option<(u64, u64)>,
) -> Result<Vec<(i64, Map<String, Value>)>, ApiError> {
    let mut sql = format!(
        "SELECT {}, (SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_foto f WHERE f.pekerjaan_id = p.id) AS foto_count, \
         (SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_penerima x WHERE x.pekerjaan_id = p.id) AS penerima_count \
         FROM tbl_pekerjaan p{where_sql} ORDER BY p.id",
        select_list("p", PEKERJAAN_COLS)
    );
    if let Some((limit, offset)) = page {
        sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}"));
    }
    let mut q = sqlx::query(&sql);
    for b in binds {
        q = q.bind(b);
    }
    let rows = q.fetch_all(pool).await.map_err(internal)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let id: i64 = r.try_get("id").map_err(internal)?;
        let mut m = read(r, PEKERJAAN_COLS).map_err(internal)?;
        m.insert(
            "foto_count".into(),
            json!(r.try_get::<i64, _>("foto_count").map_err(internal)?),
        );
        m.insert(
            "penerima_count".into(),
            json!(r.try_get::<i64, _>("penerima_count").map_err(internal)?),
        );
        out.push((id, m));
    }
    Ok(out)
}

async fn count(pool: &MySqlPool, where_sql: &str, binds: &[String]) -> Result<u64, ApiError> {
    let sql = format!("SELECT CAST(COUNT(*) AS SIGNED) FROM tbl_pekerjaan p{where_sql}");
    let mut q = sqlx::query_scalar::<_, i64>(&sql);
    for b in binds {
        q = q.bind(b);
    }
    Ok(q.fetch_one(pool).await.map_err(internal)? as u64)
}

/// Satu halaman paket dengan relasi `documentRegisterEagerLoads()`, dimuat
/// batch per halaman: kontrak pivot, penyedia, registers (+ tipe dokumen
/// master dimuat sekali jadi map), kegiatan, berita acara, output, dan
/// berkas masing-masing satu query `IN (...)` per chunk 1000 id, bukan per
/// paket/kontrak/register. Urutan kunci dan urutan relasi sama seperti
/// pemuatan per paket sebelumnya.
async fn items(
    pool: &MySqlPool,
    rows: Vec<(i64, Map<String, Value>)>,
) -> Result<Vec<Value>, ApiError> {
    let pekerjaan_ids: Vec<i64> = rows.iter().map(|(id, _)| *id).collect();

    // Kontrak lewat pivot per pekerjaan, urut id kontrak di dalam kelompok.
    #[derive(Clone)]
    struct KontrakEntry {
        kontrak_id: i64,
        penyedia_id: Option<i64>,
        attrs: Map<String, Value>,
    }
    let mut kontrak_map: HashMap<i64, Vec<KontrakEntry>> = HashMap::new();
    for chunk in pekerjaan_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {}, CAST(kp.pekerjaan_id AS SIGNED) AS pivot_pekerjaan_id, \
             CAST(kp.kontrak_id AS SIGNED) AS pivot_kontrak_id, kp.created_at AS pivot_created_at, \
             kp.updated_at AS pivot_updated_at \
             FROM kontrak_pekerjaan kp INNER JOIN tbl_kontrak k ON k.id = kp.kontrak_id \
             WHERE kp.pekerjaan_id IN ({}) ORDER BY kp.pekerjaan_id, k.id",
            select_list("k", KONTRAK_COLS),
            placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let mut m = read(r, KONTRAK_COLS).map_err(internal)?;
            let pekerjaan_id: i64 = r.try_get("pivot_pekerjaan_id").map_err(internal)?;
            m.insert(
                "pivot".into(),
                json!({
                    "pekerjaan_id": pekerjaan_id,
                    "kontrak_id": r.try_get::<i64, _>("pivot_kontrak_id").map_err(internal)?,
                    "created_at": carbon_json(r.try_get("pivot_created_at").map_err(internal)?),
                    "updated_at": carbon_json(r.try_get("pivot_updated_at").map_err(internal)?),
                }),
            );
            let kontrak_id = m.get("id").and_then(Value::as_i64).unwrap_or_default();
            let penyedia_id = m.get("id_penyedia").and_then(Value::as_i64);
            kontrak_map.entry(pekerjaan_id).or_default().push(KontrakEntry {
                kontrak_id,
                penyedia_id,
                attrs: m,
            });
        }
    }

    // Penyedia semua kontrak di halaman.
    let mut penyedia_ids: Vec<i64> = kontrak_map
        .values()
        .flat_map(|list| list.iter().filter_map(|e| e.penyedia_id))
        .collect();
    penyedia_ids.sort_unstable();
    penyedia_ids.dedup();
    let mut penyedia_map: HashMap<i64, Value> = HashMap::new();
    for chunk in penyedia_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {} FROM tbl_penyedia WHERE id IN ({})",
            select_list("", PENYEDIA_COLS),
            placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let m = read(r, PENYEDIA_COLS).map_err(internal)?;
            if let Some(id) = m.get("id").and_then(Value::as_i64) {
                penyedia_map.insert(id, Value::Object(m));
            }
        }
    }

    // Registers semua kontrak di halaman, urut id register per kontrak.
    let mut kontrak_ids: Vec<i64> = kontrak_map
        .values()
        .flat_map(|list| list.iter().map(|e| e.kontrak_id))
        .collect();
    kontrak_ids.sort_unstable();
    kontrak_ids.dedup();
    let mut registers_map: HashMap<i64, Vec<Map<String, Value>>> = HashMap::new();
    for chunk in kontrak_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {} FROM tbl_document_registers r WHERE r.kontrak_id IN ({}) \
             ORDER BY r.kontrak_id, r.id",
            select_list("r", REGISTER_COLS),
            placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let m = read(r, REGISTER_COLS).map_err(internal)?;
            let kontrak_id = m.get("kontrak_id").and_then(Value::as_i64).unwrap_or_default();
            registers_map.entry(kontrak_id).or_default().push(m);
        }
    }
    // Tipe dokumen master kecil: dimuat sekali jadi map, bukan per register.
    if !registers_map.is_empty() {
        let type_rows = sqlx::query(
            "SELECT CAST(id AS SIGNED) AS id, name, code, format_template, created_at, updated_at \
             FROM tbl_document_types",
        )
        .fetch_all(pool)
        .await
        .map_err(internal)?;
        let mut type_map: HashMap<i64, Value> = HashMap::with_capacity(type_rows.len());
        for r in &type_rows {
            let t = DocumentTypeRow {
                id: r.try_get::<i64, _>("id").map_err(internal)? as u64,
                name: r.try_get("name").map_err(internal)?,
                code: r.try_get("code").map_err(internal)?,
                format_template: r.try_get("format_template").map_err(internal)?,
                created_at: r.try_get("created_at").map_err(internal)?,
                updated_at: r.try_get("updated_at").map_err(internal)?,
            };
            type_map.insert(t.id as i64, document_type_json(&t));
        }
        for list in registers_map.values_mut() {
            for m in list.iter_mut() {
                let ty = m
                    .get("type_id")
                    .and_then(Value::as_i64)
                    .and_then(|id| type_map.get(&id).cloned())
                    .unwrap_or(Value::Null);
                m.insert("type".into(), ty);
            }
        }
    }

    // Kegiatan semua paket di halaman.
    let kegiatan_ids: Vec<u64> = rows
        .iter()
        .filter_map(|(_, attrs)| attrs.get("kegiatan_id").and_then(Value::as_i64))
        .map(|id| id as u64)
        .collect();
    let kegiatan_map = kegiatan_write::attributes_many(pool, &kegiatan_ids).await?;

    // Berita acara (baris pertama per pekerjaan, seperti LIMIT 1 sebelumnya).
    let mut berita_map: HashMap<i64, Value> = HashMap::new();
    for chunk in pekerjaan_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {} FROM tbl_berita_acara WHERE pekerjaan_id IN ({}) ORDER BY pekerjaan_id",
            select_list("", BERITA_COLS),
            placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let m = read(r, BERITA_COLS).map_err(internal)?;
            if let Some(pid) = m.get("pekerjaan_id").and_then(Value::as_i64) {
                berita_map.entry(pid).or_insert(Value::Object(m));
            }
        }
    }

    // Output dan berkas per pekerjaan, urut id di dalam kelompok.
    let mut output_map: HashMap<i64, Vec<Value>> = HashMap::new();
    for chunk in pekerjaan_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {} FROM tbl_output WHERE pekerjaan_id IN ({}) ORDER BY pekerjaan_id, id",
            select_list("", OUTPUT_COLS),
            placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let m = read(r, OUTPUT_COLS).map_err(internal)?;
            if let Some(pid) = m.get("pekerjaan_id").and_then(Value::as_i64) {
                output_map.entry(pid).or_default().push(Value::Object(m));
            }
        }
    }
    let mut berkas_map: HashMap<i64, Vec<Value>> = HashMap::new();
    for chunk in pekerjaan_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT {} FROM tbl_berkas WHERE pekerjaan_id IN ({}) ORDER BY pekerjaan_id, id",
            select_list("", BERKAS_COLS),
            placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let m = read(r, BERKAS_COLS).map_err(internal)?;
            if let Some(pid) = m.get("pekerjaan_id").and_then(Value::as_i64) {
                berkas_map.entry(pid).or_default().push(Value::Object(m));
            }
        }
    }

    let mut out = Vec::with_capacity(rows.len());
    for (id, attrs) in rows {
        let kegiatan = attrs
            .get("kegiatan_id")
            .and_then(Value::as_i64)
            .and_then(|k| kegiatan_map.get(&(k as u64)).cloned())
            .map_or(Value::Null, Value::Object);
        let kontrak_list: Vec<Value> = kontrak_map
            .get(&id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|mut e| {
                e.attrs.insert(
                    "penyedia".into(),
                    e.penyedia_id
                        .and_then(|pid| penyedia_map.get(&pid).cloned())
                        .unwrap_or(Value::Null),
                );
                let registers: Vec<Value> = registers_map
                    .get(&e.kontrak_id)
                    .map(|list| list.iter().cloned().map(Value::Object).collect())
                    .unwrap_or_default();
                e.attrs.insert("registers".into(), Value::Array(registers));
                Value::Object(e.attrs)
            })
            .collect();
        let mut m = attrs;
        m.insert("kontrak".into(), Value::Array(kontrak_list));
        m.insert("kegiatan".into(), kegiatan);
        m.insert(
            "beritaAcara".into(),
            berita_map.get(&id).cloned().unwrap_or(Value::Null),
        );
        m.insert(
            "output".into(),
            Value::Array(output_map.get(&id).cloned().unwrap_or_default()),
        );
        m.insert(
            "berkas".into(),
            Value::Array(berkas_map.get(&id).cloned().unwrap_or_default()),
        );
        out.push(Value::Object(m));
    }
    Ok(out)
}

/// `kontrak[].id` dari satu paket, untuk konsolidasi.
fn kontrak_ids(item: &Value) -> Vec<i64> {
    item.get("kontrak")
        .and_then(Value::as_array)
        .map(|ks| {
            ks.iter()
                .filter_map(|k| k.get("id").and_then(Value::as_i64))
                .collect()
        })
        .unwrap_or_default()
}

pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let pool = &state.pool;
    let roles = auth::login::roles_of(pool, user.user_id)
        .await
        .map_err(internal)?;
    let scope = access::restriction(user.user_id, &roles, "p");

    // Urutan: has('kontrak'), filter request, lalu scopeByUserRole (sama dengan Laravel).
    let (filter_sql, mut binds) = filters(&query);
    let where_sql = format!(" WHERE {HAS_KONTRAK}{filter_sql}{}", scope.sql);
    binds.extend(scope.binds.iter().map(u64::to_string));

    let summary = summary(pool, &where_sql, &binds).await?;
    let per = query
        .get("per_page")
        .map_or(PER_PAGE_DEFAULT, |v| php_int(v));

    if per == -1 {
        let rows = fetch_rows(
            pool,
            &where_sql,
            &binds,
            Some((crate::pagination::MAX_ALL_ROWS, 0)),
        )
        .await?;
        let total = rows.len();
        let data = items(pool, rows).await?;
        return Ok(Json(json!({
            "data": data,
            "meta": { "total": total, "summary": summary },
        }))
        .into_response());
    }

    // `paginate($perPage)`: nilai falsy (0) memakai `Model::$perPage`. Laravel tidak gagal di sini.
    let per_page: i64 = if per == 0 {
        PER_PAGE_MODEL
    } else if per > 0 {
        per.min(crate::pagination::MAX_PER_PAGE as i64)
    } else {
        per
    };
    let page: i64 = query
        .get("page")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(1);
    let total = count(pool, &where_sql, &binds).await?;

    // `forPage()` memakai `limit()` yang mengabaikan nilai negatif, dan `offset()` yang dibatasi 0.
    // Akibatnya per_page negatif (selain -1) mengembalikan semua baris dari offset 0.
    let page_rows = if per_page > 0 {
        let offset = (page - 1).saturating_mul(per_page);
        fetch_rows(
            pool,
            &where_sql,
            &binds,
            Some((per_page as u64, offset as u64)),
        )
        .await?
    } else {
        fetch_rows(
            pool,
            &where_sql,
            &binds,
            Some((crate::pagination::MAX_ALL_ROWS, 0)),
        )
        .await?
    };
    let page_ids: Vec<i64> = page_rows.iter().map(|(id, _)| *id).collect();
    let mut items = self::items(pool, page_rows).await?;
    let page_count = items.len() as i64;

    // Konsolidasi: paket lain yang berbagi kontrak dengan halaman ini ikut ditambahkan di akhir,
    // hanya untuk admin dan super-admin. Filter request tidak dipakai, seperti Laravel.
    let is_admin = roles.iter().any(|(_, n)| matches!(n.as_str(), "admin" | "super-admin"));
    let shared_kontrak: BTreeSet<i64> = items.iter().flat_map(kontrak_ids).collect();
    if is_admin && !shared_kontrak.is_empty() {
        let mut extra_sql = format!(
            " WHERE {HAS_KONTRAK} AND p.id IN (SELECT kp.pekerjaan_id FROM kontrak_pekerjaan kp \
             WHERE kp.kontrak_id IN ({}))",
            placeholders(shared_kontrak.len())
        );
        let mut extra_binds: Vec<String> = shared_kontrak.iter().map(i64::to_string).collect();
        if !page_ids.is_empty() {
            extra_sql.push_str(&format!(
                " AND p.id NOT IN ({})",
                placeholders(page_ids.len())
            ));
            extra_binds.extend(page_ids.iter().map(i64::to_string));
        }
        extra_sql.push_str(&scope.sql);
        extra_binds.extend(scope.binds.iter().map(u64::to_string));
        let extra_rows = fetch_rows(pool, &extra_sql, &extra_binds, None).await?;
        items.extend(self::items(pool, extra_rows).await?);
    }

    // `LengthAwarePaginator`: last_page = max(ceil(total / perPage), 1). Dengan perPage negatif hasilnya 1.
    let last_page = if per_page > 0 {
        total.div_ceil(per_page as u64).max(1)
    } else {
        1
    };
    // `firstItem()` / `lastItem()`: dari `(page - 1) * perPage + 1`, bisa negatif bila perPage negatif.
    let (from, to) = if page_count > 0 {
        let first = (page - 1).saturating_mul(per_page).saturating_add(1);
        (json!(first), json!(first + page_count - 1))
    } else {
        (Value::Null, Value::Null)
    };

    Ok(Json(json!({
        "success": true,
        "data": items,
        "meta": {
            "current_page": page,
            "last_page": last_page,
            "per_page": per_page,
            "total": total,
            "from": from,
            "to": to,
            "summary": summary,
        },
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn php_filled_treats_whitespace_as_blank() {
        assert!(!filled(""));
        assert!(!filled("   \t"));
        assert!(filled("0"));
        assert!(filled(" a "));
    }

    #[test]
    fn php_empty_matches_php_rules() {
        assert!(php_empty(&json!("0")));
        assert!(php_empty(&json!("")));
        assert!(php_empty(&json!(0)));
        assert!(php_empty(&json!(false)));
        assert!(php_empty(&json!(null)));
        assert!(!php_empty(&json!("2099-01-01")));
        assert!(!php_empty(&json!("00")));
        assert!(!php_empty(&json!(true)));
    }

    fn php(s: &str) -> Value {
        serde_json::from_str::<PhpJson>(s)
            .expect("json valid")
            .into_value()
    }

    #[test]
    fn empty_json_object_decodes_to_php_empty_array() {
        assert_eq!(php("{}"), json!([]));
        assert_eq!(php(r#"{"a": {}}"#), json!({"a": []}));
    }

    #[test]
    fn numeric_keys_in_order_become_a_list() {
        assert_eq!(php(r#"{"0": "a", "1": "b"}"#), json!(["a", "b"]));
        assert_eq!(
            php(r#"{"0": {"1": "x", "0": "y"}}"#),
            json!([{"1": "x", "0": "y"}])
        );
    }

    #[test]
    fn numeric_keys_out_of_order_stay_an_object() {
        // PHP: [1 => 'b', 0 => 'a'] tidak berurutan, jadi json_encode menulis objek.
        assert!(php(r#"{"1": "b", "0": "a"}"#).is_object());
        assert!(php(r#"{"0": "a", "2": "c"}"#).is_object());
        assert!(php(r#"{"00": "a"}"#).is_object());
        assert!(php(r#"{"-0": "a"}"#).is_object());
        assert!(php(r#"{"1": "a"}"#).is_object());
    }

    #[test]
    fn duplicate_keys_keep_first_position_and_last_value() {
        assert_eq!(php(r#"{"0": "a", "1": "b", "0": "c"}"#), json!(["c", "b"]));
    }

    #[test]
    fn scalars_and_nulls_pass_through() {
        assert_eq!(php("null"), Value::Null);
        assert_eq!(
            php(r#"{"k": null, "n": 1.5, "b": true}"#),
            json!({"k": null, "n": 1.5, "b": true})
        );
        assert_eq!(json_column(Some("not json".into())), Value::Null);
        assert_eq!(json_column(None), Value::Null);
    }

    #[test]
    fn php_int_reads_leading_digits() {
        assert_eq!(php_int("-1"), -1);
        assert_eq!(php_int(" 12abc"), 12);
        assert_eq!(php_int("abc"), 0);
    }

    #[test]
    fn date_cast_is_utc_midnight_carbon() {
        let d = NaiveDate::from_ymd_opt(2026, 4, 23);
        assert_eq!(date_json(d), json!("2026-04-23T00:00:00.000000Z"));
        assert_eq!(date_json(None), Value::Null);
    }

    #[test]
    fn filters_follow_laravel_order_and_bind_count() {
        let mut q = HashMap::new();
        q.insert("tahun".to_string(), "2099".to_string());
        q.insert("search".to_string(), "uji".to_string());
        let (sql, binds) = filters(&q);
        assert_eq!(binds.len(), 1 + 8);
        assert_eq!(sql.matches('?').count(), binds.len());
        assert_eq!(binds[0], "2099");
        assert_eq!(binds[1], "%uji%");
    }

    #[test]
    fn blank_tahun_defaults_to_current_year_and_blank_search_is_ignored() {
        use chrono::Datelike;
        let mut q = HashMap::new();
        q.insert("tahun".to_string(), "  ".to_string());
        q.insert("search".to_string(), String::new());
        let (sql, binds) = filters(&q);
        assert_eq!(binds, vec![Utc::now().year().to_string()]);
        assert_eq!(sql.matches('?').count(), 1);
    }

    #[test]
    fn missing_tahun_adds_no_year_filter() {
        let (sql, binds) = filters(&HashMap::new());
        assert!(sql.is_empty());
        assert!(binds.is_empty());
    }
}
