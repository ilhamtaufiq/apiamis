//! Pemetaan kegiatan → bidang dinas (`AMS`, `PKP`, `BANGTAH`).
//!
//! Sumber utama kode: `tbl_kegiatan.kode_sub_giat` (kode sub kegiatan SIPD, mis.
//! `1.03.03.2.01.0022`). Uraian:
//! - `1.04` → urusan Perumahan dan Permukiman → **PKP**
//! - `2.10` → urusan Pertanahan → **BANGTAH**
//! - `1.03` → urusan Pekerjaan Umum; bidangnya tergantung sub bidang, jadi TIDAK dipetakan
//!   otomatis kecuali `sub_bidang` sudah jelas Air Minum/Sanitasi (→ **AMS**).
//!
//! Aturan ini sengaja konservatif: kode yang tidak dikenali dibiarkan `None` dan dilaporkan,
//! bukan ditebak.
//!
//! Modul ini juga memuat otorisasi **user per bidang** untuk arumanis+: role `admin`
//! melihat semua bidang aktif, user lain hanya bidang yang ditugaskan lewat pivot
//! `bidang_user` (migrasi `0022_bidang`), dan user tanpa penugasan ditolak 403 di
//! endpoint plus. Penugasan diatur admin lewat `PUT /api/users/{id}/bidangs`.

use std::collections::{BTreeMap, HashMap};

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};

use crate::{dashboard::Bind, require_auth, AppState};

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Kode bidang di tabel `bidang`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KodeBidang {
    Ams,
    Pkp,
    Bangtah,
}

impl KodeBidang {
    /// Id baris `bidang` hasil seed migrasi 0022 (AMS=1, PKP=2, BANGTAH=3).
    pub fn id(self) -> i64 {
        match self {
            KodeBidang::Ams => 1,
            KodeBidang::Pkp => 2,
            KodeBidang::Bangtah => 3,
        }
    }

    pub fn kode(self) -> &'static str {
        match self {
            KodeBidang::Ams => "AMS",
            KodeBidang::Pkp => "PKP",
            KodeBidang::Bangtah => "BANGTAH",
        }
    }
}

/// Bidang hasil pemetaan otomatis, beserta alasannya (untuk laporan dry-run).
pub fn bidang_untuk(kode_sub_giat: &str, sub_bidang: Option<&str>) -> Option<KodeBidang> {
    let kode = kode_sub_giat.trim();
    let sub = sub_bidang.unwrap_or("").trim().to_lowercase();

    if kode.starts_with("1.04") {
        return Some(KodeBidang::Pkp);
    }
    if kode.starts_with("2.10") {
        return Some(KodeBidang::Bangtah);
    }
    // 22 dari 26 kegiatan lama belum punya `kode_sub_giat`, jadi `sub_bidang` tetap dipakai
    // sebagai sinyal AMS. PU lain (jalan/gedung) sengaja tidak ditebak.
    if sub == "air minum" || sub == "sanitasi" {
        return Some(KodeBidang::Ams);
    }
    None
}

/// Satu bidang aktif, bentuk yang dikirim ke frontend di `user.bidangs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BidangInfo {
    pub id: u64,
    pub kode: String,
    pub nama: String,
}

impl BidangInfo {
    pub fn json(&self) -> Value {
        json!({ "id": self.id, "kode": self.kode, "nama": self.nama })
    }
}

/// Hak bidang seorang user: `admin` semua bidang, selain itu hanya penugasan
/// `bidang_user`. `bidangs` untuk admin berisi semua bidang aktif.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BidangAccess {
    pub is_admin: bool,
    pub bidangs: Vec<BidangInfo>,
}

impl BidangAccess {
    pub fn ids(&self) -> Vec<i64> {
        self.bidangs.iter().map(|b| b.id as i64).collect()
    }

    /// Paket/kegiatan tanpa bidang (`None`) hanya boleh dilihat admin.
    pub fn allows_id(&self, bidang_id: Option<i64>) -> bool {
        if self.is_admin {
            return true;
        }
        bidang_id.is_some_and(|id| self.bidangs.iter().any(|b| b.id as i64 == id))
    }

    pub fn allows_kode(&self, kode: &str) -> bool {
        if self.is_admin {
            return true;
        }
        let kode = kode.trim();
        self.bidangs
            .iter()
            .any(|b| b.kode.eq_ignore_ascii_case(kode))
    }

