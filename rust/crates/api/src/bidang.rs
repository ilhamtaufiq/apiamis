//! Pemetaan kegiatan → bidang dinas (`AMS`, `PKP`, `BANGTAH`).
//!
//! Sumber utama kode: `tbl_kegiatan.kode_sub_giat` (kode sub kegiatan SIPD, mis.
//! `1.03.03.2.01.0022`). Uraian:
//! - `1.04` → urusan Perumahan dan Kawasan Permukiman → **PKP**
//! - `2.10` → urusan Pertanahan → **BANGTAH**
//! - `1.03` → urusan Pekerjaan Umum; bidangnya tergantung sub bidang, jadi TIDAK dipetakan
//!   otomatis kecuali `sub_bidang` sudah jelas Air Minum/Sanitasi (→ **AMS**).
//!
//! Aturan ini sengaja konservatif: kode yang tidak dikenali dibiarkan `None` dan dilaporkan,
//! bukan ditebak.

/// Kode bidang di tabel `bidang`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KodeBidang {
    Ams,
    Pkp,
    Bangtah,
}

impl KodeBidang {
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

/// `GET /api/bidang/pemetaan?tahun=` — ringkasan hasil pemetaan tanpa menulis apa pun.
pub async fn pemetaan(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Result<axum::response::Response, shared::ApiError> {
    use axum::response::IntoResponse;
    use chrono::{Datelike, Utc};
    use serde_json::json;
    use sqlx::Row;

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
}
