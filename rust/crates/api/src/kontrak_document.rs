//! Dokumen kontrak: SPK (`GET /api/kontrak/{id}/export`), cover, ZIP cover per tahun, konteks BAP, dan BAP.
//! Port `DocumentExportService`, `KontrakBapContextService`, dan metode `KontrakController` yang memakainya.
//!
//! Catatan: di Laravel, `GET kontrak/{id}/export` didaftarkan sebelum `apiResource`, sehingga metode
//! `export` (dengan `format` dan fallback ID pekerjaan) yang berjalan. `exportDoc` tidak pernah terpanggil
//! dan tidak dipindah terpisah.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{Cursor, Write},
    path::PathBuf,
};

use axum::{
    body::Bytes,
    extract::{Path, Query, RawQuery, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate, Utc};
use regex::Regex;
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

use crate::{
    berkas, bmd_data,
    disclaimer::dengan_footer_cetak,
    docx_template, kontrak,
    kontrak::{KontrakRow, SELECT_ADDENDUM},
    kontrak_document_data::{
        self as data, DocCtx, DocSettings, KegiatanDoc, Overrides, PekerjaanDoc,
        PekerjaanKontrakDoc, PenyediaDoc, RawDocSettings, RegisterDoc,
    },
    kontrak_register_gap, mailer, media, onlyoffice, penomoran, require_auth, ringkasan_overrides,
    suket_data, xlsx_template, AppState,
};

const APP_SETTING_MODEL: &str = "App\\Models\\AppSetting";
const TEMPLATE_COLLECTION: &str = "app-settings";
const DOCX_MIME: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const KONTRAK_MODEL: &str = "App\\Models\\Kontrak";
const RINGKASAN_PREVIEW_COLLECTION: &str = "kontrak/ringkasan-preview";
const SPK_KEY: &str = "kontrak_template_spk";
const BAP_KEY: &str = "kontrak_template_bap";
const COVER_AM_KEY: &str = "kontrak_template_cover_am";
const COVER_SAN_KEY: &str = "kontrak_template_cover_san";
pub(crate) const NPHD_KEY: &str = "kontrak_template_nphd";
pub(crate) const RINGKASAN_KEY: &str = "kontrak_template_ringkasan";
pub(crate) const BMD_KEY: &str = "kontrak_template_bmd";
pub(crate) const SUKET_KEY: &str = "kontrak_template_suket_desa";
pub(crate) const ADDENDUM_PAKET_KEY: &str = "kontrak_template_addendum_paket";
const STATUS_DISETUJUI: &str = "disetujui";

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Nama berkas template default (`KontrakTemplateService::TEMPLATES`).
fn template_default(key: &str) -> Option<&'static str> {
    match key {
        SPK_KEY => Some("SPK_Template.docx"),
        BAP_KEY => Some("bap_template.docx"),
        COVER_AM_KEY => Some("cover_kontrak_am.docx"),
        COVER_SAN_KEY => Some("cover_kontrak_san.docx"),
        NPHD_KEY => Some("nphd_template.docx"),
        RINGKASAN_KEY => Some("ringkasan_kontrak_template.xlsx"),
        BMD_KEY => Some("surat_pernyataan_bmd_template.docx"),
        SUKET_KEY => Some("suket_desa_template.docx"),
        ADDENDUM_PAKET_KEY => Some("addendum_paket_template.xlsx"),
        _ => None,
    }
}

/// Direktori template default. Dapat diganti dengan `KONTRAK_TEMPLATE_DIR`.
pub(crate) fn template_dir() -> PathBuf {
    std::env::var_os("KONTRAK_TEMPLATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../storage/app/templates"
            ))
        })
}

pub(crate) fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn timestamp() -> String {
    Utc::now().format("%Y%m%d%H%M%S").to_string()
}

