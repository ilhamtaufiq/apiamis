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
    pub kegiatan: String,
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

/// Tabel laporan gabungan: satu baris per pekerjaan, kolom item kedua konteks berdampingan.
pub(crate) struct TabelGabungan {
    pub item_checklist: Vec<String>,
    pub item_post: Vec<String>,
    pub rows: Vec<BarisGabungan>,
}

impl TabelGabungan {
    pub(crate) fn headings(&self) -> Vec<String> {
        let mut headings: Vec<String> =
            vec!["No".into(), "Nama Paket".into(), "Sub Kegiatan".into()];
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
        let n_check = self.item_checklist.len();
        let n_post = self.item_post.len();
        vec![
            (String::new(), 0, 3),
            ("Checklist Pekerjaan".into(), 3, n_check),
            ("Post Pekerjaan".into(), 3 + n_check, n_post),
            ("Ringkasan".into(), 3 + n_check + n_post, 3),
            ("Pembaruan Terakhir".into(), 6 + n_check + n_post, 2),
        ]
        .into_iter()
        .filter(|(_, _, span)| *span > 0)
        .collect()
    }

    /// Judul kolom PDF: tanpa Ringkasan dan Pembaruan Terakhir, ditutup kolom
    /// Keterangan Lengkap. Judul Excel (`headings`) tidak berubah.
    pub(crate) fn pdf_headings(&self) -> Vec<String> {
        let mut headings: Vec<String> =
            vec!["No".into(), "Nama Paket".into(), "Sub Kegiatan".into()];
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
            (String::new(), 0, 3),
            ("Checklist Pekerjaan".into(), 3, n_check),
            ("Post Pekerjaan".into(), 3 + n_check, n_post),
            (String::new(), 3 + n_check + n_post, 1),
        ]
        .into_iter()
        .filter(|(_, _, span)| *span > 0)
        .collect()
    }

    /// Baris teks untuk PDF: hanya paket berkontrak yang tidak batal, ditutup
    /// Keterangan Lengkap Ya/Tidak. Penomoran mengikuti baris yang tampil.
    /// Excel memakai `rows` apa adanya, jadi baris batal dan belum berkontrak
    /// tetap tampil di Excel seperti sebelumnya.
    pub(crate) fn pdf_rows(&self) -> Vec<Vec<String>> {
        self.rows
            .iter()
            .filter(|r| r.berkontrak && !r.batal)
            .enumerate()
            .map(|(i, r)| {
                let mut row = vec![
                    (i + 1).to_string(),
                    r.nama_paket.clone(),
                    r.kegiatan.clone(),
                ];
                // Khusus PDF: sel uji kualitas air paket sanitasi ditandai
                // tidak perlu. Sel Excel (`sel_checklist`/`sel_post`) utuh.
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
            .collect()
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
    let rows = mentah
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
                kegiatan: m.kegiatan,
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
         EXISTS (SELECT 1 FROM kontrak_pekerjaan kp WHERE kp.pekerjaan_id = p.id) AS berkontrak \
         FROM tbl_pekerjaan p LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id WHERE 1=1",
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

/// Berkas Excel laporan gabungan: satu sheet, header kelompok dua baris (merge cell),
/// persen sebagai angka asli berformat persen, freeze pane, dan filter pada baris judul item.
pub(crate) fn excel_bytes_gabungan(table: &TabelGabungan) -> Result<Vec<u8>, ApiError> {
    let headings = table.headings();
    let last_col = (headings.len() - 1) as u16;
    let header_format = Format::new()
        .set_bold()
        .set_align(FormatAlign::Center)
        .set_align(FormatAlign::VerticalCenter)
        .set_text_wrap();
    let persen_format = Format::new().set_num_format("0.0%");
    let tengah = Format::new().set_align(FormatAlign::Center);

    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name("Checklist Pekerjaan").map_err(internal)?;

    // Baris 0: header kelompok; baris 1: judul tiap kolom.
    for (label, start, span) in table.groups() {
        if label.is_empty() {
            continue;
        }
        let first = start as u16;
        let last = (start + span - 1) as u16;
        if span > 1 {
            ws.merge_range(0, first, 0, last, &label, &header_format)
                .map_err(internal)?;
        } else {
            ws.write_string_with_format(0, first, &label, &header_format)
                .map_err(internal)?;
        }
    }
    for (col, h) in headings.iter().enumerate() {
        ws.write_string_with_format(1, col as u16, h.as_str(), &header_format)
            .map_err(internal)?;
    }

    let n_check = table.item_checklist.len();
    let n_post = table.item_post.len();
    let persen_col = 3 + n_check + n_post;
    for (i, row) in table.rows.iter().enumerate() {
        let r = (i + 2) as u32;
        ws.write_number(r, 0, (i + 1) as f64).map_err(internal)?;
        ws.write_string(r, 1, &row.nama_paket).map_err(internal)?;
        ws.write_string(r, 2, &row.kegiatan).map_err(internal)?;
        for (j, sel) in row
            .sel_checklist
            .iter()
            .chain(row.sel_post.iter())
            .enumerate()
        {
            ws.write_string(r, (3 + j) as u16, sel).map_err(internal)?;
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

    // Keterangan di bawah tabel.
    let note_row = (table.rows.len() + 3) as u32;
    ws.merge_range(
        note_row,
        0,
        note_row,
        last_col,
        KETERANGAN_GABUNGAN,
        &Format::new().set_text_wrap(),
    )
    .map_err(internal)?;

    ws.set_column_width(0, 6).map_err(internal)?;
    ws.set_column_width(1, 48).map_err(internal)?;
    ws.set_column_width(2, 32).map_err(internal)?;
    for col in 3..(3 + n_check + n_post) {
        ws.set_column_width(col as u16, 22).map_err(internal)?;
    }
    for col in persen_col..(persen_col + 3) {
        ws.set_column_width(col as u16, 13).map_err(internal)?;
    }
    ws.set_column_width((persen_col + 3) as u16, 22)
        .map_err(internal)?;
    ws.set_column_width((persen_col + 4) as u16, 20)
        .map_err(internal)?;

    // Catatan disclaimer di bawah keterangan gabungan, lalu footer cetak
    // pada lembar. Struktur kolom data tidak diubah.
    tulis_catatan(ws, note_row + 1, last_col).map_err(internal)?;

    ws.set_freeze_panes(2, 3).map_err(internal)?;
    if !table.rows.is_empty() {
        ws.autofilter(1, 0, (table.rows.len() + 1) as u32, last_col)
            .map_err(internal)?;
    }
    dengan_footer_cetak(wb.save_to_buffer().map_err(internal)?).map_err(internal)
}

/// `GET /api/pekerjaan-checklist/export/gabungan/excel`: laporan gabungan checklist dan post
/// pekerjaan, filter dan gate sama dengan ekspor checklist.
pub async fn export_gabungan_excel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    require_full_access(&state, &headers).await?;
    let table = tabel_gabungan(&state.pool, &query).await?;
    Ok(lampiran_excel(
        "checklist_pekerjaan_gabungan",
        excel_bytes_gabungan(&table)?,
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

    fn mentah_sub_bidang(
        nama_paket: &str,
        berkontrak: bool,
        batal: bool,
        sub_bidang: &str,
        checklist: Vec<bool>,
        post: Vec<bool>,
    ) -> BarisGabunganMentah {
        BarisGabunganMentah {
            nama_paket: nama_paket.into(),
            kegiatan: "Kegiatan A".into(),
            berkontrak,
            batal,
            sub_bidang: Some(sub_bidang.into()),
            checklist: checklist.into_iter().map(sel).collect(),
            post: post.into_iter().map(sel).collect(),
            tanggal_update: "01/02/2026 10:00".into(),
            diubah_oleh: "Budi".into(),
        }
    }

    fn contoh() -> TabelGabungan {
        susun_tabel_gabungan(
            vec!["SPK".into(), "BAST".into()],
            vec!["Serah Terima".into(), "Pemeliharaan".into()],
            vec![
                BarisGabunganMentah {
                    nama_paket: "Paket berkontrak".into(),
                    kegiatan: "Kegiatan A".into(),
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
                    kegiatan: "Kegiatan A".into(),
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
                "Sub Kegiatan",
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
                "Sub Kegiatan",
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
                (String::new(), 0, 3),
                ("Checklist Pekerjaan".to_string(), 3, 2),
                ("Post Pekerjaan".to_string(), 5, 2),
                ("Ringkasan".to_string(), 7, 3),
                ("Pembaruan Terakhir".to_string(), 10, 2),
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
                "Sub Kegiatan",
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
                (String::new(), 0, 3),
                ("Checklist Pekerjaan".to_string(), 3, 2),
                ("Post Pekerjaan".to_string(), 5, 2),
                (String::new(), 7, 1),
            ]
        );

        let pdf = t.pdf_rows();
        assert_eq!(pdf.len(), 2, "batal dan belum berkontrak harus keluar");
        assert_eq!(pdf[0][0], "1");
        assert_eq!(pdf[0][1], "Paket lengkap");
        assert_eq!(pdf[0][7], "Ya");
        assert_eq!(pdf[1][0], "2");
        assert_eq!(pdf[1][1], "Paket belum lengkap");
        assert_eq!(pdf[1][7], "Tidak");
        assert!(
            pdf.iter().all(|r| r.len() == 8),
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
        let bytes = excel_bytes_gabungan(&t).expect("excel gabungan");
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

        let pdf = t.pdf_rows();
        assert_eq!(pdf.len(), 2);
        // Sel uji kualitas sanitasi ditandai tidak perlu, Lengkap Ya.
        assert_eq!(pdf[0][5], "Tidak perlu");
        assert_eq!(pdf[0][6], "Ya");
        // Air minum apa adanya, Lengkap Tidak.
        assert_eq!(pdf[1][5], "Tidak");
        assert_eq!(pdf[1][6], "Tidak");

        // Excel tidak berubah: sel uji kualitas sanitasi tetap "Tidak".
        assert_eq!(t.rows[0].sel_post[1], "Tidak");
        assert_eq!(t.rows[1].sel_post[1], "Tidak");
    }

    #[test]
    fn gabungan_excel_bytes_adalah_xlsx() {
        let bytes = excel_bytes_gabungan(&contoh()).expect("excel gabungan");
        assert!(bytes.starts_with(b"PK\x03\x04"));
        assert!(bytes.len() > 1000);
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
                mentah(
                    "PAKET CONTOH LENGKAP",
                    true,
                    false,
                    vec![true, true, true],
                    vec![true, true, true],
                ),
                mentah(
                    "Paket Contoh Belum Lengkap",
                    true,
                    false,
                    vec![true, true, false],
                    vec![true, false, false],
                ),
                // Sanitasi: uji kualitas tidak perlu, tetap Lengkap Ya.
                mentah_sub_bidang(
                    "Paket Contoh Sanitasi",
                    true,
                    false,
                    "Sanitasi",
                    vec![true, true, true],
                    vec![true, false, true],
                ),
                mentah(
                    "Paket Contoh Batal",
                    true,
                    true,
                    vec![true, true, true],
                    vec![true, true, true],
                ),
                mentah(
                    "Paket Contoh Belum Berkontrak",
                    false,
                    false,
                    vec![true, false, false],
                    vec![false, false, false],
                ),
            ],
        );
        std::fs::write(
            "/tmp/checklist-gabungan-contoh.xlsx",
            excel_bytes_gabungan(&t).expect("excel contoh"),
        )
        .expect("tulis xlsx contoh");
        let pdf_table = ChecklistTable {
            headings: t.pdf_headings(),
            rows: t.pdf_rows(),
            groups: Some(t.pdf_groups()),
        };
        std::fs::write(
            "/tmp/checklist-gabungan-contoh.pdf",
            crate::pekerjaan_checklist_pdf::render_dengan_catatan(
                "Checklist Pekerjaan",
                &format!(
                    "Tahun anggaran: 2026 · Diekspor: 24/12/2026 22:42 · Total baris: {} · {}",
                    pdf_table.rows.len(),
                    KETERANGAN_GABUNGAN_PDF
                ),
                &pdf_table,
                Some(CATATAN_UJI_KUALITAS_PDF),
            ),
        )
        .expect("tulis pdf contoh");
    }
}