    /// Non-admin tanpa penugasan tidak boleh membuka endpoint plus sama sekali.
    pub fn require_assigned(&self) -> Result<(), ApiError> {
        if !self.is_admin && self.bidangs.is_empty() {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "Anda belum ditugaskan ke bidang mana pun. Hubungi admin untuk meminta penugasan bidang.",
            ));
        }
        Ok(())
    }

    /// `?bidang=` di luar izin ditolak 403, bukan diam-diam dikosongkan.
    pub fn check_kode(&self, kode: &str) -> Result<(), ApiError> {
        if self.allows_kode(kode) {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::FORBIDDEN,
                format!(
                    "Anda tidak memiliki akses ke bidang {}.",
                    kode.trim().to_uppercase()
                ),
            ))
        }
    }

    /// Persempit akses ke satu bidang (filter `?bidang=` yang sah), termasuk
    /// untuk admin, supaya widget gabungan ikut tersaring ke bidang itu.
    pub fn narrowed_to(&self, target: &BidangInfo) -> Self {
        Self {
            is_admin: false,
            bidangs: vec![target.clone()],
        }
    }

    /// Fragmen `AND <expr> IN (?, …)` + bind-nya untuk query plus. Admin tanpa
    /// filter (perilaku lama, termasuk paket belum terpetakan); non-admin tanpa
    /// penugasan menghasilkan `AND 1 = 0` sebagai pengaman lapis kedua.
    pub fn sql_filter(&self, expr: &str) -> (String, Vec<Bind>) {
        if self.is_admin {
            return (String::new(), Vec::new());
        }
        if self.bidangs.is_empty() {
            return (" AND 1 = 0".to_string(), Vec::new());
        }
        let placeholders = vec!["?"; self.bidangs.len()].join(",");
        (
            format!(" AND {expr} IN ({placeholders})"),
            self.ids().into_iter().map(Bind::Int).collect(),
        )
    }
}

/// Admin arumanis+ adalah role `admin` persis (sama seperti guard `role:admin`).
pub fn is_admin_roles(roles: &[(u64, String)]) -> bool {
    roles.iter().any(|(_, name)| name == "admin")
}

fn bidang_rows_to_info(rows: &[sqlx::mysql::MySqlRow]) -> Result<Vec<BidangInfo>, sqlx::Error> {
    rows.iter()
        .map(|r| {
            Ok(BidangInfo {
                id: u64::from(r.try_get::<u8, _>("id")?),
                kode: r.try_get("kode")?,
                nama: r.try_get("nama")?,
            })
        })
        .collect()
}

/// Semua bidang aktif, urut `urutan` lalu `id` (AMS, PKP, BANGTAH).
pub async fn semua_bidang(pool: &MySqlPool) -> Result<Vec<BidangInfo>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, kode, nama FROM bidang WHERE is_active = 1 ORDER BY urutan, id",
    )
    .fetch_all(pool)
    .await?;
    bidang_rows_to_info(&rows)
}