/// `Str::slug`: huruf dan angka ASCII dalam huruf kecil, selain itu dipisah `-`.
pub(crate) fn slug(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

fn query_pairs(raw: Option<String>) -> Vec<(String, String)> {
    let Ok(url) = reqwest::Url::parse(&format!("http://localhost/?{}", raw.unwrap_or_default()))
    else {
        return Vec::new();
    };
    url.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn str_col(row: &sqlx::mysql::MySqlRow, name: &str) -> Result<Option<String>, ApiError> {
    row.try_get::<Option<String>, _>(name).map_err(internal)
}

// ---------------------------------------------------------------------------
// Konteks dari database
// ---------------------------------------------------------------------------

async fn load_pekerjaan(
    pool: &MySqlPool,
    id: i64,
) -> Result<Option<(PekerjaanDoc, Option<i64>)>, ApiError> {
    let Some(row) = sqlx::query(
        "SELECT CAST(p.id AS SIGNED) AS id, CAST(p.nama_paket AS CHAR) AS nama_paket, \
         CAST(p.pagu AS DOUBLE) AS pagu, CAST(p.kode_rekening AS CHAR) AS kode_rekening, \
         CAST(p.kegiatan_id AS SIGNED) AS kegiatan_id, CAST(k.n_kec AS CHAR) AS nama_kecamatan, \
         CAST(d.n_desa AS CHAR) AS nama_desa \
         FROM tbl_pekerjaan p \
         LEFT JOIN tbl_kecamatan k ON k.id = p.kecamatan_id \
         LEFT JOIN tbl_desa d ON d.id = p.desa_id \
         WHERE p.id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    else {
        return Ok(None);
    };
    let doc = PekerjaanDoc {
        id: row.try_get("id").map_err(internal)?,
        nama_paket: str_col(&row, "nama_paket")?,
        pagu: row.try_get("pagu").map_err(internal)?,
        kode_rekening: str_col(&row, "kode_rekening")?,
        nama_kecamatan: str_col(&row, "nama_kecamatan")?,
        nama_desa: str_col(&row, "nama_desa")?,
    };
    let kegiatan_id: Option<i64> = row.try_get("kegiatan_id").map_err(internal)?;
    Ok(Some((doc, kegiatan_id)))
}

async fn load_kegiatan(pool: &MySqlPool, id: i64) -> Result<Option<KegiatanDoc>, ApiError> {
    let Some(row) = sqlx::query(
        "SELECT CAST(nama_program AS CHAR) AS nama_program, CAST(nama_kegiatan AS CHAR) AS nama_kegiatan, \
         CAST(nama_sub_kegiatan AS CHAR) AS nama_sub_kegiatan, CAST(kode_sub_giat AS CHAR) AS kode_sub_giat, \
         CAST(sub_bidang AS CHAR) AS sub_bidang, \
         CAST(tahun_anggaran AS SIGNED) AS tahun_anggaran, CAST(sumber_dana AS CHAR) AS sumber_dana, \
         CAST(nama_pptk AS CHAR) AS nama_pptk, CAST(nip_pptk AS CHAR) AS nip_pptk \
         FROM tbl_kegiatan WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    else {
        return Ok(None);
    };
    Ok(Some(KegiatanDoc {
        nama_program: str_col(&row, "nama_program")?,
        nama_kegiatan: str_col(&row, "nama_kegiatan")?,
        nama_sub_kegiatan: str_col(&row, "nama_sub_kegiatan")?,
        kode_sub_giat: str_col(&row, "kode_sub_giat")?,
        sub_bidang: str_col(&row, "sub_bidang")?,
        tahun_anggaran: row.try_get("tahun_anggaran").map_err(internal)?,
        sumber_dana: str_col(&row, "sumber_dana")?,
        nama_pptk: str_col(&row, "nama_pptk")?,
        nip_pptk: str_col(&row, "nip_pptk")?,
    }))
}

pub(crate) async fn load_penyedia(pool: &MySqlPool, id: i64) -> Result<Option<PenyediaDoc>, ApiError> {
    let Some(row) = sqlx::query(
        "SELECT CAST(nama AS CHAR) AS nama, CAST(direktur AS CHAR) AS direktur, \
         CAST(alamat AS CHAR) AS alamat, CAST(bank AS CHAR) AS bank, CAST(norek AS CHAR) AS norek, \
         CAST(npwp AS CHAR) AS npwp, CAST(no_akta AS CHAR) AS no_akta, CAST(notaris AS CHAR) AS notaris, \
         CAST(tanggal_akta AS DATE) AS tanggal_akta FROM tbl_penyedia WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?
    else {
        return Ok(None);
    };
    Ok(Some(PenyediaDoc {
        nama: str_col(&row, "nama")?,
        direktur: str_col(&row, "direktur")?,
        alamat: str_col(&row, "alamat")?,
        bank: str_col(&row, "bank")?,
        norek: str_col(&row, "norek")?,
        npwp: str_col(&row, "npwp")?,
        no_akta: str_col(&row, "no_akta")?,
        notaris: str_col(&row, "notaris")?,
        tanggal_akta: row.try_get("tanggal_akta").map_err(internal)?,
    }))
}

async fn load_registers(pool: &MySqlPool, kontrak_id: i64) -> Result<Vec<RegisterDoc>, ApiError> {
    let rows = sqlx::query(
        "SELECT CAST(r.id AS SIGNED) AS id, CAST(t.code AS CHAR) AS code, CAST(t.name AS CHAR) AS name, \
         CAST(r.nomor AS CHAR) AS nomor, CAST(r.tanggal AS DATE) AS tanggal, CAST(r.nilai AS DOUBLE) AS nilai \
         FROM tbl_document_registers r LEFT JOIN tbl_document_types t ON t.id = r.type_id \
         WHERE r.kontrak_id = ? ORDER BY r.id",
    )
    .bind(kontrak_id)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    rows.iter()
        .map(|r| -> Result<RegisterDoc, sqlx::Error> {
            Ok(RegisterDoc {
                id: r.try_get("id")?,
                code: r.try_get("code")?,
                name: r.try_get("name")?,
                nomor: r.try_get("nomor")?,
                tanggal: r.try_get("tanggal")?,
                nilai: r.try_get("nilai")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(internal)
}

/// Konteks lengkap satu kontrak, sama dengan relasi yang dimuat Laravel sebelum membangun dokumen.
pub(crate) async fn load_ctx(pool: &MySqlPool, kontrak: KontrakRow) -> Result<DocCtx, ApiError> {
    // `pekerjaans->first()`: pivot `kontrak_pekerjaan` diurutkan menurut id pekerjaan.
    let pekerjaan_id: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(pekerjaan_id AS SIGNED) FROM kontrak_pekerjaan WHERE kontrak_id = ? ORDER BY pekerjaan_id LIMIT 1",
    )
    .bind(kontrak.id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;

    let (pekerjaan, kegiatan) = match pekerjaan_id {
        Some(id) => match load_pekerjaan(pool, id).await? {
            Some((doc, kegiatan_id)) => {
                let kegiatan = match kegiatan_id {
                    Some(kid) => load_kegiatan(pool, kid).await?,
                    None => None,
                };
                (Some(doc), kegiatan)
            }
            None => (None, None),
        },
        None => (None, None),
    };

    let kontrak_sub_bidang = match kontrak.id_kegiatan {
        Some(kid) => sqlx::query_scalar::<_, Option<String>>(
            "SELECT CAST(sub_bidang AS CHAR) FROM tbl_kegiatan WHERE id = ?",
        )
        .bind(kid)
        .fetch_optional(pool)
        .await
        .map_err(internal)?
        .flatten(),
        None => None,
    };

    let penyedia = match kontrak.id_penyedia {
        Some(pid) => load_penyedia(pool, pid).await?,
        None => None,
    };

    let registers = load_registers(pool, kontrak.id).await?;

    let addendum_sql = format!("{SELECT_ADDENDUM} WHERE kontrak_id = ? ORDER BY addendum_ke, id");
    let addendums = sqlx::query(&addendum_sql)
        .bind(kontrak.id)
        .fetch_all(pool)
        .await
        .map_err(internal)?
        .iter()
        .map(kontrak::map_addendum)
        .collect::<Result<Vec<_>, _>>()
        .map_err(internal)?;

    // Seluruh pekerjaan kontrak (bukan hanya yang pertama) untuk daftar nama barang.
    let pekerjaan_kontrak = sqlx::query(
        "SELECT CAST(p.nama_paket AS CHAR) AS nama_paket, CAST(p.kode_rekening AS CHAR) AS kode_rekening \
         FROM kontrak_pekerjaan kp \
         JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
         WHERE kp.kontrak_id = ? ORDER BY kp.pekerjaan_id",
    )
    .bind(kontrak.id)
    .fetch_all(pool)
    .await
    .map_err(internal)?
    .iter()
    .map(|row| -> Result<PekerjaanKontrakDoc, ApiError> {
        Ok(PekerjaanKontrakDoc {
            nama_paket: str_col(row, "nama_paket")?,
            kode_rekening: str_col(row, "kode_rekening")?,
        })
    })
    .collect::<Result<Vec<_>, ApiError>>()?;

    Ok(DocCtx {
        kontrak,
        pekerjaan_kontrak,
        pekerjaan,
        kegiatan,
        kontrak_sub_bidang,
        penyedia,
        registers,
        addendums,
    })
}

/// `GetOrCreate` pengaturan dokumen: nilai `app_settings` lalu default SPSE dari environment.
pub(crate) async fn load_settings(pool: &MySqlPool) -> Result<DocSettings, ApiError> {
    let read =
        |key: &'static str| async move { mailer::setting(pool, key).await.map_err(internal) };
    let raw = RawDocSettings {
        nama_ppk: read("kontrak_nama_ppk").await?,
        nip_ppk: read("kontrak_nip_ppk").await?,
        nama_pptk: read("kontrak_nama_pptk").await?,
        nip_pptk: read("kontrak_nip_pptk").await?,
        skpd: read("kontrak_skpd").await?,
        nomor_dpa: read("kontrak_nomor_dpa").await?,
        tanggal_dpa: read("kontrak_tanggal_dpa").await?,
        masa_pemeliharaan_hari: read("kontrak_masa_pemeliharaan_hari").await?,
        cara_pembayaran: read("kontrak_cara_pembayaran").await?,
    };
    // Nama dan NIP PPK tidak punya nilai bawaan di kode. Sumbernya app_settings, lalu env yang sama
    // dengan push SPSE (`SPSE_PPK_*`), supaya dokumen dan data yang dikirim ke SPSE selalu cocok.
    let default_ppk = (env_or("SPSE_PPK_NAMA", ""), env_or("SPSE_PPK_NIP", ""));
    if default_ppk.0.is_empty() || default_ppk.1.is_empty() {
        tracing::warn!(
            "SPSE_PPK_NAMA/SPSE_PPK_NIP belum di-set dan pengaturan dokumen kontrak kosong"
        );
    }
    let default_cara = env_or("SPSE_CARA_PEMBAYARAN", "Sekaligus");
    Ok(DocSettings::from_raw(raw, default_ppk, &default_cara))
}

/// Template dari media `app-settings` bila diunggah, selain itu berkas default (`resolvePath`).
pub(crate) async fn resolve_template(pool: &MySqlPool, key: &str) -> Result<PathBuf, ApiError> {
    let default = template_default(key).ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Unknown kontrak template key: {key}"),
        )
    })?;
    let setting_id: Option<u64> = sqlx::query_scalar(
        "SELECT CAST(id AS UNSIGNED) FROM app_settings WHERE `key` = ? ORDER BY id LIMIT 1",
    )
    .bind(key)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    if let Some(id) = setting_id {
        if let Some(info) = media::first_media(pool, APP_SETTING_MODEL, id, TEMPLATE_COLLECTION)
            .await
            .map_err(internal)?
        {
            let path = media::media_dir(info.id).join(&info.file_name);
            if path.exists() {
                return Ok(path);
            }
        }
    }
    let path = template_dir().join(default);
    if !path.exists() {
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Template tidak ditemukan: {default}"),
        ));
    }
    Ok(path)
}

// ---------------------------------------------------------------------------
// Render dan respons
// ---------------------------------------------------------------------------

/// Mengisi template `key` dengan data kontrak. Mengembalikan isi `.docx` dan nama unduhannya.
async fn render_docx(
    pool: &MySqlPool,
    ctx: &DocCtx,
    key: &str,
    overrides: &Overrides,
) -> Result<(Vec<u8>, String), ApiError> {
    let settings = load_settings(pool).await?;
    let template = resolve_template(pool, key).await?;
    let template_bytes = tokio::fs::read(&template).await.map_err(internal)?;
    let values = data::build(ctx, &settings, overrides)
        .map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))?;
    let filled = docx_template::fill(&template_bytes, &values).map_err(internal)?;
    let nama_paket = ctx
        .pekerjaan
        .as_ref()
        .and_then(|p| p.nama_paket.as_deref())
        .unwrap_or("");
    let name = format!("Kontrak_{}_{}.docx", slug(nama_paket), timestamp());
    Ok((filled, name))
}

