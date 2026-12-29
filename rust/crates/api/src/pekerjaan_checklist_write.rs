//! Centang checklist pekerjaan (`PekerjaanChecklistController::toggle`) dan ekspor Excel
//! (`exportExcel`, `PekerjaanChecklistExport`). Baca dan riwayat ada di `checklist.rs`.
//!
//! Ekspor PDF ada di `pekerjaan_checklist_pdf.rs`; tabelnya memakai `checklist_table` di sini.

use std::collections::HashMap;

use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::NaiveDateTime;
use rust_xlsxwriter::{Format, FormatAlign, Workbook};
use serde_json::{json, Map, Value};
use shared::ApiError;
use sqlx::{MySql, MySqlPool, QueryBuilder, Row};

use crate::{
    checklist::{
        checks_for, checks_for_many, items_in_context, pekerjaan_page, require_full_access,
        user_name, user_names, CheckRow, ItemRow, PekerjaanFilter,
    },
    disclaimer::{dengan_footer_cetak, tulis_catatan},
    require_auth,
    validation::Errors,
    AppState,
};

const XLSX_MIME: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn parse_body(body: &Bytes) -> Map<String, Value> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// `boolean` Laravel: bool, 0/1, atau teks "0"/"1"/"true"/"false".
fn boolean(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => match n.as_i64() {
            Some(1) => Some(true),
            Some(0) => Some(false),
            _ => None,
        },
        Value::String(s) => match s.as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `exists:tabel,id` untuk id bilangan bulat. `false` bila tidak ada atau bukan angka.
async fn exists(pool: &MySqlPool, table: &str, id: &Value) -> Result<bool, ApiError> {
    let Some(id) = id
        .as_i64()
        .or_else(|| id.as_str().and_then(|s| s.trim().parse().ok()))
    else {
        return Ok(false);
    };
    // Nama tabel hanya berasal dari konstanta di modul ini.
    let sql = format!("SELECT CAST(COUNT(*) AS SIGNED) FROM {table} WHERE id = ?");
    let n: i64 = sqlx::query_scalar(&sql)
        .bind(id)
        .fetch_one(pool)
        .await
        .map_err(internal)?;
    Ok(n > 0)
}

/// `POST /api/pekerjaan-checklist/toggle`: simpan centang, catat riwayat, dan balas status terbaru.
pub async fn toggle(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    let input = parse_body(&body);
    let mut e = Errors::default();

    let pekerjaan = match input.get("pekerjaan_id") {
        None | Some(Value::Null) => {
            e.add("pekerjaan_id", "The pekerjaan id field is required.");
            None
        }
        Some(v) => {
            if exists(&state.pool, "tbl_pekerjaan", v).await? {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            } else {
                e.add("pekerjaan_id", "The selected pekerjaan id is invalid.");
                None
            }
        }
    };
    let item = match input.get("checklist_item_id") {
        None | Some(Value::Null) => {
            e.add(
                "checklist_item_id",
                "The checklist item id field is required.",
            );
            None
        }
        Some(v) => {
            if exists(&state.pool, "tbl_checklist_items", v).await? {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
            } else {
                e.add(
                    "checklist_item_id",
                    "The selected checklist item id is invalid.",
                );
                None
            }
        }
    };
    let checked = match input.get("is_checked") {
        None | Some(Value::Null) => {
            e.add("is_checked", "The is checked field is required.");
            None
        }
        Some(v) => match boolean(v) {
            Some(b) => Some(b),
            None => {
                e.add("is_checked", "The is checked field must be true or false.");
                None
            }
        },
    };
    let notes = match input.get("notes") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            e.add("notes", "The notes field must be a string.");
            None
        }
    };
    e.finish()?;
    let (Some(pekerjaan), Some(item), Some(checked)) = (pekerjaan, item, checked) else {
        return Err(internal("validasi tidak lengkap"));
    };

    // Satu waktu untuk semua kolom, seperti `now()` di Laravel.
    let now: String = sqlx::query_scalar("SELECT DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')")
        .fetch_one(&state.pool)
        .await
        .map_err(internal)?;
    let existing: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT CAST(id AS SIGNED), CAST(checked_at AS CHAR) FROM pekerjaan_checklist \
         WHERE pekerjaan_id = ? AND checklist_item_id = ?",
    )
    .bind(pekerjaan)
    .bind(item)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;

    let uid = user.user_id as i64;
    let checked_flag = if checked { 1i8 } else { 0 };
    match existing {
        Some((row_id, prev_checked_at)) => {
            // `checked_at` ikut waktu centang terakhir: diganti hanya saat dicentang.
            let checked_at = if checked {
                Some(now.clone())
            } else {
                prev_checked_at
            };
            sqlx::query(
                "UPDATE pekerjaan_checklist SET is_checked = ?, checked_at = ?, checked_by = ?, notes = ?, updated_at = ? \
                 WHERE id = ?",
            )
            .bind(checked_flag)
            .bind(checked_at)
            .bind(uid)
            .bind(&notes)
            .bind(&now)
            .bind(row_id)
            .execute(&state.pool)
            .await
            .map_err(internal)?;
        }
        None => {
            let checked_at = if checked { Some(now.clone()) } else { None };
            sqlx::query(
                "INSERT INTO pekerjaan_checklist (is_checked, checked_at, checked_by, notes, updated_at, pekerjaan_id, checklist_item_id, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(checked_flag)
            .bind(checked_at)
            .bind(uid)
            .bind(&notes)
            .bind(&now)
            .bind(pekerjaan)
            .bind(item)
            .bind(&now)
            .execute(&state.pool)
            .await
            .map_err(internal)?;
        }
    }

    sqlx::query(
        "INSERT INTO pekerjaan_checklist_histories (pekerjaan_id, checklist_item_id, is_checked, notes, user_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(pekerjaan)
    .bind(item)
    .bind(checked_flag)
    .bind(&notes)
    .bind(uid)
    .bind(&now)
    .execute(&state.pool)
    .await
    .map_err(internal)?;

    let name = user_name(&state.pool, user.user_id)
        .await
        .map_err(internal)?;
    Ok(Json(json!({
        "message": "Checklist updated",
        "is_checked": checked,
        "checked_by": user.user_id,
        "checked_by_name": name,
        "updated_at": now,
    }))
    .into_response())
}

/// Format `date('d/m/Y H:i', strtotime($teks))`. Teks yang tidak terbaca dikembalikan apa adanya.
fn fmt_dt(raw: &str) -> String {
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S")
        .map(|d| d.format("%d/%m/%Y %H:%M").to_string())
        .unwrap_or_else(|_| raw.to_string())
}

/// Tabel ekspor checklist (`PekerjaanChecklistExport`: `headings` dan `map`). Sel sudah berupa teks,
/// dipakai bersama oleh ekspor Excel dan PDF.
pub(crate) struct ChecklistTable {
    pub headings: Vec<String>,
    pub rows: Vec<Vec<String>>,
    /// Header kelompok di atas `headings`: (label, kolom awal, jumlah kolom). Hanya laporan gabungan.
    pub groups: Option<Vec<(String, usize, usize)>>,
}

/// Konteks checklist: pekerjaan biasa, atau post pekerjaan (hanya pekerjaan yang sudah berkontrak).
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Konteks {
    Pekerjaan,
    PostPekerjaan,
}

impl Konteks {
    /// Nilai `context` pada `checklist_items`.
    pub(crate) fn nama(self) -> &'static str {
        match self {
            Konteks::Pekerjaan => "pekerjaan",
            Konteks::PostPekerjaan => "post_pekerjaan",
        }
    }
}

/// Satu baris pekerjaan untuk tabel ekspor.
struct BarisEkspor {
    id: u64,
    nama_paket: String,
    kegiatan: String,
}

/// Pekerjaan post pekerjaan yang cocok dengan filter, tanpa paginasi. Filter sama dengan `post_index`.
async fn post_pekerjaan_rows(
    pool: &MySqlPool,
    query: &HashMap<String, String>,
) -> Result<Vec<BarisEkspor>, ApiError> {
    let filter_tahun = query.get("tahun").filter(|v| !v.is_empty()).cloned();
    let filter_keg = query.get("kegiatan_id").filter(|v| !v.is_empty()).cloned();
    let filter_search = query.get("search").filter(|v| !v.is_empty()).cloned();

    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT p.id, p.nama_paket, k.nama_sub_kegiatan FROM tbl_pekerjaan p \
         LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
         WHERE EXISTS (SELECT 1 FROM kontrak_pekerjaan kp WHERE kp.pekerjaan_id = p.id)",
    );
    if let Some(t) = &filter_tahun {
        qb.push(" AND k.tahun_anggaran = ").push_bind(t.clone());
    }
    if let Some(g) = &filter_keg {
        qb.push(" AND p.kegiatan_id = ").push_bind(g.clone());
    }
    if let Some(s) = &filter_search {
        let like = format!("%{s}%");
        qb.push(" AND (p.nama_paket LIKE ")
            .push_bind(like.clone())
            .push(" OR EXISTS (SELECT 1 FROM kontrak_pekerjaan kp2 JOIN tbl_kontrak kt ON kt.id = kp2.kontrak_id WHERE kp2.pekerjaan_id = p.id AND (kt.nomor_penawaran LIKE ")
            .push_bind(like.clone())
            .push(" OR kt.spk LIKE ")
            .push_bind(like.clone())
            .push(" OR kt.kode_paket LIKE ")
            .push_bind(like)
            .push(")))");
    }
    qb.push(" ORDER BY p.id");

    let rows = qb.build().fetch_all(pool).await.map_err(internal)?;
    rows.iter()
        .map(|r| {
            Ok(BarisEkspor {
                id: r.try_get("id").map_err(internal)?,
                nama_paket: r
                    .try_get::<Option<String>, _>("nama_paket")
                    .map_err(internal)?
                    .unwrap_or_default(),
                kegiatan: r
                    .try_get::<Option<String>, _>("nama_sub_kegiatan")
                    .map_err(internal)?
                    .unwrap_or_else(|| "-".into()),
            })
        })
        .collect()
}

