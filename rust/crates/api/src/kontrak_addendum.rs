//! Addendum kontrak: `kontrak-addendums` dan rute addendum di bawah `kontrak/{id}`.
//!
//! Workflow kanonik yang ditegakkan server (admin maupun pengawas sama):
//! `draft` --submit--> `diajukan` --process (admin)--> `diproses`
//! --approve (admin)--> `disetujui`; dari `diajukan`/`diproses` admin bisa
//! `reject` dengan `alasan_penolakan` wajib menjadi `ditolak`. Submit wajib
//! bernomor dan lampiran wajib lengkap (berkas terupload untuk 9 tipe), kecuali
//! `kelengkapan_override` aktif yang hanya bisa diatur admin dan tercatat audit.
//! Edit/hapus/upload hanya pada `draft`/`ditolak`; mengedit addendum `ditolak`
//! mengembalikannya ke `draft` dan membersihkan `alasan_penolakan`.
//! Register-gap ada di `kontrak_register_gap`.

use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Map, Value};
use shared::ApiError;
use sqlx::{MySql, MySqlPool, Row, Transaction};

use crate::{
    access, audit, format::number_like_php, foto, kontrak, lookup::carbon_json, media, pagination,
    penomoran, require_auth, AppState,
};

const MODEL: &str = "App\\Models\\KontrakAddendum";
const COLLECTION: &str = "kontrak/addendum";
const PER_PAGE: u64 = 20;
const UPLOAD_EXT: [&str; 8] = ["pdf", "doc", "docx", "xls", "xlsx", "jpg", "jpeg", "png"];
const UPLOAD_MAX_KB: usize = 10_240;
const JENIS: [&str; 5] = ["teknis", "biaya", "waktu", "teknis_biaya", "lainnya"];

/// Lampiran wajib dan labelnya (urutan sama dengan Laravel).
const ATTACHMENT_TYPES: [(&str, &str); 9] = [
    ("cco", "CCO"),
    ("dokumen_nego_addendum", "Dokumen Nego Addendum"),
    (
        "surat_permohonan_pembahasan",
        "Surat Permohonan Pembahasan Adendum (Penyedia)",
    ),
    (
        "surat_undangan_pembahasan",
        "Surat Undangan Pembahasan (PPK)",
    ),
    (
        "berita_acara_negosiasi_harga",
        "Berita Acara Negosiasi Harga Item Pekerjaan Baru",
    ),
    (
        "risalah_rapat_pembahasan",
        "Risalah Rapat Pembahasan Adendum",
    ),
    ("berita_acara_penelitian", "Berita Acara Penelitian"),
    ("ba_cco_addendum", "BA CCO & Adendum Kontrak"),
    (
        "surat_perintah_pelaksanaan",
        "Surat Perintah Pelaksanaan (PPK)",
    ),
];

fn label_of(key: &str) -> Option<&'static str> {
    ATTACHMENT_TYPES
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, l)| *l)
}

/// Keluarga jenis nomor addendum: `add` pengadaan langsung (alias lama
/// `addendum`) dan `add-t` tender/seleksi. Beda dari `jenis_addendum`
/// (isi perubahan: teknis/biaya/waktu), ini jenis dokumen penomoran.
fn normalisasi_jenis_nomor(kode: &str) -> Option<&'static str> {
    match kode.trim().to_lowercase().as_str() {
        "add" | "addendum" => Some("add"),
        "add-t" => Some("add-t"),
        _ => None,
    }
}

/// Sinyal metode pengadaan kontrak induk untuk default jenis nomor
/// addendum. Sumber andal: kode jenis nomor kontrak di ledger (SP,
/// SPPBJ-T, SPMK-T = tender/seleksi; SPK-PL, SPPBJ-PL, SPMK-PL =
/// pengadaan langsung) dan awalan kode klasifikasi pada teks nomor
/// induk TA 2027 (`000.3.3/` tender/seleksi, `000.3.2/` pengadaan
/// langsung). Tanpa sinyal, `None` dan pemanggil memakai `add`
/// (perilaku lama untuk kontrak existing).
fn sinyal_tender_induk(kode_ledger: &[String], nomor_induk: &[Option<&str>]) -> Option<bool> {
    let mut pl = false;
    for kode in kode_ledger {
        match kode.trim().to_lowercase().as_str() {
            "sp" | "sppbj-t" | "spmk-t" => return Some(true),
            "spk" | "spk-pl" | "sppbj-pl" | "spmk-pl" => pl = true,
            _ => {}
        }
    }
    for nomor in nomor_induk.iter().flatten() {
        let teks = nomor.trim();
        if teks.starts_with("000.3.3/") {
            return Some(true);
        }
        if teks.starts_with("000.3.2/") {
            pl = true;
        }
    }
    pl.then_some(false)
}

/// Jenis nomor addendum terpilih: pilihan eksplisit frontend adalah
/// penentu akhir; tanpa pilihan, turunan kontrak induk; tanpa sinyal
/// induk, `add` seperti perilaku lama.
fn pilih_jenis_nomor(eksplisit: Option<&'static str>, tender_induk: Option<bool>) -> &'static str {
    match eksplisit {
        Some(kode) => kode,
        None if tender_induk == Some(true) => "add-t",
        None => "add",
    }
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn forbidden(msg: &str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, msg)
}

fn unprocessable(msg: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, msg)
}

fn fmt_date(d: Option<NaiveDate>) -> Value {
    d.map_or(Value::Null, |d| json!(d.format("%Y-%m-%d").to_string()))
}

/// Nama atribut untuk pesan validasi: `addendum_ke` menjadi `addendum ke`.
fn attr_name(key: &str) -> String {
    key.replace('_', " ")
}

// ---------------------------------------------------------------------------
// Otorisasi
// ---------------------------------------------------------------------------

pub(crate) struct Actor {
    pub(crate) user_id: u64,
    pub(crate) roles: Vec<(u64, String)>,
}

pub(crate) async fn actor(state: &AppState, headers: &HeaderMap) -> Result<Actor, ApiError> {
    let user = require_auth(state, headers).await?;
    let roles = auth::login::roles_of(&state.pool, user.user_id)
        .await
        .map_err(internal)?;
    Ok(Actor {
        user_id: user.user_id,
        roles,
    })
}

impl Actor {
    pub(crate) fn is_admin(&self) -> bool {
        self.roles.iter().any(|(_, n)| n == "admin")
    }

    fn is_pengawas(&self) -> bool {
        self.roles
            .iter()
            .any(|(_, n)| n.to_lowercase() == "pengawas")
    }
}

pub(crate) fn authorize_admin(a: &Actor) -> Result<(), ApiError> {
    if a.is_admin() {
        Ok(())
    } else {
        Err(forbidden("Hanya admin yang boleh melakukan aksi ini"))
    }
}

/// Akses ke kontrak lewat pekerjaan mana pun miliknya: `id_pekerjaan`
/// langsung ATAU pivot `kontrak_pekerjaan` (kontrak konsolidasi). Pengawas
/// yang terassign ke salah satu paket pivot berhak, bukan hanya paket utama.
async fn can_access_kontrak(
    state: &AppState,
    a: &Actor,
    kontrak: &kontrak::KontrakRow,
) -> Result<bool, ApiError> {
    let mut ids: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(pekerjaan_id AS SIGNED) FROM kontrak_pekerjaan WHERE kontrak_id = ?",
    )
    .bind(kontrak.id)
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?;
    if let Some(p) = kontrak.id_pekerjaan {
        if !ids.contains(&p) {
            ids.push(p);
        }
    }
    for p in ids {
        if access::user_can_access(&state.pool, a.user_id, &a.roles, p as u64)
            .await
            .map_err(internal)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn authorize_view_kontrak(
    state: &AppState,
    a: &Actor,
    kontrak: &kontrak::KontrakRow,
) -> Result<(), ApiError> {
    if a.is_admin() {
        return Ok(());
    }
    if can_access_kontrak(state, a, kontrak).await? {
        Ok(())
    } else {
        Err(forbidden("Anda tidak memiliki akses ke kontrak ini"))
    }
}

/// `authorizeCreate`: admin, atau pengawas untuk pekerjaan yang diassign.
async fn authorize_create(
    state: &AppState,
    a: &Actor,
    kontrak: &kontrak::KontrakRow,
) -> Result<(), ApiError> {
    if a.is_admin() {
        return Ok(());
    }
    if !a.is_pengawas() {
        return Err(forbidden(
            "Hanya admin atau Pengawas yang boleh membuat pengajuan addendum",
        ));
    }
    if can_access_kontrak(state, a, kontrak).await? {
        Ok(())
    } else {
        Err(forbidden(
            "Pengawas hanya boleh mengajukan addendum untuk pekerjaan yang diassign",
        ))
    }
}

/// `authorizeSubmit`: sama dengan create, dengan pesan untuk pengajuan.
async fn authorize_submit(
    state: &AppState,
    a: &Actor,
    kontrak: &kontrak::KontrakRow,
) -> Result<(), ApiError> {
    if a.is_admin() {
        return Ok(());
    }
    if !a.is_pengawas() {
        return Err(forbidden(
            "Hanya admin atau Pengawas yang boleh mengajukan addendum",
        ));
    }
    if can_access_kontrak(state, a, kontrak).await? {
        Ok(())
    } else {
        Err(forbidden(
            "Pengawas hanya boleh mengajukan addendum untuk pekerjaan yang diassign",
        ))
    }
}

/// Edit/hapus/upload/nomor lampiran hanya pada `draft` dan `ditolak`.
/// Addendum yang sedang diajukan/diproses terkunci supaya yang dinilai admin
/// tidak berubah di tengah jalan; yang disetujui terkunci permanen.
fn ensure_editable(row: &kontrak::AddendumRow) -> Result<(), ApiError> {
    match row.status.as_str() {
        "draft" | "ditolak" => Ok(()),
        "disetujui" => Err(unprocessable(
            "Addendum yang sudah disetujui tidak bisa diubah",
        )),
        "diajukan" => Err(unprocessable(
            "Addendum yang sudah diajukan tidak bisa diubah; minta admin menolaknya terlebih dahulu bila perlu perbaikan",
        )),
        "diproses" => Err(unprocessable(
            "Addendum yang sedang diproses tidak bisa diubah; minta admin menolaknya terlebih dahulu bila perlu perbaikan",
        )),
        _ => Err(unprocessable("Status addendum tidak dikenal")),
    }
}

/// Nomor addendum sudah dipakai addendum lain, atau register dokumen lain.
/// Pengecualian register-gap: register milik kontrak yang sama yang belum
/// tertaut addendum (gap yang sedang dilengkapi) atau yang sudah tertaut ke
/// addendum ini tidak dihitung, supaya melengkapi gap dengan nomor registernya
/// sendiri tidak ditolak nomornya sendiri.
async fn nomor_taken(
    pool: &MySqlPool,
    nomor: &str,
    kontrak_id: i64,
    current_id: i64,
) -> Result<bool, ApiError> {
    let taken: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tbl_kontrak_addendums WHERE nomor_addendum = ? AND id <> ?",
    )
    .bind(nomor)
    .bind(current_id)
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    if taken > 0 {
        return Ok(true);
    }
    let reg_taken: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tbl_document_registers WHERE nomor = ? \
         AND NOT (kontrak_id = ? AND (addendum_id IS NULL OR addendum_id = ?))",
    )
    .bind(nomor)
    .bind(kontrak_id)
    .bind(current_id)
    .fetch_one(pool)
    .await
    .map_err(internal)?;
    Ok(reg_taken > 0)
}

/// Label lampiran wajib yang berkasnya belum terupload untuk addendum ini.
/// Nomor lampiran saja tidak dihitung lengkap: yang wajib adalah berkasnya.
async fn lampiran_kurang(
    pool: &MySqlPool,
    addendum_id: i64,
) -> Result<Vec<&'static str>, ApiError> {
    let rows = sqlx::query(
        "SELECT CAST(custom_properties AS CHAR) FROM media WHERE model_type = ? AND model_id = ? AND collection_name = ?",
    )
    .bind(MODEL)
    .bind(addendum_id as u64)
    .bind(COLLECTION)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let mut ada: Vec<String> = Vec::new();
    for r in &rows {
        let props: Value = r
            .try_get::<Option<String>, _>(0)
            .map_err(internal)?
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or(Value::Null);
        if let Some(ty) = props.get("type").and_then(Value::as_str) {
            ada.push(ty.to_string());
        }
    }
    Ok(ATTACHMENT_TYPES
        .iter()
        .filter(|(k, _)| !ada.iter().any(|t| t == k))
        .map(|(_, l)| *l)
        .collect())
}

/// Gerbang kelengkapan submit/process/approve: bernomor dan lampiran lengkap,
/// kecuali override admin aktif. Pesan menyebut lampiran yang kurang.
async fn ensure_lengkap(
    pool: &MySqlPool,
    row: &kontrak::AddendumRow,
    nomor: Option<&str>,
) -> Result<(), ApiError> {
    let nomor = nomor.or(row.nomor_addendum.as_deref());
    if nomor.map(str::trim).filter(|n| !n.is_empty()).is_none() {
        return Err(unprocessable(
            "Nomor addendum wajib diisi sebelum addendum diajukan",
        ));
    }
    if row.kelengkapan_override {
        return Ok(());
    }
    let kurang = lampiran_kurang(pool, row.id).await?;
    if kurang.is_empty() {
        Ok(())
    } else {
        Err(unprocessable(format!(
            "Lampiran wajib belum lengkap: {}. Lengkapi berkasnya atau aktifkan override kelengkapan oleh admin.",
            kurang.join(", ")
        )))
    }
}

/// Rantai nilai: `nilai_kontrak_sebelum` harus sama dengan nilai berjalan
/// sebelum addendum ini. Untuk ke-1 pembandingnya nilai kontrak utama; untuk
/// ke berikutnya hanya ditegakkan bila sudah ada addendum disetujui sebelumnya
/// (pembanding: nilai sesudah non-null terakhir yang disetujui, jatuh ke nilai
/// kontrak utama). Data lama yang belum disetujui berurutan tidak diblokir.
/// Mengembalikan pesan error bila rantai putus.
async fn cek_rantai_nilai(
    pool: &MySqlPool,
    kontrak: &kontrak::KontrakRow,
    addendum_ke: i64,
    nilai_sebelum: Option<f64>,
    current_id: i64,
) -> Result<Option<String>, ApiError> {
    let Some(sebelum) = nilai_sebelum else {
        return Ok(None);
    };
    let diharapkan: Option<f64> = if addendum_ke <= 1 {
        kontrak.nilai_kontrak
    } else {
        let disetujui: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tbl_kontrak_addendums \
             WHERE kontrak_id = ? AND status = 'disetujui' AND addendum_ke < ? AND id <> ?",
        )
        .bind(kontrak.id)
        .bind(addendum_ke)
        .bind(current_id)
        .fetch_one(pool)
        .await
        .map_err(internal)?;
        if disetujui == 0 {
            return Ok(None);
        }
        let terakhir: Option<Option<f64>> = sqlx::query_scalar(
            "SELECT CAST(nilai_kontrak_sesudah AS DOUBLE) FROM tbl_kontrak_addendums \
             WHERE kontrak_id = ? AND status = 'disetujui' AND addendum_ke < ? AND id <> ? \
             AND nilai_kontrak_sesudah IS NOT NULL ORDER BY addendum_ke DESC, id DESC LIMIT 1",
        )
        .bind(kontrak.id)
        .bind(addendum_ke)
        .bind(current_id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?;
        terakhir.flatten().or(kontrak.nilai_kontrak)
    };
    Ok(match diharapkan {
        Some(d) if (sebelum - d).abs() > 0.5 => Some(format!(
            "Nilai kontrak sebelum ({sebelum:.0}) tidak sama dengan nilai berjalan sebelum addendum ini ({d:.0}). Samakan dengan nilai kontrak/addendum disetujui terakhir."
        )),
        _ => None,
    })
}

// ---------------------------------------------------------------------------
// Muat data dan resource
// ---------------------------------------------------------------------------

pub(crate) async fn find_addendum(pool: &MySqlPool, id: i64) -> Result<kontrak::AddendumRow, ApiError> {
    let sql = format!("{} WHERE id = ?", kontrak::SELECT_ADDENDUM);
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    kontrak::map_addendum(&row).map_err(internal)
}