/// Pemilihan template cover dari sub bidang (`exportCover`).
fn cover_key(sub_bidang: &str) -> Result<&'static str, ApiError> {
    let lower = sub_bidang.to_lowercase();
    if lower.contains("air minum") {
        Ok(COVER_AM_KEY)
    } else if lower.contains("sanitasi") {
        Ok(COVER_SAN_KEY)
    } else {
        Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Template cover kontrak untuk sub bidang ini belum tersedia.",
        ))
    }
}

/// Daftar nama paket untuk cover kontrak konsolidasi: semua paket anggota
/// (urut id pekerjaan, sesuai urutan `pekerjaan_kontrak`) sebagai daftar
/// bernomor satu per baris. Nama kosong dilewati dan duplikat persis sesudah
/// trim tidak diulang. Kontrak satu pekerjaan mengembalikan `None` supaya
/// cover-nya persis seperti sebelumnya (nama paket tunggal tanpa nomor, dari
/// data bawaan); begitu pula bila tidak ada nama yang bisa disebut.
fn daftar_paket_cover<'a>(nama_paket: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    let semua: Vec<Option<&str>> = nama_paket.into_iter().collect();
    if semua.len() <= 1 {
        return None;
    }
    let mut unik: Vec<&str> = Vec::new();
    for nama in semua.into_iter().flatten() {
        let nama = nama.trim();
        if !nama.is_empty() && !unik.contains(&nama) {
            unik.push(nama);
        }
    }
    match unik.len() {
        0 => None,
        1 => Some(unik[0].to_string()),
        _ => Some(
            unik.iter()
                .enumerate()
                .map(|(i, nama)| format!("{}. {nama}", i + 1))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    }
}

/// Render cover satu kontrak sesuai sub bidang. Pada kontrak konsolidasi,
/// placeholder `{nama_paket}` (dan alias `{Pekerjaan}`) diisi daftar semua
/// paket anggota lewat override, supaya template bawaan maupun template yang
/// diunggah lewat pengaturan sama-sama menyebut semua paket tanpa placeholder
/// baru; baris baru pada daftar menjadi pemutus baris Word di
/// `docx_template::fill`. Dokumen non-cover tidak terpengaruh karena override
/// hanya dipasang di jalur ini. Kegiatan/sub kegiatan tetap dari pekerjaan
/// pertama, dan nama berkas unduhan tetap memakai paket pertama.
async fn render_cover_docx(pool: &MySqlPool, ctx: &DocCtx) -> Result<(Vec<u8>, String), ApiError> {
    let key = cover_key(&ctx.sub_bidang())?;
    let overrides = match daftar_paket_cover(
        ctx.pekerjaan_kontrak
            .iter()
            .map(|p| p.nama_paket.as_deref()),
    ) {
        Some(daftar) => Overrides::from_pairs(vec![
            ("nama_paket".to_string(), daftar.clone()),
            ("Pekerjaan".to_string(), daftar),
        ]),
        None => Overrides::default(),
    };
    render_docx(pool, ctx, key, &overrides).await
}

pub(crate) fn file_response(bytes: Vec<u8>, name: &str, content_type: &str) -> Response {
    let safe: String = name
        .chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n'))
        .collect();
    (
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{safe}\""),
            ),
        ],
        bytes,
    )
        .into_response()
}

fn parse_id(raw: &str) -> Result<i64, ApiError> {
    raw.parse().map_err(|_| ApiError::not_found())
}

async fn find_kontrak(pool: &MySqlPool, id: i64) -> Result<KontrakRow, ApiError> {
    kontrak::find_row(pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)
}

/// `Kontrak::whereHas('pekerjaans', whereKey(id))->latest()`: kontrak terbaru untuk satu pekerjaan.
pub(crate) async fn kontrak_of_pekerjaan(
    pool: &MySqlPool,
    pekerjaan_id: i64,
) -> Result<Option<KontrakRow>, ApiError> {
    let kontrak_id: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(kp.kontrak_id AS SIGNED) FROM kontrak_pekerjaan kp \
         JOIN tbl_kontrak k ON k.id = kp.kontrak_id \
         WHERE kp.pekerjaan_id = ? ORDER BY k.created_at DESC, k.id DESC LIMIT 1",
    )
    .bind(pekerjaan_id)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    match kontrak_id {
        Some(id) => kontrak::find_row(pool, id).await.map_err(internal),
        None => Ok(None),
    }
}

/// `GET /api/kontrak/{id}/export?format=docx|pdf`: SPK kontrak. Id pekerjaan dipakai bila bukan id kontrak.
pub async fn export(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let id = parse_id(&id)?;
    let kontrak = match kontrak::find_row(&state.pool, id).await.map_err(internal)? {
        Some(k) => k,
        None => kontrak_of_pekerjaan(&state.pool, id)
            .await?
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Kontrak not found"))?,
    };
    let format = query.get("format").map(String::as_str).unwrap_or("docx");
    let ctx = load_ctx(&state.pool, kontrak).await?;

    let exported = async {
        let (docx, name) = render_docx(&state.pool, &ctx, SPK_KEY, &Overrides::default()).await?;
        if format != "pdf" {
            return Ok::<_, ApiError>((docx, name, DOCX_MIME));
        }
        let pdf = onlyoffice::convert_docx_to_pdf(&state.app_url, &docx, &name)
            .await
            .ok_or_else(|| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Gagal konversi ke PDF: ONLYOFFICE tidak mengembalikan hasil.",
                )
            })?;
        let pdf_name = format!("{}.pdf", name.trim_end_matches(".docx"));
        Ok((pdf, pdf_name, "application/pdf"))
    }
    .await;

    match exported {
        Ok((bytes, name, mime)) => Ok(file_response(bytes, &name, mime)),
        Err(e) => Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Export failed: {}", e.message),
        )),
    }
}

/// Hasil generate cover satu kontrak beserta status simpan ke berkas pekerjaannya.
struct CoverKontrakHasil {
    nama: String,
    bytes: Vec<u8>,
    name: String,
    pekerjaan_total: usize,
    tersimpan: usize,
    simpan_error: Option<String>,
}

/// Render cover satu kontrak lalu simpan sebagai satu berkas `Cover Kontrak`
/// shared terikat kontrak, yang tampil di halaman kontrak dan tab Berkas tiap
/// pekerjaan anggota; generate ulang menimpa cover shared lama kontrak yang
/// sama dan membersihkan salinan cover lama per pekerjaan. Kegagalan render
/// dikembalikan sebagai error beserta nama paket/kode kontrak untuk laporan;
/// kegagalan simpan tidak menggagalkan render, melainkan dilaporkan lewat
/// `simpan_error`. Jumlah `tersimpan` adalah jumlah pekerjaan anggota yang
/// kini ter-cover oleh file shared itu (sukses = semua anggota, gagal simpan
/// = 0), bukan jumlah berkas yang ditulis. Dipakai bersama cover per kontrak
/// dan cover semua kontrak.
async fn generate_dan_simpan_cover(
    state: &AppState,
    headers: &HeaderMap,
    user_id: u64,
    kontrak: KontrakRow,
    pekerjaan_ids: &[i64],
) -> Result<CoverKontrakHasil, (String, ApiError)> {
    let kontrak_id = kontrak.id;
    let nama_cadangan = kontrak
        .kode_paket
        .clone()
        .unwrap_or_else(|| format!("kontrak_{kontrak_id}"));
    let ctx = load_ctx(&state.pool, kontrak)
        .await
        .map_err(|e| (nama_cadangan.clone(), e))?;
    let nama = ctx
        .pekerjaan
        .as_ref()
        .and_then(|p| p.nama_paket.clone())
        .unwrap_or(nama_cadangan);
    let (bytes, name) = render_cover_docx(&state.pool, &ctx)
        .await
        .map_err(|e| (nama.clone(), e))?;
    // Berkas shared hanya pelengkap untuk unduhan per kontrak. Bila folder
    // storage tidak bisa ditulis, cover tetap diunduh dan kegagalannya dicatat di log.
    // Simpan shared bersifat atomik, jadi statusnya tersimpan penuh (semua
    // anggota ter-cover) atau tidak sama sekali.
    let (tersimpan, simpan_error) = if pekerjaan_ids.is_empty() {
        (0, None)
    } else {
        let (tersimpan, error) = berkas::simpan_cover_kontrak(
            state,
            headers,
            user_id,
            kontrak_id,
            pekerjaan_ids,
            &name,
            bytes.clone(),
        )
        .await;
        if let Some(e) = &error {
            tracing::warn!(
                kontrak_id,
                tersimpan,
                error = %e.message,
                "cover kontrak tidak tersimpan sebagai berkas shared"
            );
        }
        (tersimpan, error.map(|e| e.message))
    };
    Ok(CoverKontrakHasil {
        nama,
        bytes,
        name,
        pekerjaan_total: pekerjaan_ids.len(),
        tersimpan,
        simpan_error,
    })
}