/// Pekerjaan pekerjaan biasa yang cocok dengan filter, dibaca per halaman besar.
async fn pekerjaan_rows(
    pool: &MySqlPool,
    query: &HashMap<String, String>,
) -> Result<Vec<BarisEkspor>, ApiError> {
    let filter = PekerjaanFilter::from_query(query);
    let mut hasil = Vec::new();
    let mut page = 1u64;
    loop {
        let (rows, total) = pekerjaan_page(pool, &filter, page, 1000)
            .await
            .map_err(internal)?;
        let got = rows.len() as u64;
        hasil.extend(rows.into_iter().map(|p| {
            BarisEkspor {
                id: p.id,
                nama_paket: p.nama_paket.unwrap_or_default(),
                kegiatan: p
                    .kegiatan
                    .and_then(|(_, n)| n)
                    .unwrap_or_else(|| "-".into()),
            }
        }));
        if got == 0 || hasil.len() as u64 >= total {
            break;
        }
        page += 1;
    }
    Ok(hasil)
}

/// Satu sel checklist pada tabel ekspor: status centang dan teksnya (`Ya (tanggal · pengubah)` / `Tidak`).
pub(crate) struct SelChecklist {
    pub tercentang: bool,
    pub teks: String,
}

/// Sel untuk tiap item, teks sama persis dengan ekspor checklist yang sudah ada.
/// Nama pengubah diambil dari map preload, bukan query per sel.
fn sel_checklist(
    checks: &[CheckRow],
    columns: &[ItemRow],
    names: &HashMap<u64, String>,
) -> Vec<SelChecklist> {
    let mut hasil = Vec::with_capacity(columns.len());
    for item in columns {
        let data = checks.iter().find(|c| c.item_id == item.id);
        let (tercentang, teks) = match data {
            Some(d) if d.is_checked => {
                let at = d.updated_at.clone().or_else(|| d.checked_at.clone());
                let by = d
                    .checked_by
                    .and_then(|uid| names.get(&uid).cloned())
                    .unwrap_or_else(|| "-".into());
                let teks = match at {
                    Some(at) => {
                        let suffix = if by != "-" {
                            format!(" · {by}")
                        } else {
                            String::new()
                        };
                        format!("Ya ({}{suffix})", fmt_dt(&at))
                    }
                    None => "Ya".into(),
                };
                (true, teks)
            }
            _ => (false, "Tidak".into()),
        };
        hasil.push(SelChecklist { tercentang, teks });
    }
    hasil
}

/// Tanggal dan pengubah pembaruan terakhir dari semua baris checklist satu pekerjaan.
fn pembaruan_terakhir(
    checks: &[CheckRow],
    names: &HashMap<u64, String>,
) -> (String, String) {
    let latest = checks
        .iter()
        .max_by_key(|c| c.updated_at.clone().or_else(|| c.checked_at.clone()));
    let at = latest.and_then(|c| c.updated_at.clone().or_else(|| c.checked_at.clone()));
    let tanggal = at.as_deref().map(fmt_dt).unwrap_or_else(|| "-".into());
    let diubah = latest
        .and_then(|c| c.checked_by)
        .and_then(|uid| names.get(&uid).cloned())
        .unwrap_or_else(|| "-".into());
    (tanggal, diubah)
}

/// Susun tabel checklist dengan filter sama dengan daftar (`tahun`, `kegiatan_id`, `search`).
pub(crate) async fn checklist_table(
    pool: &MySqlPool,
    query: &HashMap<String, String>,
    konteks: Konteks,
) -> Result<ChecklistTable, ApiError> {
    let columns = items_in_context(pool, konteks.nama())
        .await
        .map_err(internal)?;
    let baris = match konteks {
        Konteks::Pekerjaan => pekerjaan_rows(pool, query).await?,
        Konteks::PostPekerjaan => post_pekerjaan_rows(pool, query).await?,
    };

    let mut headings: Vec<String> = vec!["No".into(), "Nama Paket".into(), "Kegiatan".into()];
    headings.extend(columns.iter().map(|c| c.name.clone()));
    headings.push("Tanggal Update Terakhir".into());
    headings.push("Diubah Oleh".into());

    // Preload checks dan nama pengubah untuk semua baris ekspor sekaligus
    // (query IN per chunk), bukan per baris dan per sel.
    let baris_ids: Vec<u64> = baris.iter().map(|p| p.id).collect();
    let checks_map = checks_for_many(pool, &baris_ids)
        .await
        .map_err(internal)?;
    let user_ids: Vec<u64> = checks_map
        .values()
        .flat_map(|list| list.iter().filter_map(|c| c.checked_by))
        .collect();
    let names = user_names(pool, &user_ids).await.map_err(internal)?;

    let mut rows = Vec::with_capacity(baris.len());
    for (i, p) in baris.iter().enumerate() {
        let checks: &[CheckRow] = checks_map.get(&p.id).map(Vec::as_slice).unwrap_or(&[]);
        let mut row = vec![
            (i + 1).to_string(),
            p.nama_paket.clone(),
            p.kegiatan.clone(),
        ];

        for sel in sel_checklist(checks, &columns, &names) {
            row.push(sel.teks);
        }

        let (tanggal, diubah) = pembaruan_terakhir(checks, &names);
        row.push(tanggal);
        row.push(diubah);
        rows.push(row);
    }

    Ok(ChecklistTable {
        headings,
        rows,
        groups: None,
    })
}

/// Berkas Excel dari tabel checklist: baris judul di baris pertama, lalu data.
pub(crate) fn excel_bytes(table: &ChecklistTable) -> Result<Vec<u8>, ApiError> {
    let bold = Format::new().set_bold();
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    for (col, h) in table.headings.iter().enumerate() {
        ws.write_string_with_format(0, col as u16, h.as_str(), &bold)
            .map_err(internal)?;
    }
    for (i, row) in table.rows.iter().enumerate() {
        let r = (i + 1) as u32;
        for (col, cell) in row.iter().enumerate() {
            if col == 0 {
                ws.write_number(r, 0, (i + 1) as f64).map_err(internal)?;
            } else {
                ws.write_string(r, col as u16, cell.as_str())
                    .map_err(internal)?;
            }
        }
    }
    // Catatan disclaimer di bawah tabel (sesudah satu baris kosong), lalu
    // footer cetak pada lembar. Struktur kolom data tidak diubah.
    let last_col = table.headings.len().saturating_sub(1) as u16;
    tulis_catatan(ws, table.rows.len() as u32 + 2, last_col).map_err(internal)?;
    dengan_footer_cetak(wb.save_to_buffer().map_err(internal)?).map_err(internal)
}

/// Respons unduhan Excel dengan nama berkas `{prefix}_{waktu}.xlsx`.
fn lampiran_excel(prefix: &str, bytes: Vec<u8>) -> Response {
    let filename = format!(
        "{prefix}_{}.xlsx",
        chrono::Utc::now().format("%Y%m%d_%H%M%S")
    );
    (
        [
            (header::CONTENT_TYPE, XLSX_MIME.to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        bytes,
    )
        .into_response()
}

/// `GET /api/pekerjaan-checklist/export/excel`: filter sama dengan daftar (`tahun`, `kegiatan_id`, `search`).
pub async fn export_excel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    require_full_access(&state, &headers).await?;
    let table = checklist_table(&state.pool, &query, Konteks::Pekerjaan).await?;
    Ok(lampiran_excel("checklist_pekerjaan", excel_bytes(&table)?))
}

/// `GET /api/post-pekerjaan-checklist/export/excel`: sama seperti ekspor pekerjaan, untuk post pekerjaan.
pub async fn export_post_excel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    require_full_access(&state, &headers).await?;
    let table = checklist_table(&state.pool, &query, Konteks::PostPekerjaan).await?;
    Ok(lampiran_excel("post_pekerjaan", excel_bytes(&table)?))
}

// ── Laporan gabungan checklist + post pekerjaan ─────────────────────────────

/// Keterangan yang menyertai laporan gabungan Excel.
pub(crate) const KETERANGAN_GABUNGAN: &str =
    "Kolom Post Pekerjaan hanya berlaku untuk pekerjaan yang sudah berkontrak; \
     pekerjaan yang belum berkontrak ditandai strip dan persen totalnya dihitung dari checklist pekerjaan saja.";

/// Keterangan yang menyertai laporan gabungan PDF. Berbeda dari Excel: PDF hanya
/// memuat paket berkontrak yang tidak batal, tanpa ringkasan persen dan tanpa
/// kolom pembaruan terakhir, diganti kolom Keterangan Lengkap.
pub(crate) const KETERANGAN_GABUNGAN_PDF: &str =
    "Hanya paket berkontrak yang tidak batal yang ditampilkan. Keterangan Lengkap \
     bernilai Ya bila semua item checklist pekerjaan dan post pekerjaan sudah Ya.";

/// Catatan tercetak di bawah tabel PDF gabungan, sebelum footer disclaimer.
pub(crate) const CATATAN_UJI_KUALITAS_PDF: &str =
    "Catatan: Untuk sub bidang Sanitasi, uji kualitas air tidak diperlukan. \
     Untuk sub bidang Air Minum, periksa kembali RAB terkait uji kualitas air.";