/// Bidang efektif user untuk `user.bidangs`: admin semua bidang aktif, user lain
/// penugasannya di `bidang_user` (kosong bila belum ditugaskan).
pub async fn bidangs_of_user(
    pool: &MySqlPool,
    user_id: u64,
    roles: &[(u64, String)],
) -> Result<Vec<BidangInfo>, sqlx::Error> {
    if is_admin_roles(roles) {
        return semua_bidang(pool).await;
    }
    let rows = sqlx::query(
        "SELECT b.id, b.kode, b.nama FROM bidang b \
         INNER JOIN bidang_user bu ON bu.bidang_id = b.id \
         WHERE bu.user_id = ? AND b.is_active = 1 ORDER BY b.urutan, b.id",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    bidang_rows_to_info(&rows)
}

/// Bidang efektif banyak user sekaligus untuk daftar user: bidang aktif
/// dimuat sekali bila ada admin, penugasan non-admin satu query
/// `user_id IN (...)`. Hasil per user sama seperti `bidangs_of_user`.
pub async fn bidangs_of_users(
    pool: &MySqlPool,
    users: &[(u64, Vec<(u64, String)>)],
) -> Result<HashMap<u64, Vec<BidangInfo>>, sqlx::Error> {
    let mut out: HashMap<u64, Vec<BidangInfo>> =
        users.iter().map(|(id, _)| (*id, Vec::new())).collect();
    if users.iter().any(|(_, roles)| is_admin_roles(roles)) {
        let semua = semua_bidang(pool).await?;
        for (id, roles) in users {
            if is_admin_roles(roles) {
                out.insert(*id, semua.clone());
            }
        }
    }
    let non_admin: Vec<u64> = users
        .iter()
        .filter(|(_, roles)| !is_admin_roles(roles))
        .map(|(id, _)| *id)
        .collect();
    for chunk in non_admin.chunks(1000) {
        let sql = format!(
            "SELECT CAST(bu.user_id AS UNSIGNED) AS user_id, b.id, b.kode, b.nama FROM bidang b \
             INNER JOIN bidang_user bu ON bu.bidang_id = b.id \
             WHERE bu.user_id IN ({}) AND b.is_active = 1 ORDER BY bu.user_id, b.urutan, b.id",
            crate::pekerjaan_rel::in_placeholders(chunk.len())
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        for r in &q.fetch_all(pool).await? {
            let user_id: u64 = r.try_get("user_id")?;
            if let Some(list) = out.get_mut(&user_id) {
                list.push(BidangInfo {
                    id: u64::from(r.try_get::<u8, _>("id")?),
                    kode: r.try_get("kode")?,
                    nama: r.try_get("nama")?,
                });
            }
        }
    }
    Ok(out)
}

/// Muat hak bidang user dari roles + pivot `bidang_user`.
///
/// Bila middleware sudah mengambil role user yang sama pada request ini,
/// status adminnya dipakai ulang tanpa query role; daftar bidang tetap
/// diambil dari database. Selain itu role diambil seperti sebelumnya.
pub async fn access_for(pool: &MySqlPool, user_id: u64) -> Result<BidangAccess, ApiError> {
    if let Some(ctx) = crate::request_context::current() {
        if ctx.user.user_id == user_id {
            let is_admin = ctx.is_admin();
            let bidangs = if is_admin {
                semua_bidang(pool).await
            } else {
                bidangs_of_user(pool, user_id, &[]).await
            }
            .map_err(internal)?;
            return Ok(BidangAccess { is_admin, bidangs });
        }
    }
    let roles = auth::login::roles_of(pool, user_id).await.map_err(internal)?;
    let bidangs = bidangs_of_user(pool, user_id, &roles)
        .await
        .map_err(internal)?;
    Ok(BidangAccess {
        is_admin: is_admin_roles(&roles),
        bidangs,
    })
}

/// `require_auth` + hak bidang + tolak user belum ditugaskan. Dipakai semua
/// handler plus supaya tidak ada endpoint plus yang lolos tanpa scoping.
pub async fn require_bidang_access(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<(auth::AuthUser, BidangAccess), ApiError> {
    let actor = require_auth(state, headers).await?;
    let access = access_for(&state.pool, actor.user_id).await?;
    access.require_assigned()?;
    Ok((actor, access))
}

/// `PUT /api/users/{id}/bidangs` — khusus admin. Body utama
/// `{"bidang_ids":[1,3]}`; bentuk `{"kode":["AMS","BANGTAH"]}` juga diterima
/// (keduanya boleh digabung, hasilnya union). Array kosong mencabut semua
/// penugasan. Id/kode harus bidang yang ada dan aktif, selain itu 422.
/// Respons: `{"data": <user resource terbaru>, "bidangs": [<penugasan tersimpan>]}`.
pub async fn update_user_bidangs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let actor = require_auth(&state, &headers).await?;
    let actor_access = access_for(&state.pool, actor.user_id).await?;
    if !actor_access.is_admin {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Hanya admin yang dapat mengatur penugasan bidang pengguna.",
        ));
    }
    let user_id: u64 = id.parse().map_err(|_| ApiError::not_found())?;
    let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_one(&state.pool)
        .await
        .map_err(internal)?;
    if exists == 0 {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Pengguna tidak ditemukan.",
        ));
    }

    let aktif = semua_bidang(&state.pool).await.map_err(internal)?;
    let mut errs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut dipilih: Vec<BidangInfo> = Vec::new();
    let push_unik = |b: &BidangInfo, dipilih: &mut Vec<BidangInfo>| {
        if !dipilih.iter().any(|x| x.id == b.id) {
            dipilih.push(b.clone());
        }
    };

    if body.get("bidang_ids").is_none() && body.get("kode").is_none() {
        errs.insert(
            "bidang_ids".to_string(),
            vec![
                "bidang_ids wajib diisi (boleh array kosong untuk mencabut semua penugasan)."
                    .to_string(),
            ],
        );
    }
    if let Some(v) = body.get("bidang_ids") {
        match v.as_array() {
            None => {
                errs.insert(
                    "bidang_ids".to_string(),
                    vec!["bidang_ids harus berupa array id bidang.".to_string()],
                );
            }
            Some(items) => {
                for item in items {
                    let parsed = item
                        .as_u64()
                        .or_else(|| item.as_str().and_then(|s| s.trim().parse::<u64>().ok()));
                    match parsed.and_then(|bid| aktif.iter().find(|b| b.id == bid)) {
                        Some(b) => push_unik(b, &mut dipilih),
                        None => errs
                            .entry("bidang_ids".to_string())
                            .or_default()
                            .push(format!(
                                "Bidang dengan id {} tidak ditemukan atau tidak aktif.",
                                item
                            )),
                    }
                }
            }
        }
    }
    if let Some(v) = body.get("kode") {
        match v.as_array() {
            None => {
                errs.insert(
                    "kode".to_string(),
                    vec!["kode harus berupa array kode bidang.".to_string()],
                );
            }
            Some(items) => {
                for item in items {
                    let found = item.as_str().and_then(|kode| {
                        aktif
                            .iter()
                            .find(|b| b.kode.eq_ignore_ascii_case(kode.trim()))
                    });
                    match found {
                        Some(b) => push_unik(b, &mut dipilih),
                        None => errs.entry("kode".to_string()).or_default().push(format!(
                            "Bidang dengan kode {} tidak ditemukan atau tidak aktif.",
                            item
                        )),
                    }
                }
            }
        }
    }
    if !errs.is_empty() {
        return Err(ApiError::validation("The given data was invalid.", errs));
    }
    // Urutkan sesuai urutan bidang resmi, bukan urutan kiriman.
    dipilih.sort_by_key(|b| aktif.iter().position(|x| x.id == b.id).unwrap_or(usize::MAX));

    let mut tx = state.pool.begin().await.map_err(internal)?;
    sqlx::query("DELETE FROM bidang_user WHERE user_id = ?")
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    for b in &dipilih {
        sqlx::query(
            "INSERT INTO bidang_user (user_id, bidang_id, peran, created_at, updated_at) \
             VALUES (?, ?, 'anggota', NOW(), NOW())",
        )
        .bind(user_id)
        .bind(b.id as u8)
        .execute(&mut *tx)
        .await
        .map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;

    let user = crate::users::resource(&state.pool, &state.app_url, user_id)
        .await
        .map_err(internal)?
        .ok_or_else(ApiError::not_found)?;
    Ok(Json(json!({
        "data": user,
        "bidangs": dipilih.iter().map(BidangInfo::json).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// `GET /api/bidang/pemetaan?tahun=` — ringkasan hasil pemetaan tanpa menulis apa pun.
pub async fn pemetaan(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<axum::response::Response, shared::ApiError> {
    use chrono::{Datelike, Utc};

    crate::require_auth(&state, &headers).await?;
    let p = crate::php::Params::parse(raw.as_deref());
    let tahun = p
        .get("tahun")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| Utc::now().year().to_string());

    let rows = sqlx::query(
        "SELECT id, kode_sub_giat, sub_bidang, bidang_id FROM tbl_kegiatan \
         WHERE tahun_anggaran = ? ORDER BY id",
    )
    .bind(&tahun)
    .fetch_all(&state.pool)
    .await
    .map_err(|e| shared::ApiError::new(axum::http::StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut hitung = std::collections::BTreeMap::<String, i64>::new();
    let mut belum: Vec<serde_json::Value> = Vec::new();

    for r in &rows {
        let kode: Option<String> = r.try_get("kode_sub_giat").ok();
        let sub: Option<String> = r.try_get("sub_bidang").ok();
        let tersimpan: Option<u8> = r.try_get("bidang_id").ok().flatten();
        match bidang_untuk(kode.as_deref().unwrap_or(""), sub.as_deref()) {
            Some(b) => {
                *hitung.entry(b.kode().to_string()).or_insert(0) += 1;
            }
            None => {
                if tersimpan.is_none() {
                    belum.push(json!({
                        "kegiatan_id": r.try_get::<u64, _>("id").ok(),
                        "kode_sub_giat": kode,
                        "sub_bidang": sub,
                    }));
                }
            }
        }
    }

    Ok(axum::Json(json!({
        "tahun": tahun,
        "terpetakan": hitung,
        "belum_dipetakan": belum.len(),
        "contoh_belum_dipetakan": belum.into_iter().take(20).collect::<Vec<_>>(),
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urusan_perumahan_ke_pkp() {
        assert_eq!(
            bidang_untuk("1.04.01.2.03.0001", Some("Perumahan")),
            Some(KodeBidang::Pkp)
        );
    }

    #[test]
    fn urusan_pertanahan_ke_bangtah() {
        assert_eq!(
            bidang_untuk("2.10.01.2.01.0001", None),
            Some(KodeBidang::Bangtah)
        );
    }

    #[test]
    fn pu_ams_hanya_bila_sub_bidang_jelas() {
        assert_eq!(
            bidang_untuk("1.03.03.2.01.0022", Some("Air Minum")),
            Some(KodeBidang::Ams)
        );
        assert_eq!(
            bidang_untuk("1.03.03.2.02.0001", Some("Sanitasi")),
            Some(KodeBidang::Ams)
        );
        // PU lain (jalan/gedung) tidak ditebak.
        assert_eq!(bidang_untuk("1.03.02.2.01.0001", None), None);
        assert_eq!(bidang_untuk("1.03.02.2.01.0001", Some("Jalan")), None);
    }

    #[test]
    fn kegiatan_lama_tanpa_kode_memakai_sub_bidang() {
        assert_eq!(bidang_untuk("", Some("Air Minum")), Some(KodeBidang::Ams));
        assert_eq!(bidang_untuk("", Some("Sanitasi")), Some(KodeBidang::Ams));
        assert_eq!(bidang_untuk("", None), None);
    }

    #[test]
    fn kode_tak_dikenal_tidak_dipaksa() {
        assert_eq!(bidang_untuk("", None), None);
        assert_eq!(bidang_untuk("5.02.01.2.01.0001", Some("Pendidikan")), None);
        assert_eq!(bidang_untuk("1.03.03.2.01.0022", Some("Air Minum ")), Some(KodeBidang::Ams));
    }

    fn info(id: u64, kode: &str) -> BidangInfo {
        BidangInfo {
            id,
            kode: kode.to_string(),
            nama: kode.to_string(),
        }
    }

    #[test]
    fn admin_boleh_semua_bidang_termasuk_belum_terpetakan() {
        let access = BidangAccess {
            is_admin: true,
            bidangs: vec![info(1, "AMS"), info(2, "PKP"), info(3, "BANGTAH")],
        };
        assert!(access.allows_id(Some(2)));
        assert!(access.allows_id(None));
        assert!(access.allows_kode("PKP"));
        assert!(access.require_assigned().is_ok());
        let (sql, binds) = access.sql_filter("COALESCE(p.bidang_id, k.bidang_id)");
        assert!(sql.is_empty());
        assert!(binds.is_empty());
    }

    #[test]
    fn anggota_hanya_bidang_ditugaskan() {
        let access = BidangAccess {
            is_admin: false,
            bidangs: vec![info(1, "AMS"), info(3, "BANGTAH")],
        };
        assert!(access.allows_id(Some(1)));
        assert!(access.allows_id(Some(3)));
        assert!(!access.allows_id(Some(2)));
        assert!(!access.allows_id(None));
        assert!(access.allows_kode("ams"));
        assert!(!access.allows_kode("PKP"));
        assert!(access.check_kode("BANGTAH").is_ok());
        assert_eq!(
            access.check_kode("PKP").unwrap_err().status,
            StatusCode::FORBIDDEN
        );
        let (sql, binds) = access.sql_filter("COALESCE(p.bidang_id, k.bidang_id)");
        assert_eq!(sql, " AND COALESCE(p.bidang_id, k.bidang_id) IN (?,?)");
        assert_eq!(binds, vec![Bind::Int(1), Bind::Int(3)]);
    }

    #[test]
    fn belum_ditugaskan_ditolak_dan_filter_menutup_semua() {
        let access = BidangAccess {
            is_admin: false,
            bidangs: Vec::new(),
        };
        let err = access.require_assigned().unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert!(err.message.contains("belum ditugaskan"));
        assert!(!access.allows_id(Some(1)));
        let (sql, binds) = access.sql_filter("bidang_id");
        assert_eq!(sql, " AND 1 = 0");
        assert!(binds.is_empty());
    }

    #[test]
    fn narrowed_menyaring_admin_ke_satu_bidang() {
        let access = BidangAccess {
            is_admin: true,
            bidangs: vec![info(1, "AMS"), info(2, "PKP"), info(3, "BANGTAH")],
        };
        let sempit = access.narrowed_to(&info(2, "PKP"));
        assert!(!sempit.is_admin);
        assert!(sempit.allows_id(Some(2)));
        assert!(!sempit.allows_id(Some(1)));
        assert!(!sempit.allows_id(None));
    }

    #[test]
    fn is_admin_roles_hanya_role_admin() {
        assert!(is_admin_roles(&[(1, "admin".to_string())]));
        assert!(!is_admin_roles(&[(2, "pengawas".to_string())]));
        assert!(!is_admin_roles(&[]));
    }
}