/// `POST /api/kontrak/{id}/cover`: buat cover sesuai sub bidang, lalu simpan sebagai satu berkas
/// `Cover Kontrak` shared terikat kontrak. Respons berupa berkas .docx untuk diunduh.
pub async fn store_cover(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let pekerjaan_ids = pekerjaan_ids_kontrak(&state.pool, kontrak.id).await?;
    let hasil = generate_dan_simpan_cover(&state, &headers, user.user_id, kontrak, &pekerjaan_ids)
        .await
        .map_err(|(_, e)| e)?;
    let mut response = file_response(hasil.bytes, &hasil.name, DOCX_MIME);
    for (nama, nilai) in cover_status_headers(hasil.tersimpan, hasil.simpan_error.is_some()) {
        response.headers_mut().insert(nama, nilai);
    }
    Ok(response)
}

/// Batas entri error yang dikembalikan ringkasan cover semua kontrak; sisanya dihitung
/// di `errors_dipotong` supaya respons tidak membengkak pada tahun anggaran besar.
const COVER_SEMUA_ERROR_MAKS: usize = 50;

/// Agregasi hasil generate cover semua kontrak untuk respons ringkasan.
#[derive(Default)]
struct RingkasanCoverSemua {
    total_kontrak: usize,
    berhasil: usize,
    sebagian: usize,
    gagal: usize,
    dilewati_tanpa_pekerjaan: usize,
    total_pekerjaan_tersimpan: usize,
    errors: Vec<Value>,
    errors_total: usize,
}

impl RingkasanCoverSemua {
    fn catat_error(&mut self, nama: &str, pesan: &str) {
        self.errors_total += 1;
        if self.errors.len() < COVER_SEMUA_ERROR_MAKS {
            self.errors.push(json!({ "nama": nama, "pesan": pesan }));
        }
    }

    fn catat_gagal(&mut self, nama: &str, pesan: &str) {
        self.gagal += 1;
        self.catat_error(nama, pesan);
    }

    fn catat_dilewati(&mut self) {
        self.dilewati_tanpa_pekerjaan += 1;
    }

    /// Klasifikasi satu kontrak yang cover-nya berhasil dirender: file shared
    /// tersimpan sehingga semua anggota ter-cover = berhasil; tidak tersimpan
    /// padahal ada pekerjaan = gagal. Cabang sebagian dipertahankan untuk
    /// kompatibilitas bentuk ringkasan, walau simpan shared yang atomik tidak
    /// lagi menghasilkan hasil sebagian.
    fn catat_hasil(&mut self, hasil: &CoverKontrakHasil) {
        self.total_pekerjaan_tersimpan += hasil.tersimpan;
        if hasil.simpan_error.is_none() && hasil.tersimpan == hasil.pekerjaan_total {
            self.berhasil += 1;
        } else if hasil.tersimpan > 0 {
            self.sebagian += 1;
            let pesan = hasil
                .simpan_error
                .as_deref()
                .unwrap_or("Cover hanya tampil di sebagian pekerjaan kontrak.");
            self.catat_error(&hasil.nama, pesan);
        } else {
            let pesan = hasil
                .simpan_error
                .as_deref()
                .unwrap_or("Cover tidak tersimpan sebagai berkas shared kontrak.");
            self.catat_gagal(&hasil.nama, pesan);
        }
    }

    fn to_json(&self, tahun: Option<i64>) -> Value {
        json!({
            "tahun": tahun,
            "total_kontrak": self.total_kontrak,
            "berhasil": self.berhasil,
            "sebagian": self.sebagian,
            "gagal": self.gagal,
            "dilewati_tanpa_pekerjaan": self.dilewati_tanpa_pekerjaan,
            "total_pekerjaan_tersimpan": self.total_pekerjaan_tersimpan,
            "errors": self.errors,
            "errors_dipotong": self.errors_total - self.errors.len(),
        })
    }
}

/// Parameter `tahun` opsional pada ekspor cover: kosong berarti semua tahun anggaran,
/// terisi harus 2000-2100.
fn parse_tahun_cover(query: &HashMap<String, String>) -> Result<Option<i64>, ApiError> {
    match query
        .get("tahun")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        None => Ok(None),
        Some(raw) => match raw.parse::<i64>() {
            Ok(t) if (2000..=2100).contains(&t) => Ok(Some(t)),
            _ => {
                let mut errors = BTreeMap::new();
                errors.insert(
                    "tahun".to_string(),
                    vec!["The tahun field must be between 2000 and 2100.".to_string()],
                );
                Err(ApiError::validation(
                    "The tahun field must be between 2000 and 2100.",
                    errors,
                ))
            }
        },
    }
}

/// Id semua kontrak, dibatasi tahun anggaran kegiatan bila `tahun` terisi.
async fn kontrak_ids_tahun(pool: &MySqlPool, tahun: Option<i64>) -> Result<Vec<i64>, ApiError> {
    match tahun {
        Some(t) => sqlx::query_scalar(
            "SELECT CAST(id AS SIGNED) FROM tbl_kontrak \
             WHERE id_kegiatan IN (SELECT id FROM tbl_kegiatan WHERE tahun_anggaran = ?) ORDER BY id",
        )
        .bind(t)
        .fetch_all(pool)
        .await
        .map_err(internal),
        None => sqlx::query_scalar("SELECT CAST(id AS SIGNED) FROM tbl_kontrak ORDER BY id")
            .fetch_all(pool)
            .await
            .map_err(internal),
    }
}

/// `POST /api/kontrak/cover/semua?tahun=`: generate cover semua kontrak tahun anggaran
/// tersebut (semua tahun bila kosong) dan simpan sebagai satu berkas shared per
/// kontrak, menimpa cover lama. Tanpa unduhan; respons ringkasan JSON. Kegagalan
/// satu kontrak tidak menghentikan kontrak lain, kontrak tanpa pekerjaan dilewati.
pub async fn store_cover_semua(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let tahun = parse_tahun_cover(&query)?;
    let ids = kontrak_ids_tahun(&state.pool, tahun).await?;

    let mut ringkasan = RingkasanCoverSemua {
        total_kontrak: ids.len(),
        ..Default::default()
    };
    for id in ids {
        let kontrak = match kontrak::find_row(&state.pool, id).await {
            Ok(Some(kontrak)) => kontrak,
            Ok(None) => {
                ringkasan.catat_gagal(&format!("kontrak_{id}"), "Kontrak tidak ditemukan.");
                continue;
            }
            Err(e) => {
                ringkasan.catat_gagal(&format!("kontrak_{id}"), &e.to_string());
                continue;
            }
        };
        let nama_cadangan = kontrak
            .kode_paket
            .clone()
            .unwrap_or_else(|| format!("kontrak_{id}"));
        let pekerjaan_ids = match pekerjaan_ids_kontrak(&state.pool, id).await {
            Ok(ids) => ids,
            Err(e) => {
                ringkasan.catat_gagal(&nama_cadangan, &e.message);
                continue;
            }
        };
        if pekerjaan_ids.is_empty() {
            ringkasan.catat_dilewati();
            continue;
        }
        match generate_dan_simpan_cover(&state, &headers, user.user_id, kontrak, &pekerjaan_ids)
            .await
        {
            Ok(hasil) => ringkasan.catat_hasil(&hasil),
            Err((nama, e)) => ringkasan.catat_gagal(&nama, &e.message),
        }
    }

    Ok(Json(json!({ "data": ringkasan.to_json(tahun) })).into_response())
}