/// Item uji kualitas air. Nama item checklist diatur di database
/// (`tbl_checklist_items.name`), jadi dikenali dari namanya: mengandung
/// "uji" dan "kualitas" (misalnya "Uji Kualitas" atau "Uji Kualitas Air"),
/// di konteks checklist pekerjaan maupun post pekerjaan.
fn item_uji_kualitas(nama: &str) -> bool {
    let lower = nama.to_lowercase();
    lower.contains("uji") && lower.contains("kualitas")
}

/// Satu baris mentah laporan gabungan, sebelum persen dihitung.
pub(crate) struct BarisGabunganMentah {
    pub nama_paket: String,
    pub kegiatan: String,
    /// Nama pengawas (`tbl_pekerjaan.pengawas_id` ke `pengawas.nama`); "-" bila kosong.
    pub pengawas: String,
    /// Nama pendamping (`tbl_pekerjaan.pendamping_id` ke tabel `pengawas` yang sama).
    pub pendamping: String,
    pub berkontrak: bool,
    /// Paket batal: `tbl_pekerjaan.status = 'canceled'` (status NULL dihitung aktif,
    /// sama dengan filter `active` pada daftar pekerjaan).
    pub batal: bool,
    /// `tbl_kegiatan.sub_bidang` kegiatan paket, misalnya "Air Minum" atau "Sanitasi".
    pub sub_bidang: Option<String>,
    pub checklist: Vec<SelChecklist>,
    pub post: Vec<SelChecklist>,
    pub tanggal_update: String,
    pub diubah_oleh: String,
}

/// Satu baris laporan gabungan: sel kedua konteks dan persen ringkasannya (pecahan 0..=1).
pub(crate) struct BarisGabungan {
    pub nama_paket: String,
    /// Label sub kegiatan kelompok baris ini ("Tanpa Sub Kegiatan" bila kosong).
    pub kegiatan: String,
    pub pengawas: String,
    pub pendamping: String,
    pub berkontrak: bool,
    pub batal: bool,
    /// Sub bidang Sanitasi: item uji kualitas air tidak diperlukan, jadi
    /// dikecualikan dari Keterangan Lengkap dan selnya "Tidak perlu" di PDF.
    pub sanitasi: bool,
    /// Semua item checklist dan post sudah Ya. Hanya dipakai kolom
    /// Keterangan Lengkap pada PDF; Excel tetap memakai persen.
    pub lengkap: bool,
    pub sel_checklist: Vec<String>,
    pub sel_post: Vec<String>,
    pub persen_checklist: Option<f64>,
    pub persen_post: Option<f64>,
    pub persen_total: Option<f64>,
    pub tanggal_update: String,
    pub diubah_oleh: String,
}

/// Format sheet Excel laporan gabungan, dipilih lewat query `format_sheet`.
/// Hanya berlaku untuk Excel gabungan; PDF gabungan dan ekspor konteks
/// tunggal tidak mengenal opsi ini.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FormatSheetGabungan {
    /// Seluruh pekerjaan dalam satu sheet "Checklist Pekerjaan", dengan
    /// kolom Sub Kegiatan supaya bisa difilter.
    SatuSheet,
    /// Satu sheet per sub kegiatan, tanpa kolom Sub Kegiatan. Bawaan bila
    /// `format_sheet` tidak dikirim, sama dengan perilaku sebelumnya.
    PerSubKegiatan,
}

impl FormatSheetGabungan {
    pub(crate) fn dari_query(query: &HashMap<String, String>) -> Result<Self, ApiError> {
        match query.get("format_sheet").map(|v| v.trim()) {
            None | Some("") | Some("per_sub_kegiatan") => Ok(Self::PerSubKegiatan),
            Some("satu_sheet") => Ok(Self::SatuSheet),
            Some(_) => Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Parameter format_sheet harus satu_sheet atau per_sub_kegiatan.",
            )),
        }
    }

    /// Jumlah kolom identitas sebelum kolom item checklist: No, Nama Paket,
    /// (Sub Kegiatan pada format satu sheet), Nama Pengawas, Nama Pendamping.
    fn kolom_awal(self) -> usize {
        match self {
            Self::SatuSheet => 5,
            Self::PerSubKegiatan => 4,
        }
    }
}

/// Tabel laporan gabungan: satu baris per pekerjaan, kolom item kedua konteks berdampingan.
pub(crate) struct TabelGabungan {
    pub item_checklist: Vec<String>,
    pub item_post: Vec<String>,
    pub rows: Vec<BarisGabungan>,
}

impl TabelGabungan {
    pub(crate) fn headings(&self) -> Vec<String> {
        self.headings_excel(FormatSheetGabungan::PerSubKegiatan)
    }

    /// Judul kolom Excel gabungan. Format per sub kegiatan tanpa kolom Sub
    /// Kegiatan (sub kegiatan menjadi nama sheet); format satu sheet
    /// menyisipkan kolom Sub Kegiatan sesudah Nama Paket, sebelum Nama
    /// Pengawas dan Nama Pendamping, supaya bisa difilter.
    pub(crate) fn headings_excel(&self, format: FormatSheetGabungan) -> Vec<String> {
        let mut headings: Vec<String> = vec!["No".into(), "Nama Paket".into()];
        if format == FormatSheetGabungan::SatuSheet {
            headings.push("Sub Kegiatan".into());
        }
        headings.push("Nama Pengawas".into());
        headings.push("Nama Pendamping".into());
        headings.extend(self.item_checklist.iter().cloned());
        headings.extend(self.item_post.iter().cloned());
        headings.push("% Checklist".into());
        headings.push("% Post".into());
        headings.push("% Total".into());
        headings.push("Tanggal Update Terakhir".into());
        headings.push("Diubah Oleh".into());
        headings
    }

    /// Kelompok kolom untuk header dua baris: (label, kolom awal, jumlah kolom).
    pub(crate) fn groups(&self) -> Vec<(String, usize, usize)> {
        self.groups_excel(FormatSheetGabungan::PerSubKegiatan)
    }

    /// Kelompok kolom header dua baris Excel gabungan, bergeser mengikuti
    /// kolom Sub Kegiatan pada format satu sheet.
    pub(crate) fn groups_excel(&self, format: FormatSheetGabungan) -> Vec<(String, usize, usize)> {
        let awal = format.kolom_awal();
        let n_check = self.item_checklist.len();
        let n_post = self.item_post.len();
        vec![
            (String::new(), 0, awal),
            ("Checklist Pekerjaan".into(), awal, n_check),
            ("Post Pekerjaan".into(), awal + n_check, n_post),
            ("Ringkasan".into(), awal + n_check + n_post, 3),
            ("Pembaruan Terakhir".into(), awal + 3 + n_check + n_post, 2),
        ]
        .into_iter()
        .filter(|(_, _, span)| *span > 0)
        .collect()
    }

    /// Judul kolom PDF: tanpa Ringkasan dan Pembaruan Terakhir, ditutup kolom
    /// Keterangan Lengkap. Judul Excel (`headings`) tidak berubah.
    pub(crate) fn pdf_headings(&self) -> Vec<String> {
        let mut headings: Vec<String> = vec![
            "No".into(),
            "Nama Paket".into(),
            "Nama Pengawas".into(),
            "Nama Pendamping".into(),
        ];
        headings.extend(self.item_checklist.iter().cloned());
        headings.extend(self.item_post.iter().cloned());
        headings.push("Keterangan Lengkap".into());
        headings
    }

    /// Kelompok kolom header dua baris untuk PDF.
    pub(crate) fn pdf_groups(&self) -> Vec<(String, usize, usize)> {
        let n_check = self.item_checklist.len();
        let n_post = self.item_post.len();
        vec![
            (String::new(), 0, 4),
            ("Checklist Pekerjaan".into(), 4, n_check),
            ("Post Pekerjaan".into(), 4 + n_check, n_post),
            (String::new(), 4 + n_check + n_post, 1),
        ]
        .into_iter()
        .filter(|(_, _, span)| *span > 0)
        .collect()
    }

    /// Baris-baris laporan dikelompokkan per sub kegiatan, mengikuti urutan
    /// baris yang sudah terurut sub kegiatan lalu id paket.
    pub(crate) fn kelompok_sub_kegiatan(&self) -> Vec<(String, Vec<&BarisGabungan>)> {
        let mut hasil: Vec<(String, Vec<&BarisGabungan>)> = Vec::new();
        for row in &self.rows {
            match hasil.last_mut() {
                Some((label, rows)) if *label == row.kegiatan => rows.push(row),
                _ => hasil.push((row.kegiatan.clone(), vec![row])),
            }
        }
        hasil
    }

