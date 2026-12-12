//! Endpoint baca `/api/public/v1/*` untuk layanan lain (mis. arsgis), dilindungi kunci API `X-API-Key`
//! (lihat `public_key`). Bukan untuk pengguna: tidak ada peran, hanya scope per endpoint.
//!
//! - `GET /api/public/v1/spam-units` (scope `spam-units:read`): sama dengan `GET /api/spam-units`, ditambah
//!   field turunan existing SPM per unit agar arsgis bisa menampilkan data existing seperti portal:
//!   `anggaran_total` (jumlah `budgets[].nilai_kontrak`), `capaian_per_tahun[]` (gabungan
//!   `achievements` dan `budgets` per tahun), `tahun_dibangun` (dari `tahun_pembangunan`), dan
//!   `lokasi` (nama desa dan kecamatan). Aditif saja: field lama dan envelope tidak berubah.
//!   `tbl_unit_spam` tidak punya kolom status/lokasi detail, jadi keduanya tidak dikirim.
//! - `GET /api/public/v1/peripaan` (scope `peripaan:read`): daftar peta perpipaan per pekerjaan, ditambah
//!   `unit_spam_ids` (unit SPAM yang tertaut ke pekerjaannya). Nama pengunggah dibuang.
//!
//! - `GET /api/public/v1/pekerjaan` (scope `pekerjaan:read`): daftar pekerjaan ringkas (id, nama paket, kode
//!   rekening, kecamatan dan desa, status). Tanpa pagu, catatan, dan data pengawas.
//!
//! Berkas KMZ/KML diambil lewat `file_url` pada daftar (alamat `/storage/...` dengan nama UUID).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::Row;

use crate::{format::number_like_php, peripaan, public_key, spam_units, AppState};

/// Batas `per_page` untuk daftar publik, supaya satu permintaan tidak bisa menarik seluruh tabel.
const MAX_PER_PAGE: i64 = 200;
/// Batas bila `include=geojson` (geometri membuat tiap baris jauh lebih besar).
const MAX_PER_PAGE_GEOJSON: i64 = 50;

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// `per_page` yang aman: kosong menjadi `default`, nol, negatif (termasuk `-1` = semua), dan terlalu besar dijepit.
fn clamp_per_page(raw: Option<&str>, default: i64, max: i64) -> i64 {
    match raw.and_then(|v| v.trim().parse::<i64>().ok()) {
        None => default.min(max),
        Some(n) if n <= 0 || n > max => max,
        Some(n) => n,
    }
}

/// `GET /api/public/v1/spam-units`.
pub async fn spam_units_index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(mut query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    public_key::authenticate(&state.pool, &headers, "spam-units:read").await?;
    let per = clamp_per_page(query.get("per_page").map(String::as_str), 15, MAX_PER_PAGE);
    query.insert("per_page".into(), per.to_string());
    let mut body = spam_units::index_data(&state, &query).await?;
    enrich_spam_units(&mut body);
    Ok(Json(body).into_response())
}