/// Header status simpan cover shared pada respons unduhan cover.
/// `x-cover-berkas-tersimpan` selalu ada dan berisi jumlah pekerjaan anggota
/// yang kini ter-cover oleh satu file shared itu (0 bila tidak ada pekerjaan
/// atau gagal simpan), supaya frontend lama yang membandingkannya dengan
/// jumlah pekerjaan kontrak tetap benar. `x-cover-berkas-gagal: 1` hanya bila
/// simpan gagal.
fn cover_status_headers(tersimpan: usize, gagal: bool) -> Vec<(HeaderName, HeaderValue)> {
    let mut headers = vec![(
        HeaderName::from_static("x-cover-berkas-tersimpan"),
        HeaderValue::from(tersimpan),
    )];
    if gagal {
        headers.push((
            HeaderName::from_static("x-cover-berkas-gagal"),
            HeaderValue::from_static("1"),
        ));
    }
    headers
}

/// Pekerjaan yang terhubung ke kontrak: pivot `kontrak_pekerjaan` dan kolom
/// legacy `id_pekerjaan`, urut id menaik tanpa duplikat. Urutan hasil `UNION`
/// tidak dijamin database, jadi diurutkan di sini; elemen pertama adalah
/// pekerjaan primer (id terkecil) untuk berkas shared kontrak.
async fn pekerjaan_ids_kontrak(pool: &MySqlPool, kontrak_id: i64) -> Result<Vec<i64>, ApiError> {
    let mut ids: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(pekerjaan_id AS SIGNED) FROM kontrak_pekerjaan WHERE kontrak_id = ? \
         UNION SELECT CAST(id_pekerjaan AS SIGNED) FROM tbl_kontrak WHERE id = ? AND id_pekerjaan IS NOT NULL",
    )
    .bind(kontrak_id)
    .bind(kontrak_id)
    .fetch_all(pool)
    .await
    .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// `GET /api/kontrak/{id}/export-cover`: cover kontrak sesuai sub bidang.
pub async fn export_cover(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let ctx = load_ctx(&state.pool, kontrak).await?;
    let (bytes, name) = render_cover_docx(&state.pool, &ctx).await?;
    Ok(file_response(bytes, &name, DOCX_MIME))
}

/// `GET /api/kontrak/export-all-covers?tahun=`: ZIP berisi cover semua kontrak (per tahun anggaran bila diisi).
pub async fn export_all_covers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let pool = &state.pool;
    let tahun = parse_tahun_cover(&query)?;
    let ids = kontrak_ids_tahun(pool, tahun).await?;
    if ids.is_empty() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Tidak ada kontrak untuk diekspor",
        ));
    }

    let unsafe_chars = Regex::new(r"[^A-Za-z0-9_.\-]+").map_err(internal)?;
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let mut used: HashSet<String> = HashSet::new();
    let mut errors: Vec<String> = Vec::new();
    let mut count = 0usize;

    for id in ids {
        let Some(kontrak) = kontrak::find_row(pool, id).await.map_err(internal)? else {
            continue;
        };
        let ctx = match load_ctx(pool, kontrak).await {
            Ok(ctx) => ctx,
            Err(e) => {
                errors.push(format!("kontrak {id}: {}", e.message));
                continue;
            }
        };
        let nama = ctx
            .pekerjaan
            .as_ref()
            .and_then(|p| p.nama_paket.clone())
            .or_else(|| ctx.kontrak.kode_paket.clone())
            .unwrap_or_else(|| format!("kontrak_{id}"));

        let rendered = render_cover_docx(pool, &ctx).await;
        let (bytes, _) = match rendered {
            Ok(file) => file,
            Err(e) => {
                errors.push(format!("{nama}: {}", e.message));
                continue;
            }
        };

        let safe = unsafe_chars.replace_all(&nama, "_");
        let mut entry = format!("cover_{safe}.docx");
        if !used.insert(entry.clone()) {
            entry = format!("cover_{safe}_{id}.docx");
            used.insert(entry.clone());
        }
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zip.start_file(entry, options).map_err(internal)?;
        zip.write_all(&bytes).map_err(internal)?;
        count += 1;
    }

    if count == 0 {
        return Err(ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Tidak ada cover yang bisa dibuat: {}", errors.join("; ")),
        ));
    }
    let archive = zip.finish().map_err(internal)?.into_inner();
    let name = format!(
        "cover_kontrak{}.zip",
        tahun.map(|t| format!("_{t}")).unwrap_or_default()
    );
    Ok(file_response(archive, &name, "application/zip"))
}

/// Serialisasi register untuk `bapContext`.
fn register_json(register: Option<&RegisterDoc>) -> Value {
    match register {
        None => Value::Null,
        Some(r) => json!({
            "register_id": r.id,
            "nomor": r.nomor,
            "tanggal": r.tanggal.map(|d| d.format("%Y-%m-%d").to_string()),
            "nilai": r.nilai,
            "type_code": r.code,
            "type_name": r.name,
        }),
    }
}

/// `KontrakBapContextService::build`.
fn bap_context_json(ctx: &DocCtx, gaps: Vec<Value>) -> Value {
    let bastp = ctx.find_register("BASTP");
    let jaminan_um = ctx.find_register("JAMINAN_UM");
    let uang_muka = ctx.find_register("UANG_MUKA");
    let latest = ctx.latest_approved();
    let missing: Vec<&str> = if bastp.is_none() {
        vec!["bastp"]
    } else {
        Vec::new()
    };
    let date = |d: Option<NaiveDate>| d.map(|d| d.format("%Y-%m-%d").to_string());

    // `where('status', '!=', 'disetujui')` lalu `sortByDesc('addendum_ke')`.
    let pending: Vec<Value> = ctx
        .addendums
        .iter()
        .filter(|a| a.status != STATUS_DISETUJUI)
        .rev()
        .map(|a| {
            json!({
                "id": a.id,
                "addendum_ke": a.addendum_ke,
                "nomor": a.nomor_addendum,
                "tanggal": date(a.tanggal_addendum),
                "status": a.status,
                "nilai_kontrak_sesudah": a.nilai_kontrak_sesudah,
            })
        })
        .collect();

    json!({
        "can_generate": missing.is_empty(),
        "missing": missing,
        "nilai_kontrak_efektif": latest.and_then(|a| a.nilai_kontrak_sesudah).or(ctx.kontrak.nilai_kontrak),
        "nilai_kontrak_awal": ctx.kontrak.nilai_kontrak,
        "bastp": register_json(bastp),
        "addendum": latest.map(|a| json!({
            "id": a.id,
            "addendum_ke": a.addendum_ke,
            "nomor": a.nomor_addendum,
            "tanggal": date(a.tanggal_addendum),
            "nilai_kontrak_sesudah": a.nilai_kontrak_sesudah,
        })),
        "addendum_register_gaps": gaps,
        "pending_addendums": pending,
        "jaminan_uang_muka": register_json(jaminan_um),
        "uang_muka": register_json(uang_muka),
        "pekerjaan": ctx.pekerjaan.as_ref().map(|p| json!({
            "id": p.id,
            "nama_paket": p.nama_paket,
        })),
    })
}

/// `GET /api/kontrak/{id}/bap-context`.
pub async fn bap_context(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let kontrak_id = kontrak.id;
    let ctx = load_ctx(&state.pool, kontrak).await?;
    let gaps: Vec<Value> = kontrak_register_gap::gap_items(&state.pool)
        .await?
        .into_iter()
        .map(|(_, v)| v)
        .filter(|v| v["kontrak_id"] == json!(kontrak_id))
        .collect();
    Ok(Json(bap_context_json(&ctx, gaps)).into_response())
}

/// `GET /api/kontrak/{id}/export-bap`: BAP dengan override dari query string.
pub async fn export_bap(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let ctx = load_ctx(&state.pool, kontrak).await?;
    if ctx.find_register("BASTP").is_none() {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "message": "Register dokumen BASTP belum tersedia untuk kontrak ini.",
                "missing": ["bastp"],
            })),
        )
            .into_response());
    }
    let overrides = Overrides::from_pairs(query_pairs(raw));
    let (bytes, name) = render_docx(&state.pool, &ctx, BAP_KEY, &overrides).await?;
    Ok(file_response(bytes, &name, DOCX_MIME))
}

// ---------------------------------------------------------------------------
// Ringkasan kontrak (.xlsx)
// ---------------------------------------------------------------------------