    /// Seksi teks untuk PDF: satu seksi per sub kegiatan, hanya paket
    /// berkontrak yang tidak batal, ditutup Keterangan Lengkap Ya/Tidak.
    /// Penomoran mulai lagi dari 1 di tiap seksi, dan sub kegiatan yang
    /// sesudah penyaringan tidak punya baris tidak ditampilkan. Excel
    /// memakai `kelompok_sub_kegiatan` apa adanya, jadi baris batal dan
    /// belum berkontrak tetap tampil di Excel seperti sebelumnya.
    pub(crate) fn pdf_seksi(&self) -> Vec<(String, Vec<Vec<String>>)> {
        self.kelompok_sub_kegiatan()
            .into_iter()
            .filter_map(|(label, rows)| {
                let tampil: Vec<Vec<String>> = rows
                    .into_iter()
                    .filter(|r| r.berkontrak && !r.batal)
                    .enumerate()
                    .map(|(i, r)| {
                        let mut row = vec![
                            (i + 1).to_string(),
                            r.nama_paket.clone(),
                            r.pengawas.clone(),
                            r.pendamping.clone(),
                        ];
                        // Khusus PDF: sel uji kualitas air paket sanitasi
                        // ditandai tidak perlu. Sel Excel utuh.
                        let sel = |items: &[String], cells: &[String]| {
                            items
                                .iter()
                                .zip(cells)
                                .map(|(nama, teks)| {
                                    if r.sanitasi && item_uji_kualitas(nama) {
                                        "Tidak perlu".to_string()
                                    } else {
                                        teks.clone()
                                    }
                                })
                                .collect::<Vec<_>>()
                        };
                        row.extend(sel(&self.item_checklist, &r.sel_checklist));
                        row.extend(sel(&self.item_post, &r.sel_post));
                        row.push(if r.lengkap { "Ya" } else { "Tidak" }.into());
                        row
                    })
                    .collect();
                (!tampil.is_empty()).then_some((label, tampil))
            })
            .collect()
    }

    /// Semua baris teks PDF berurutan seksi, untuk total baris di meta.
    pub(crate) fn pdf_total_baris(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| r.berkontrak && !r.batal)
            .count()
    }
}

/// Label kelompok sub kegiatan. Nama kosong atau "-" (bawaan baris tanpa
/// kegiatan) dikelompokkan sebagai "Tanpa Sub Kegiatan", sama di Excel dan PDF.
pub(crate) fn label_sub_kegiatan(kegiatan: &str) -> String {
    let bersih = kegiatan.trim();
    if bersih.is_empty() || bersih == "-" {
        "Tanpa Sub Kegiatan".into()
    } else {
        bersih.to_string()
    }
}

fn persen(tercentang: usize, total: usize) -> Option<f64> {
    (total > 0).then(|| tercentang as f64 / total as f64)
}

/// Gabungkan baris mentah menjadi tabel laporan. Pekerjaan yang belum berkontrak: sel post
/// strip, persen post kosong, dan persen total hanya dari item checklist pekerjaan.
pub(crate) fn susun_tabel_gabungan(
    item_checklist: Vec<String>,
    item_post: Vec<String>,
    mentah: Vec<BarisGabunganMentah>,
) -> TabelGabungan {
    let mut rows: Vec<BarisGabungan> = mentah
        .into_iter()
        .map(|m| {
            let check_tercentang = m.checklist.iter().filter(|s| s.tercentang).count();
            let persen_checklist = persen(check_tercentang, m.checklist.len());
            // Sub bidang dari kegiatan: "Sanitasi" berarti uji kualitas air
            // tidak diperlukan. Air Minum tidak ada pengecualian otomatis.
            let sanitasi = m
                .sub_bidang
                .as_deref()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("sanitasi"));
            let dikecualikan = |nama: &String| sanitasi && item_uji_kualitas(nama);
            // Lengkap hanya bila ada item yang berlaku dan semuanya
            // tercentang, di kedua konteks. Paket belum berkontrak tidak
            // pernah lengkap karena item post-nya belum berlaku.
            let ada_item_berlaku = item_checklist.iter().any(|n| !dikecualikan(n))
                || item_post.iter().any(|n| !dikecualikan(n));
            let lengkap = m.berkontrak
                && ada_item_berlaku
                && m.checklist
                    .iter()
                    .zip(item_checklist.iter())
                    .all(|(s, nama)| dikecualikan(nama) || s.tercentang)
                && m.post
                    .iter()
                    .zip(item_post.iter())
                    .all(|(s, nama)| dikecualikan(nama) || s.tercentang);
            let (sel_post, persen_post, persen_total) = if m.berkontrak {
                let post_tercentang = m.post.iter().filter(|s| s.tercentang).count();
                (
                    m.post.into_iter().map(|s| s.teks).collect(),
                    persen(post_tercentang, item_post.len()),
                    persen(
                        check_tercentang + post_tercentang,
                        m.checklist.len() + item_post.len(),
                    ),
                )
            } else {
                (
                    vec!["-".to_string(); item_post.len()],
                    None,
                    persen_checklist,
                )
            };
            BarisGabungan {
                nama_paket: m.nama_paket,
                kegiatan: label_sub_kegiatan(&m.kegiatan),
                pengawas: m.pengawas,
                pendamping: m.pendamping,
                berkontrak: m.berkontrak,
                batal: m.batal,
                sanitasi,
                lengkap,
                sel_checklist: m.checklist.into_iter().map(|s| s.teks).collect(),
                sel_post,
                persen_checklist,
                persen_post,
                persen_total,
                tanggal_update: m.tanggal_update,
                diubah_oleh: m.diubah_oleh,
            }
        })
        .collect();
    // Urut sub kegiatan lalu paket: sort stabil mempertahankan urutan id
    // paket di dalam sub kegiatan yang sama. "Tanpa Sub Kegiatan" di akhir.
    rows.sort_by(|a, b| {
        let kunci = |r: &BarisGabungan| {
            (
                r.kegiatan == "Tanpa Sub Kegiatan",
                r.kegiatan.to_lowercase(),
            )
        };
        kunci(a).cmp(&kunci(b))
    });
    TabelGabungan {
        item_checklist,
        item_post,
        rows,
    }
}

/// Baca tabel laporan gabungan: semua pekerjaan sesuai filter checklist pekerjaan
/// (`tahun`, `kegiatan_id`, `search`), urut `id`, dengan penanda sudah berkontrak.
pub(crate) async fn tabel_gabungan(
    pool: &MySqlPool,
    query: &HashMap<String, String>,
) -> Result<TabelGabungan, ApiError> {
    let item_checklist = items_in_context(pool, Konteks::Pekerjaan.nama())
        .await
        .map_err(internal)?;
    let item_post = items_in_context(pool, Konteks::PostPekerjaan.nama())
        .await
        .map_err(internal)?;

    let filter = PekerjaanFilter::from_query(query);
    let mut qb = QueryBuilder::<MySql>::new(
        "SELECT p.id, p.nama_paket, p.status, k.nama_sub_kegiatan, k.sub_bidang, \
         pg.nama AS nama_pengawas, pd.nama AS nama_pendamping, \
         EXISTS (SELECT 1 FROM kontrak_pekerjaan kp WHERE kp.pekerjaan_id = p.id) AS berkontrak \
         FROM tbl_pekerjaan p LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
         LEFT JOIN pengawas pg ON pg.id = p.pengawas_id \
         LEFT JOIN pengawas pd ON pd.id = p.pendamping_id WHERE 1=1",
    );
    if let Some(t) = &filter.tahun {
        qb.push(" AND k.tahun_anggaran = ").push_bind(t.clone());
    }
    if let Some(g) = &filter.kegiatan_id {
        qb.push(" AND p.kegiatan_id = ").push_bind(g.clone());
    }
    if let Some(s) = &filter.search {
        qb.push(" AND p.nama_paket LIKE ")
            .push_bind(format!("%{s}%"));
    }
    qb.push(" ORDER BY p.id");
    let rows = qb.build().fetch_all(pool).await.map_err(internal)?;

    // Preload checks dan nama pengubah semua baris sekaligus (query IN).
    let all_ids: Vec<u64> = rows
        .iter()
        .map(|r| r.try_get::<u64, _>("id").map_err(internal))
        .collect::<Result<_, _>>()?;
    let checks_map = checks_for_many(pool, &all_ids).await.map_err(internal)?;
    let user_ids: Vec<u64> = checks_map
        .values()
        .flat_map(|list| list.iter().filter_map(|c| c.checked_by))
        .collect();
    let names = user_names(pool, &user_ids).await.map_err(internal)?;

    let mut mentah = Vec::with_capacity(rows.len());
    for r in &rows {
        let pid: u64 = r.try_get("id").map_err(internal)?;
        let checks: &[CheckRow] = checks_map.get(&pid).map(Vec::as_slice).unwrap_or(&[]);
        let (tanggal_update, diubah_oleh) = pembaruan_terakhir(checks, &names);
        mentah.push(BarisGabunganMentah {
            nama_paket: r
                .try_get::<Option<String>, _>("nama_paket")
                .map_err(internal)?
                .unwrap_or_default(),
            kegiatan: r
                .try_get::<Option<String>, _>("nama_sub_kegiatan")
                .map_err(internal)?
                .unwrap_or_else(|| "-".into()),
            pengawas: r
                .try_get::<Option<String>, _>("nama_pengawas")
                .map_err(internal)?
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "-".into()),
            pendamping: r
                .try_get::<Option<String>, _>("nama_pendamping")
                .map_err(internal)?
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| "-".into()),
            berkontrak: r.try_get::<bool, _>("berkontrak").map_err(internal)?,
            // Paket batal: status 'canceled'; NULL dihitung aktif.
            batal: r
                .try_get::<Option<String>, _>("status")
                .map_err(internal)?
                .as_deref()
                == Some("canceled"),
            sub_bidang: r
                .try_get::<Option<String>, _>("sub_bidang")
                .map_err(internal)?,
            checklist: sel_checklist(checks, &item_checklist, &names),
            post: sel_checklist(checks, &item_post, &names),
            tanggal_update,
            diubah_oleh,
        });
    }

    Ok(susun_tabel_gabungan(
        item_checklist.into_iter().map(|i| i.name).collect(),
        item_post.into_iter().map(|i| i.name).collect(),
        mentah,
    ))
}