/// Kontrak induk dari addendum. Baris yang hilang dianggap tidak ditemukan.
pub(crate) async fn find_kontrak(
    pool: &MySqlPool,
    id: i64,
) -> Result<kontrak::KontrakRow, ApiError> {
    kontrak::find_row(pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)
}

/// Bagian resource yang ikut dimuat, sesuai `with()` pada tiap aksi di Laravel.
#[derive(Clone, Copy, Default)]
struct Include {
    items: bool,
    people: bool,
    kontrak: bool,
}

/// Ringkasan banyak user sekaligus (satu query per chunk 1000 id).
/// User yang tidak ada tidak masuk map (pemanggil mengirim null).
async fn user_summaries(
    pool: &MySqlPool,
    ids: &[i64],
) -> Result<HashMap<i64, Value>, ApiError> {
    let mut uniq: Vec<i64> = ids.to_vec();
    uniq.sort_unstable();
    uniq.dedup();
    let mut out = HashMap::with_capacity(uniq.len());
    for chunk in uniq.chunks(1000) {
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id, name FROM users WHERE id IN ({})",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await.map_err(internal)? {
            let id: i64 = r.try_get("id").map_err(internal)?;
            out.insert(
                id,
                json!({
                    "id": id,
                    "name": r.try_get::<String, _>("name").map_err(internal)?,
                }),
            );
        }
    }
    Ok(out)
}

/// Ringkasan kontrak untuk `KontrakAddendumResource` (`kontrak` pada index `all` dan `show`).
async fn kontrak_summary(pool: &MySqlPool, kontrak_id: i64) -> Result<Value, ApiError> {
    Ok(kontrak_summaries(pool, &[kontrak_id])
        .await?
        .remove(&kontrak_id)
        .unwrap_or(Value::Null))
}

/// Ringkasan banyak kontrak sekaligus untuk satu halaman addendum: baris
/// kontrak, pekerjaan pivot, pekerjaan utama, penyedia, dan nilai berjalan
/// masing-masing dimuat batch `IN (...)`, bukan ±6 query per addendum.
/// Kontrak yang tidak ada tidak masuk map (pemanggil mengirim null).
async fn kontrak_summaries(
    pool: &MySqlPool,
    kontrak_ids: &[i64],
) -> Result<HashMap<i64, Value>, ApiError> {
    let kontrak_map = kontrak::find_rows_many(pool, kontrak_ids).await?;
    if kontrak_map.is_empty() {
        return Ok(HashMap::new());
    }
    let found_ids: Vec<i64> = kontrak_map.keys().copied().collect();

    // Pekerjaan pivot per kontrak, urut id pekerjaan.
    let mut pivot_map: HashMap<i64, Vec<Value>> =
        found_ids.iter().map(|id| (*id, Vec::new())).collect();
    for chunk in found_ids.chunks(1000) {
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
            if let Some(list) = pivot_map.get_mut(&kid) {
                list.push(json!({
                    "id": r.try_get::<i64, _>("id").map_err(internal)?,
                    "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(internal)?,
                    "kode_rekening": r.try_get::<Option<String>, _>("kode_rekening").map_err(internal)?,
                }));
            }
        }
    }

    // Pekerjaan utama (id_pekerjaan) semua kontrak.
    let utama_ids: Vec<i64> = kontrak_map
        .values()
        .filter_map(|k| k.id_pekerjaan)
        .collect();
    let mut utama_map: HashMap<i64, Value> = HashMap::new();
    for chunk in utama_ids.chunks(1000) {
        if chunk.is_empty() {
            continue;
        }
        let sql = format!(
            "SELECT CAST(id AS SIGNED) AS id, nama_paket, kode_rekening FROM tbl_pekerjaan \
             WHERE id IN ({})",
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
                json!({
                    "id": id,
                    "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(internal)?,
                    "kode_rekening": r.try_get::<Option<String>, _>("kode_rekening").map_err(internal)?,
                }),
            );
        }
    }

    // Penyedia semua kontrak.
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

    let kontrak_rows: Vec<kontrak::KontrakRow> = kontrak_map.values().cloned().collect();
    let berjalan_map = kontrak::nilai_berjalan_many(pool, &kontrak_rows).await?;

    let mut out = HashMap::with_capacity(kontrak_map.len());
    for (kid, k) in &kontrak_map {
        let (nilai_berjalan, tgl_berjalan) = berjalan_map
            .get(kid)
            .copied()
            .unwrap_or((k.nilai_kontrak, k.tgl_selesai));
        out.insert(
            *kid,
            json!({
                "id": k.id,
                "spk": k.spk,
                "kode_paket": k.kode_paket,
                "nilai_kontrak": k.nilai_kontrak.map_or(Value::Null, number_like_php),
                "nilai_kontrak_berjalan": nilai_berjalan.map_or(Value::Null, number_like_php),
                "tgl_selesai": fmt_date(k.tgl_selesai),
                "tgl_selesai_berjalan": fmt_date(tgl_berjalan),
                "pekerjaan": k
                    .id_pekerjaan
                    .and_then(|id| utama_map.get(&id).cloned())
                    .unwrap_or(Value::Null),
                "pekerjaans": pivot_map.remove(kid).unwrap_or_default(),
                "penyedia": k
                    .id_penyedia
                    .and_then(|id| penyedia_map.get(&id).cloned())
                    .unwrap_or(Value::Null),
            }),
        );
    }
    Ok(out)
}

/// `KontrakAddendumResource` dengan relasi yang dimuat sesuai aksi.
async fn resource(
    state: &AppState,
    row: &kontrak::AddendumRow,
    inc: Include,
    actor: Option<&Actor>,
) -> Result<Value, ApiError> {
    Ok(resources(state, std::slice::from_ref(row), inc, actor)
        .await?
        .into_iter()
        .next()
        .unwrap_or(Value::Null))
}

/// `KontrakAddendumResource` satu halaman sekaligus: items, attachments,
/// creator/approver, dan ringkasan kontrak dimuat batch `IN (...)` per
/// halaman, bukan per addendum. Lampiran tidak lagi diambil dua kali
/// (sebelumnya `addendum_json` dan `resource` sama-sama query media).
/// Bentuk dan urutan respons sama seperti per baris sebelumnya.
async fn resources(
    state: &AppState,
    rows: &[kontrak::AddendumRow],
    inc: Include,
    actor: Option<&Actor>,
) -> Result<Vec<Value>, ApiError> {
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let mut items_map = if inc.items {
        kontrak::addendum_items_many(&state.pool, &ids).await?
    } else {
        HashMap::new()
    };
    let mut atts_map = kontrak::attachments_many(state, &ids).await?;
    let users_map = if inc.people {
        let user_ids: Vec<i64> = rows
            .iter()
            .flat_map(|r| [r.created_by, r.approved_by])
            .flatten()
            .collect();
        user_summaries(&state.pool, &user_ids).await?
    } else {
        HashMap::new()
    };
    let kontrak_map = if inc.kontrak {
        let kontrak_ids: Vec<i64> = rows.iter().map(|r| r.kontrak_id).collect();
        kontrak_summaries(&state.pool, &kontrak_ids).await?
    } else {
        HashMap::new()
    };

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let items = if inc.items {
            Some(items_map.remove(&row.id).unwrap_or_default())
        } else {
            None
        };
        let mut value = kontrak::addendum_json_with(
            row,
            items,
            atts_map.remove(&row.id).unwrap_or_default(),
        );
        let obj = value
            .as_object_mut()
            .ok_or_else(|| internal("resource addendum bukan objek"))?;
        // can_* dihitung server dari status + role aktor. Tanpa aktor (mis. dari
        // detail kontrak) nilai berbasis status dari addendum_json yang dipakai.
        if let Some(a) = actor {
            let editable = row.status == "draft" || row.status == "ditolak";
            let pelaku = a.is_admin() || a.is_pengawas();
            obj.insert("can_submit".into(), json!(editable && pelaku));
            obj.insert("can_edit".into(), json!(editable && pelaku));
            obj.insert(
                "can_process".into(),
                json!(a.is_admin() && row.status == "diajukan"),
            );
            obj.insert(
                "can_approve".into(),
                json!(a.is_admin() && row.status == "diproses"),
            );
            obj.insert(
                "can_reject".into(),
                json!(a.is_admin() && (row.status == "diajukan" || row.status == "diproses")),
            );
        }
        if inc.people {
            obj.insert(
                "creator".into(),
                row.created_by
                    .and_then(|id| users_map.get(&id).cloned())
                    .unwrap_or(Value::Null),
            );
            obj.insert(
                "approver".into(),
                row.approved_by
                    .and_then(|id| users_map.get(&id).cloned())
                    .unwrap_or(Value::Null),
            );
        }
        if inc.kontrak {
            obj.insert(
                "kontrak".into(),
                kontrak_map.get(&row.kontrak_id).cloned().unwrap_or(Value::Null),
            );
        }
        out.push(value);
    }
    Ok(out)
}

/// Atribut untuk audit: kolom tabel, JSON `attachment_nomors` diurai.
pub(crate) fn attributes(row: &kontrak::AddendumRow) -> Map<String, Value> {
    let attachment: Value = row
        .attachment_nomors
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let mut m = Map::new();
    m.insert("id".into(), json!(row.id));
    m.insert("kontrak_id".into(), json!(row.kontrak_id));
    m.insert("addendum_ke".into(), json!(row.addendum_ke));
    m.insert("nomor_addendum".into(), json!(row.nomor_addendum));
    m.insert("attachment_nomors".into(), attachment);
    m.insert("tanggal_addendum".into(), fmt_date(row.tanggal_addendum));
    m.insert("jenis_addendum".into(), json!(row.jenis_addendum));
    m.insert("alasan".into(), json!(row.alasan));
    m.insert("deskripsi_perubahan".into(), json!(row.deskripsi_perubahan));
    m.insert(
        "nilai_kontrak_sebelum".into(),
        row.nilai_kontrak_sebelum
            .map_or(Value::Null, number_like_php),
    );
    m.insert(
        "nilai_kontrak_sesudah".into(),
        row.nilai_kontrak_sesudah
            .map_or(Value::Null, number_like_php),
    );
    m.insert(
        "tgl_selesai_sebelum".into(),
        fmt_date(row.tgl_selesai_sebelum),
    );
    m.insert(
        "tgl_selesai_sesudah".into(),
        fmt_date(row.tgl_selesai_sesudah),
    );
    m.insert("status".into(), json!(row.status));
    m.insert("alasan_penolakan".into(), json!(row.alasan_penolakan));
    m.insert(
        "kelengkapan_override".into(),
        json!(row.kelengkapan_override),
    );
    m.insert("created_by".into(), json!(row.created_by));
    m.insert("approved_by".into(), json!(row.approved_by));
    m.insert("approved_at".into(), carbon_json(row.approved_at));
    m.insert("created_at".into(), carbon_json(row.created_at));
    m.insert("updated_at".into(), carbon_json(row.updated_at));
    m
}

/// Hanya kolom yang berubah (`getDirty`). `updated_at` ikut bila ada perubahan.
fn dirty(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> Option<(Map<String, Value>, Map<String, Value>)> {
    let mut old = Map::new();
    let mut new = Map::new();
    for (k, v) in after {
        if k == "updated_at" {
            continue;
        }
        if before.get(k) != Some(v) {
            old.insert(k.clone(), before.get(k).cloned().unwrap_or(Value::Null));
            new.insert(k.clone(), v.clone());
        }
    }
    if new.is_empty() {
        return None;
    }
    old.insert(
        "updated_at".into(),
        before.get("updated_at").cloned().unwrap_or(Value::Null),
    );
    new.insert(
        "updated_at".into(),
        after.get("updated_at").cloned().unwrap_or(Value::Null),
    );
    Some((old, new))
}

#[allow(clippy::too_many_arguments)]
async fn audit(
    tx: &mut Transaction<'_, MySql>,
    headers: &HeaderMap,
    actor: u64,
    event: &str,
    id: i64,
    old: Option<Map<String, Value>>,
    new: Option<Map<String, Value>>,
    url: &str,
) -> Result<(), ApiError> {
    audit::write(
        tx,
        audit::Entry {
            actor,
            event,
            auditable_type: MODEL,
            auditable_id: id as u64,
            old,
            new,
            url,
        },
        headers,
    )
    .await
    .map_err(internal)
}

// ---------------------------------------------------------------------------
// Input dan validasi
// ---------------------------------------------------------------------------

/// Field teks kosong dianggap null (`ConvertEmptyStringsToNull`).
fn text_value(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(if *b { "1".into() } else { "0".into() }),
        _ => None,
    }
}

/// Tanggal dengan aturan `date`. Format yang diterima mirip `strtotime` untuk umum.
fn parse_date_str(raw: &str) -> Option<NaiveDate> {
    let s = raw.trim();
    let date_part = s.split(['T', ' ']).next()?;
    for fmt in ["%Y-%m-%d", "%Y/%m/%d", "%m/%d/%Y", "%d-%m-%Y"] {
        if let Ok(d) = NaiveDate::parse_from_str(date_part, fmt) {
            return Some(d);
        }
    }
    None
}