/// Body JSON opsional berisi override. Body kosong sama dengan tanpa override.
fn ringkasan_overrides(body: &Bytes) -> Result<Overrides, ApiError> {
    let input: Value = if body.iter().all(u8::is_ascii_whitespace) {
        json!({})
    } else {
        serde_json::from_slice(body).map_err(|_| {
            ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Body permintaan harus berupa JSON.",
            )
        })?
    };
    if !input.is_object() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Body permintaan harus berupa objek JSON.",
        ));
    }
    ringkasan_overrides::validate(&input)
}

/// `ExcelDocumentExportService::exportRingkasan`. Mengembalikan isi `.xlsx`, nama unduhan
/// (`Ringkasan_<slug nama paket>.xlsx`), dan judul pratinjau.
async fn render_ringkasan(
    pool: &MySqlPool,
    ctx: &DocCtx,
    overrides: &Overrides,
) -> Result<(Vec<u8>, String, String), ApiError> {
    let Some(pekerjaan) = ctx.pekerjaan.as_ref() else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Kontrak tidak memiliki pekerjaan terkait.",
        ));
    };
    let template = resolve_template(pool, RINGKASAN_KEY).await?;
    let is_xlsx = template
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"));
    if !is_xlsx {
        return Err(internal(
            "Template ringkasan kontrak harus berformat .xlsx.",
        ));
    }
    let settings = load_settings(pool).await?;
    let values = data::build(ctx, &settings, overrides)
        .map_err(|m| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, m))?;
    let template_bytes = tokio::fs::read(&template).await.map_err(internal)?;
    let filled = xlsx_template::fill(&template_bytes, &values).map_err(internal)?;
    // Semua lembar hasil generate diatur tercetak muat selebar satu
    // halaman: template (default maupun custom) dapat berisi lembar
    // tabel lebar seperti lampiran negosiasi yang kolom kanannya
    // terpotong ke halaman berikutnya tanpa fit-to-page.
    let filled = xlsx_template::cetak_satu_halaman_lebar(filled).map_err(internal)?;
    // Ringkasan kontrak adalah laporan Excel dari template: pasang footer
    // cetak disclaimer pada semua lembar tanpa mengubah isi sel template,
    // yang tata letaknya dapat disesuaikan pengguna.
    let filled = dengan_footer_cetak(filled).map_err(internal)?;
    let nama_paket = pekerjaan
        .nama_paket
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Kontrak".to_string());
    let file_name = format!("Ringkasan_{}.xlsx", slug(&nama_paket));
    let title = format!("Ringkasan Kontrak - {nama_paket}");
    Ok((filled, file_name, title))
}

/// Pejabat surat pernyataan BMD dari `app_settings` (kunci `bmd_*`). Dibaca dengan `mailer::setting`,
/// sama seperti `load_settings`, tetapi tidak memakai default environment.
async fn load_bmd_pejabat(pool: &MySqlPool) -> Result<bmd_data::BmdPejabat, ApiError> {
    let mut v = Vec::with_capacity(bmd_data::PEJABAT_KEYS.len());
    for key in bmd_data::PEJABAT_KEYS {
        v.push(mailer::setting(pool, key).await.map_err(internal)?);
    }
    let mut it = v.into_iter();
    let mut next = || it.next().flatten();
    bmd_data::pejabat(bmd_data::RawPejabat {
        kasubag_nama: next(),
        kasubag_nip: next(),
        pengelola_nama: next(),
        pengelola_nip: next(),
        pengelola_pangkat: next(),
        pengelola_jabatan: next(),
    })
}

/// Isi `surat_pernyataan_bmd_template.docx` untuk satu kontrak. Mengembalikan isi `.docx` dan nama unduhan.
async fn render_bmd(
    pool: &MySqlPool,
    ctx: &DocCtx,
    form: &bmd_data::BmdForm,
    pejabat: &bmd_data::BmdPejabat,
) -> Result<(Vec<u8>, String), ApiError> {
    let Some(pekerjaan) = ctx.pekerjaan.as_ref() else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Kontrak tidak memiliki pekerjaan terkait.",
        ));
    };
    let template = resolve_template(pool, BMD_KEY).await?;
    let template_bytes = tokio::fs::read(&template).await.map_err(internal)?;
    let values = bmd_data::build(ctx, form, pejabat);
    let filled = docx_template::fill(&template_bytes, &values).map_err(internal)?;
    let nama_paket = pekerjaan
        .nama_paket
        .clone()
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Kontrak".to_string());
    let name = format!("Surat_Pernyataan_BMD_{}.docx", slug(&nama_paket));
    Ok((filled, name))
}

/// Catat nomor manual dokumen ekspor (BMD/suket) ke ledger satu pintu.
/// Tahun ledger ikut tahun tanggal dokumen ekspor. Idempoten untuk kontrak
/// yang sama supaya ekspor ulang tidak ditolak; nomor yang sudah aktif untuk
/// kontrak lain di tahun dokumen yang sama ditolak 422. Nomor existing tidak
/// diubah, pencatatan hanya berlaku untuk ekspor sesudah deploy.
async fn catat_nomor_ekspor(
    state: &AppState,
    user_id: u64,
    kontrak: &KontrakRow,
    modul: &'static str,
    nomor: &str,
    tanggal: NaiveDate,
    perihal: &str,
) -> Result<(), ApiError> {
    let nomor = nomor.trim();
    if nomor.is_empty() {
        return Ok(());
    }
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let catatan = penomoran::Catatan {
        tahun_anggaran: tanggal.year() as i64,
        sequence_number: None,
        nomor: nomor.to_string(),
        type_id: None,
        modul,
        pekerjaan_id: kontrak.id_pekerjaan,
        kontrak_id: Some(kontrak.id),
        ref_id: Some(kontrak.id),
        ref_type: None,
        perihal: Some(perihal.to_string()),
        tanggal_dokumen: Some(tanggal),
        created_by: Some(user_id),
    };
    match penomoran::taut_atau_catat_manual_tx(&mut tx, &catatan).await {
        Ok(_) => tx.commit().await.map_err(internal),
        Err(penomoran::CatatError::Duplikat(n)) => Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Nomor {n} sudah tercatat aktif untuk kontrak lain pada tahun yang sama."),
        )),
        Err(penomoran::CatatError::Db(e)) => Err(internal(e)),
    }
}