/// Nama sheet Excel dari nama sub kegiatan: karakter terlarang
/// (\ / ? * [ ] :) diganti spasi, dipotong 31 karakter, dan nama yang
/// setelah dipotong bentrok diberi pembeda " (2)", " (3)", dan seterusnya.
/// Perbandingan bentrok tidak peka huruf besar/kecil, seperti Excel.
pub(crate) fn nama_sheet(label: &str, terpakai: &mut std::collections::HashSet<String>) -> String {
    let bersih: String = label
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | '?' | '*' | '[' | ']' | ':') || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    let bersih = bersih.split_whitespace().collect::<Vec<_>>().join(" ");
    let bersih = bersih.trim_matches('\'').trim().to_string();
    let dasar = if bersih.is_empty() || bersih.eq_ignore_ascii_case("history") {
        "Sub Kegiatan".to_string()
    } else {
        bersih
    };
    let potong = |teks: &str, maks: usize| -> String {
        teks.chars()
            .take(maks)
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    let mut kandidat = potong(&dasar, 31);
    let mut nomor = 2;
    while !terpakai.insert(kandidat.to_lowercase()) {
        let akhiran = format!(" ({nomor})");
        kandidat = format!("{}{akhiran}", potong(&dasar, 31 - akhiran.len()));
        nomor += 1;
    }
    kandidat
}

/// Berkas Excel laporan gabungan: header kelompok dua baris (merge cell),
/// persen sebagai angka asli berformat persen, freeze pane, filter pada
/// baris judul item, keterangan dan disclaimer di tiap sheet. Format
/// `PerSubKegiatan` satu sheet per sub kegiatan seperti sebelumnya; format
/// `SatuSheet` seluruh pekerjaan dalam satu sheet "Checklist Pekerjaan"
/// dengan kolom Sub Kegiatan dan nomor urut global, urutan baris mengikuti
/// pengelompokan sub kegiatan ("Tanpa Sub Kegiatan" terakhir). Tanpa baris
/// sama sekali, satu sheet kosong "Checklist Pekerjaan" seperti sebelumnya.
pub(crate) fn excel_bytes_gabungan(
    table: &TabelGabungan,
    format: FormatSheetGabungan,
) -> Result<Vec<u8>, ApiError> {
    let headings = table.headings_excel(format);
    let last_col = (headings.len() - 1) as u16;
    let header_format = Format::new()
        .set_bold()
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter)
        .set_text_wrap();
    let persen_format = Format::new().set_num_format("0.0%");
    let tengah = Format::new().set_align(FormatAlign::Center);

    // (label sub kegiatan untuk keterangan, baris-barisnya). Label `None`
    // berarti sheet "Checklist Pekerjaan": format satu sheet, atau format
    // per sub kegiatan tanpa baris sama sekali.
    let lembar: Vec<(Option<String>, Vec<&BarisGabungan>)> = match format {
        FormatSheetGabungan::SatuSheet => {
            vec![(None, table.rows.iter().collect())]
        }
        FormatSheetGabungan::PerSubKegiatan => {
            let kelompok = table.kelompok_sub_kegiatan();
            if kelompok.is_empty() {
                vec![(None, Vec::new())]
            } else {
                kelompok
                    .into_iter()
                    .map(|(label, rows)| (Some(label), rows))
                    .collect()
            }
        }
    };

    let awal = format.kolom_awal();
    let n_check = table.item_checklist.len();
    let n_post = table.item_post.len();
    let persen_col = awal + n_check + n_post;

    let mut wb = Workbook::new();
    let mut nama_terpakai = std::collections::HashSet::new();
    for (label, rows) in &lembar {
        let ws = wb.add_worksheet();
        let nama = match label {
            Some(label) => nama_sheet(label, &mut nama_terpakai),
            None => "Checklist Pekerjaan".to_string(),
        };
        ws.set_name(&nama).map_err(internal)?;

        // Baris 0: header kelompok; baris 1: judul tiap kolom.
        for (grup, start, span) in table.groups_excel(format) {
            if grup.is_empty() {
                continue;
            }
            let first = start as u16;
            let last = (start + span - 1) as u16;
            if span > 1 {
                ws.merge_range(0, first, 0, last, &grup, &header_format)
                    .map_err(internal)?;
            } else {
                ws.write_string_with_format(0, first, &grup, &header_format)
                    .map_err(internal)?;
            }
        }
        for (col, h) in headings.iter().enumerate() {
            ws.write_string_with_format(1, col as u16, h.as_str(), &header_format)
                .map_err(internal)?;
        }

        for (i, row) in rows.iter().enumerate() {
            let r = (i + 2) as u32;
            ws.write_number(r, 0, (i + 1) as f64).map_err(internal)?;
            ws.write_string(r, 1, &row.nama_paket).map_err(internal)?;
            if format == FormatSheetGabungan::SatuSheet {
                // `kegiatan` sudah berlabel "Tanpa Sub Kegiatan" bila
                // kosong, jadi kolom ini tidak pernah kosong dan bisa
                // difilter apa adanya.
                ws.write_string(r, 2, &row.kegiatan).map_err(internal)?;
            }
            ws.write_string(r, (awal - 2) as u16, &row.pengawas)
                .map_err(internal)?;
            ws.write_string(r, (awal - 1) as u16, &row.pendamping)
                .map_err(internal)?;
            for (j, sel) in row
                .sel_checklist
                .iter()
                .chain(row.sel_post.iter())
                .enumerate()
            {
                ws.write_string(r, (awal + j) as u16, sel)
                    .map_err(internal)?;
            }
            for (j, p) in [row.persen_checklist, row.persen_post, row.persen_total]
                .iter()
                .enumerate()
            {
                let col = (persen_col + j) as u16;
                match p {
                    Some(p) => ws
                        .write_number_with_format(r, col, *p, &persen_format)
                        .map_err(internal)?,
                    None => ws
                        .write_string_with_format(r, col, "-", &tengah)
                        .map_err(internal)?,
                };
            }
            ws.write_string(r, (persen_col + 3) as u16, &row.tanggal_update)
                .map_err(internal)?;
            ws.write_string(r, (persen_col + 4) as u16, &row.diubah_oleh)
                .map_err(internal)?;
        }

        // Keterangan di bawah tabel; nama sub kegiatan utuh ikut ditulis
        // karena nama sheet bisa terpotong 31 karakter.
        let keterangan = match label {
            Some(label) => format!("Sub Kegiatan: {label}. {KETERANGAN_GABUNGAN}"),
            None => KETERANGAN_GABUNGAN.to_string(),
        };
        let note_row = (rows.len() + 3) as u32;
        ws.merge_range(
            note_row,
            0,
            note_row,
            last_col,
            &keterangan,
            &Format::new().set_text_wrap(),
        )
        .map_err(internal)?;
        ws.set_row_height(note_row, 30).map_err(internal)?;

        ws.set_column_width(0, 6).map_err(internal)?;
        ws.set_column_width(1, 48).map_err(internal)?;
        if format == FormatSheetGabungan::SatuSheet {
            ws.set_column_width(2, 36).map_err(internal)?;
        }
        ws.set_column_width((awal - 2) as u16, 24)
            .map_err(internal)?;
        ws.set_column_width((awal - 1) as u16, 24)
            .map_err(internal)?;
        for col in awal..(awal + n_check + n_post) {
            ws.set_column_width(col as u16, 22).map_err(internal)?;
        }
        for col in persen_col..(persen_col + 3) {
            ws.set_column_width(col as u16, 13).map_err(internal)?;
        }
        ws.set_column_width((persen_col + 3) as u16, 22)
            .map_err(internal)?;
        ws.set_column_width((persen_col + 4) as u16, 20)
            .map_err(internal)?;

        // Catatan disclaimer di bawah keterangan gabungan, lalu footer
        // cetak pada semua lembar. Struktur kolom data tidak diubah.
        tulis_catatan(ws, note_row + 1, last_col).map_err(internal)?;

        ws.set_freeze_panes(2, awal as u16).map_err(internal)?;
        if !rows.is_empty() {
            ws.autofilter(1, 0, (rows.len() + 1) as u32, last_col)
                .map_err(internal)?;
        }
    }
    dengan_footer_cetak(wb.save_to_buffer().map_err(internal)?).map_err(internal)
}