fn numeric(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

#[derive(Debug, Clone, Default)]
struct ItemInput {
    nama_item: Option<String>,
    spesifikasi_sebelum: Option<String>,
    spesifikasi_sesudah: Option<String>,
    volume_sebelum: Option<f64>,
    volume_sesudah: Option<f64>,
    harga_sebelum: Option<f64>,
    harga_sesudah: Option<f64>,
    subtotal_sebelum: Option<f64>,
    subtotal_sesudah: Option<f64>,
}

/// Input addendum yang sudah divalidasi. `None` = field tidak dikirim (tidak diubah).
#[derive(Debug, Default)]
struct AddendumInput {
    addendum_ke: i64,
    nomor_addendum: Option<Option<String>>,
    tanggal_addendum: NaiveDate,
    jenis_addendum: String,
    alasan: Option<Option<String>>,
    deskripsi_perubahan: Option<Option<String>>,
    nilai_kontrak_sebelum: Option<Option<f64>>,
    nilai_kontrak_sesudah: Option<Option<f64>>,
    tgl_selesai_sebelum: Option<Option<NaiveDate>>,
    tgl_selesai_sesudah: Option<Option<NaiveDate>>,
    items: Option<Vec<ItemInput>>,
}

/// Aturan `validateAddendum`. `current` dipakai untuk mengecualikan baris sendiri pada `unique`.
async fn validate_addendum(
    pool: &MySqlPool,
    body: &Value,
    kontrak: &kontrak::KontrakRow,
    current: Option<&kontrak::AddendumRow>,
) -> Result<AddendumInput, ApiError> {
    let kontrak_id = kontrak.id;
    let obj = body.as_object().cloned().unwrap_or_default();
    let mut errs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut input = AddendumInput::default();

    // addendum_ke: wajib, integer >= 1, unik per kontrak.
    match obj.get("addendum_ke").filter(|v| !v.is_null()) {
        None => foto::add(
            &mut errs,
            "addendum_ke",
            "Addendum ke wajib diisi.".into(),
        ),
        Some(v) => match v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
        {
            Some(n) if n >= 1 => {
                let taken: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM tbl_kontrak_addendums WHERE kontrak_id = ? AND addendum_ke = ? AND id <> ?",
                )
                .bind(kontrak_id)
                .bind(n)
                .bind(current.map_or(0, |c| c.id))
                .fetch_one(pool)
                .await
                .map_err(internal)?;
                if taken > 0 {
                    foto::add(
                        &mut errs,
                        "addendum_ke",
                        "Addendum ke tersebut sudah ada untuk kontrak ini.".into(),
                    );
                }
                input.addendum_ke = n;
            }
            _ => foto::add(
                &mut errs,
                "addendum_ke",
                "Addendum ke wajib bilangan bulat minimal 1.".into(),
            ),
        },
    }

    // nomor_addendum: nullable, max 100, unik di addendum dan di register dokumen.
    match obj.get("nomor_addendum").and_then(text_value) {
        None => {
            if obj.contains_key("nomor_addendum") {
                input.nomor_addendum = Some(None);
            }
        }
        Some(nomor) => {
            if nomor.chars().count() > 100 {
                foto::add(
                    &mut errs,
                    "nomor_addendum",
                    "Nomor addendum maksimal 100 karakter.".into(),
                );
            } else {
                if nomor_taken(pool, &nomor, kontrak_id, current.map_or(0, |c| c.id)).await? {
                    foto::add(
                        &mut errs,
                        "nomor_addendum",
                        "Nomor addendum sudah dipakai addendum atau register dokumen lain.".into(),
                    );
                }
                input.nomor_addendum = Some(Some(nomor));
            }
        }
    }

    // tanggal_addendum: wajib, date.
    match obj.get("tanggal_addendum").and_then(text_value) {
        None => foto::add(
            &mut errs,
            "tanggal_addendum",
            "Tanggal addendum wajib diisi.".into(),
        ),
        Some(s) => match parse_date_str(&s) {
            Some(d) => input.tanggal_addendum = d,
            None => foto::add(
                &mut errs,
                "tanggal_addendum",
"Tanggal addendum harus tanggal yang valid.".into(),
            ),
        },
    }

    // jenis_addendum: wajib, salah satu dari daftar.
    match obj.get("jenis_addendum").and_then(text_value) {
        None => foto::add(
            &mut errs,
            "jenis_addendum",
            "Jenis addendum wajib diisi.".into(),
        ),
        Some(j) if JENIS.contains(&j.as_str()) => input.jenis_addendum = j,
        Some(_) => foto::add(
            &mut errs,
            "jenis_addendum",
            "Jenis addendum tidak valid.".into(),
        ),
    }

    input.alasan = optional_text(&obj, "alasan", &mut errs);
    input.deskripsi_perubahan = optional_text(&obj, "deskripsi_perubahan", &mut errs);
    input.nilai_kontrak_sebelum = optional_money(&obj, "nilai_kontrak_sebelum", &mut errs);
    input.nilai_kontrak_sesudah = optional_money(&obj, "nilai_kontrak_sesudah", &mut errs);
    input.tgl_selesai_sebelum = optional_date(&obj, "tgl_selesai_sebelum", &mut errs);
    input.tgl_selesai_sesudah = optional_date(&obj, "tgl_selesai_sesudah", &mut errs);

    match obj.get("items") {
        None => {}
        Some(Value::Null) => input.items = None,
        Some(Value::Array(list)) => {
            let mut items = Vec::with_capacity(list.len());
            for (i, raw) in list.iter().enumerate() {
                let Some(item) = raw.as_object() else {
                    foto::add(
                        &mut errs,
                        &format!("items.{i}"),
                        format!("Item ke-{} harus berupa objek.", i + 1),
                    );
                    continue;
                };
                items.push(parse_item(item, i, &mut errs));
            }
            input.items = Some(items);
        }
        Some(_) => foto::add(
            &mut errs,
            "items",
            "Items harus berupa daftar.".into(),
        ),
    }

    // ---- Validasi silang atas nilai efektif (input menimpa baris lama). ----
    let eff = |baru: &Option<Option<String>>, lama: Option<&String>| -> Option<String> {
        match baru {
            Some(v) => v.clone(),
            None => lama.cloned(),
        }
    };
    let eff_alasan = eff(&input.alasan, current.and_then(|c| c.alasan.as_ref()));
    if eff_alasan.as_deref().map(str::trim).filter(|t| !t.is_empty()).is_none() {
        foto::add(
            &mut errs,
            "alasan",
            "Alasan addendum wajib diisi.".into(),
        );
    }
    let eff_nilai_sebelum = match input.nilai_kontrak_sebelum {
        Some(v) => v,
        None => current.and_then(|c| c.nilai_kontrak_sebelum),
    };
    let eff_nilai_sesudah = match input.nilai_kontrak_sesudah {
        Some(v) => v,
        None => current.and_then(|c| c.nilai_kontrak_sesudah),
    };
    let eff_tgl_sebelum = match input.tgl_selesai_sebelum {
        Some(v) => v,
        None => current.and_then(|c| c.tgl_selesai_sebelum),
    };
    let eff_tgl_sesudah = match input.tgl_selesai_sesudah {
        Some(v) => v,
        None => current.and_then(|c| c.tgl_selesai_sesudah),
    };
    if input.jenis_addendum == "biaya" || input.jenis_addendum == "teknis_biaya" {
        match (eff_nilai_sebelum, eff_nilai_sesudah) {
            (Some(a), Some(b)) if (a - b).abs() > 0.5 => {}
            (Some(_), Some(_)) => foto::add(
                &mut errs,
                "nilai_kontrak_sesudah",
                "Jenis addendum biaya wajib mengubah nilai kontrak (nilai sesudah harus berbeda dari nilai sebelum).".into(),
            ),
            _ => foto::add(
                &mut errs,
                "nilai_kontrak_sesudah",
                "Jenis addendum biaya wajib mengisi nilai kontrak sebelum dan sesudah.".into(),
            ),
        }
    }
    if let (Some(a), Some(b)) = (eff_tgl_sebelum, eff_tgl_sesudah) {
        if b < a {
            foto::add(
                &mut errs,
                "tgl_selesai_sesudah",
                "Tanggal selesai sesudah tidak boleh lebih awal dari tanggal selesai sebelum.".into(),
            );
        }
    }
    if let Some(b) = eff_tgl_sesudah {
        if input.tanggal_addendum > b {
            foto::add(
                &mut errs,
                "tgl_selesai_sesudah",
                "Tanggal selesai sesudah tidak boleh lebih awal dari tanggal addendum.".into(),
            );
        }
    }
    // Urutan tanggal antar-addendum: ke-n tidak boleh mendahului ke-(n-1)
    // dan tidak boleh melewati ke-(n+1) yang sudah ada.
    if input.addendum_ke >= 1 {
        let tetangga: Vec<(i64, Option<NaiveDate>)> = sqlx::query(
            "SELECT CAST(addendum_ke AS SIGNED), tanggal_addendum FROM tbl_kontrak_addendums \
             WHERE kontrak_id = ? AND id <> ? AND addendum_ke IN (?, ?)",
        )
        .bind(kontrak_id)
        .bind(current.map_or(0, |c| c.id))
        .bind(input.addendum_ke - 1)
        .bind(input.addendum_ke + 1)
        .fetch_all(pool)
        .await
        .map_err(internal)?
        .iter()
        .map(|r| -> Result<(i64, Option<NaiveDate>), ApiError> {
            Ok((
                r.try_get(0).map_err(internal)?,
                r.try_get(1).map_err(internal)?,
            ))
        })
        .collect::<Result<Vec<_>, _>>()?;
        for (ke, tgl) in tetangga {
            let Some(tgl) = tgl else { continue };
            if ke == input.addendum_ke - 1 && input.tanggal_addendum < tgl {
                foto::add(
                    &mut errs,
                    "tanggal_addendum",
                    format!(
                        "Tanggal addendum ke-{} tidak boleh lebih awal dari tanggal addendum ke-{} ({}).",
                        input.addendum_ke,
                        ke,
                        tgl.format("%Y-%m-%d")
                    ),
                );
            }
            if ke == input.addendum_ke + 1 && input.tanggal_addendum > tgl {
                foto::add(
                    &mut errs,
                    "tanggal_addendum",
                    format!(
                        "Tanggal addendum ke-{} tidak boleh melewati tanggal addendum ke-{} ({}).",
                        input.addendum_ke,
                        ke,
                        tgl.format("%Y-%m-%d")
                    ),
                );
            }
        }
        if let Some(pesan) = cek_rantai_nilai(
            pool,
            kontrak,
            input.addendum_ke,
            eff_nilai_sebelum,
            current.map_or(0, |c| c.id),
        )
        .await?
        {
            foto::add(&mut errs, "nilai_kontrak_sebelum", pesan);
        }
    }
    // Rekonsiliasi item: total subtotal sesudah harus sama dengan nilai
    // sesudah (toleransi pembulatan Rp1) bila item dikirim dan subtotalnya
    // bisa dihitung (subtotal eksplisit, atau volume x harga).
    if let (Some(items), Some(nilai_sesudah)) = (&input.items, eff_nilai_sesudah) {
        if !items.is_empty() {
            let mut total = 0.0_f64;
            let mut terhitung = true;
            for item in items {
                match item.subtotal_sesudah {
                    Some(v) => total += v,
                    None => match (item.volume_sesudah, item.harga_sesudah) {
                        (Some(v), Some(h)) => total += v * h,
                        _ => terhitung = false,
                    },
                }
            }
            if terhitung && (total - nilai_sesudah).abs() > 1.0 {
                foto::add(
                    &mut errs,
                    "items",
                    format!(
                        "Total subtotal item sesudah ({total:.0}) tidak sama dengan nilai kontrak sesudah ({nilai_sesudah:.0})."
                    ),
                );
            }
        }
    }

    if errs.is_empty() {
        Ok(input)
    } else {
        Err(ApiError::validation(
            "Data yang dikirim tidak valid.",
            errs,
        ))
    }
}

fn optional_text(
    obj: &Map<String, Value>,
    key: &str,
    errs: &mut BTreeMap<String, Vec<String>>,
) -> Option<Option<String>> {
    let v = obj.get(key)?;
    match text_value(v) {
        None => Some(None),
        Some(s) if v.is_string() || v.is_number() => Some(Some(s)),
        Some(_) => {
            foto::add(
                errs,
                key,
                format!("{} harus berupa teks.", attr_name(key)),
            );
            None
        }
    }
}

fn optional_money(
    obj: &Map<String, Value>,
    key: &str,
    errs: &mut BTreeMap<String, Vec<String>>,
) -> Option<Option<f64>> {
    let v = obj.get(key)?;
    if v.is_null() || text_value(v).is_none() {
        return Some(None);
    }
    match numeric(v) {
        Some(n) if n >= 0.0 => Some(Some(n)),
        Some(_) => {
            foto::add(
                errs,
                key,
                format!("{} tidak boleh negatif.", attr_name(key)),
            );
            None
        }
        None => {
            foto::add(
                errs,
                key,
                format!("{} harus berupa angka.", attr_name(key)),
            );
            None
        }
    }
}

fn optional_date(
    obj: &Map<String, Value>,
    key: &str,
    errs: &mut BTreeMap<String, Vec<String>>,
) -> Option<Option<NaiveDate>> {
    let v = obj.get(key)?;
    match text_value(v) {
        None => Some(None),
        Some(s) => match parse_date_str(&s) {
            Some(d) => Some(Some(d)),
            None => {
                foto::add(
                    errs,
                    key,
                    format!("{} harus tanggal yang valid.", attr_name(key)),
                );
                None
            }
        },
    }
}

fn parse_item(
    item: &Map<String, Value>,
    index: usize,
    errs: &mut BTreeMap<String, Vec<String>>,
) -> ItemInput {
    let key = |field: &str| format!("items.{index}.{field}");
    let mut out = ItemInput::default();
    if let Some(v) = item.get("nama_item").and_then(text_value) {
        if v.chars().count() > 255 {
            foto::add(
                errs,
                &key("nama_item"),
                "Nama item maksimal 255 karakter.".into(),
            );
        } else {
            out.nama_item = Some(v);
        }
    }
    out.spesifikasi_sebelum = item.get("spesifikasi_sebelum").and_then(text_value);
    out.spesifikasi_sesudah = item.get("spesifikasi_sesudah").and_then(text_value);
    let num = |field: &str, min0: bool, errs: &mut BTreeMap<String, Vec<String>>| -> Option<f64> {
        let v = item.get(field).filter(|v| text_value(v).is_some())?;
        match numeric(v) {
            Some(n) if !min0 || n >= 0.0 => Some(n),
            Some(_) => {
                foto::add(
                    errs,
                    &key(field),
                    format!("{} tidak boleh negatif.", attr_name(field)),
                );
                None
            }
            None => {
                foto::add(
                    errs,
                    &key(field),
                    format!("{} harus berupa angka.", attr_name(field)),
                );
                None
            }
        }
    };
    out.volume_sebelum = num("volume_sebelum", true, errs);
    out.volume_sesudah = num("volume_sesudah", true, errs);
    out.harga_sebelum = num("harga_sebelum", true, errs);
    out.harga_sesudah = num("harga_sesudah", true, errs);
    out.subtotal_sebelum = num("subtotal_sebelum", true, errs);
    out.subtotal_sesudah = num("subtotal_sesudah", true, errs);
    out
}

/// `buildAttachmentNomors`: `attachment_nomor` (objek tipe→nomor) dengan `attachment_tanggal`.
fn build_attachment_nomors(body: &Value) -> Option<Value> {
    let nomors = body.get("attachment_nomor")?.as_object()?;
    if nomors.is_empty() {
        return None;
    }
    let tanggals = body.get("attachment_tanggal").and_then(Value::as_object);
    let mut result = Map::new();
    for (ty, raw) in nomors {
        if label_of(ty).is_none() {
            continue;
        }
        let nomor = match raw {
            Value::String(s) => s.trim().to_string(),
            Value::Number(n) => n.to_string(),
            _ => String::new(),
        };
        if nomor.is_empty() {
            continue;
        }
        let tanggal = tanggals
            .and_then(|t| t.get(ty))
            .cloned()
            .unwrap_or(Value::Null);
        result.insert(ty.clone(), json!({ "nomor": nomor, "tanggal": tanggal }));
    }
    if result.is_empty() {
        None
    } else {
        Some(Value::Object(result))
    }
}

// ---------------------------------------------------------------------------
// Register dan sequence
// ---------------------------------------------------------------------------

/// `linkRegister`: kaitkan register dengan nomor yang sama dan belum punya addendum.
async fn link_register(
    tx: &mut Transaction<'_, MySql>,
    row: &kontrak::AddendumRow,
) -> Result<(), ApiError> {
    let Some(nomor) = row.nomor_addendum.as_deref().filter(|n| !n.is_empty()) else {
        return Ok(());
    };
    sqlx::query(
        "UPDATE tbl_document_registers SET addendum_id = ? WHERE kontrak_id = ? AND nomor = ? AND addendum_id IS NULL",
    )
    .bind(row.id)
    .bind(row.kontrak_id)
    .bind(nomor)
    .execute(&mut **tx)
    .await
    .map_err(internal)?;
    Ok(())
}