/// Tentukan nomor surat BMD sebelum render, supaya dokumen tidak pernah
/// tercetak dengan nomor kosong:
/// - isian manual dipakai apa adanya dan tercatat di ledger (nomor
///   eksternal/lama tetap boleh);
/// - kosong dan kontrak sudah punya nomor BMD aktif: nomor lama dipakai
///   lagi, tidak ada nomor baru dan data existing tidak diubah;
/// - kosong dan belum ada: ambil nomor otomatis jenis berkode `BMD` dari
///   penomoran satu pintu (deret bersama tahun anggaran aktif) dalam satu
///   transaksi, tercatat di ledger terhubung kontrak/pekerjaan. Jenis BMD
///   dikelola dari UI Jenis Dokumen; bila belum ada atau templatenya tanpa
///   token urutan, gagal 422 dengan pesan jelas, bukan nomor kosong.
/// Baris kontrak dikunci selama transaksi supaya dua ekspor bersamaan untuk
/// kontrak yang sama tidak menerbitkan dua nomor.
async fn tentukan_nomor_bmd(
    state: &AppState,
    user_id: u64,
    kontrak: &KontrakRow,
    form: &bmd_data::BmdForm,
) -> Result<String, ApiError> {
    if !form.nomor_surat.trim().is_empty() {
        catat_nomor_ekspor(
            state,
            user_id,
            kontrak,
            "bmd",
            &form.nomor_surat,
            form.tanggal_surat,
            "Surat pernyataan BMD",
        )
        .await?;
        return Ok(form.nomor_surat.trim().to_string());
    }

    let mut tx = state.pool.begin().await.map_err(internal)?;
    sqlx::query("SELECT id FROM tbl_kontrak WHERE id = ? FOR UPDATE")
        .bind(kontrak.id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(internal)?;

    let existing: Option<String> = sqlx::query_scalar(
        "SELECT nomor FROM tbl_penomoran_ledger \
         WHERE modul = 'bmd' AND kontrak_id = ? AND status = 'aktif' \
         ORDER BY id DESC LIMIT 1",
    )
    .bind(kontrak.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    if let Some(nomor) = existing {
        tx.commit().await.map_err(internal)?;
        return Ok(nomor);
    }

    let tipe = sqlx::query(
        "SELECT CAST(id AS SIGNED) AS id, code, format_template \
         FROM tbl_document_types WHERE code = 'BMD' LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(internal)?;
    let Some(tipe) = tipe else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Jenis dokumen BMD belum ada di Penomoran. Tambahkan jenis berkode BMD \
             dengan format 900/{sequence}/KEU-SP/DPKP/{tahun} di tab Jenis Dokumen, \
             atau isi nomor surat secara manual.",
        ));
    };
    let type_id: i64 = tipe.try_get("id").map_err(internal)?;
    let code: String = tipe.try_get("code").map_err(internal)?;
    let format_template: Option<String> = tipe.try_get("format_template").map_err(internal)?;
    if !penomoran::template_punya_urutan(format_template.as_deref()) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Format jenis dokumen BMD harus memuat token {sequence}, \
             contoh 900/{sequence}/KEU-SP/DPKP/{tahun}.",
        ));
    }

    let tahun = penomoran::tahun_anggaran_aktif(&mut tx)
        .await
        .map_err(internal)?;
    let sequence = penomoran::ambil_urutan_tx(&mut tx, tahun)
        .await
        .map_err(internal)?;
    let nomor = penomoran::format_nomor(
        format_template.as_deref(),
        &code,
        form.tanggal_surat,
        tahun,
        sequence,
        Some(kontrak.id),
        kontrak.id_pekerjaan,
    );
    let catatan = penomoran::Catatan {
        tahun_anggaran: tahun,
        sequence_number: Some(sequence),
        nomor: nomor.clone(),
        type_id: Some(type_id),
        modul: "bmd",
        pekerjaan_id: kontrak.id_pekerjaan,
        kontrak_id: Some(kontrak.id),
        ref_id: Some(kontrak.id),
        ref_type: None,
        perihal: Some("Surat pernyataan BMD".to_string()),
        tanggal_dokumen: Some(form.tanggal_surat),
        created_by: Some(user_id),
    };
    match penomoran::catat_tx(&mut tx, &catatan).await {
        Ok(_) => {}
        Err(penomoran::CatatError::Duplikat(n)) => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Nomor {n} sudah tercatat aktif pada tahun yang sama."),
            ));
        }
        Err(penomoran::CatatError::Db(e)) => return Err(internal(e)),
    }
    tx.commit().await.map_err(internal)?;
    Ok(nomor)
}

/// `POST /api/kontrak/{id}/export-bmd`: unduh surat pernyataan pencatatan BMD (.docx).
/// Body: `nomor_surat` (boleh kosong, lihat `tentukan_nomor_bmd`),
/// `tanggal_surat`, `tanggal_perolehan`. Data pejabat dari pengaturan `bmd_*`.
pub async fn export_bmd(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let mut form = bmd_data::parse_form(&body)?;
    let ctx = load_ctx(&state.pool, kontrak.clone()).await?;
    let pejabat = load_bmd_pejabat(&state.pool).await?;
    form.nomor_surat = tentukan_nomor_bmd(&state, user.user_id, &kontrak, &form).await?;
    let (bytes, name) = render_bmd(&state.pool, &ctx, &form, &pejabat).await?;
    Ok(file_response(bytes, &name, DOCX_MIME))
}

/// Isi `suket_desa_template.docx` untuk satu kontrak. Mengembalikan isi `.docx` dan nama unduhan.
async fn render_suket(
    pool: &MySqlPool,
    ctx: &DocCtx,
    form: &suket_data::SuketForm,
) -> Result<(Vec<u8>, String), ApiError> {
    // Validasi data pekerjaan lebih dulu, supaya error 422 tidak tertutup oleh error template.
    let values = suket_data::build(ctx, form)?;
    let template = resolve_template(pool, SUKET_KEY).await?;
    let template_bytes = tokio::fs::read(&template).await.map_err(internal)?;
    let filled = docx_template::fill(&template_bytes, &values).map_err(internal)?;
    let nama_paket = ctx
        .pekerjaan
        .as_ref()
        .and_then(|p| p.nama_paket.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "Kontrak".to_string());
    let name = format!("Surat_Keterangan_Desa_{}.docx", slug(&nama_paket));
    Ok((filled, name))
}

/// `POST /api/kontrak/{id}/export-suket-desa`: unduh surat keterangan kepala desa (.docx).
/// Body: `nomor_surat`, `tanggal_surat`, `nama_kepala_desa`, `alamat_kantor`, `serah_terima_kepada`,
/// `nomor_ba`, `tanggal_ba`. Desa, kecamatan, dan tanggal kontrak diambil dari pekerjaan dan kontrak.
pub async fn export_suket_desa(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let form = suket_data::parse_form(&body)?;
    let ctx = load_ctx(&state.pool, kontrak.clone()).await?;
    let (bytes, name) = render_suket(&state.pool, &ctx, &form).await?;
    catat_nomor_ekspor(
        &state,
        user.user_id,
        &kontrak,
        "suket",
        &form.nomor_surat,
        form.tanggal_surat,
        "Surat keterangan desa",
    )
    .await?;
    catat_nomor_ekspor(
        &state,
        user.user_id,
        &kontrak,
        "suket",
        &form.nomor_ba,
        form.tanggal_ba,
        "Berita acara serah terima suket desa",
    )
    .await?;
    Ok(file_response(bytes, &name, DOCX_MIME))
}

/// `POST /api/kontrak/{id}/export-ringkasan`: unduh ringkasan kontrak (.xlsx) dari template.
pub async fn export_ringkasan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let overrides = ringkasan_overrides(&body)?;
    let ctx = load_ctx(&state.pool, kontrak).await?;
    let (bytes, name, _) = render_ringkasan(&state.pool, &ctx, &overrides).await?;
    Ok(file_response(bytes, &name, XLSX_MIME))
}