/// `GET /api/pekerjaan-checklist/export/gabungan/excel`: laporan gabungan checklist dan post
/// pekerjaan, filter dan gate sama dengan ekspor checklist. Query
/// `format_sheet=satu_sheet` menaruh seluruh pekerjaan dalam satu sheet
/// dengan kolom Sub Kegiatan; `format_sheet=per_sub_kegiatan` (bawaan bila
/// tidak dikirim) satu sheet per sub kegiatan seperti sebelumnya. Nilai
/// lain ditolak 400.
pub async fn export_gabungan_excel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    require_full_access(&state, &headers).await?;
    let format = FormatSheetGabungan::dari_query(&query)?;
    let table = tabel_gabungan(&state.pool, &query).await?;
    Ok(lampiran_excel(
        "checklist_pekerjaan_gabungan",
        excel_bytes_gabungan(&table, format)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(tercentang: bool) -> SelChecklist {
        SelChecklist {
            tercentang,
            teks: if tercentang {
                "Ya".into()
            } else {
                "Tidak".into()
            },
        }
    }

    fn mentah(
        nama_paket: &str,
        berkontrak: bool,
        batal: bool,
        checklist: Vec<bool>,
        post: Vec<bool>,
    ) -> BarisGabunganMentah {
        mentah_sub_bidang(nama_paket, berkontrak, batal, "Air Minum", checklist, post)
    }

    fn mentah_kegiatan(
        nama_paket: &str,
        kegiatan: &str,
        berkontrak: bool,
        batal: bool,
        sub_bidang: &str,
        checklist: Vec<bool>,
        post: Vec<bool>,
    ) -> BarisGabunganMentah {
        BarisGabunganMentah {
            nama_paket: nama_paket.into(),
            kegiatan: kegiatan.into(),
            pengawas: "Pengawas Contoh".into(),
            pendamping: "Pendamping Contoh".into(),
            berkontrak,
            batal,
            sub_bidang: Some(sub_bidang.into()),
            checklist: checklist.into_iter().map(sel).collect(),
            post: post.into_iter().map(sel).collect(),
            tanggal_update: "01/02/2026 10:00".into(),
            diubah_oleh: "Budi".into(),
        }
    }

    fn mentah_sub_bidang(
        nama_paket: &str,
        berkontrak: bool,
        batal: bool,
        sub_bidang: &str,
        checklist: Vec<bool>,
        post: Vec<bool>,
    ) -> BarisGabunganMentah {
        mentah_kegiatan(
            nama_paket,
            "Kegiatan A",
            berkontrak,
            batal,
            sub_bidang,
            checklist,
            post,
        )
    }

    fn contoh() -> TabelGabungan {
        susun_tabel_gabungan(
            vec!["SPK".into(), "BAST".into()],
            vec!["Serah Terima".into(), "Pemeliharaan".into()],
            vec![
                BarisGabunganMentah {
                    nama_paket: "Paket berkontrak".into(),
                    kegiatan: "Kegiatan A".into(),
                    pengawas: "Sari Pengawas".into(),
                    pendamping: "-".into(),
                    berkontrak: true,
                    batal: false,
                    sub_bidang: Some("Air Minum".into()),
                    checklist: vec![sel(true), sel(true)],
                    post: vec![sel(true), sel(false)],
                    tanggal_update: "01/02/2026 10:00".into(),
                    diubah_oleh: "Budi".into(),
                },
                BarisGabunganMentah {
                    nama_paket: "Paket belum berkontrak".into(),
                    kegiatan: "Kegiatan B".into(),
                    pengawas: "-".into(),
                    pendamping: "Dedi Pendamping".into(),
                    berkontrak: false,
                    batal: false,
                    sub_bidang: Some("Air Minum".into()),
                    checklist: vec![sel(true), sel(false)],
                    post: vec![sel(false), sel(false)],
                    tanggal_update: "-".into(),
                    diubah_oleh: "-".into(),
                },
            ],
        )
    }

    /// Isi satu bagian berkas xlsx (zip) sebagai teks, untuk memeriksa
    /// nama sheet, shared strings, dan xml lembar hasil ekspor.
    fn bagian_xlsx(bytes: &[u8], nama: &str) -> String {
        use std::io::Read;
        let mut ar = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
        let mut isi = String::new();
        ar.by_name(nama).unwrap().read_to_string(&mut isi).unwrap();
        isi
    }

    #[test]
    fn gabungan_persen_berkontrak_dan_belum() {
        let t = contoh();
        let berkontrak = &t.rows[0];
        assert_eq!(berkontrak.persen_checklist, Some(1.0));
        assert_eq!(berkontrak.persen_post, Some(0.5));
        assert_eq!(berkontrak.persen_total, Some(0.75));

        let belum = &t.rows[1];
        assert_eq!(belum.sel_post, vec!["-".to_string(), "-".to_string()]);
        assert_eq!(belum.persen_post, None);
        // Total tidak dihukum kolom post: sama dengan persen checklist.
        assert_eq!(belum.persen_checklist, Some(0.5));
        assert_eq!(belum.persen_total, Some(0.5));
    }

    #[test]
    fn gabungan_item_kosong_persen_kosong() {
        let t = susun_tabel_gabungan(
            vec![],
            vec![],
            vec![BarisGabunganMentah {
                nama_paket: "Paket".into(),
                kegiatan: "-".into(),
                pengawas: "-".into(),
                pendamping: "-".into(),
                berkontrak: true,
                batal: false,
                sub_bidang: Some("Air Minum".into()),
                checklist: vec![],
                post: vec![],
                tanggal_update: "-".into(),
                diubah_oleh: "-".into(),
            }],
        );
        assert_eq!(t.rows[0].persen_checklist, None);
        assert_eq!(t.rows[0].persen_post, None);
        assert_eq!(t.rows[0].persen_total, None);
        assert_eq!(
            t.headings(),
            vec![
                "No",
                "Nama Paket",
                "Nama Pengawas",
                "Nama Pendamping",
                "% Checklist",
                "% Post",
                "% Total",
                "Tanggal Update Terakhir",
                "Diubah Oleh"
            ]
        );
    }

    #[test]
    fn gabungan_headings_dan_groups() {
        let t = contoh();
        assert_eq!(
            t.headings(),
            vec![
                "No",
                "Nama Paket",
                "Nama Pengawas",
                "Nama Pendamping",
                "SPK",
                "BAST",
                "Serah Terima",
                "Pemeliharaan",
                "% Checklist",
                "% Post",
                "% Total",
                "Tanggal Update Terakhir",
                "Diubah Oleh"
            ]
        );
        assert_eq!(
            t.groups(),
            vec![
                (String::new(), 0, 4),
                ("Checklist Pekerjaan".to_string(), 4, 2),
                ("Post Pekerjaan".to_string(), 6, 2),
                ("Ringkasan".to_string(), 8, 3),
                ("Pembaruan Terakhir".to_string(), 11, 2),
            ]
        );
    }

    #[test]
    fn gabungan_pdf_tanpa_ringkasan_dan_pembaruan_terakhir() {
        let t = susun_tabel_gabungan(
            vec!["SPK".into(), "BAST".into()],
            vec!["Serah Terima".into(), "Pemeliharaan".into()],
            vec![
                // Berkontrak aktif, semua item Ya: tampil, Lengkap Ya.
                mentah(
                    "Paket lengkap",
                    true,
                    false,
                    vec![true, true],
                    vec![true, true],
                ),
                // Berkontrak aktif, satu item post belum: tampil, Lengkap Tidak.
                mentah(
                    "Paket belum lengkap",
                    true,
                    false,
                    vec![true, true],
                    vec![true, false],
                ),
                // Berkontrak tetapi batal: tidak tampil di PDF.
                mentah(
                    "Paket batal",
                    true,
                    true,
                    vec![true, true],
                    vec![true, true],
                ),
                // Belum berkontrak: tidak tampil di PDF.
                mentah(
                    "Paket belum berkontrak",
                    false,
                    false,
                    vec![true, true],
                    vec![false, false],
                ),
            ],
        );

        assert_eq!(
            t.pdf_headings(),
            vec![
                "No",
                "Nama Paket",
                "Nama Pengawas",
                "Nama Pendamping",
                "SPK",
                "BAST",
                "Serah Terima",
                "Pemeliharaan",
                "Keterangan Lengkap",
            ]
        );
        assert_eq!(
            t.pdf_groups(),
            vec![
                (String::new(), 0, 4),
                ("Checklist Pekerjaan".to_string(), 4, 2),
                ("Post Pekerjaan".to_string(), 6, 2),
                (String::new(), 8, 1),
            ]
        );

        let seksi = t.pdf_seksi();
        assert_eq!(seksi.len(), 1);
        assert_eq!(seksi[0].0, "Kegiatan A");
        let pdf = &seksi[0].1;
        assert_eq!(pdf.len(), 2, "batal dan belum berkontrak harus keluar");
        assert_eq!(pdf[0][0], "1");
        assert_eq!(pdf[0][1], "Paket lengkap");
        assert_eq!(pdf[0][2], "Pengawas Contoh");
        assert_eq!(pdf[0][3], "Pendamping Contoh");
        assert_eq!(pdf[0][8], "Ya");
        assert_eq!(pdf[1][0], "2");
        assert_eq!(pdf[1][1], "Paket belum lengkap");
        assert_eq!(pdf[1][8], "Tidak");
        assert_eq!(t.pdf_total_baris(), 2);
        assert!(
            pdf.iter().all(|r| r.len() == 9),
            "tidak ada kolom persen atau pembaruan terakhir di PDF"
        );

        // Excel tidak berubah: semua baris tetap ada, judul dan kelompok
        // Ringkasan serta Pembaruan Terakhir tetap seperti sebelumnya.
        assert_eq!(t.rows.len(), 4);
        assert_eq!(t.rows[2].nama_paket, "Paket batal");
        assert_eq!(t.rows[3].nama_paket, "Paket belum berkontrak");
        assert_eq!(t.rows[3].sel_post, vec!["-".to_string(), "-".to_string()]);
        assert!(t.headings().iter().any(|h| h == "% Total"));
        assert!(t.headings().iter().any(|h| h == "Tanggal Update Terakhir"));
        assert!(t.groups().iter().any(|(g, _, _)| g == "Ringkasan"));
        assert!(t.groups().iter().any(|(g, _, _)| g == "Pembaruan Terakhir"));
        let bytes =
            excel_bytes_gabungan(&t, FormatSheetGabungan::PerSubKegiatan).expect("excel gabungan");
        assert!(bytes.starts_with(b"PK\x03\x04"));
    }

    #[test]
    fn gabungan_pdf_uji_kualitas_sanitasi_dikecualikan_air_minum_tidak() {
        let t = susun_tabel_gabungan(
            vec!["SPK".into()],
            vec!["Serah Terima".into(), "UJI KUALITAS AIR".into()],
            vec![
                // Sanitasi: semua item lain Ya, uji kualitas Tidak.
                mentah_sub_bidang(
                    "Paket sanitasi",
                    true,
                    false,
                    "Sanitasi",
                    vec![true],
                    vec![true, false],
                ),
                // Air Minum: uji kualitas Tidak tetap membuat belum lengkap.
                mentah_sub_bidang(
                    "Paket air minum",
                    true,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![true, false],
                ),
            ],
        );

        let seksi = t.pdf_seksi();
        assert_eq!(seksi.len(), 1);
        let pdf = &seksi[0].1;
        assert_eq!(pdf.len(), 2);
        // Sel uji kualitas sanitasi ditandai tidak perlu, Lengkap Ya.
        assert_eq!(pdf[0][6], "Tidak perlu");
        assert_eq!(pdf[0][7], "Ya");
        // Air minum apa adanya, Lengkap Tidak.
        assert_eq!(pdf[1][6], "Tidak");
        assert_eq!(pdf[1][7], "Tidak");

        // Excel tidak berubah: sel uji kualitas sanitasi tetap "Tidak".
        assert_eq!(t.rows[0].sel_post[1], "Tidak");
        assert_eq!(t.rows[1].sel_post[1], "Tidak");
    }

    #[test]
    fn gabungan_excel_bytes_adalah_xlsx() {
        let bytes = excel_bytes_gabungan(&contoh(), FormatSheetGabungan::PerSubKegiatan)
            .expect("excel gabungan");
        assert!(bytes.starts_with(b"PK\x03\x04"));
        assert!(bytes.len() > 1000);
    }

    #[test]
    fn gabungan_terpisah_per_sub_kegiatan_urut_dan_nomor_mulai_lagi() {
        let t = susun_tabel_gabungan(
            vec!["SPK".into()],
            vec!["Serah Terima".into()],
            vec![
                // Urutan masukan = urutan id paket, sub kegiatan berselang.
                mentah_kegiatan(
                    "Paket B1",
                    "Sub Kegiatan B",
                    true,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![true],
                ),
                mentah_kegiatan(
                    "Paket A1",
                    "Sub Kegiatan A",
                    true,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![true],
                ),
                mentah_kegiatan(
                    "Paket B2",
                    "Sub Kegiatan B",
                    true,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![false],
                ),
                mentah_kegiatan(
                    "Paket tanpa kegiatan",
                    "-",
                    false,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![false],
                ),
                // Sub kegiatan C hanya berisi paket batal: seksi PDF-nya hilang,
                // kelompok Excel-nya tetap ada.
                mentah_kegiatan(
                    "Paket C batal",
                    "Sub Kegiatan C",
                    true,
                    true,
                    "Air Minum",
                    vec![true],
                    vec![true],
                ),
            ],
        );

        // Urut sub kegiatan, "Tanpa Sub Kegiatan" terakhir, urutan id di
        // dalam sub kegiatan dipertahankan (B1 sebelum B2).
        let nama: Vec<&str> = t.rows.iter().map(|r| r.nama_paket.as_str()).collect();
        assert_eq!(
            nama,
            vec![
                "Paket A1",
                "Paket B1",
                "Paket B2",
                "Paket C batal",
                "Paket tanpa kegiatan"
            ]
        );
        let kelompok = t.kelompok_sub_kegiatan();
        let label: Vec<&str> = kelompok.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(
            label,
            vec![
                "Sub Kegiatan A",
                "Sub Kegiatan B",
                "Sub Kegiatan C",
                "Tanpa Sub Kegiatan"
            ]
        );

        // PDF: seksi C (batal saja) dan Tanpa Sub Kegiatan (belum
        // berkontrak) tidak tampil; nomor mulai lagi dari 1 tiap seksi.
        let seksi = t.pdf_seksi();
        let label_pdf: Vec<&str> = seksi.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(label_pdf, vec!["Sub Kegiatan A", "Sub Kegiatan B"]);
        assert_eq!(seksi[0].1[0][0], "1");
        assert_eq!(seksi[1].1[0][0], "1");
        assert_eq!(seksi[1].1[1][0], "2");
        assert_eq!(seksi[1].1[1][1], "Paket B2");
        assert_eq!(t.pdf_total_baris(), 3);
    }

    #[test]
    fn nama_sheet_dipotong_dibersihkan_dan_bentrok_dibedakan() {
        let mut terpakai = std::collections::HashSet::new();
        assert_eq!(
            nama_sheet("Penyediaan Air Minum", &mut terpakai),
            "Penyediaan Air Minum"
        );
        // Karakter terlarang Excel diganti spasi.
        assert_eq!(
            nama_sheet("Sanitasi: SPALD-T/Skala [Kecil]", &mut terpakai),
            "Sanitasi SPALD-T Skala Kecil"
        );
        // Lebih dari 31 karakter dipotong.
        let panjang = nama_sheet(
            "Pengembangan Sistem Penyediaan Air Minum Perdesaan",
            &mut terpakai,
        );
        // 31 karakter terpotong tepat di spasi, jadi tersisa 30.
        assert_eq!(panjang, "Pengembangan Sistem Penyediaan");
        assert!(panjang.chars().count() <= 31);
        // Nama lain yang setelah dipotong sama diberi pembeda, tetap <= 31.
        let bentrok = nama_sheet(
            "Pengembangan Sistem Penyediaan Air Minum Perkotaan",
            &mut terpakai,
        );
        assert!(bentrok.ends_with(" (2)"), "{bentrok}");
        assert!(bentrok.chars().count() <= 31);
        // Bentrok hanya beda huruf besar/kecil juga dibedakan.
        assert_eq!(
            nama_sheet("penyediaan air minum", &mut terpakai),
            "penyediaan air minum (2)"
        );
        assert_eq!(nama_sheet("", &mut terpakai), "Sub Kegiatan");
        assert_eq!(nama_sheet("History", &mut terpakai), "Sub Kegiatan (2)");
    }

    #[test]
    fn gabungan_excel_satu_sheet_per_sub_kegiatan() {
        use std::io::Read;
        let bytes = excel_bytes_gabungan(&contoh(), FormatSheetGabungan::PerSubKegiatan)
            .expect("excel gabungan");
        let mut ar = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
        let mut workbook = String::new();
        ar.by_name("xl/workbook.xml")
            .unwrap()
            .read_to_string(&mut workbook)
            .unwrap();
        // contoh(): Kegiatan A dan Kegiatan B menjadi dua sheet.
        assert!(workbook.contains(r#"name="Kegiatan A""#), "{workbook}");
        assert!(workbook.contains(r#"name="Kegiatan B""#), "{workbook}");
        assert!(!workbook.contains("Checklist Pekerjaan"), "{workbook}");
        let mut strings = String::new();
        ar.by_name("xl/sharedStrings.xml")
            .unwrap()
            .read_to_string(&mut strings)
            .unwrap();
        for needle in [
            "Nama Pengawas",
            "Nama Pendamping",
            "Sari Pengawas",
            "Dedi Pendamping",
            "Sub Kegiatan: Kegiatan A.",
            "Sub Kegiatan: Kegiatan B.",
        ] {
            assert!(strings.contains(needle), "hilang: {needle}");
        }
        assert!(
            !strings.contains(">Sub Kegiatan<"),
            "kolom Sub Kegiatan harus hilang"
        );
        // Disclaimer terbaca di tiap sheet (dua kali di shared strings bisa
        // ter-dedupe, jadi cek footer cetak kedua lembar).
        for lembar in ["xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"] {
            let mut xml = String::new();
            ar.by_name(lembar)
                .unwrap()
                .read_to_string(&mut xml)
                .unwrap();
            assert!(xml.contains("<oddFooter>"), "{lembar}");
            assert!(xml.contains("bukan kanal resmi"), "{lembar}");
            // 13 kolom (A..M), satu baris data per sheet: autofilter di
            // baris judul, freeze sesudah kolom Nama Pendamping.
            assert!(xml.contains(r#"ref="A2:M3""#), "{lembar}: {xml}");
            assert!(xml.contains(r#"xSplit="4""#), "{lembar}: {xml}");
        }
        assert_eq!(workbook.matches("<sheet ").count(), 2, "{workbook}");
    }

    #[test]
    fn format_sheet_dari_query_default_dan_validasi() {
        let query = |nilai: Option<&str>| {
            nilai
                .map(|v| HashMap::from([("format_sheet".to_string(), v.to_string())]))
                .unwrap_or_default()
        };
        // Tanpa parameter (atau kosong) tetap per sub kegiatan seperti
        // sebelumnya; nilai eksplisit memilih formatnya.
        assert_eq!(
            FormatSheetGabungan::dari_query(&query(None)).unwrap(),
            FormatSheetGabungan::PerSubKegiatan
        );
        assert_eq!(
            FormatSheetGabungan::dari_query(&query(Some(""))).unwrap(),
            FormatSheetGabungan::PerSubKegiatan
        );
        assert_eq!(
            FormatSheetGabungan::dari_query(&query(Some("per_sub_kegiatan"))).unwrap(),
            FormatSheetGabungan::PerSubKegiatan
        );
        assert_eq!(
            FormatSheetGabungan::dari_query(&query(Some("satu_sheet"))).unwrap(),
            FormatSheetGabungan::SatuSheet
        );
        let galat = FormatSheetGabungan::dari_query(&query(Some("semua"))).unwrap_err();
        assert_eq!(galat.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn gabungan_headings_dan_groups_satu_sheet() {
        let t = contoh();
        assert_eq!(
            t.headings_excel(FormatSheetGabungan::SatuSheet),
            vec![
                "No",
                "Nama Paket",
                "Sub Kegiatan",
                "Nama Pengawas",
                "Nama Pendamping",
                "SPK",
                "BAST",
                "Serah Terima",
                "Pemeliharaan",
                "% Checklist",
                "% Post",
                "% Total",
                "Tanggal Update Terakhir",
                "Diubah Oleh"
            ]
        );
        assert_eq!(
            t.groups_excel(FormatSheetGabungan::SatuSheet),
            vec![
                (String::new(), 0, 5),
                ("Checklist Pekerjaan".to_string(), 5, 2),
                ("Post Pekerjaan".to_string(), 7, 2),
                ("Ringkasan".to_string(), 9, 3),
                ("Pembaruan Terakhir".to_string(), 12, 2),
            ]
        );
        // Judul bawaan (per sub kegiatan dan PDF) tidak berubah.
        assert!(!t.headings().iter().any(|h| h == "Sub Kegiatan"));
        assert!(!t.pdf_headings().iter().any(|h| h == "Sub Kegiatan"));
    }

    #[test]
    fn gabungan_excel_satu_sheet_semua_pekerjaan_kolom_sub_kegiatan() {
        let t = susun_tabel_gabungan(
            vec!["SPK".into()],
            vec!["Serah Terima".into()],
            vec![
                mentah_kegiatan(
                    "Paket B1",
                    "Sub Kegiatan B",
                    true,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![true],
                ),
                mentah_kegiatan(
                    "Paket A1",
                    "Sub Kegiatan A",
                    true,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![false],
                ),
                mentah_kegiatan(
                    "Paket tanpa kegiatan",
                    "-",
                    false,
                    false,
                    "Air Minum",
                    vec![true],
                    vec![false],
                ),
                mentah_kegiatan(
                    "Paket B2",
                    "Sub Kegiatan B",
                    true,
                    false,
                    "Air Minum",
                    vec![false],
                    vec![false],
                ),
            ],
        );
        let bytes = excel_bytes_gabungan(&t, FormatSheetGabungan::SatuSheet)
            .expect("excel gabungan satu sheet");

        // Satu sheet saja bernama Checklist Pekerjaan, bukan per sub kegiatan.
        let workbook = bagian_xlsx(&bytes, "xl/workbook.xml");
        assert_eq!(workbook.matches("<sheet ").count(), 1, "{workbook}");
        assert!(
            workbook.contains(r#"name="Checklist Pekerjaan""#),
            "{workbook}"
        );

        // Kolom Sub Kegiatan ada dan terisi label kelompoknya, termasuk
        // "Tanpa Sub Kegiatan" supaya bisa difilter. Urutan shared strings
        // mengikuti urutan penulisan baris: kelompok sub kegiatan A, lalu
        // B (B1 sebelum B2), Tanpa Sub Kegiatan terakhir.
        let strings = bagian_xlsx(&bytes, "xl/sharedStrings.xml");
        let posisi = |needle: &str| {
            strings
                .find(needle)
                .unwrap_or_else(|| panic!("hilang: {needle}"))
        };
        assert!(strings.contains(">Sub Kegiatan<"), "{strings}");
        assert!(posisi(">Paket A1<") < posisi(">Sub Kegiatan A<"));
        assert!(posisi(">Sub Kegiatan A<") < posisi(">Pengawas Contoh<"));
        assert!(posisi(">Paket A1<") < posisi(">Paket B1<"));
        assert!(posisi(">Paket B1<") < posisi(">Paket B2<"));
        assert!(posisi(">Paket B2<") < posisi(">Paket tanpa kegiatan<"));
        assert!(posisi(">Paket tanpa kegiatan<") < posisi(">Tanpa Sub Kegiatan<"));
        // Keterangan tanpa awalan nama sub kegiatan per sheet.
        assert!(!strings.contains("Sub Kegiatan: Sub Kegiatan"), "{strings}");

        let xml = bagian_xlsx(&bytes, "xl/worksheets/sheet1.xml");
        // 12 kolom (A..L) dan 4 baris data: autofilter mencakup baris
        // judul termasuk kolom Sub Kegiatan, freeze sesudah Nama
        // Pendamping, header kelompok bergeser satu kolom.
        assert!(xml.contains(r#"ref="A2:L6""#), "{xml}");
        assert!(xml.contains(r#"xSplit="5""#), "{xml}");
        assert!(xml.contains(r#"ySplit="2""#), "{xml}");
        assert!(xml.contains(r#"ref="H1:J1""#), "Ringkasan: {xml}");
        assert!(xml.contains(r#"ref="K1:L1""#), "Pembaruan: {xml}");
        // Nomor urut global 1..4, tidak mulai lagi per sub kegiatan.
        for (sel, nilai) in [("A3", "1"), ("A4", "2"), ("A5", "3"), ("A6", "4")] {
            let awal = xml.find(&format!(r#"r="{sel}""#)).expect(sel);
            assert!(
                xml[awal..].starts_with(&format!(r#"r="{sel}""#))
                    && xml[awal..awal + 80].contains(&format!("<v>{nilai}</v>")),
                "{sel}: {}",
                &xml[awal..awal + 80]
            );
        }
        // Persen tetap angka asli: % Total Paket A1 di J3 bernilai 0.5.
        let awal = xml.find(r#"r="J3""#).expect("J3");
        assert!(
            xml[awal..awal + 80].contains("<v>0.5</v>"),
            "{}",
            &xml[awal..awal + 80]
        );
        // Footer disclaimer tetap ada.
        assert!(xml.contains("<oddFooter>"), "{xml}");
        assert!(xml.contains("bukan kanal resmi"), "{xml}");

        // Tanpa baris sama sekali tetap satu sheet Checklist Pekerjaan,
        // kolom Sub Kegiatan tetap ada.
        let kosong = susun_tabel_gabungan(vec!["SPK".into()], vec![], vec![]);
        let bytes = excel_bytes_gabungan(&kosong, FormatSheetGabungan::SatuSheet)
            .expect("excel gabungan satu sheet kosong");
        let workbook = bagian_xlsx(&bytes, "xl/workbook.xml");
        assert_eq!(workbook.matches("<sheet ").count(), 1, "{workbook}");
        assert!(
            workbook.contains(r#"name="Checklist Pekerjaan""#),
            "{workbook}"
        );
        assert!(
            bagian_xlsx(&bytes, "xl/sharedStrings.xml").contains(">Sub Kegiatan<"),
            "kolom Sub Kegiatan harus ada walau kosong"
        );
    }

    /// Tulis contoh berkas gabungan ke /tmp untuk pemeriksaan manual: `cargo test -- --ignored contoh_file_gabungan`.
    #[test]
    #[ignore]
    fn contoh_file_gabungan() {
        // Data contoh saja untuk pemeriksaan visual PDF dan Excel.
        let t = susun_tabel_gabungan(
            vec![
                "Dokumen Persiapan".into(),
                "SPK".into(),
                "Berita Acara".into(),
            ],
            // Nama item kapital semua dari data contoh: tampil Title Case di PDF.
            vec![
                "SERAH TERIMA".into(),
                "UJI KUALITAS AIR".into(),
                "Pemeliharaan".into(),
            ],
            vec![
                mentah_kegiatan(
                    "PAKET CONTOH LENGKAP",
                    "Penyediaan Air Minum dan Sanitasi Perdesaan",
                    true,
                    false,
                    "Air Minum",
                    vec![true, true, true],
                    vec![true, true, true],
                ),
                mentah_kegiatan(
                    "Paket Contoh Belum Lengkap",
                    "Penyediaan Air Minum dan Sanitasi Perdesaan",
                    true,
                    false,
                    "Air Minum",
                    vec![true, true, false],
                    vec![true, false, false],
                ),
                // Sanitasi: uji kualitas tidak perlu, tetap Lengkap Ya.
                mentah_kegiatan(
                    "Paket Contoh Sanitasi",
                    "Pengembangan Sanitasi: SPALD-T",
                    true,
                    false,
                    "Sanitasi",
                    vec![true, true, true],
                    vec![true, false, true],
                ),
                mentah_kegiatan(
                    "Paket Contoh Batal",
                    "Pengembangan Sanitasi: SPALD-T",
                    true,
                    true,
                    "Sanitasi",
                    vec![true, true, true],
                    vec![true, true, true],
                ),
                mentah_kegiatan(
                    "Paket Contoh Belum Berkontrak",
                    "-",
                    false,
                    false,
                    "Air Minum",
                    vec![true, false, false],
                    vec![false, false, false],
                ),
            ],
        );
        std::fs::write(
            "/tmp/checklist-gabungan-contoh.xlsx",
            excel_bytes_gabungan(&t, FormatSheetGabungan::PerSubKegiatan).expect("excel contoh"),
        )
        .expect("tulis xlsx contoh");
        let seksi: Vec<(String, ChecklistTable)> = t
            .pdf_seksi()
            .into_iter()
            .map(|(label, rows)| {
                (
                    label,
                    ChecklistTable {
                        headings: t.pdf_headings(),
                        rows,
                        groups: Some(t.pdf_groups()),
                    },
                )
            })
            .collect();
        std::fs::write(
            "/tmp/checklist-gabungan-contoh.pdf",
            crate::pekerjaan_checklist_pdf::render_seksi_dengan_catatan(
                "Checklist Pekerjaan",
                &format!(
                    "Tahun anggaran: 2026 · Diekspor: 29/12/2026 09:42 · Total baris: {} · {}",
                    t.pdf_total_baris(),
                    KETERANGAN_GABUNGAN_PDF
                ),
                &seksi,
                Some(CATATAN_UJI_KUALITAS_PDF),
            ),
        )
        .expect("tulis pdf contoh");
    }
}