/// Catat/tautkan nomor addendum ke ledger satu pintu. Reservasi dari
/// generate ditautkan ke addendum ini; nomor ketik bebas dicatat manual
/// tanpa urutan dan ditolak bila sudah aktif untuk kontrak/ref lain.
/// Parsing teks nomor untuk melompatkan counter tidak dipakai lagi.
async fn catat_nomor_addendum(
    tx: &mut Transaction<'_, MySql>,
    row: &kontrak::AddendumRow,
    user_id: u64,
) -> Result<(), ApiError> {
    let Some(nomor) = row
        .nomor_addendum
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    else {
        return Ok(());
    };
    // Catat manual: tahun ledger ikut tahun tanggal addendum. Reservasi
    // otomatis tahun anggaran aktif tetap tertaut lewat pencarian reservasi
    // di `taut_atau_catat_manual_tx` walaupun tahunnya beda. Tanpa tanggal
    // addendum, tahun dari akhiran nomor lalu tahun berjalan.
    let tahun = match row.tanggal_addendum {
        Some(t) => t.year() as i64,
        None => penomoran::tahun_dari_nomor(nomor, year_of(None) as i64),
    };
    let pekerjaan_id: Option<i64> =
        sqlx::query_scalar("SELECT CAST(id_pekerjaan AS SIGNED) FROM tbl_kontrak WHERE id = ?")
            .bind(row.kontrak_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(internal)?
            .flatten();
    let catatan = penomoran::Catatan {
        tahun_anggaran: tahun,
        sequence_number: None,
        nomor: nomor.to_string(),
        type_id: None,
        modul: "addendum",
        pekerjaan_id,
        kontrak_id: Some(row.kontrak_id),
        ref_id: Some(row.id),
        ref_type: Some("addendum".to_string()),
        perihal: Some(format!("Addendum ke-{}", row.addendum_ke)),
        tanggal_dokumen: row.tanggal_addendum,
        created_by: Some(user_id),
    };
    match penomoran::taut_atau_catat_manual_tx(tx, &catatan).await {
        Ok(_) => Ok(()),
        Err(penomoran::CatatError::Duplikat(n)) => {
            let mut errors = BTreeMap::new();
            errors.insert(
                "nomor_addendum".to_string(),
                vec![format!(
                    "Nomor {n} sudah tercatat aktif pada tahun yang sama."
                )],
            );
            Err(ApiError::validation("Data yang dikirim tidak valid.", errors))
        }
        Err(penomoran::CatatError::Db(e)) => Err(internal(e)),
    }
}

/// Batalkan ledger nomor addendum lama saat nomor diganti/dikosongkan.
/// Berlaku ke depan: hanya baris aktif yang tertaut ke addendum ini.
async fn batalkan_nomor_lama(
    tx: &mut Transaction<'_, MySql>,
    addendum_id: i64,
    nomor_lama: Option<&str>,
) -> Result<(), ApiError> {
    if let Some(nomor) = nomor_lama.map(str::trim).filter(|n| !n.is_empty()) {
        penomoran::batalkan_nomor_ref_tx(
            tx,
            "addendum",
            addendum_id,
            nomor,
            "Nomor addendum diganti atau dikosongkan",
        )
        .await
        .map_err(internal)?;
    }
    Ok(())
}

/// Tautkan reservasi nomor lampiran hasil generate ke addendum yang baru
/// tersimpan: baris ledger aktif modul addendum untuk kontrak ini dengan
/// `ref_type = addendum_lampiran:<tipe>` dan teks nomor yang sama diisi
/// `ref_id` addendum. Nomor lampiran ketik bebas tanpa reservasi tidak
/// dicatat manual di sini (register lampirannya tercatat saat process).
async fn taut_reservasi_lampiran(
    tx: &mut Transaction<'_, MySql>,
    row: &kontrak::AddendumRow,
) -> Result<(), ApiError> {
    let nomors: Value = row
        .attachment_nomors
        .as_deref()
        .and_then(|t| serde_json::from_str(t).ok())
        .unwrap_or(Value::Null);
    let Some(obj) = nomors.as_object() else {
        return Ok(());
    };
    for (ty, entry) in obj {
        if label_of(ty).is_none() {
            continue;
        }
        let Some(nomor) = entry.get("nomor").and_then(text_value) else {
            continue;
        };
        sqlx::query(
            "UPDATE tbl_penomoran_ledger SET ref_id = ?, updated_at = NOW() \
             WHERE modul = 'addendum' AND kontrak_id = ? AND nomor = ? \
             AND ref_type = ? AND ref_id IS NULL AND status = 'aktif'",
        )
        .bind(row.id)
        .bind(row.kontrak_id)
        .bind(&nomor)
        .bind(format!("addendum_lampiran:{ty}"))
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    }
    Ok(())
}

/// Tahun dari tanggal addendum (`substr(tanggal, 0, 4)`), atau tahun sekarang bila kosong.
fn year_of(tanggal: Option<NaiveDate>) -> i32 {
    tanggal.map_or_else(|| chrono::Utc::now().year(), |d| d.year())
}

async fn insert_items(
    tx: &mut Transaction<'_, MySql>,
    addendum_id: i64,
    items: &[ItemInput],
) -> Result<(), ApiError> {
    for item in items {
        sqlx::query(
            "INSERT INTO tbl_kontrak_addendum_items (addendum_id, nama_item, spesifikasi_sebelum, spesifikasi_sesudah, \
             volume_sebelum, volume_sesudah, harga_sebelum, harga_sesudah, subtotal_sebelum, subtotal_sesudah, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NOW(), NOW())",
        )
        .bind(addendum_id)
        .bind(&item.nama_item)
        .bind(&item.spesifikasi_sebelum)
        .bind(&item.spesifikasi_sesudah)
        .bind(item.volume_sebelum)
        .bind(item.volume_sesudah)
        .bind(item.harga_sebelum)
        .bind(item.harga_sesudah)
        .bind(item.subtotal_sebelum)
        .bind(item.subtotal_sesudah)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Handler: daftar dan detail
// ---------------------------------------------------------------------------

fn truthy_query(v: Option<&String>) -> Option<&str> {
    v.map(|s| s.as_str()).filter(|s| !s.is_empty())
}

/// `GET /api/kontrak-addendums`: admin. Filter `status` (termasuk
/// pseudo-status `perlu_dilengkapi` untuk register-gap), `tahun` (tahun
/// tanggal addendum), `search` (nomor, alasan, nama paket termasuk pivot
/// konsolidasi `kontrak_pekerjaan`, penyedia), `sort`
/// (`tanggal_desc`|`tanggal_asc`|`nilai_desc`|`nilai_asc`), `page`/`per_page`
/// (maks 100). Respons paginator biasa plus `counts` per status (menghormati
/// search+tahun, tanpa filter status) untuk tab dan export client-side.
pub async fn all(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;

    let status = truthy_query(query.get("status")).filter(|s| *s != "all");
    let search = truthy_query(query.get("search"));
    let tahun = truthy_query(query.get("tahun"))
        .and_then(|t| t.parse::<i64>().ok())
        .filter(|t| (2000..=2100).contains(t));
    let page = page_of(&query);
    let per_page = query
        .get("per_page")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 1)
        .map_or(PER_PAGE, |v| v.min(100));
    let base = format!(
        "{}/api/kontrak-addendums",
        state.app_url.trim_end_matches('/')
    );

    // Klausa bersama search+tahun (tanpa status) untuk daftar dan counts.
    let mut shared = String::from(" WHERE 1 = 1");
    let mut binds: Vec<String> = Vec::new();
    if let Some(search) = search {
        let like = format!("%{search}%");
        shared.push_str(
            " AND (nomor_addendum LIKE ? OR alasan LIKE ? \
             OR kontrak_id IN (SELECT k.id FROM tbl_kontrak k WHERE k.id_pekerjaan IN (SELECT id FROM tbl_pekerjaan WHERE nama_paket LIKE ?)) \
             OR kontrak_id IN (SELECT kp.kontrak_id FROM kontrak_pekerjaan kp JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id WHERE p.nama_paket LIKE ?) \
             OR kontrak_id IN (SELECT k.id FROM tbl_kontrak k WHERE k.id_penyedia IN (SELECT id FROM tbl_penyedia WHERE nama LIKE ?)))",
        );
        binds.extend(std::iter::repeat_n(like, 5));
    }
    if let Some(tahun) = tahun {
        shared.push_str(" AND YEAR(tanggal_addendum) = ?");
        binds.push(tahun.to_string());
    }

    // Counts per status nyata + perlu_dilengkapi (register-gap).
    let mut counts = json!({
        "draft": 0, "diajukan": 0, "diproses": 0, "disetujui": 0, "ditolak": 0,
        "perlu_dilengkapi": 0,
    });
    {
        let sql = format!(
            "SELECT status, COUNT(*) FROM tbl_kontrak_addendums{shared} GROUP BY status"
        );
        let mut q = sqlx::query(&sql);
        for b in &binds {
            q = q.bind(b);
        }
        for r in q.fetch_all(&state.pool).await.map_err(internal)? {
            let st: String = r.try_get(0).map_err(internal)?;
            let n: i64 = r.try_get(1).map_err(internal)?;
            if let Some(slot) = counts.get_mut(&st) {
                *slot = json!(n);
            }
        }
    }
    let gaps = crate::kontrak_register_gap::gap_items(&state.pool).await?;
    let gap_filtered: Vec<Value> = gaps
        .into_iter()
        .map(|(_, v)| v)
        .filter(|v| {
            if let Some(tahun) = tahun {
                let tgl = v["tanggal_register"].as_str().unwrap_or("");
                if !tgl.starts_with(&tahun.to_string()) {
                    return false;
                }
            }
            if let Some(search) = search {
                let needle = search.to_lowercase();
                let hay = format!(
                    "{} {} {} {}",
                    v["nomor_register"].as_str().unwrap_or(""),
                    v["pekerjaan"]["nama_paket"].as_str().unwrap_or(""),
                    v["penyedia"]["nama"].as_str().unwrap_or(""),
                    v["pekerjaans"]
                        .as_array()
                        .map(|list| list
                            .iter()
                            .filter_map(|p| p["nama_paket"].as_str())
                            .collect::<Vec<_>>()
                            .join(" "))
                        .unwrap_or_default(),
                )
                .to_lowercase();
                if !hay.contains(&needle) {
                    return false;
                }
            }
            true
        })
        .collect();
    counts["perlu_dilengkapi"] = json!(gap_filtered.len());

    if status == Some("perlu_dilengkapi") {
        // Baris gap berbentuk addendum supaya tabel FE satu bentuk.
        let mut rows: Vec<Value> = gap_filtered
            .iter()
            .map(|v| {
                json!({
                    "id": Value::Null,
                    "register_id": v["register_id"],
                    "kontrak_id": v["kontrak_id"],
                    "addendum_ke": v["addendum_count"].as_i64().unwrap_or(0) + 1,
                    "nomor_addendum": v["nomor_register"],
                    "tanggal_addendum": v["tanggal_register"],
                    "jenis_addendum": Value::Null,
                    "alasan": v["description"],
                    "alasan_penolakan": Value::Null,
                    "nilai_kontrak_sebelum": Value::Null,
                    "nilai_kontrak_sesudah": v["nilai"],
                    "status": "perlu_dilengkapi",
                    "kelengkapan_override": false,
                    "can_submit": false,
                    "can_edit": false,
                    "can_process": false,
                    "can_approve": false,
                    "can_reject": false,
                    "kontrak": {
                        "id": v["kontrak_id"],
                        "pekerjaan": v["pekerjaan"],
                        "pekerjaans": v["pekerjaans"],
                        "penyedia": v["penyedia"],
                    },
                    "pengawas": v["pengawas"],
                    "attachments": [],
                    "items": [],
                })
            })
            .collect();
        let sort = query.get("sort").map(|s| s.as_str()).unwrap_or("");
        if sort == "tanggal_asc" {
            rows.reverse();
        }
        let total = rows.len() as u64;
        let start = ((page - 1) * per_page) as usize;
        let data: Vec<Value> = rows
            .into_iter()
            .skip(start)
            .take(per_page as usize)
            .collect();
        let mut body = pagination::paginate_with_query(
            data,
            total,
            pagination::PageParams { page, per_page },
            &base,
            "",
        );
        body["counts"] = counts;
        return Ok(Json(body).into_response());
    }

    let mut sql = format!("{}{shared}", kontrak::SELECT_ADDENDUM);
    let mut all_binds = binds.clone();
    if let Some(status) = status {
        sql.push_str(" AND status = ?");
        all_binds.push(status.to_string());
    }
    let count_sql = sql.replacen(
        kontrak::SELECT_ADDENDUM,
        "SELECT COUNT(*) FROM tbl_kontrak_addendums",
        1,
    );
    let mut cq = sqlx::query_scalar::<_, i64>(&count_sql);
    for b in &all_binds {
        cq = cq.bind(b);
    }
    let total = cq.fetch_one(&state.pool).await.map_err(internal)?;

    let order = match query.get("sort").map(|s| s.as_str()) {
        Some("tanggal_asc") => "tanggal_addendum ASC, created_at ASC, id ASC",
        Some("nilai_desc") => "nilai_kontrak_sesudah DESC, id DESC",
        Some("nilai_asc") => "nilai_kontrak_sesudah ASC, id ASC",
        _ => "tanggal_addendum DESC, created_at DESC, id DESC",
    };
    sql.push_str(&format!(" ORDER BY {order} LIMIT ? OFFSET ?"));
    let mut q = sqlx::query(&sql);
    for b in &all_binds {
        q = q.bind(b);
    }
    let rows = q
        .bind(per_page as i64)
        .bind(((page - 1) * per_page) as i64)
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?;
    let addendum_rows: Vec<kontrak::AddendumRow> = rows
        .iter()
        .map(|r| kontrak::map_addendum(r).map_err(internal))
        .collect::<Result<_, _>>()?;
    let data = resources(
        &state,
        &addendum_rows,
        Include {
            items: true,
            people: true,
            kontrak: true,
        },
        Some(&a),
    )
    .await?;
    let mut body = pagination::paginate_with_query(
        data,
        total as u64,
        pagination::PageParams { page, per_page },
        &base,
        "",
    );
    body["counts"] = counts;
    Ok(Json(body).into_response())
}

fn page_of(query: &HashMap<String, String>) -> u64 {
    query
        .get("page")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 1)
        .unwrap_or(1)
}

/// Riwayat audit addendum untuk timeline: aksi, aktor, waktu, perubahan
/// status, dan alasan penolakan bila ada, urut kronologis.
async fn riwayat_audit(
    pool: &MySqlPool,
    addendum_id: i64,
) -> Result<Vec<Value>, ApiError> {
    let rows = sqlx::query(
        "SELECT CAST(a.id AS SIGNED), a.event, CAST(a.user_id AS SIGNED), u.name, \
         CAST(a.old_values AS CHAR), CAST(a.new_values AS CHAR), a.created_at \
         FROM tbl_audit_logs a LEFT JOIN users u ON u.id = a.user_id \
         WHERE a.auditable_type = ? AND a.auditable_id = ? ORDER BY a.id",
    )
    .bind(MODEL)
    .bind(addendum_id as u64)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let parse = |idx: usize| -> Result<Value, ApiError> {
            Ok(r.try_get::<Option<String>, _>(idx)
                .map_err(internal)?
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(Value::Null))
        };
        let old = parse(4)?;
        let new = parse(5)?;
        out.push(json!({
            "id": r.try_get::<i64, _>(0).map_err(internal)?,
            "event": r.try_get::<String, _>(1).map_err(internal)?,
            "actor": {
                "id": r.try_get::<Option<i64>, _>(2).map_err(internal)?,
                "name": r.try_get::<Option<String>, _>(3).map_err(internal)?,
            },
            "status_dari": old.get("status").cloned().unwrap_or(Value::Null),
            "status_ke": new.get("status").cloned().unwrap_or(Value::Null),
            "alasan_penolakan": new.get("alasan_penolakan").cloned().unwrap_or(Value::Null),
            "old_values": old,
            "new_values": new,
            "created_at": carbon_json(r.try_get(6).map_err(internal)?),
        }));
    }
    Ok(out)
}

/// `GET /api/kontrak-addendums/{id}`: detail dengan kontrak, item,
/// pembuat/penyetuju, dan `riwayat` audit untuk timeline persetujuan.
pub async fn show(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    let k = find_kontrak(&state.pool, row.kontrak_id).await?;
    authorize_view_kontrak(&state, &a, &k).await?;
    let mut data = resource(
        &state,
        &row,
        Include {
            items: true,
            people: true,
            kontrak: true,
        },
        Some(&a),
    )
    .await?;
    if let Some(obj) = data.as_object_mut() {
        obj.insert(
            "riwayat".into(),
            Value::Array(riwayat_audit(&state.pool, id).await?),
        );
    }
    Ok(Json(json!({ "data": data })).into_response())
}