/// `POST /api/kontrak/{id}/preview-ringkasan`: sama dengan export, hasilnya disimpan sebagai media
/// koleksi `kontrak/ringkasan-preview` untuk dibuka di editor ONLYOFFICE.
pub async fn preview_ringkasan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let kontrak = find_kontrak(&state.pool, parse_id(&id)?).await?;
    let kontrak_id = kontrak.id as u64;
    let overrides = ringkasan_overrides(&body)?;
    let ctx = load_ctx(&state.pool, kontrak).await?;
    let (bytes, name, title) = render_ringkasan(&state.pool, &ctx, &overrides).await?;

    let upload = media::Upload {
        original_name: name.clone(),
        bytes,
    };
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let stored = media::attach_named(
        &mut tx,
        KONTRAK_MODEL,
        kontrak_id,
        RINGKASAN_PREVIEW_COLLECTION,
        &upload,
        XLSX_MIME,
        false,
        Some(name),
    )
    .await?;
    if let Err(e) = tx.commit().await {
        let _ = tokio::fs::remove_dir_all(&stored.dir).await;
        return Err(internal(e));
    }
    Ok(Json(json!({
        "data": {
            "media_id": stored.media_id,
            "file_name": stored.file_name,
            "title": title,
        }
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_matches_laravel_for_common_names() {
        assert_eq!(slug("Jalan & Jembatan Cianjur"), "jalan-jembatan-cianjur");
        assert_eq!(slug(""), "");
    }

    #[test]
    fn cover_key_follows_sub_bidang() {
        assert_eq!(cover_key("Air Minum").unwrap(), COVER_AM_KEY);
        assert_eq!(cover_key("Sanitasi Lingkungan").unwrap(), COVER_SAN_KEY);
        assert!(cover_key("Lainnya").is_err());
    }

    #[test]
    fn daftar_paket_cover_konsolidasi_bernomor_semua_paket() {
        assert_eq!(
            daftar_paket_cover([Some("Paket A"), Some("Paket B"), Some("Paket C")]),
            Some("1. Paket A\n2. Paket B\n3. Paket C".to_string())
        );
    }

    #[test]
    fn daftar_paket_cover_tunggal_tanpa_override() {
        // Satu pekerjaan: cover persis seperti sebelumnya, tanpa daftar bernomor.
        assert_eq!(daftar_paket_cover([Some("Paket A")]), None);
        assert_eq!(daftar_paket_cover([None]), None);
        assert_eq!(daftar_paket_cover([] as [Option<&str>; 0]), None);
    }

    #[test]
    fn daftar_paket_cover_melewati_kosong_dan_duplikat() {
        assert_eq!(
            daftar_paket_cover([
                Some("  Paket A  "),
                None,
                Some(""),
                Some("   "),
                Some("Paket A"),
                Some("Paket B"),
            ]),
            Some("1. Paket A\n2. Paket B".to_string())
        );
        // Konsolidasi yang nama uniknya tinggal satu disebut tanpa nomor.
        assert_eq!(
            daftar_paket_cover([None, Some("Paket B")]),
            Some("Paket B".to_string())
        );
        assert_eq!(daftar_paket_cover([None, Some("  ")]), None);
    }

    #[test]
    fn cover_status_headers_report_saved_count_and_failure() {
        let penuh = cover_status_headers(3, false);
        assert_eq!(penuh.len(), 1);
        assert_eq!(penuh[0].0.as_str(), "x-cover-berkas-tersimpan");
        assert_eq!(penuh[0].1.to_str().unwrap(), "3");

        let sebagian = cover_status_headers(1, true);
        assert_eq!(sebagian.len(), 2);
        assert_eq!(sebagian[0].1.to_str().unwrap(), "1");
        assert_eq!(sebagian[1].0.as_str(), "x-cover-berkas-gagal");
        assert_eq!(sebagian[1].1.to_str().unwrap(), "1");

        let kosong = cover_status_headers(0, false);
        assert_eq!(kosong.len(), 1);
        assert_eq!(kosong[0].1.to_str().unwrap(), "0");
    }

    fn hasil_cover(tersimpan: usize, total: usize, error: Option<&str>) -> CoverKontrakHasil {
        CoverKontrakHasil {
            nama: "Paket Contoh".to_string(),
            bytes: Vec::new(),
            name: "cover.docx".to_string(),
            pekerjaan_total: total,
            tersimpan,
            simpan_error: error.map(str::to_string),
        }
    }

    #[test]
    fn ringkasan_cover_semua_mengklasifikasi_hasil() {
        let mut r = RingkasanCoverSemua {
            total_kontrak: 5,
            ..Default::default()
        };
        r.catat_hasil(&hasil_cover(2, 2, None));
        r.catat_hasil(&hasil_cover(1, 3, Some("storage penuh")));
        r.catat_hasil(&hasil_cover(0, 1, Some("storage tidak bisa ditulis")));
        r.catat_gagal("Paket Tanpa Sub Bidang", "Template cover belum tersedia.");
        r.catat_dilewati();

        assert_eq!(r.berhasil, 1);
        assert_eq!(r.sebagian, 1);
        assert_eq!(r.gagal, 2);
        assert_eq!(r.dilewati_tanpa_pekerjaan, 1);
        assert_eq!(r.total_pekerjaan_tersimpan, 3);
        assert_eq!(r.errors.len(), 3);

        let json = r.to_json(Some(2026));
        assert_eq!(json["tahun"], 2026);
        assert_eq!(json["total_kontrak"], 5);
        assert_eq!(json["errors_dipotong"], 0);
        assert_eq!(json["errors"][0]["nama"], "Paket Contoh");
    }

    #[test]
    fn ringkasan_cover_semua_membatasi_entri_error() {
        let mut r = RingkasanCoverSemua::default();
        for i in 0..(COVER_SEMUA_ERROR_MAKS + 5) {
            r.catat_gagal(&format!("Paket {i}"), "gagal");
        }
        assert_eq!(r.gagal, COVER_SEMUA_ERROR_MAKS + 5);
        assert_eq!(r.errors.len(), COVER_SEMUA_ERROR_MAKS);
        assert_eq!(r.to_json(None)["errors_dipotong"], 5);
        assert_eq!(r.to_json(None)["tahun"], Value::Null);
    }

    #[test]
    fn parse_tahun_cover_memvalidasi_rentang() {
        let kosong = HashMap::new();
        assert_eq!(parse_tahun_cover(&kosong).unwrap(), None);
        let terisi = HashMap::from([("tahun".to_string(), " 2026 ".to_string())]);
        assert_eq!(parse_tahun_cover(&terisi).unwrap(), Some(2026));
        let di_luar = HashMap::from([("tahun".to_string(), "1999".to_string())]);
        assert!(parse_tahun_cover(&di_luar).is_err());
        let bukan_angka = HashMap::from([("tahun".to_string(), "abc".to_string())]);
        assert!(parse_tahun_cover(&bukan_angka).is_err());
    }

    #[test]
    fn bmd_template_default_is_docx() {
        assert_eq!(
            template_default(BMD_KEY),
            Some("surat_pernyataan_bmd_template.docx")
        );
        assert!(template_dir()
            .join("surat_pernyataan_bmd_template.docx")
            .exists());
    }

    #[test]
    fn suket_template_default_is_docx() {
        assert_eq!(
            template_default(SUKET_KEY),
            Some("suket_desa_template.docx")
        );
        assert!(template_dir().join("suket_desa_template.docx").exists());
    }

    #[test]
    fn ringkasan_template_default_is_xlsx() {
        assert_eq!(
            template_default(RINGKASAN_KEY),
            Some("ringkasan_kontrak_template.xlsx")
        );
        assert!(template_dir()
            .join("ringkasan_kontrak_template.xlsx")
            .exists());
    }

    /// Template cover default: masa memakai angka murni (`{masa}` sudah
    /// berisi "60 Hari", jadi "{masa} Hari Kalender" menggandakan kata
    /// Hari), tahun anggaran dari placeholder, dan kotak judul
    /// `{nama_paket}` cukup lebar/tinggi dengan normAutofit agar daftar
    /// paket konsolidasi tidak terpotong. Tabel rincian tidak melayang di
    /// posisi tetap supaya tidak ditimpa kotak PEKERJAAN yang tumbuh.
    #[test]
    fn cover_template_default_masa_tahun_dan_kotak_judul() {
        use std::io::Read as _;

        for key in [COVER_AM_KEY, COVER_SAN_KEY] {
            let nama = template_default(key).expect("template cover default");
            let bytes = std::fs::read(template_dir().join(nama)).expect("baca template cover");
            let mut arsip = zip::ZipArchive::new(Cursor::new(bytes)).expect("arsip docx");
            let mut xml = String::new();
            arsip
                .by_name("word/document.xml")
                .expect("document.xml")
                .read_to_string(&mut xml)
                .expect("baca document.xml");

            assert!(xml.contains("{masa_hari} Hari Kalender"), "{nama}: masa");
            assert!(!xml.contains("{masa} Hari"), "{nama}: masa dobel");
            assert!(xml.contains("{tahun}"), "{nama}: placeholder tahun");
            assert!(!xml.contains("2026"), "{nama}: tahun hardcoded");
            assert!(
                xml.contains("cx=\"4900000\" cy=\"1750000\""),
                "{nama}: ukuran kotak judul"
            );
            assert!(
                xml.contains("width:385.8pt;height:137.8pt"),
                "{nama}: ukuran fallback kotak judul"
            );
            assert!(xml.contains("<a:normAutofit"), "{nama}: normAutofit judul");
            assert!(
                !xml.contains("vertAnchor=\"page\""),
                "{nama}: tabel rincian masih melayang"
            );
        }
    }

    #[test]
    fn addendum_paket_template_default_is_xlsx() {
        assert_eq!(
            template_default(ADDENDUM_PAKET_KEY),
            Some("addendum_paket_template.xlsx")
        );
        assert!(template_dir()
            .join("addendum_paket_template.xlsx")
            .exists());
    }

    #[test]
    fn ringkasan_body_parsing() {
        assert!(ringkasan_overrides(&Bytes::new()).is_ok());
        assert!(ringkasan_overrides(&Bytes::from_static(b"{\"persen_tagih\":95}")).is_ok());
        assert!(ringkasan_overrides(&Bytes::from_static(b"{\"persen_tagih\":7}")).is_err());
        assert!(ringkasan_overrides(&Bytes::from_static(b"bukan json")).is_err());
    }

    #[test]
    fn query_pairs_decode_values() {
        let pairs = query_pairs(Some("nama=Jalan%20Raya&nilai_lain=5".to_string()));
        assert_eq!(pairs[0], ("nama".to_string(), "Jalan Raya".to_string()));
        assert_eq!(pairs[1], ("nilai_lain".to_string(), "5".to_string()));
    }
}