/// Angka dari nilai JSON (angka atau string angka), selain itu 0.
fn num(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Bilangan bulat dari nilai JSON (angka atau string angka), selain itu 0.
fn int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Teks tak-kosong dari nilai JSON (string di-trim, angka ditulis apa adanya).
fn text(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// Capaian dan anggaran satu tahun, hasil gabungan `achievements` dan `budgets`.
#[derive(Default)]
struct CapaianTahun {
    sr: i64,
    kk: i64,
    jiwa: i64,
    bjp: i64,
    bjp_jiwa: i64,
    anggaran: f64,
    sumber: BTreeSet<String>,
    sumber_dana: BTreeSet<String>,
}

/// Menambahkan field turunan existing SPM pada tiap baris `data` daftar unit SPAM.
///
/// Sumbernya hanya field yang sudah ada di respons yang sama, tanpa query tambahan:
/// `anggaran_total` dari `budgets[].nilai_kontrak` (`tbl_spam_budgets`),
/// `capaian_per_tahun` dari `achievements` (`tbl_spam_achievements`: `jumlah_sr/kk/jiwa`,
/// `jumlah_bjp_kk` sebagai `bjp`, `jumlah_bjp_jiwa`, `sumber`) digabung anggaran per tahun
/// (`budgets[].tahun`/`sumber_dana`), `tahun_dibangun` dari `tahun_pembangunan`
/// (`tbl_unit_spam`), dan `lokasi` dari `desa.n_desa` + `desa.kecamatan.n_kec`.
/// `catatan` capaian tidak ikut disalin ke field baru.
fn enrich_spam_units(body: &mut Value) {
    let Some(items) = body.get_mut("data").and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        let Some(obj) = item.as_object_mut() else { continue };

        let mut per_tahun: BTreeMap<String, CapaianTahun> = BTreeMap::new();
        if let Some(rows) = obj.get("achievements").and_then(Value::as_array) {
            for row in rows {
                let Some(tahun) = text(row.get("tahun")) else { continue };
                let c = per_tahun.entry(tahun).or_default();
                c.sr += int(row.get("jumlah_sr"));
                c.kk += int(row.get("jumlah_kk"));
                c.jiwa += int(row.get("jumlah_jiwa"));
                c.bjp += int(row.get("jumlah_bjp_kk"));
                c.bjp_jiwa += int(row.get("jumlah_bjp_jiwa"));
                if let Some(s) = text(row.get("sumber")) {
                    c.sumber.insert(s);
                }
            }
        }
        let mut anggaran_total = 0.0;
        if let Some(rows) = obj.get("budgets").and_then(Value::as_array) {
            for row in rows {
                let nilai = num(row.get("nilai_kontrak"));
                anggaran_total += nilai;
                let Some(tahun) = text(row.get("tahun")) else { continue };
                let c = per_tahun.entry(tahun).or_default();
                c.anggaran += nilai;
                if let Some(s) = text(row.get("sumber_dana")) {
                    c.sumber_dana.insert(s);
                }
            }
        }
        let capaian_per_tahun: Vec<Value> = per_tahun
            .into_iter()
            .map(|(tahun, c)| {
                json!({
                    "tahun": tahun,
                    "sr": c.sr,
                    "kk": c.kk,
                    "jiwa": c.jiwa,
                    "bjp": c.bjp,
                    "bjp_jiwa": c.bjp_jiwa,
                    "anggaran": number_like_php(c.anggaran),
                    "sumber": c.sumber.into_iter().collect::<Vec<_>>(),
                    "sumber_dana": c.sumber_dana.into_iter().collect::<Vec<_>>(),
                })
            })
            .collect();

        let tahun_dibangun = text(obj.get("tahun_pembangunan"));
        let desa = obj.get("desa");
        let nama_desa = text(desa.and_then(|d| d.get("n_desa")));
        let nama_kecamatan =
            text(desa.and_then(|d| d.get("kecamatan")).and_then(|k| k.get("n_kec")));
        let lokasi = match (nama_desa, nama_kecamatan) {
            (Some(d), Some(k)) => Some(format!("{d}, {k}")),
            (Some(d), None) => Some(d),
            (None, Some(k)) => Some(k),
            (None, None) => None,
        };

        obj.insert("anggaran_total".into(), number_like_php(anggaran_total));
        obj.insert("capaian_per_tahun".into(), json!(capaian_per_tahun));
        obj.insert("tahun_dibangun".into(), json!(tahun_dibangun));
        obj.insert("lokasi".into(), json!(lokasi));
    }
}

/// `GET /api/public/v1/peripaan?pekerjaan_id=&per_page=&include=geojson`.
pub async fn peripaan_index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(mut query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    public_key::authenticate(&state.pool, &headers, "peripaan:read").await?;
    let max = if query.get("include").is_some_and(|v| v == "geojson") {
        MAX_PER_PAGE_GEOJSON
    } else {
        MAX_PER_PAGE
    };
    let per = clamp_per_page(query.get("per_page").map(String::as_str), 50, max);
    query.insert("per_page".into(), per.to_string());

    let mut body = peripaan::index_data(&state, &query).await?;
    enrich(&state, &mut body).await?;
    Ok(Json(body).into_response())
}

/// `GET /api/public/v1/pekerjaan?status=&page=&per_page=`: daftar pekerjaan ringkas.
pub async fn pekerjaan_index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    public_key::authenticate(&state.pool, &headers, "pekerjaan:read").await?;
    let per = clamp_per_page(query.get("per_page").map(String::as_str), 50, MAX_PER_PAGE);
    let page = query
        .get("page")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|p| *p >= 1)
        .unwrap_or(1);
    let status = query
        .get("status")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let (total,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM tbl_pekerjaan WHERE (? IS NULL OR status = ?)",
    )
    .bind(status.as_deref())
    .bind(status.as_deref())
    .fetch_one(&state.pool)
    .await
    .map_err(internal)?;

    let rows = sqlx::query(
        "SELECT CAST(id AS SIGNED) AS id, nama_paket, kode_rekening, \
         CAST(kecamatan_id AS SIGNED) AS kecamatan_id, CAST(desa_id AS SIGNED) AS desa_id, status \
         FROM tbl_pekerjaan WHERE (? IS NULL OR status = ?) ORDER BY id LIMIT ? OFFSET ?",
    )
    .bind(status.as_deref())
    .bind(status.as_deref())
    .bind(per)
    .bind((page - 1) * per)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;

    let mut data = Vec::with_capacity(rows.len());
    for r in &rows {
        data.push(json!({
            "id": r.try_get::<i64, _>("id").map_err(internal)?,
            "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(internal)?,
            "kode_rekening": r.try_get::<Option<String>, _>("kode_rekening").map_err(internal)?,
            "kecamatan_id": r.try_get::<Option<i64>, _>("kecamatan_id").map_err(internal)?,
            "desa_id": r.try_get::<Option<i64>, _>("desa_id").map_err(internal)?,
            "status": r.try_get::<Option<String>, _>("status").map_err(internal)?,
        }));
    }
    let last_page = (total.max(1) + per - 1) / per;
    Ok(Json(json!({
        "data": data,
        "meta": { "page": page, "per_page": per, "total": total, "last_page": last_page },
    }))
    .into_response())
}