/// `GET /api/kontrak-addendums/export?status=&tahun=&search=&format=csv|json`:
/// rekap addendum untuk admin, tanpa pagination (maks 10000 baris), filter
/// sama dengan daftar. Status kosong/`all` ikut memuat baris register-gap
/// sebagai `perlu_dilengkapi`; status `perlu_dilengkapi` hanya baris gap itu.
/// Bila hasil melebihi batas, `truncated` true pada JSON dan header
/// `x-export-truncated: 1` pada CSV supaya pemotongan tidak diam-diam.
/// Format bawaan CSV.
pub async fn export_rekap(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;

    let status = truthy_query(query.get("status")).filter(|s| *s != "all");
    let tahun = truthy_query(query.get("tahun"))
        .and_then(|t| t.parse::<i64>().ok())
        .filter(|t| (2000..=2100).contains(t));
    let search = truthy_query(query.get("search"));

    let mut items: Vec<Value> = Vec::new();
    if status != Some("perlu_dilengkapi") {
        let mut sql = format!("{} WHERE 1 = 1", kontrak::SELECT_ADDENDUM);
        let mut binds: Vec<String> = Vec::new();
        if let Some(status) = status {
            sql.push_str(" AND status = ?");
            binds.push(status.to_string());
        }
        if let Some(tahun) = tahun {
            sql.push_str(" AND YEAR(tanggal_addendum) = ?");
            binds.push(tahun.to_string());
        }
        if let Some(search) = search {
            let like = format!("%{search}%");
            // Pencarian sama dengan daftar: nomor, alasan, nama paket
            // pekerjaan utama maupun pivot konsolidasi, dan penyedia.
            sql.push_str(
                " AND (nomor_addendum LIKE ? OR alasan LIKE ? \
                 OR kontrak_id IN (SELECT k.id FROM tbl_kontrak k WHERE k.id_pekerjaan IN (SELECT id FROM tbl_pekerjaan WHERE nama_paket LIKE ?)) \
                 OR kontrak_id IN (SELECT kp.kontrak_id FROM kontrak_pekerjaan kp JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id WHERE p.nama_paket LIKE ?) \
                 OR kontrak_id IN (SELECT k.id FROM tbl_kontrak k WHERE k.id_penyedia IN (SELECT id FROM tbl_penyedia WHERE nama LIKE ?)))",
            );
            binds.extend(std::iter::repeat_n(like, 5));
        }
        sql.push_str(" ORDER BY tanggal_addendum DESC, id DESC LIMIT 10001");
        let mut q = sqlx::query(&sql);
        for b in &binds {
            q = q.bind(b);
        }
        let rows = q.fetch_all(&state.pool).await.map_err(internal)?;

        for r in &rows {
            let row = kontrak::map_addendum(r).map_err(internal)?;
            let summary = kontrak_summary(&state.pool, row.kontrak_id).await?;
            items.push(json!({
                "id": row.id,
                "register_id": Value::Null,
                "kontrak_id": row.kontrak_id,
                "pekerjaan": summary["pekerjaan"]["nama_paket"].clone(),
                "pekerjaans": summary["pekerjaans"].clone(),
                "penyedia": summary["penyedia"]["nama"].clone(),
                "addendum_ke": row.addendum_ke,
                "nomor_addendum": row.nomor_addendum,
                "tanggal_addendum": fmt_date(row.tanggal_addendum),
                "jenis_addendum": row.jenis_addendum,
                "alasan": row.alasan,
                "nilai_kontrak_sebelum": row.nilai_kontrak_sebelum.map_or(Value::Null, number_like_php),
                "nilai_kontrak_sesudah": row.nilai_kontrak_sesudah.map_or(Value::Null, number_like_php),
                "tgl_selesai_sebelum": fmt_date(row.tgl_selesai_sebelum),
                "tgl_selesai_sesudah": fmt_date(row.tgl_selesai_sesudah),
                "status": row.status,
                "alasan_penolakan": row.alasan_penolakan,
                "kelengkapan_override": row.kelengkapan_override,
            }));
        }
    }

    if status.is_none() || status == Some("perlu_dilengkapi") {
        // Baris register-gap berbentuk sama dengan baris addendum, filter
        // tahun dan search mengikuti counts pada daftar.
        for (_, v) in crate::kontrak_register_gap::gap_items(&state.pool).await? {
            if let Some(tahun) = tahun {
                let tgl = v["tanggal_register"].as_str().unwrap_or("");
                if !tgl.starts_with(&tahun.to_string()) {
                    continue;
                }
            }
            if let Some(search) = search {
                let needle = search.to_lowercase();
                let hay = format!(
                    "{} {} {} {}",
                    v["nomor_register"].as_str().unwrap_or(""),
                    v["pekerjaan"]["nama_paket"].as_str().unwrap_or(""),
                    v["penyedia"]["nama"].as_str().unwrap_or(""),
                    v["pekerjaans"]
                        .as_array()
                        .map(|list| list
                            .iter()
                            .filter_map(|p| p["nama_paket"].as_str())
                            .collect::<Vec<_>>()
                            .join(" "))
                        .unwrap_or_default(),
                )
                .to_lowercase();
                if !hay.contains(&needle) {
                    continue;
                }
            }
            items.push(json!({
                "id": Value::Null,
                "register_id": v["register_id"].clone(),
                "kontrak_id": v["kontrak_id"].clone(),
                "pekerjaan": v["pekerjaan"]["nama_paket"].clone(),
                "pekerjaans": v["pekerjaans"].clone(),
                "penyedia": v["penyedia"]["nama"].clone(),
                "addendum_ke": v["addendum_count"].as_i64().unwrap_or(0) + 1,
                "nomor_addendum": v["nomor_register"].clone(),
                "tanggal_addendum": v["tanggal_register"].clone(),
                "jenis_addendum": Value::Null,
                "alasan": v["description"].clone(),
                "nilai_kontrak_sebelum": Value::Null,
                "nilai_kontrak_sesudah": v["nilai"].clone(),
                "tgl_selesai_sebelum": Value::Null,
                "tgl_selesai_sesudah": Value::Null,
                "status": "perlu_dilengkapi",
                "alasan_penolakan": Value::Null,
                "kelengkapan_override": false,
            }));
        }
    }

    // Gabungan addendum dan gap diurutkan tanggal menurun seperti daftar.
    items.sort_by(|x, y| {
        y["tanggal_addendum"]
            .as_str()
            .unwrap_or("")
            .cmp(x["tanggal_addendum"].as_str().unwrap_or(""))
    });
    let truncated = items.len() > 10000;
    items.truncate(10000);

    if query.get("format").map(|f| f.as_str()) == Some("json") {
        return Ok(Json(json!({
            "data": items,
            "total": items.len(),
            "truncated": truncated,
        }))
        .into_response());
    }
    fn csv_cell(v: &Value) -> String {
        let text = match v {
            Value::Null => String::new(),
            Value::String(t) => t.clone(),
            other => other.to_string(),
        };
        if text.contains([',', '"', '\n']) {
            format!("\"{}\"", text.replace('"', "\"\""))
        } else {
            text
        }
    }
    let kolom = [
        "id",
        "register_id",
        "kontrak_id",
        "pekerjaan",
        "penyedia",
        "addendum_ke",
        "nomor_addendum",
        "tanggal_addendum",
        "jenis_addendum",
        "alasan",
        "nilai_kontrak_sebelum",
        "nilai_kontrak_sesudah",
        "tgl_selesai_sebelum",
        "tgl_selesai_sesudah",
        "status",
        "alasan_penolakan",
        "kelengkapan_override",
    ];
    let mut csv = kolom.join(",");
    csv.push('\n');
    for item in &items {
        let cells: Vec<String> = kolom.iter().map(|k| csv_cell(&item[*k])).collect();
        csv.push_str(&cells.join(","));
        csv.push('\n');
    }
    Ok((
        [
            (axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                axum::http::header::CONTENT_DISPOSITION,
                "attachment; filename=\"rekap-addendum-kontrak.csv\"",
            ),
            (
                axum::http::HeaderName::from_static("x-export-truncated"),
                if truncated { "1" } else { "0" },
            ),
        ],
        csv,
    )
        .into_response())
}

/// `GET /api/kontrak/{id}/addendums`: semua addendum kontrak, urut `addendum_ke`.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let k = find_kontrak(&state.pool, id).await?;
    authorize_view_kontrak(&state, &a, &k).await?;
    let sql = format!(
        "{} WHERE kontrak_id = ? ORDER BY addendum_ke, id",
        kontrak::SELECT_ADDENDUM
    );
    let rows = sqlx::query(&sql)
        .bind(id)
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?;
    let addendum_rows: Vec<kontrak::AddendumRow> = rows
        .iter()
        .map(|r| kontrak::map_addendum(r).map_err(internal))
        .collect::<Result<_, _>>()?;
    let data = resources(
        &state,
        &addendum_rows,
        Include {
            items: true,
            people: true,
            kontrak: false,
        },
        Some(&a),
    )
    .await?;
    Ok(Json(json!({ "data": data })).into_response())
}

// ---------------------------------------------------------------------------
// Handler: nomor
// ---------------------------------------------------------------------------

/// Pengganti `str_replace` berurutan (PHP) dengan daftar pasangan.
/// Nomor SPK untuk prefix lampiran: `DISPERKIM-AMS.N` (tanpa peka huruf) atau `.N.N/N` di akhir.
fn spk_prefix(spk: &str, fallback: String) -> String {
    let lower = spk.to_lowercase();
    let needle = "disperkim-ams.";
    let mut from = 0;
    while let Some(pos) = lower[from..].find(needle) {
        let start = from + pos + needle.len();
        let digits: String = spk[start..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            return digits;
        }
        from = start;
    }
    if let Some(slash) = spk.rfind('/') {
        let right = &spk[slash + 1..];
        let left = &spk[..slash];
        if !right.is_empty() && right.bytes().all(|b| b.is_ascii_digit()) {
            if let Some(dot) = left.rfind('.') {
                let mid = &left[dot + 1..];
                if !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit()) {
                    if let Some(dot2) = left[..dot].rfind('.') {
                        let first = &left[dot2 + 1..dot];
                        if !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()) {
                            return first.to_string();
                        }
                    }
                }
            }
        }
    }
    fallback
}

/// `POST /api/kontrak/{id}/addendum-numbers`: pratinjau nomor addendum dan lampiran.
pub async fn generate_numbers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let k = find_kontrak(&state.pool, id).await?;
    authorize_create(&state, &a, &k).await?;

    let mut errs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let tanggal = body.get("tanggal").and_then(text_value);
    let tanggal_date = match tanggal.as_deref() {
        None => {
            foto::add(
                &mut errs,
                "tanggal",
                "Tanggal wajib diisi.".into(),
            );
            None
        }
        Some(s) => parse_date_str(s).or_else(|| {
            foto::add(
                &mut errs,
                "tanggal",
                "Tanggal harus tanggal yang valid.".into(),
            );
            None
        }),
    };
    let count = match body.get("count").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    }) {
        None => {
            foto::add(&mut errs, "count", "Jumlah nomor wajib diisi.".into());
            None
        }
        Some(n) if (1..=20).contains(&n) => Some(n),
        Some(_) => {
            foto::add(
                &mut errs,
                "count",
                "Jumlah nomor harus antara 1 dan 20.".into(),
            );
            None
        }
    };
    // Jenis nomor addendum eksplisit dari frontend (dropdown Add/Add-T)
    // adalah penentu akhir; hanya keluarga addendum yang diterima.
    let jenis_eksplisit = match body.get("jenis_kode").and_then(text_value) {
        None => None,
        Some(kode) => match normalisasi_jenis_nomor(&kode) {
            Some(keluarga) => Some(keluarga),
            None => {
                foto::add(
                    &mut errs,
                    "jenis_kode",
                    "Jenis nomor addendum harus Add (pengadaan langsung) atau Add-T (tender/seleksi)."
                        .into(),
                );
                None
            }
        },
    };
    if !errs.is_empty() {
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    }
    let (Some(date), Some(count)) = (tanggal_date, count) else {
        return Err(internal("validasi generate nomor tidak lengkap"));
    };

    // Tanpa pilihan eksplisit, jenis diturunkan dari kontrak induk:
    // kode jenis nomor kontrak di ledger, lalu awalan klasifikasi teks
    // nomor induk. Kontrak existing tanpa sinyal tetap Add.
    let tender_induk = if jenis_eksplisit.is_none() {
        let kode_ledger: Vec<String> = sqlx::query_scalar(
            "SELECT t.code FROM tbl_penomoran_ledger l \
             JOIN tbl_document_types t ON t.id = l.type_id \
             WHERE l.modul = 'kontrak' AND l.kontrak_id = ? AND l.status = 'aktif'",
        )
        .bind(k.id)
        .fetch_all(&state.pool)
        .await
        .map_err(internal)?;
        sinyal_tender_induk(
            &kode_ledger,
            &[k.spk.as_deref(), k.sppbj.as_deref(), k.spmk.as_deref()],
        )
    } else {
        None
    };
    let keluarga = pilih_jenis_nomor(jenis_eksplisit, tender_induk);

    let keluarga_types: Vec<(i64, String, Option<String>, Option<String>)> = sqlx::query(
        "SELECT CAST(id AS SIGNED), code, format_template, name FROM tbl_document_types \
         WHERE LOWER(TRIM(code)) IN ('add', 'addendum', 'add-t') ORDER BY id",
    )
    .fetch_all(&state.pool)
    .await
    .map_err(internal)?
    .iter()
    .map(|r| -> Result<_, ApiError> {
        Ok((
            r.try_get(0).map_err(internal)?,
            r.try_get(1).map_err(internal)?,
            r.try_get(2).map_err(internal)?,
            r.try_get(3).map_err(internal)?,
        ))
    })
    .collect::<Result<_, _>>()?;
    let cari = |target: &str| {
        keluarga_types
            .iter()
            .find(|(_, code, _, _)| normalisasi_jenis_nomor(code) == Some(target))
            .cloned()
    };
    // Pilihan eksplisit Add-T yang tipenya belum ada adalah error jelas;
    // turunan otomatis Add-T tanpa tipe Add-T jatuh kembali ke Add
    // supaya kontrak tender lama tidak kehilangan jalur nomornya.
    let addendum_type = match (keluarga, jenis_eksplisit) {
        ("add-t", Some(_)) => cari("add-t"),
        ("add-t", None) => cari("add-t").or_else(|| cari("add")),
        _ => cari("add"),
    };
    let Some((type_id, code, format_template, jenis_nama)) = addendum_type else {
        return Err(unprocessable(if keluarga == "add-t" {
            "Tipe dokumen Addendum Tender/Seleksi (Add-T) belum dikonfigurasi di Master Tipe Dokumen."
        } else {
            "Tipe dokumen Addendum (ADD) belum dikonfigurasi di Master Tipe Dokumen."
        }));
    };

    // Reservasi sungguhan satu pintu: tiap nomor mengambil urutan deret
    // bersama tahun anggaran aktif dan langsung tercatat aktif di ledger,
    // bukan pratinjau kosong. Token tahun dan akhiran pola lampiran memakai
    // tahun anggaran aktif; tanggal addendum tetap asli. Nomor pertama
    // memakai template master tipe; nomor lampiran berikutnya mempertahankan
    // pola teks lama dengan segmen kode bidang kontrak (bukan hardcode AMS).
    // Reservasi tertaut tipe: nomor pertama `addendum`, berikutnya
    // `addendum_lampiran:<tipe>` mengikuti urutan ATTACHMENT_TYPES, dan
    // `ref_id` diisi saat draft tersimpan. Batal form membatalkan lewat
    // endpoint addendum-numbers/batalkan.
    let kode_bidang: Option<String> = sqlx::query_scalar(
        "SELECT b.kode FROM tbl_pekerjaan p \
         LEFT JOIN tbl_kegiatan kg ON kg.id = p.kegiatan_id \
         JOIN bidang b ON b.id = COALESCE(p.bidang_id, kg.bidang_id) \
         WHERE p.id = ? OR p.id IN (SELECT pekerjaan_id FROM kontrak_pekerjaan WHERE kontrak_id = ?) \
         ORDER BY (p.id = ?) DESC, p.id LIMIT 1",
    )
    .bind(k.id_pekerjaan.unwrap_or(0))
    .bind(k.id)
    .bind(k.id_pekerjaan.unwrap_or(0))
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;
    // Fallback jelas bila bidang kontrak tidak diketahui: segmen dinas,
    // bukan mengarang bidang tertentu.
    let segmen_bidang = kode_bidang
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| t.to_uppercase())
        .unwrap_or_else(|| "DISPERKIM".to_string());
    let id_pekerjaan = k.id_pekerjaan.map_or(String::new(), |v| v.to_string());
    let prefix = match k.spk.as_deref() {
        Some(spk) => spk_prefix(spk, id_pekerjaan.clone()),
        None => id_pekerjaan.clone(),
    };
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let year = penomoran::tahun_anggaran_aktif(&mut tx)
        .await
        .map_err(internal)?;
    let year_s = year.to_string();
    let mut numbers: Vec<String> = Vec::new();
    let mut ledger_ids: Vec<i64> = Vec::new();
    for i in 0..count {
        let sequence = penomoran::ambil_urutan_tx(&mut tx, year)
            .await
            .map_err(internal)?;
        let nomor = if i == 0 {
            penomoran::format_nomor(
                format_template.as_deref(),
                &code,
                date,
                year,
                sequence,
                Some(k.id),
                k.id_pekerjaan,
            )
        } else {
            format!("{id_pekerjaan}.{sequence:03}/{prefix}/{segmen_bidang}/{year_s}")
        };
        let ref_type = if i == 0 {
            "addendum".to_string()
        } else if let Some((ty, _)) = ATTACHMENT_TYPES.get((i - 1) as usize) {
            format!("addendum_lampiran:{ty}")
        } else {
            "addendum_lampiran".to_string()
        };
        let catatan = penomoran::Catatan {
            tahun_anggaran: year,
            sequence_number: Some(sequence),
            nomor: nomor.clone(),
            type_id: Some(type_id),
            modul: "addendum",
            pekerjaan_id: k.id_pekerjaan,
            kontrak_id: Some(k.id),
            ref_id: None,
            ref_type: Some(ref_type),
            perihal: Some("Addendum kontrak".to_string()),
            tanggal_dokumen: Some(date),
            created_by: Some(a.user_id),
        };
        match penomoran::catat_tx(&mut tx, &catatan).await {
            Ok(id) => ledger_ids.push(id),
            Err(penomoran::CatatError::Duplikat(n)) => {
                return Err(unprocessable(&format!(
                    "Nomor {n} sudah tercatat aktif pada tahun yang sama."
                )));
            }
            Err(penomoran::CatatError::Db(e)) => return Err(internal(e)),
        }
        numbers.push(nomor);
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({
        "numbers": numbers,
        "ledger_id": ledger_ids.first().copied(),
        "ledger_ids": ledger_ids,
        "kode_bidang": segmen_bidang,
        "jenis_kode": code,
        "jenis_nama": jenis_nama,
    }))
    .into_response())
}

/// `POST /api/kontrak/{id}/addendum-numbers/batalkan`: batalkan reservasi
/// nomor generate yang belum tertaut addendum tersimpan (dipakai FE saat
/// Batal form). Body `{"ledger_ids": [...]}` dan/atau `{"numbers": [...]}`.
/// Hanya reservasi milik pemanggil (admin bebas) untuk kontrak ini, modul
/// addendum, `ref_id` kosong, dan masih aktif yang dibatalkan; sisanya
/// dilaporkan sebagai tidak dibatalkan, bukan error.
pub async fn cancel_number_reservations(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let k = find_kontrak(&state.pool, id).await?;
    authorize_create(&state, &a, &k).await?;

    let ledger_ids: Vec<i64> = body
        .get("ledger_ids")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let numbers: Vec<String> = body
        .get("numbers")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|v| text_value(v)).collect())
        .unwrap_or_default();
    if ledger_ids.is_empty() && numbers.is_empty() {
        let mut errs = BTreeMap::new();
        foto::add(
            &mut errs,
            "ledger_ids",
            "Sebutkan ledger_ids atau numbers reservasi yang dibatalkan.".into(),
        );
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    }

    let mut tx = state.pool.begin().await.map_err(internal)?;
    let mut dibatalkan: Vec<i64> = Vec::new();
    // Kandidat: reservasi belum tertaut untuk kontrak ini.
    let rows = sqlx::query(
        "SELECT CAST(id AS SIGNED), nomor, CAST(created_by AS SIGNED) FROM tbl_penomoran_ledger \
         WHERE modul = 'addendum' AND kontrak_id = ? AND ref_id IS NULL AND status = 'aktif' FOR UPDATE",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    for r in &rows {
        let ledger_id: i64 = r.try_get(0).map_err(internal)?;
        let nomor: String = r.try_get(1).map_err(internal)?;
        let created_by: Option<i64> = r.try_get(2).map_err(internal)?;
        let diminta = ledger_ids.contains(&ledger_id) || numbers.iter().any(|n| n == &nomor);
        let milik = a.is_admin() || created_by == Some(a.user_id as i64);
        if diminta && milik {
            sqlx::query(
                "UPDATE tbl_penomoran_ledger SET status = 'batal', \
                 alasan_batal = 'Reservasi nomor addendum dibatalkan sebelum draft tersimpan', \
                 updated_at = NOW() WHERE id = ? AND status = 'aktif' AND ref_id IS NULL",
            )
            .bind(ledger_id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
            dibatalkan.push(ledger_id);
        }
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({
        "message": "Reservasi nomor yang belum terpakai dibatalkan",
        "cancelled_ledger_ids": dibatalkan,
    }))
    .into_response())
}

// ---------------------------------------------------------------------------
// Handler: tulis addendum
// ---------------------------------------------------------------------------

/// `POST /api/kontrak/{id}/addendums`: buat draft beserta item.
pub async fn store(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let k = find_kontrak(&state.pool, id).await?;
    authorize_create(&state, &a, &k).await?;
    let input = validate_addendum(&state.pool, &body, &k, None).await?;

    let url = format!(
        "{}/api/kontrak-addendums",
        state.app_url.trim_end_matches('/')
    );
    let attachment = build_attachment_nomors(&body).map(|v| v.to_string());
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let res = sqlx::query(
        "INSERT INTO tbl_kontrak_addendums (kontrak_id, addendum_ke, nomor_addendum, attachment_nomors, tanggal_addendum, \
         jenis_addendum, alasan, deskripsi_perubahan, nilai_kontrak_sebelum, nilai_kontrak_sesudah, tgl_selesai_sebelum, \
         tgl_selesai_sesudah, status, kelengkapan_override, created_by, approved_by, approved_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'draft', 0, ?, NULL, NULL, NOW(), NOW())",
    )
    .bind(id)
    .bind(input.addendum_ke)
    .bind(input.nomor_addendum.clone().flatten())
    .bind(attachment)
    .bind(input.tanggal_addendum)
    .bind(&input.jenis_addendum)
    .bind(input.alasan.clone().flatten())
    .bind(input.deskripsi_perubahan.clone().flatten())
    .bind(input.nilai_kontrak_sebelum.flatten())
    .bind(input.nilai_kontrak_sesudah.flatten())
    .bind(input.tgl_selesai_sebelum.flatten())
    .bind(input.tgl_selesai_sesudah.flatten())
    .bind(a.user_id)
    .execute(&mut *tx)
    .await
    .map_err(|e| {
        // Tabrakan unik (kontrak_id, addendum_ke) dari store ganda bersamaan
        // adalah error validasi 422, bukan 500.
        if matches!(&e, sqlx::Error::Database(d) if d.code().as_deref() == Some("1062")) {
            let mut errs = BTreeMap::new();
            foto::add(
                &mut errs,
                "addendum_ke",
                "Addendum ke tersebut sudah ada untuk kontrak ini.".into(),
            );
            ApiError::validation("Data yang dikirim tidak valid.", errs)
        } else {
            internal(e)
        }
    })?;
    let new_id = res.last_insert_id() as i64;
    let row = kontrak::map_addendum(
        &sqlx::query(&format!("{} WHERE id = ?", kontrak::SELECT_ADDENDUM))
            .bind(new_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(internal)?,
    )
    .map_err(internal)?;
    link_register(&mut tx, &row).await?;
    insert_items(&mut tx, new_id, input.items.as_deref().unwrap_or(&[])).await?;

    catat_nomor_addendum(&mut tx, &row, a.user_id).await?;
    taut_reservasi_lampiran(&mut tx, &row).await?;

    audit(
        &mut tx,
        &headers,
        a.user_id,
        "created",
        new_id,
        None,
        Some(attributes(&row)),
        &url,
    )
    .await?;
    tx.commit().await.map_err(internal)?;

    let row = find_addendum(&state.pool, new_id).await?;
    let out = resource(
        &state,
        &row,
        Include {
            items: true,
            ..Default::default()
        },
        Some(&a),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(json!({ "data": out }))).into_response())
}