/// Membuang bidang pengunggah dan menambahkan `unit_spam_ids` pada tiap baris `data`.
async fn enrich(state: &AppState, body: &mut Value) -> Result<(), ApiError> {
    let Some(items) = body.get_mut("data").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    let ids: Vec<i64> = items
        .iter()
        .filter_map(|i| i.get("pekerjaan_id").and_then(Value::as_i64))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mut links: HashMap<i64, BTreeSet<i64>> = HashMap::new();
    if !ids.is_empty() {
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!(
            "SELECT CAST(pekerjaan_id AS SIGNED) AS pekerjaan_id, CAST(unit_spam_id AS SIGNED) AS unit_spam_id \
             FROM tbl_unit_spam_pekerjaan WHERE pekerjaan_id IN ({placeholders})"
        );
        let mut q = sqlx::query(&sql);
        for id in &ids {
            q = q.bind(*id);
        }
        for row in q.fetch_all(&state.pool).await.map_err(internal)? {
            let p: i64 = row.try_get("pekerjaan_id").map_err(internal)?;
            let u: i64 = row.try_get("unit_spam_id").map_err(internal)?;
            links.entry(p).or_default().insert(u);
        }
    }

    for item in items {
        let Some(obj) = item.as_object_mut() else { continue };
        obj.remove("uploader");
        obj.remove("uploaded_by");
        let linked: Vec<i64> = obj
            .get("pekerjaan_id")
            .and_then(Value::as_i64)
            .and_then(|p| links.get(&p))
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        obj.insert("unit_spam_ids".into(), json!(linked));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_page_is_always_bounded() {
        assert_eq!(clamp_per_page(None, 50, 200), 50);
        assert_eq!(clamp_per_page(Some("10"), 50, 200), 10);
        assert_eq!(clamp_per_page(Some("200"), 50, 200), 200);
        assert_eq!(clamp_per_page(Some("201"), 50, 200), 200);
        assert_eq!(clamp_per_page(Some("99999"), 50, 200), 200);
        // -1 berarti "semua" pada rute internal; di sini dijepit.
        assert_eq!(clamp_per_page(Some("-1"), 50, 200), 200);
        assert_eq!(clamp_per_page(Some("0"), 50, 200), 200);
        assert_eq!(clamp_per_page(Some("abc"), 50, 200), 50);
        assert_eq!(clamp_per_page(Some(" 25 "), 50, 200), 25);
        assert_eq!(clamp_per_page(None, 500, 200), 200);
    }

    #[test]
    fn spam_units_existing_fields_are_additive() {
        let mut body = json!({
            "success": true,
            "data": [{
                "id": 7,
                "name": "SPAM Desa Contoh",
                "tahun_pembangunan": "2019",
                "desa": { "n_desa": "Contoh", "kecamatan": { "n_kec": "Uji" } },
                "achievements": [
                    { "tahun": "2024", "sumber": "integrasi", "jumlah_sr": 10, "jumlah_kk": 12,
                      "jumlah_jiwa": 40, "jumlah_bjp_kk": 3, "jumlah_bjp_jiwa": 9, "catatan": "internal" },
                    { "tahun": "2024", "sumber": "manual", "jumlah_sr": 2, "jumlah_kk": 2,
                      "jumlah_jiwa": 5, "jumlah_bjp_kk": 1, "jumlah_bjp_jiwa": 4 },
                    { "tahun": "2019", "sumber": "manual", "jumlah_sr": 50, "jumlah_kk": 50,
                      "jumlah_jiwa": 150, "jumlah_bjp_kk": 0, "jumlah_bjp_jiwa": 0 }
                ],
                "budgets": [
                    { "tahun": "2024", "nilai_kontrak": 300_000_000, "sumber_dana": "DAK" },
                    { "tahun": "2019", "nilai_kontrak": 900_000_000.0, "sumber_dana": "APBD" },
                    { "tahun": "2024", "nilai_kontrak": 50_000_000, "sumber_dana": "APBD" }
                ]
            }],
            "meta": { "total": 1 }
        });
        enrich_spam_units(&mut body);

        // Envelope dan field lama tidak berubah.
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["meta"]["total"], json!(1));
        let unit = &body["data"][0];
        assert_eq!(unit["name"], json!("SPAM Desa Contoh"));
        assert_eq!(unit["tahun_pembangunan"], json!("2019"));

        assert_eq!(unit["anggaran_total"], json!(1_250_000_000));
        assert_eq!(unit["tahun_dibangun"], json!("2019"));
        assert_eq!(unit["lokasi"], json!("Contoh, Uji"));
        assert_eq!(
            unit["capaian_per_tahun"],
            json!([
                { "tahun": "2019", "sr": 50, "kk": 50, "jiwa": 150, "bjp": 0, "bjp_jiwa": 0,
                  "anggaran": 900_000_000, "sumber": ["manual"], "sumber_dana": ["APBD"] },
                { "tahun": "2024", "sr": 12, "kk": 14, "jiwa": 45, "bjp": 4, "bjp_jiwa": 13,
                  "anggaran": 350_000_000, "sumber": ["integrasi", "manual"],
                  "sumber_dana": ["APBD", "DAK"] }
            ])
        );
        // Catatan internal capaian tidak disalin ke field baru.
        assert!(!unit["capaian_per_tahun"].to_string().contains("internal"));
    }

    #[test]
    fn spam_units_existing_fields_handle_missing_relations() {
        let mut body = json!({
            "data": [{ "id": 1, "tahun_pembangunan": "", "desa": null }]
        });
        enrich_spam_units(&mut body);
        let unit = &body["data"][0];
        assert_eq!(unit["anggaran_total"], json!(0));
        assert_eq!(unit["capaian_per_tahun"], json!([]));
        assert_eq!(unit["tahun_dibangun"], Value::Null);
        assert_eq!(unit["lokasi"], Value::Null);

        // Bentuk tak terduga dibiarkan apa adanya, tanpa panik.
        let mut odd = json!({ "data": "bukan array" });
        enrich_spam_units(&mut odd);
        assert_eq!(odd, json!({ "data": "bukan array" }));
    }
}