/// `PUT` dan `PATCH /api/kontrak-addendums/{id}`. Field yang tidak dikirim tidak diubah.
pub async fn update(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let current = find_addendum(&state.pool, id).await?;
    let k = find_kontrak(&state.pool, current.kontrak_id).await?;
    authorize_create(&state, &a, &k).await?;
    ensure_editable(&current)?;
    let input = validate_addendum(&state.pool, &body, &k, Some(&current)).await?;

    let url = format!(
        "{}/api/kontrak-addendums/{id}",
        state.app_url.trim_end_matches('/')
    );
    let before = attributes(&current);
    // `attachment_nomors` hanya ditulis bila `attachment_nomor` dikirim;
    // PATCH tanpa field itu mempertahankan nomor lampiran yang ada.
    let attachment_dikirim = body.get("attachment_nomor").is_some();
    let attachment = build_attachment_nomors(&body).map(|v| v.to_string());

    let mut tx = state.pool.begin().await.map_err(internal)?;
    // Kunci baris dan cek ulang status di dalam transaksi (guard atomik
    // terhadap transisi bersamaan, mis. submit saat edit berjalan).
    let terkunci = find_addendum_tx_for_update(&mut tx, id).await?;
    ensure_editable(&terkunci)?;
    let mut sets: Vec<&str> = vec![
        "addendum_ke = ?",
        "tanggal_addendum = ?",
        "jenis_addendum = ?",
    ];
    if attachment_dikirim {
        sets.push("attachment_nomors = ?");
    }
    // Mengedit addendum ditolak mengembalikannya ke draft dan membersihkan
    // alasan penolakan, supaya alur Ajukan ulang bersih.
    if terkunci.status == "ditolak" {
        sets.push("status = 'draft'");
        sets.push("alasan_penolakan = NULL");
        sets.push("approved_by = NULL");
        sets.push("approved_at = NULL");
    }
    if input.nomor_addendum.is_some() {
        sets.push("nomor_addendum = ?");
    }
    if input.alasan.is_some() {
        sets.push("alasan = ?");
    }
    if input.deskripsi_perubahan.is_some() {
        sets.push("deskripsi_perubahan = ?");
    }
    if input.nilai_kontrak_sebelum.is_some() {
        sets.push("nilai_kontrak_sebelum = ?");
    }
    if input.nilai_kontrak_sesudah.is_some() {
        sets.push("nilai_kontrak_sesudah = ?");
    }
    if input.tgl_selesai_sebelum.is_some() {
        sets.push("tgl_selesai_sebelum = ?");
    }
    if input.tgl_selesai_sesudah.is_some() {
        sets.push("tgl_selesai_sesudah = ?");
    }
    let sql = format!(
        "UPDATE tbl_kontrak_addendums SET {}, updated_at = NOW() WHERE id = ?",
        sets.join(", ")
    );
    let mut q = sqlx::query(&sql)
        .bind(input.addendum_ke)
        .bind(input.tanggal_addendum)
        .bind(&input.jenis_addendum);
    if attachment_dikirim {
        q = q.bind(attachment);
    }
    if let Some(v) = &input.nomor_addendum {
        q = q.bind(v.clone());
    }
    if let Some(v) = &input.alasan {
        q = q.bind(v.clone());
    }
    if let Some(v) = &input.deskripsi_perubahan {
        q = q.bind(v.clone());
    }
    if let Some(v) = input.nilai_kontrak_sebelum {
        q = q.bind(v);
    }
    if let Some(v) = input.nilai_kontrak_sesudah {
        q = q.bind(v);
    }
    if let Some(v) = input.tgl_selesai_sebelum {
        q = q.bind(v);
    }
    if let Some(v) = input.tgl_selesai_sesudah {
        q = q.bind(v);
    }
    q.bind(id).execute(&mut *tx).await.map_err(|e| {
        if matches!(&e, sqlx::Error::Database(d) if d.code().as_deref() == Some("1062")) {
            let mut errs = BTreeMap::new();
            foto::add(
                &mut errs,
                "addendum_ke",
                "Addendum ke tersebut sudah ada untuk kontrak ini.".into(),
            );
            ApiError::validation("Data yang dikirim tidak valid.", errs)
        } else {
            internal(e)
        }
    })?;

    let after = find_addendum_tx(&mut tx, id).await?;
    link_register(&mut tx, &after).await?;
    if let Some(items) = &input.items {
        sqlx::query("DELETE FROM tbl_kontrak_addendum_items WHERE addendum_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        insert_items(&mut tx, id, items).await?;
    }

    if after.nomor_addendum != current.nomor_addendum {
        batalkan_nomor_lama(&mut tx, id, current.nomor_addendum.as_deref()).await?;
        catat_nomor_addendum(&mut tx, &after, a.user_id).await?;
    }
    taut_reservasi_lampiran(&mut tx, &after).await?;

    if let Some((old, new)) = dirty(&before, &attributes(&after)) {
        audit(
            &mut tx,
            &headers,
            a.user_id,
            "updated",
            id,
            Some(old),
            Some(new),
            &url,
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;

    let row = find_addendum(&state.pool, id).await?;
    Ok(Json(json!({ "data": resource(&state, &row, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

async fn find_addendum_tx(
    tx: &mut Transaction<'_, MySql>,
    id: i64,
) -> Result<kontrak::AddendumRow, ApiError> {
    let sql = format!("{} WHERE id = ?", kontrak::SELECT_ADDENDUM);
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    kontrak::map_addendum(&row).map_err(internal)
}

/// Seperti `find_addendum_tx`, tetapi mengunci baris (`FOR UPDATE`) supaya
/// cek status + tulis dalam satu transaksi atomik terhadap transisi lain.
async fn find_addendum_tx_for_update(
    tx: &mut Transaction<'_, MySql>,
    id: i64,
) -> Result<kontrak::AddendumRow, ApiError> {
    let sql = format!("{} WHERE id = ? FOR UPDATE", kontrak::SELECT_ADDENDUM);
    let row = sqlx::query(&sql)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    kontrak::map_addendum(&row).map_err(internal)
}

/// `DELETE /api/kontrak-addendums/{id}`: hapus addendum beserta item dan lampirannya.
/// Hanya draft/ditolak; yang diajukan/diproses/disetujui terkunci.
pub async fn destroy(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    let k = find_kontrak(&state.pool, row.kontrak_id).await?;
    authorize_submit(&state, &a, &k).await?;
    ensure_editable(&row)?;

    let url = format!(
        "{}/api/kontrak-addendums/{id}",
        state.app_url.trim_end_matches('/')
    );
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let terkunci = find_addendum_tx_for_update(&mut tx, id).await?;
    ensure_editable(&terkunci)?;
    // Ledger nomor addendum dan lampirannya dibatalkan (tidak dihapus).
    penomoran::batalkan_ref_tx(&mut tx, "addendum", id, "Addendum dihapus")
        .await
        .map_err(internal)?;
    // Register lampiran yang dibentuk sistem saat process (attachment_type
    // terisi) dihapus beserta ledgernya supaya tidak menjadi gap palsu.
    // Register manual user yang tertaut (attachment_type kosong, mis. gap
    // yang dilengkapi) hanya dilepas tautannya: ia kembali menjadi gap yang
    // sah untuk dilengkapi ulang, bukan dihapus.
    let register_sistem: Vec<i64> = sqlx::query_scalar(
        "SELECT CAST(id AS SIGNED) FROM tbl_document_registers \
         WHERE addendum_id = ? AND attachment_type IS NOT NULL AND attachment_type <> ''",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await
    .map_err(internal)?;
    for register_id in register_sistem {
        penomoran::batalkan_ref_tx(&mut tx, "register", register_id, "Addendum dihapus")
            .await
            .map_err(internal)?;
    }
    sqlx::query(
        "DELETE FROM tbl_document_registers \
         WHERE addendum_id = ? AND attachment_type IS NOT NULL AND attachment_type <> ''",
    )
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    sqlx::query("UPDATE tbl_document_registers SET addendum_id = NULL WHERE addendum_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    sqlx::query("DELETE FROM tbl_kontrak_addendum_items WHERE addendum_id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    let dirs = media::delete_collection(&mut tx, MODEL, id as u64, COLLECTION, None).await?;
    sqlx::query("DELETE FROM tbl_kontrak_addendums WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    audit(
        &mut tx,
        &headers,
        a.user_id,
        "deleted",
        id,
        Some(attributes(&row)),
        None,
        &url,
    )
    .await?;
    tx.commit().await.map_err(internal)?;
    media::remove_dirs(&dirs).await;
    Ok(Json(json!({ "message": "Addendum kontrak berhasil dihapus" })).into_response())
}

/// Ubah status secara atomik: `UPDATE ... WHERE status IN (...)` dan cek
/// rows_affected, supaya transisi bersamaan (approve vs reject) tidak saling
/// menimpa — yang kalah menerima 422. Audit `updated` dicatat dalam transaksi
/// yang sama. `extra_sets`/`binds` untuk kolom tambahan (mis. alasan_penolakan).
#[allow(clippy::too_many_arguments)]
async fn set_status(
    state: &AppState,
    headers: &HeaderMap,
    actor_id: u64,
    row: &kontrak::AddendumRow,
    status_baru: &str,
    dari: &[&str],
    extra_sets: &str,
    binds: Vec<Option<String>>,
    approve_stamp: bool,
) -> Result<kontrak::AddendumRow, ApiError> {
    let url = format!(
        "{}/api/kontrak-addendums/{}",
        state.app_url.trim_end_matches('/'),
        row.id
    );
    let before = attributes(row);
    let placeholders = vec!["?"; dari.len()].join(", ");
    let stamp = if approve_stamp {
        ", approved_by = ?, approved_at = NOW()"
    } else {
        ", approved_by = NULL, approved_at = NULL"
    };
    let sql = format!(
        "UPDATE tbl_kontrak_addendums SET status = ?, updated_at = NOW(){stamp}{extra_sets} \
         WHERE id = ? AND status IN ({placeholders})"
    );
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let mut q = sqlx::query(&sql).bind(status_baru);
    if approve_stamp {
        q = q.bind(actor_id);
    }
    for b in binds {
        q = q.bind(b);
    }
    q = q.bind(row.id);
    for d in dari {
        q = q.bind(*d);
    }
    let hasil = q.execute(&mut *tx).await.map_err(internal)?;
    if hasil.rows_affected() == 0 {
        return Err(unprocessable(
            "Status addendum sudah berubah oleh aksi lain; muat ulang halaman lalu coba lagi",
        ));
    }
    let after = find_addendum_tx(&mut tx, row.id).await?;
    if let Some((old, new)) = dirty(&before, &attributes(&after)) {
        audit(
            &mut tx,
            headers,
            actor_id,
            "updated",
            row.id,
            Some(old),
            Some(new),
            &url,
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(after)
}

/// `POST /api/kontrak-addendums/{id}/submit`: draft atau ditolak menjadi diajukan.
/// Wajib bernomor, lampiran wajib lengkap (atau override admin), dan rantai
/// nilai sebelum sama dengan nilai berjalan.
pub async fn submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    let k = find_kontrak(&state.pool, row.kontrak_id).await?;
    authorize_submit(&state, &a, &k).await?;
    if row.status != "draft" && row.status != "ditolak" {
        return Err(unprocessable(
            "Addendum hanya bisa diajukan dari status draft atau ditolak",
        ));
    }
    ensure_lengkap(&state.pool, &row, None).await?;
    if let Some(pesan) = cek_rantai_nilai(
        &state.pool,
        &k,
        row.addendum_ke,
        row.nilai_kontrak_sebelum,
        row.id,
    )
    .await?
    {
        return Err(unprocessable(pesan));
    }
    let after = set_status(
        &state,
        &headers,
        a.user_id,
        &row,
        "diajukan",
        &["draft", "ditolak"],
        ", alasan_penolakan = NULL",
        vec![],
        false,
    )
    .await?;
    Ok(Json(json!({ "data": resource(&state, &after, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

/// Nomor dan tanggal dokumen untuk register (`dokumen`).
#[derive(Debug)]
struct Dokumen {
    ty: String,
    nomor: Option<String>,
    tanggal: Option<String>,
}

/// `dokumenFromAttachments`: nomor dan tanggal dari lampiran yang sudah diupload.
async fn dokumen_from_attachments(
    pool: &MySqlPool,
    addendum_id: i64,
) -> Result<Vec<Dokumen>, ApiError> {
    let rows = sqlx::query(
        "SELECT CAST(custom_properties AS CHAR) FROM media WHERE model_type = ? AND model_id = ? AND collection_name = ? ORDER BY order_column, id",
    )
    .bind(MODEL)
    .bind(addendum_id as u64)
    .bind(COLLECTION)
    .fetch_all(pool)
    .await
    .map_err(internal)?;
    let mut out = Vec::new();
    for r in &rows {
        let props: Value = r
            .try_get::<Option<String>, _>(0)
            .map_err(internal)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        let Some(ty) = props.get("type").and_then(text_value) else {
            continue;
        };
        out.push(Dokumen {
            ty,
            nomor: props.get("nomor").and_then(text_value),
            tanggal: props.get("tanggal").and_then(text_value),
        });
    }
    Ok(out)
}

/// `POST /api/kontrak-addendums/{id}/process`: admin mulai memproses addendum
/// diajukan menjadi `diproses`, menetapkan nomor (boleh dikosongkan bila sudah
/// ada) dan membentuk register lampiran. Persetujuan tetap langkah terpisah.
pub async fn process(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    if row.status != "diajukan" {
        return Err(unprocessable(
            "Hanya addendum yang sudah diajukan yang bisa diproses",
        ));
    }

    let mut errs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // Nomor boleh tidak dikirim bila addendum sudah bernomor sejak diajukan.
    let nomor_addendum = match body.get("nomor_addendum").and_then(text_value) {
        Some(n) if n.chars().count() <= 100 => Some(n),
        Some(_) => {
            foto::add(
                &mut errs,
                "nomor_addendum",
                "Nomor addendum maksimal 100 karakter.".into(),
            );
            None
        }
        None => row.nomor_addendum.clone(),
    };
    if let Some(n) = nomor_addendum.as_deref().filter(|n| !n.trim().is_empty()) {
        if nomor_taken(&state.pool, n, row.kontrak_id, row.id).await? {
            foto::add(
                &mut errs,
                "nomor_addendum",
                "Nomor addendum sudah dipakai addendum atau register dokumen lain.".into(),
            );
        }
    }

    // `dokumen` nullable array: bila tidak dikirim, pakai lampiran yang diupload.
    let mut dokumen: Vec<Dokumen> = Vec::new();
    let from_body = match body.get("dokumen") {
        None | Some(Value::Null) => None,
        Some(Value::Array(list)) => {
            for (i, d) in list.iter().enumerate() {
                let ty = d.get("type").and_then(text_value);
                if ty.is_none() {
                    foto::add(
                        &mut errs,
                        &format!("dokumen.{i}.type"),
                        format!("Tipe dokumen ke-{} wajib diisi.", i + 1),
                    );
                }
                let nomor = d.get("nomor").and_then(text_value);
                if nomor.as_deref().is_some_and(|n| n.chars().count() > 255) {
                    foto::add(
                        &mut errs,
                        &format!("dokumen.{i}.nomor"),
                        format!("Nomor dokumen ke-{} maksimal 255 karakter.", i + 1),
                    );
                }
                let tanggal = d.get("tanggal").and_then(text_value);
                if let Some(t) = tanggal.as_deref() {
                    if parse_date_str(t).is_none() {
                        foto::add(
                            &mut errs,
                            &format!("dokumen.{i}.tanggal"),
                            format!("Tanggal dokumen ke-{} harus tanggal yang valid.", i + 1),
                        );
                    }
                }
                if let Some(ty) = ty {
                    dokumen.push(Dokumen { ty, nomor, tanggal });
                }
            }
            Some(())
        }
        Some(_) => {
            foto::add(
                &mut errs,
                "dokumen",
                "Dokumen harus berupa daftar.".into(),
            );
            None
        }
    };
    if !errs.is_empty() {
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    }
    ensure_lengkap(&state.pool, &row, nomor_addendum.as_deref()).await?;
    if from_body.is_none() {
        dokumen = dokumen_from_attachments(&state.pool, id).await?;
    }
    let Some(nomor_addendum) = nomor_addendum else {
        return Err(internal("nomor addendum tidak tersedia setelah validasi"));
    };

    // Tipe register lampiran mengikuti jenis nomor addendum ini sendiri
    // (Add atau Add-T) dari ledger reservasi/catatan nomornya; addendum
    // lama tanpa tipe di ledger jatuh kembali ke Add seperti sebelumnya.
    let addendum_type_id: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(l.type_id AS SIGNED) FROM tbl_penomoran_ledger l \
         JOIN tbl_document_types t ON t.id = l.type_id \
         WHERE l.modul = 'addendum' AND l.kontrak_id = ? AND l.nomor = ? \
         AND l.status = 'aktif' AND LOWER(TRIM(t.code)) IN ('add', 'addendum', 'add-t') \
         ORDER BY (l.ref_id = ?) DESC, l.id LIMIT 1",
    )
    .bind(row.kontrak_id)
    .bind(&nomor_addendum)
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?
    .flatten();
    let addendum_type_id: Option<i64> = match addendum_type_id {
        Some(type_id) => Some(type_id),
        None => sqlx::query_scalar(
            "SELECT CAST(id AS SIGNED) FROM tbl_document_types WHERE LOWER(TRIM(code)) IN ('add', 'addendum') ORDER BY id LIMIT 1",
        )
        .fetch_optional(&state.pool)
        .await
        .map_err(internal)?,
    };

    let url = format!(
        "{}/api/kontrak-addendums/{id}",
        state.app_url.trim_end_matches('/')
    );
    let before = attributes(&row);
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let hasil = sqlx::query(
        "UPDATE tbl_kontrak_addendums SET nomor_addendum = ?, status = 'diproses', approved_by = NULL, approved_at = NULL, updated_at = NOW() WHERE id = ? AND status = 'diajukan'",
    )
    .bind(&nomor_addendum)
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    if hasil.rows_affected() == 0 {
        return Err(unprocessable(
            "Status addendum sudah berubah oleh aksi lain; muat ulang halaman lalu coba lagi",
        ));
    }
    let after = find_addendum_tx(&mut tx, id).await?;
    link_register(&mut tx, &after).await?;
    if after.nomor_addendum != row.nomor_addendum {
        batalkan_nomor_lama(&mut tx, id, row.nomor_addendum.as_deref()).await?;
        catat_nomor_addendum(&mut tx, &after, a.user_id).await?;
    }

    for dok in &dokumen {
        let Some(nomor) = dok.nomor.as_deref().filter(|n| !n.is_empty() && *n != "0") else {
            continue;
        };
        let lama: Vec<i64> = sqlx::query_scalar(
            "SELECT CAST(id AS SIGNED) FROM tbl_document_registers WHERE addendum_id = ? AND attachment_type = ?",
        )
        .bind(id)
        .bind(&dok.ty)
        .fetch_all(&mut *tx)
        .await
        .map_err(internal)?;
        for register_id in lama {
            penomoran::batalkan_ref_tx(
                &mut tx,
                "register",
                register_id,
                "Lampiran addendum diganti saat proses",
            )
            .await
            .map_err(internal)?;
        }
        sqlx::query(
            "DELETE FROM tbl_document_registers WHERE addendum_id = ? AND attachment_type = ?",
        )
        .bind(id)
        .bind(&dok.ty)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        // `tanggal` wajib di tabel register. Nomor lampiran boleh tercatat
        // tanpa tanggal (checklist FE), jadi tanggal kosong memakai tanggal
        // addendum, bukan menggagalkan process dengan error internal.
        let tanggal = dok
            .tanggal
            .as_deref()
            .and_then(parse_date_str)
            .or(after.tanggal_addendum)
            .ok_or_else(|| internal("Column 'tanggal' cannot be null"))?;
        let type_id =
            addendum_type_id.ok_or_else(|| internal("Column 'type_id' cannot be null"))?;
        let hasil = sqlx::query(
            "INSERT INTO tbl_document_registers (kontrak_id, addendum_id, type_id, attachment_type, nomor, tanggal, sequence_number, year, description, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 0, ?, ?, NOW(), NOW())",
        )
        .bind(after.kontrak_id)
        .bind(id)
        .bind(type_id)
        .bind(&dok.ty)
        .bind(nomor)
        .bind(tanggal)
        .bind(tanggal.year())
        .bind(label_of(&dok.ty))
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
        // Lampiran register tercatat ke ledger tanpa urutan deret, sama
        // seperti dual-write register tahap 1 untuk sequence 0.
        let catatan = penomoran::Catatan {
            tahun_anggaran: tanggal.year() as i64,
            sequence_number: None,
            nomor: nomor.to_string(),
            type_id: Some(type_id),
            modul: "register",
            pekerjaan_id: None,
            kontrak_id: Some(after.kontrak_id),
            ref_id: Some(hasil.last_insert_id() as i64),
            ref_type: None,
            perihal: label_of(&dok.ty).map(str::to_string),
            tanggal_dokumen: Some(tanggal),
            created_by: Some(a.user_id),
        };
        match penomoran::catat_tx(&mut tx, &catatan).await {
            Ok(_) => {}
            Err(penomoran::CatatError::Duplikat(n)) => {
                return Err(unprocessable(&format!(
                    "Nomor lampiran {n} sudah tercatat aktif pada tahun yang sama."
                )));
            }
            Err(penomoran::CatatError::Db(e)) => return Err(internal(e)),
        }
    }

    if let Some((old, new)) = dirty(&before, &attributes(&after)) {
        audit(
            &mut tx,
            &headers,
            a.user_id,
            "updated",
            id,
            Some(old),
            Some(new),
            &url,
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;

    let row = find_addendum(&state.pool, id).await?;
    Ok(Json(json!({ "data": resource(&state, &row, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

/// `POST /api/kontrak-addendums/{id}/approve`: admin menyetujui dari `diproses`
/// saja (alur Ajukan -> Proses -> Setujui, tanpa jalan pintas dari draft/diajukan).
pub async fn approve(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    if row.status != "diproses" {
        return Err(unprocessable(
            "Hanya addendum yang sedang diproses yang bisa disetujui; ajukan lalu proses terlebih dahulu",
        ));
    }
    let mut errs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let input = body.get("nomor_addendum").and_then(text_value);
    if input.as_deref().is_some_and(|n| n.chars().count() > 100) {
        foto::add(
            &mut errs,
            "nomor_addendum",
            "Nomor addendum maksimal 100 karakter.".into(),
        );
    }
    // Kosong atau "0" memakai nomor yang ada.
    let nomor = input
        .filter(|n| n != "0")
        .or_else(|| row.nomor_addendum.clone());
    if let Some(n) = nomor.as_deref().filter(|n| !n.trim().is_empty()) {
        if nomor_taken(&state.pool, n, row.kontrak_id, row.id).await? {
            foto::add(
                &mut errs,
                "nomor_addendum",
                "Nomor addendum sudah dipakai addendum atau register dokumen lain.".into(),
            );
        }
    }
    if !errs.is_empty() {
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    }
    ensure_lengkap(&state.pool, &row, nomor.as_deref()).await?;

    let url = format!(
        "{}/api/kontrak-addendums/{id}",
        state.app_url.trim_end_matches('/')
    );
    let before = attributes(&row);
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let hasil = sqlx::query(
        "UPDATE tbl_kontrak_addendums SET nomor_addendum = ?, status = 'disetujui', alasan_penolakan = NULL, approved_by = ?, approved_at = NOW(), updated_at = NOW() WHERE id = ? AND status = 'diproses'",
    )
    .bind(nomor)
    .bind(a.user_id)
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    if hasil.rows_affected() == 0 {
        return Err(unprocessable(
            "Status addendum sudah berubah oleh aksi lain; muat ulang halaman lalu coba lagi",
        ));
    }
    let after = find_addendum_tx(&mut tx, id).await?;
    link_register(&mut tx, &after).await?;
    if after.nomor_addendum != row.nomor_addendum {
        batalkan_nomor_lama(&mut tx, id, row.nomor_addendum.as_deref()).await?;
        catat_nomor_addendum(&mut tx, &after, a.user_id).await?;
    }
    if let Some((old, new)) = dirty(&before, &attributes(&after)) {
        audit(
            &mut tx,
            &headers,
            a.user_id,
            "updated",
            id,
            Some(old),
            Some(new),
            &url,
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;

    let row = find_addendum(&state.pool, id).await?;
    Ok(Json(json!({ "data": resource(&state, &row, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

/// `POST /api/kontrak-addendums/{id}/override-kelengkapan`: atur `kelengkapan_override`.
pub async fn override_kelengkapan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    if row.status == "disetujui" {
        return Err(unprocessable(
            "Addendum yang sudah disetujui tidak bisa diubah kelengkapannya",
        ));
    }
    // Hanya admin (authorize_admin di atas) yang bisa mengatur override, dan
    // perubahan tercatat audit lewat dirty() di bawah.
    let value = match body.get("kelengkapan_override") {
        None | Some(Value::Null) => {
            let mut errs = BTreeMap::new();
            foto::add(
                &mut errs,
                "kelengkapan_override",
                "Nilai override kelengkapan wajib diisi.".into(),
            );
            return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
        }
        Some(v) => match v {
            Value::Bool(b) => *b,
            Value::Number(n) if n.as_i64() == Some(0) || n.as_i64() == Some(1) => {
                n.as_i64() == Some(1)
            }
            Value::String(s) if s == "0" || s == "false" => false,
            Value::String(s) if s == "1" || s == "true" => true,
            _ => {
                let mut errs = BTreeMap::new();
                foto::add(
                    &mut errs,
                    "kelengkapan_override",
                    "Nilai override kelengkapan harus true atau false.".into(),
                );
                return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
            }
        },
    };

    let url = format!(
        "{}/api/kontrak-addendums/{id}",
        state.app_url.trim_end_matches('/')
    );
    let before = attributes(&row);
    let mut tx = state.pool.begin().await.map_err(internal)?;
    sqlx::query("UPDATE tbl_kontrak_addendums SET kelengkapan_override = ?, updated_at = NOW() WHERE id = ?")
        .bind(value)
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    let after = find_addendum_tx(&mut tx, id).await?;
    if let Some((old, new)) = dirty(&before, &attributes(&after)) {
        audit(
            &mut tx,
            &headers,
            a.user_id,
            "updated",
            id,
            Some(old),
            Some(new),
            &url,
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;
    Ok(Json(json!({ "data": resource(&state, &after, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

/// `POST /api/kontrak-addendums/{id}/reject`: admin menolak dari diajukan
/// atau diproses. Body JSON `{"alasan_penolakan": "..."}` wajib non-kosong
/// dan tersimpan di kolom `alasan_penolakan` (kunci `alasan` juga diterima).
pub async fn reject(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    if row.status != "diajukan" && row.status != "diproses" {
        return Err(unprocessable(
            "Hanya addendum yang sudah diajukan atau sedang diproses yang bisa ditolak",
        ));
    }
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let alasan = body
        .get("alasan_penolakan")
        .and_then(text_value)
        .or_else(|| body.get("alasan").and_then(text_value));
    let Some(alasan) = alasan.filter(|t| !t.trim().is_empty()) else {
        let mut errs = BTreeMap::new();
        foto::add(
            &mut errs,
            "alasan_penolakan",
            "Alasan penolakan wajib diisi.".into(),
        );
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    };
    if alasan.chars().count() > 1000 {
        let mut errs = BTreeMap::new();
        foto::add(
            &mut errs,
            "alasan_penolakan",
            "Alasan penolakan maksimal 1000 karakter.".into(),
        );
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    }
    let after = set_status(
        &state,
        &headers,
        a.user_id,
        &row,
        "ditolak",
        &["diajukan", "diproses"],
        ", alasan_penolakan = ?",
        vec![Some(alasan)],
        true,
    )
    .await?;
    Ok(Json(json!({ "data": resource(&state, &after, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

/// Ganti `custom_properties` sebuah media dengan `props` (gabungan kunci).
async fn merge_media_props(
    tx: &mut Transaction<'_, MySql>,
    media_id: i64,
    props: Map<String, Value>,
) -> Result<(), ApiError> {
    let current: Option<String> =
        sqlx::query_scalar("SELECT CAST(custom_properties AS CHAR) FROM media WHERE id = ?")
            .bind(media_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(internal)?
            .flatten();
    let mut merged: Map<String, Value> = current
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    for (k, v) in props {
        merged.insert(k, v);
    }
    sqlx::query("UPDATE media SET custom_properties = ?, updated_at = NOW() WHERE id = ?")
        .bind(Value::Object(merged).to_string())
        .bind(media_id)
        .execute(&mut **tx)
        .await
        .map_err(internal)?;
    Ok(())
}

/// Media lampiran (`kontrak/addendum`) dengan custom property `type` tertentu.
async fn media_of_type(
    tx: &mut Transaction<'_, MySql>,
    addendum_id: i64,
    ty: &str,
) -> Result<Vec<i64>, ApiError> {
    let rows = sqlx::query(
        "SELECT CAST(id AS SIGNED), CAST(custom_properties AS CHAR) FROM media WHERE model_type = ? AND model_id = ? AND collection_name = ? ORDER BY id",
    )
    .bind(MODEL)
    .bind(addendum_id as u64)
    .bind(COLLECTION)
    .fetch_all(&mut **tx)
    .await
    .map_err(internal)?;
    let mut ids = Vec::new();
    for r in &rows {
        let props: Value = r
            .try_get::<Option<String>, _>(1)
            .map_err(internal)?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        if props.get("type").and_then(Value::as_str) == Some(ty) {
            ids.push(r.try_get(0).map_err(internal)?);
        }
    }
    Ok(ids)
}

/// `PUT /api/kontrak-addendums/{id}/attachment-numbers`: admin mengubah nomor dan tanggal lampiran.
pub async fn update_attachment_numbers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    authorize_admin(&a)?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    ensure_editable(&row)?;

    let numbers = match body.get("numbers") {
        Some(Value::Object(m)) => m.clone(),
        _ => {
            let mut errs = BTreeMap::new();
            foto::add(
                &mut errs,
                "numbers",
                "Nomor lampiran wajib diisi.".into(),
            );
            return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
        }
    };

    let url = format!(
        "{}/api/kontrak-addendums/{id}/attachment-numbers",
        state.app_url.trim_end_matches('/')
    );
    let before = attributes(&row);
    let mut existing: Map<String, Value> = row
        .attachment_nomors
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let mut tx = state.pool.begin().await.map_err(internal)?;
    let terkunci = find_addendum_tx_for_update(&mut tx, id).await?;
    ensure_editable(&terkunci)?;
    for (ty, entry) in &numbers {
        if label_of(ty).is_none() {
            continue;
        }
        let nomor = entry.get("nomor").and_then(text_value).unwrap_or_default();
        let tanggal = entry.get("tanggal").and_then(text_value);

        // Sinkron ke media yang sudah diupload untuk tipe ini.
        for media_id in media_of_type(&mut tx, id, ty).await? {
            let mut props = Map::new();
            if !nomor.is_empty() {
                props.insert("nomor".into(), json!(nomor));
            }
            if let Some(t) = &tanggal {
                props.insert("tanggal".into(), json!(t));
            }
            merge_media_props(&mut tx, media_id, props).await?;
        }

        if nomor.is_empty() && tanggal.is_none() {
            existing.remove(ty);
            continue;
        }
        let prev = existing.get(ty).cloned().unwrap_or(Value::Null);
        let mut next = Map::new();
        let nomor_value = if nomor.is_empty() {
            prev.get("nomor").cloned().unwrap_or(Value::Null)
        } else {
            json!(nomor)
        };
        let tanggal_value = match &tanggal {
            Some(t) => json!(t),
            None => prev.get("tanggal").cloned().unwrap_or(Value::Null),
        };
        if !nomor_value.is_null() {
            next.insert("nomor".into(), nomor_value);
        }
        if !tanggal_value.is_null() {
            next.insert("tanggal".into(), tanggal_value);
        }
        existing.insert(ty.clone(), Value::Object(next));
    }

    let stored = if existing.is_empty() {
        None
    } else {
        Some(Value::Object(existing).to_string())
    };
    sqlx::query(
        "UPDATE tbl_kontrak_addendums SET attachment_nomors = ?, updated_at = NOW() WHERE id = ?",
    )
    .bind(stored)
    .bind(id)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    let after = find_addendum_tx(&mut tx, id).await?;
    if let Some((old, new)) = dirty(&before, &attributes(&after)) {
        audit(
            &mut tx,
            &headers,
            a.user_id,
            "updated",
            id,
            Some(old),
            Some(new),
            &url,
        )
        .await?;
    }
    tx.commit().await.map_err(internal)?;

    let row = find_addendum(&state.pool, id).await?;
    Ok(Json(json!({ "data": resource(&state, &row, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

/// `POST /api/kontrak-addendums/{id}/upload`: unggah lampiran untuk satu tipe (mengganti yang lama).
pub async fn upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    multipart: Multipart,
) -> Result<Response, ApiError> {
    let a = actor(&state, &headers).await?;
    let id: i64 = id.parse().map_err(|_| ApiError::not_found())?;
    let row = find_addendum(&state.pool, id).await?;
    let k = find_kontrak(&state.pool, row.kontrak_id).await?;
    authorize_submit(&state, &a, &k).await?;
    // Lampiran addendum diajukan/diproses/disetujui tidak bisa diganti.
    ensure_editable(&row)?;

    let form = foto::read_form(multipart).await?;
    let mut errs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let ty = form
        .fields
        .get("type")
        .cloned()
        .flatten()
        .filter(|s| !s.is_empty());
    if ty.is_none() {
        foto::add(&mut errs, "type", "Tipe lampiran wajib diisi.".into());
    }
    let file = form.file.as_ref();
    match file {
        None => foto::add(&mut errs, "file", "Berkas lampiran wajib diisi.".into()),
        Some(f) => {
            let ext = f
                .original_name
                .rsplit('.')
                .next()
                .unwrap_or("")
                .to_lowercase();
            if !UPLOAD_EXT.contains(&ext.as_str()) {
                foto::add(
                    &mut errs,
                    "file",
                    format!(
                        "Berkas harus bertipe: {}.",
                        UPLOAD_EXT.join(", ")
                    ),
                );
            }
            if f.bytes.len() > UPLOAD_MAX_KB * 1024 {
                foto::add(
                    &mut errs,
                    "file",
                    format!("Ukuran berkas maksimal {UPLOAD_MAX_KB} KB."),
                );
            }
        }
    }
    let nomor_in = form
        .fields
        .get("nomor")
        .cloned()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    if nomor_in.as_deref().is_some_and(|s| s.chars().count() > 255) {
        foto::add(
            &mut errs,
            "nomor",
            "Nomor lampiran maksimal 255 karakter.".into(),
        );
    }
    let tanggal_in = form
        .fields
        .get("tanggal")
        .cloned()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    if let Some(t) = tanggal_in.as_deref() {
        if parse_date_str(t).is_none() {
            foto::add(
                &mut errs,
                "tanggal",
                "Tanggal harus tanggal yang valid.".into(),
            );
        }
    }
    if !errs.is_empty() {
        return Err(ApiError::validation("Data yang dikirim tidak valid.", errs));
    }
    let (Some(ty), Some(file)) = (ty, file) else {
        return Err(internal("validasi upload tidak lengkap"));
    };
    let Some(label) = label_of(&ty) else {
        return Err(unprocessable("Jenis lampiran tidak valid"));
    };

    // `?:` PHP: nomor/tanggal kosong memakai nilai lama dari attachment_nomors.
    let attachments = row
        .attachment_nomors
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);
    let prev = attachments.get(&ty).cloned().unwrap_or(Value::Null);
    let nomor = nomor_in.or_else(|| prev.get("nomor").and_then(text_value));
    let tanggal = tanggal_in.or_else(|| prev.get("tanggal").and_then(text_value));

    let mime = media::mime_for_name(&file.original_name);
    let mut tx = state.pool.begin().await.map_err(internal)?;
    let mut old_dirs = Vec::new();
    for media_id in media_of_type(&mut tx, id, &ty).await? {
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(media_id)
            .execute(&mut *tx)
            .await
            .map_err(internal)?;
        old_dirs.push(media::media_dir(media_id as u64));
    }
    let stored = media::attach(&mut tx, MODEL, id as u64, COLLECTION, file, mime, false).await?;
    let props = Map::from_iter([
        ("type".to_string(), json!(ty)),
        ("label".to_string(), json!(label)),
        ("nomor".to_string(), json!(nomor)),
        ("tanggal".to_string(), json!(tanggal)),
    ]);
    if let Err(e) = merge_media_props(&mut tx, stored.media_id as i64, props).await {
        media::remove_dirs(std::slice::from_ref(&stored.dir)).await;
        return Err(e);
    }
    // Audit penggantian lampiran: tipe, nomor lama/baru, dan nama berkas.
    {
        let mut old = Map::new();
        old.insert("lampiran_type".into(), json!(ty));
        old.insert("lampiran_nomor".into(), prev.get("nomor").cloned().unwrap_or(Value::Null));
        let mut new = Map::new();
        new.insert("lampiran_type".into(), json!(ty));
        new.insert("lampiran_nomor".into(), json!(nomor));
        new.insert("lampiran_tanggal".into(), json!(tanggal));
        new.insert("lampiran_file".into(), json!(file.original_name));
        let url = format!(
            "{}/api/kontrak-addendums/{id}/upload",
            state.app_url.trim_end_matches('/')
        );
        if let Err(e) = audit(&mut tx, &headers, a.user_id, "updated", id, Some(old), Some(new), &url).await {
            media::remove_dirs(std::slice::from_ref(&stored.dir)).await;
            return Err(e);
        }
    }
    if let Err(e) = tx.commit().await {
        media::remove_dirs(std::slice::from_ref(&stored.dir)).await;
        return Err(internal(e));
    }
    media::remove_dirs(&old_dirs).await;

    let row = find_addendum(&state.pool, id).await?;
    Ok(Json(json!({ "data": resource(&state, &row, Include { items: true, ..Default::default() }, Some(&a)).await? })).into_response())
}

#[cfg(test)]
mod tests_jenis_nomor {
    use super::{normalisasi_jenis_nomor, pilih_jenis_nomor, sinyal_tender_induk};

    #[test]
    fn normalisasi_hanya_keluarga_addendum() {
        assert_eq!(normalisasi_jenis_nomor("Add"), Some("add"));
        assert_eq!(normalisasi_jenis_nomor(" addendum "), Some("add"));
        assert_eq!(normalisasi_jenis_nomor("Add-T"), Some("add-t"));
        assert_eq!(normalisasi_jenis_nomor("SP"), None);
        assert_eq!(normalisasi_jenis_nomor("SPK-PL"), None);
        assert_eq!(normalisasi_jenis_nomor(""), None);
    }

    #[test]
    fn sinyal_dari_kode_ledger_induk() {
        let tender = vec!["SP".to_string()];
        assert_eq!(sinyal_tender_induk(&tender, &[None]), Some(true));
        let tender_sppbj = vec!["SPPBJ-T".to_string(), "SPMK-T".to_string()];
        assert_eq!(sinyal_tender_induk(&tender_sppbj, &[None]), Some(true));
        let pl = vec!["SPK-PL".to_string(), "SPPBJ-PL".to_string()];
        assert_eq!(sinyal_tender_induk(&pl, &[None]), Some(false));
        assert_eq!(sinyal_tender_induk(&[], &[None, None]), None);
    }

    #[test]
    fn sinyal_dari_teks_nomor_induk() {
        assert_eq!(
            sinyal_tender_induk(&[], &[Some("000.3.3/SP/PPK/DISPERKIM-AMS/1/2027")]),
            Some(true)
        );
        assert_eq!(
            sinyal_tender_induk(&[], &[Some("000.3.2/SPK/PPK/DISPERKIM-AMS/2/2027")]),
            Some(false)
        );
        // Nomor lama tanpa awalan klasifikasi: tidak ada sinyal.
        assert_eq!(
            sinyal_tender_induk(&[], &[Some("602.4/SPK-ADD/PPK/DISPERKIM-AMS.488.1/2026")]),
            None
        );
    }

    #[test]
    fn pilihan_eksplisit_menang_atas_turunan() {
        assert_eq!(pilih_jenis_nomor(Some("add"), Some(true)), "add");
        assert_eq!(pilih_jenis_nomor(Some("add-t"), Some(false)), "add-t");
        assert_eq!(pilih_jenis_nomor(None, Some(true)), "add-t");
        assert_eq!(pilih_jenis_nomor(None, Some(false)), "add");
        assert_eq!(pilih_jenis_nomor(None, None), "add");
    }
}
