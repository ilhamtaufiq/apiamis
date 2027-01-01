//! Lookup dan konfigurasi: `app-settings` (index dan maintenance) dan `tags`.
//!
//! Setara `AppSettingController@index`, `@maintenanceStatus`, `AppSettingResource`,
//! `MaintenanceModeService::statusPayload`, `TagController@index`, `@show`, dan `TagResource`.

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    Json,
};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};
use std::collections::HashMap;

use crate::{
    bidang, desa::internal, format::iso8601_utc, maintenance, require_auth, storage_guard,
    AppState,
};

/// Bentuk Carbon mentah (`toJSON`) untuk kolom datetime model Eloquent.
/// Format belum diverifikasi terhadap produksi (lihat T17).
pub fn carbon_json(ts: Option<DateTime<Utc>>) -> Value {
    match ts {
        Some(t) => Value::String(t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()),
        None => Value::Null,
    }
}

/// Setting yang nilainya tidak pernah dikirim ke klien mana pun, termasuk
/// admin (`AppSettingResource`): hanya `is_configured` yang menunjukkan
/// nilainya terisi. Formulir admin memang tidak pernah mem-prefill key ini.
pub fn is_hidden_setting(key: &str) -> bool {
    key == "chat_api_key"
        || key.starts_with("chat_api_key_")
        || key == "mail_password"
        || key.starts_with("google_drive_")
        || key == "s3_secret_access_key"
}

/// Key rahasia yang hanya boleh dilihat admin. Di luar admin nilainya
/// selalu `null`, apa pun whitelist-nya (lapis pertahanan kedua).
fn is_secret_setting(key: &str) -> bool {
    is_hidden_setting(key)
        || key == "penerima_pin"
        || key == "s3_access_key_id"
        || key.contains("password")
        || key.contains("secret")
        || key.contains("token")
        || key.contains("api_key")
        || key.contains("access_key")
        || key.ends_with("_pin")
}

/// Key teks yang nilainya boleh dibaca publik tanpa login. Daftar ini
/// hasil audit pemakaian frontend arumanis di permukaan publik (landing,
/// login, publikasi, /mobile, /capaian-spm, maintenance): hanya key yang
/// terbukti dibutuhkan di sana. Key baru tertutup secara default.
const PUBLIC_SETTING_KEYS: &[&str] = &[
    "app_name",
    "app_description",
    "tahun_anggaran",
    "brand_primary_color",
    "contact_email",
    "landing_page_active",
    "spm_detail_page_active",
    "capaian_publik_section_active",
    "maintenance_mode",
    "puspen_progress_fisik_public",
    "mobile_apk_url",
];

/// Key teks tambahan untuk user terautentikasi non-admin: flag berkas
/// pengawas (tab berkas pekerjaan) dan data pejabat/DPA untuk autofill
/// ekspor laporan progres. Key operasional lain (kontrak PPK, BMD, mail,
/// S3, chat) hanya dibaca formulir Pengaturan admin, jadi tidak dibuka.
const AUTHENTICATED_SETTING_KEYS: &[&str] = &[
    "pengawas_berkas_show_rab",
    "pengawas_berkas_show_gambar",
    "pengawas_berkas_show_nego",
    "kontrak_nama_pptk",
    "kontrak_nip_pptk",
    "kontrak_skpd",
    "kontrak_nomor_dpa",
    "kontrak_tanggal_dpa",
];

/// Jenjang penonton `GET /api/app-settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingViewer {
    /// Tanpa token sah.
    Public,
    /// Login, bukan admin.
    Authenticated,
    /// Login admin: melihat semua seperti sebelumnya.
    Admin,
}

impl SettingViewer {
    /// Apakah nilai setting teks `key` boleh dikirim ke penonton ini.
    fn can_read_text(self, key: &str) -> bool {
        if is_hidden_setting(key) {
            return false;
        }
        match self {
            SettingViewer::Admin => true,
            SettingViewer::Authenticated => {
                !is_secret_setting(key)
                    && (PUBLIC_SETTING_KEYS.contains(&key)
                        || AUTHENTICATED_SETTING_KEYS.contains(&key))
            }
            SettingViewer::Public => !is_secret_setting(key) && PUBLIC_SETTING_KEYS.contains(&key),
        }
    }
}

/// `filled()` di Laravel: tidak null, tidak kosong, dan tidak hanya spasi.
pub fn is_filled(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.trim().is_empty())
}

/// Nilai dan `is_configured` yang dikirim untuk satu setting, dilihat
/// publik (tanpa login). Lihat `setting_view_for`.
pub fn setting_view(
    key: &str,
    kind: &str,
    value: Option<&str>,
    media_url: Option<String>,
) -> (Value, bool) {
    setting_view_for(key, kind, value, media_url, SettingViewer::Public)
}

/// Sama dengan `setting_view`, dengan kesadaran jenjang penonton.
///
/// Setting teks memakai whitelist berjenjang (`PUBLIC_SETTING_KEYS`,
/// `AUTHENTICATED_SETTING_KEYS`): di luar daftar jenjangnya nilai dikirim
/// `null` tetapi `is_configured` tetap menunjukkan nilai ada, supaya
/// bentuk respons tidak berubah dan UI tidak mengira setting kosong.
/// Admin melihat semua seperti sebelumnya, kecuali key rahasia
/// `is_hidden_setting` yang memang tidak pernah dikirim.
///
/// Berkas setting non-publik (mis. `kontrak_template_*`) hanya memuat
/// URL-nya untuk admin; jalur unduh admin tetap lewat
/// `GET /api/app-settings/kontrak-templates/{key}/download`.
pub fn setting_view_for(
    key: &str,
    kind: &str,
    value: Option<&str>,
    media_url: Option<String>,
    viewer: SettingViewer,
) -> (Value, bool) {
    let (mut out, mut configured) = if viewer.can_read_text(key) {
        (
            value.map_or(Value::Null, |v| Value::String(v.to_string())),
            false,
        )
    } else {
        (Value::Null, is_filled(value))
    };
    if kind == "file" {
        configured = media_url.is_some();
        out = if viewer == SettingViewer::Admin || storage_guard::is_public_setting_key(key) {
            media_url.map_or(Value::Null, Value::String)
        } else {
            Value::Null
        };
    }
    (out, configured)
}

/// Jenjang penonton dari token request. Token tidak ada/tidak sah berarti
/// publik (endpoint ini publik); token sah non-admin berarti
/// terautentikasi.
async fn setting_viewer(state: &AppState, headers: &HeaderMap) -> SettingViewer {
    let Some(token) = crate::session::token_from_headers(headers, &state.session) else {
        return SettingViewer::Public;
    };
    let Ok(user) = auth::authenticate(&state.pool, &token).await else {
        return SettingViewer::Public;
    };
    match auth::login::roles_of(&state.pool, user.user_id).await {
        Ok(roles) if bidang::is_admin_roles(&roles) => SettingViewer::Admin,
        _ => SettingViewer::Authenticated,
    }
}

#[derive(Debug, Clone)]
pub struct SettingRow {
    pub id: u64,
    pub key: String,
    pub value: Option<String>,
    pub kind: String,
    pub updated_at: Option<DateTime<Utc>>,
}

pub async fn settings(pool: &MySqlPool) -> Result<Vec<SettingRow>, sqlx::Error> {
    let rows =
        sqlx::query("SELECT id, `key`, `value`, `type`, updated_at FROM app_settings ORDER BY id")
            .fetch_all(pool)
            .await?;
    rows.iter()
        .map(|r| {
            Ok(SettingRow {
                id: r.try_get("id")?,
                key: r.try_get("key")?,
                value: r.try_get("value")?,
                kind: r.try_get("type")?,
                updated_at: r.try_get("updated_at")?,
            })
        })
        .collect()
}

/// URL media pertama koleksi `app-settings` (hanya disk `public` yang diketahui).
async fn setting_media_url(
    pool: &MySqlPool,
    app_url: &str,
    setting_id: u64,
) -> Result<Option<String>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, disk, file_name FROM media WHERE model_type = 'App\\\\Models\\\\AppSetting' \
         AND model_id = ? AND collection_name = 'app-settings' ORDER BY order_column, id LIMIT 1",
    )
    .bind(setting_id)
    .fetch_optional(pool)
    .await?;
    let Some(r) = row else { return Ok(None) };
    let disk: String = r.try_get("disk")?;
    let media_id: u64 = r.try_get("id")?;
    let file_name: String = r.try_get("file_name")?;
    Ok((disk == "public").then(|| {
        format!(
            "{}/storage/{media_id}/{file_name}",
            app_url.trim_end_matches('/')
        )
    }))
}

/// `GET /api/app-settings`: publik, `{"data": [...]}`. Nilai setting teks
/// mengikuti whitelist berjenjang penonton; URL berkas setting non-publik
/// (template kontrak dan sejenisnya) hanya untuk admin.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let viewer = setting_viewer(&state, &headers).await;
    let rows = settings(&state.pool).await.map_err(internal)?;
    let mut data = Vec::with_capacity(rows.len());
    for s in &rows {
        let media_url = if s.kind == "file" {
            setting_media_url(&state.pool, &state.app_url, s.id)
                .await
                .map_err(internal)?
        } else {
            None
        };
        let (value, configured) =
            setting_view_for(&s.key, &s.kind, s.value.as_deref(), media_url, viewer);
        data.push(json!({
            "id": s.id,
            "key": s.key,
            "value": value,
            "type": s.kind,
            "is_configured": configured,
            "updated_at": iso8601_utc(s.updated_at),
        }));
    }
    Ok(Json(json!({ "data": data })))
}

/// `GET /api/app-settings/maintenance`: status ringkas, user dibaca dari token bila ada.
pub async fn maintenance_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let enabled = maintenance::is_enabled_db(&state.pool)
        .await
        .map_err(internal)?;
    let bypass_list = maintenance::bypass_list_db(&state.pool)
        .await
        .map_err(internal)?;
    let user_email = match crate::session::token_from_headers(&headers, &state.session) {
        Some(token) => match auth::authenticate(&state.pool, &token).await {
            Ok(u) => sqlx::query("SELECT email FROM users WHERE id = ?")
                .bind(u.user_id)
                .fetch_optional(&state.pool)
                .await
                .map_err(internal)?
                .and_then(|r| r.try_get::<String, _>("email").ok()),
            Err(_) => None,
        },
        None => None,
    };
    let bypass = allows(user_email.as_deref(), &bypass_list);
    Ok(Json(
        json!({ "data": maintenance_payload(enabled, bypass) }),
    ))
}

fn allows(email: Option<&str>, list: &[String]) -> bool {
    maintenance::allows_email(email, list)
}

/// `statusPayload()` di Laravel.
pub fn maintenance_payload(enabled: bool, bypass: bool) -> Value {
    json!({
        "enabled": enabled,
        "bypass": enabled && bypass,
        "message": if enabled {
            Value::String("Aplikasi sedang maintenance. Hanya akun bypass yang dapat mengakses.".into())
        } else {
            Value::Null
        },
        "can_access": !enabled || bypass,
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct TagRow {
    pub id: u64,
    pub name: String,
    pub slug: String,
    pub color: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// `TagResource`.
pub fn tag_resource(t: &TagRow) -> Value {
    json!({
        "id": t.id,
        "name": t.name,
        "slug": t.slug,
        "color": t.color,
        "created_at": iso8601_utc(t.created_at),
        "updated_at": iso8601_utc(t.updated_at),
    })
}

fn map_tag(r: &sqlx::mysql::MySqlRow) -> Result<TagRow, sqlx::Error> {
    Ok(TagRow {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        slug: r.try_get("slug")?,
        color: r.try_get("color")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

/// Semua tag, urut nama. `search` memakai `LIKE %search%` seperti Laravel.
pub async fn tags(pool: &MySqlPool, search: Option<&str>) -> Result<Vec<TagRow>, sqlx::Error> {
    let rows = match search.filter(|s| !s.is_empty()) {
        Some(s) => {
            sqlx::query("SELECT id, name, slug, color, created_at, updated_at FROM tbl_tags WHERE name LIKE ? ORDER BY name")
                .bind(format!("%{s}%"))
                .fetch_all(pool)
                .await?
        }
        None => {
            sqlx::query("SELECT id, name, slug, color, created_at, updated_at FROM tbl_tags ORDER BY name")
                .fetch_all(pool)
                .await?
        }
    };
    rows.iter().map(map_tag).collect()
}

pub async fn tag(pool: &MySqlPool, id: u64) -> Result<Option<TagRow>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT id, name, slug, color, created_at, updated_at FROM tbl_tags WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    row.map(|r| map_tag(&r)).transpose()
}

/// `GET /api/tags` (butuh login): `{"data": [...]}`.
pub async fn tags_index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    require_auth(&state, &headers).await?;
    let rows = tags(&state.pool, query.get("search").map(String::as_str))
        .await
        .map_err(internal)?;
    let data: Vec<Value> = rows.iter().map(tag_resource).collect();
    Ok(Json(json!({ "data": data })))
}

/// `GET /api/tags/{id}` (butuh login): `{"data": TagResource}`.
pub async fn tags_show(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_auth(&state, &headers).await?;
    let row = match id.parse::<u64>() {
        Ok(id) => tag(&state.pool, id).await.map_err(internal)?,
        Err(_) => None,
    };
    let row = row.ok_or_else(ApiError::not_found)?;
    Ok(Json(json!({ "data": tag_resource(&row) })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_settings_never_expose_value() {
        // Tanpa login dan sebagai non-admin, key rahasia selalu null.
        for key in [
            "penerima_pin",
            "s3_access_key_id",
            "s3_secret_access_key",
            "mail_password",
            "chat_api_key",
            "chat_api_key_local",
            "google_drive_token",
        ] {
            for viewer in [SettingViewer::Public, SettingViewer::Authenticated] {
                let (v, configured) = setting_view_for(key, "text", Some("rahasia"), None, viewer);
                assert_eq!(v, Value::Null, "{key} {viewer:?}");
                assert!(configured, "{key} {viewer:?}");
            }
        }
        // Key rahasia pola lama juga tidak dikirim ke admin.
        for key in [
            "chat_api_key",
            "chat_api_key_local",
            "mail_password",
            "google_drive_token",
            "s3_secret_access_key",
        ] {
            let (v, configured) =
                setting_view_for(key, "text", Some("rahasia"), None, SettingViewer::Admin);
            assert_eq!(v, Value::Null, "admin {key}");
            assert!(configured, "admin {key}");
        }
    }

    #[test]
    fn public_whitelist_only_exposes_public_keys() {
        for key in PUBLIC_SETTING_KEYS {
            let (v, configured) = setting_view(key, "text", Some("nilai"), None);
            assert_eq!(v, json!("nilai"), "{key}");
            assert!(!configured, "{key}");
        }
        // Key operasional dan key tak dikenal tertutup untuk publik,
        // tetapi is_configured tetap menunjukkan nilainya ada.
        for key in [
            "kontrak_nip_ppk",
            "bmd_kasubag_nip",
            "mail_username",
            "mail_host",
            "maintenance_bypass_emails",
            "s3_bucket",
            "s3_endpoint",
            "pengawas_berkas_show_rab",
            "kontrak_nama_pptk",
            "key_baru_belum_diaudit",
        ] {
            let (v, configured) = setting_view(key, "text", Some("nilai"), None);
            assert_eq!(v, Value::Null, "{key}");
            assert!(configured, "{key}");
        }
    }

    #[test]
    fn authenticated_non_admin_reads_operational_keys_only() {
        for key in AUTHENTICATED_SETTING_KEYS {
            let (v, _) = setting_view_for(
                key,
                "text",
                Some("nilai"),
                None,
                SettingViewer::Authenticated,
            );
            assert_eq!(v, json!("nilai"), "{key}");
        }
        // Key yang hanya dibaca formulir admin tetap tertutup.
        for key in [
            "kontrak_nama_ppk",
            // Tim peneliti paket addendum mengikuti pola kunci kontrak:
            // diedit formulir Pengaturan admin, tidak dibuka ke non-admin.
            "addendum_tim_peneliti_ketua",
            "addendum_sk_tim_peneliti",
            "kontrak_nip_ppk",
            "bmd_pengelola_nip",
            "mail_username",
            "s3_bucket",
            "maintenance_bypass_emails",
            "key_baru_belum_diaudit",
        ] {
            let (v, configured) = setting_view_for(
                key,
                "text",
                Some("nilai"),
                None,
                SettingViewer::Authenticated,
            );
            assert_eq!(v, Value::Null, "{key}");
            assert!(configured, "{key}");
        }
    }

    #[test]
    fn admin_reads_everything_like_before() {
        for key in [
            "app_name",
            "penerima_pin",
            "s3_access_key_id",
            "kontrak_nip_ppk",
            "mail_username",
            "key_baru_belum_diaudit",
        ] {
            let (v, configured) =
                setting_view_for(key, "text", Some("nilai"), None, SettingViewer::Admin);
            assert_eq!(v, json!("nilai"), "{key}");
            assert!(!configured, "{key}");
        }
    }

    #[test]
    fn mobile_apk_url_is_public_but_secrets_stay_hidden() {
        // URL APK cadangan memang untuk halaman publik /mobile.
        let (v, _) = setting_view(
            "mobile_apk_url",
            "text",
            Some("https://contoh.test/arumanis.apk"),
            None,
        );
        assert_eq!(v, json!("https://contoh.test/arumanis.apk"));
        // Key rahasia di koleksi yang sama tetap tidak bocor.
        for key in [
            "penerima_pin",
            "s3_access_key_id",
            "mail_password",
            "s3_secret_access_key",
            "google_drive_token",
        ] {
            let (v, configured) = setting_view(key, "text", Some("rahasia"), None);
            assert_eq!(v, Value::Null, "{key}");
            assert!(configured, "{key}");
        }
    }

    #[test]
    fn public_settings_expose_value_and_not_configured_flag() {
        let (v, configured) = setting_view("app_name", "text", Some("arumanis"), None);
        assert_eq!(v, json!("arumanis"));
        assert!(!configured);
    }

    #[test]
    fn filled_treats_blank_as_empty() {
        assert!(!is_filled(None));
        assert!(!is_filled(Some("   ")));
        assert!(is_filled(Some("x")));
    }

    #[test]
    fn file_setting_uses_media_url_and_flag() {
        let (v, configured) = setting_view(
            "logo",
            "file",
            Some("ignored"),
            Some("http://x/storage/1/a.png".into()),
        );
        assert_eq!(v, json!("http://x/storage/1/a.png"));
        assert!(configured);
        let (v, configured) = setting_view("logo", "file", None, None);
        assert_eq!(v, Value::Null);
        assert!(!configured);
    }

    #[test]
    fn private_file_setting_url_is_admin_only() {
        let url = Some("http://x/storage/9/template.docx".to_string());
        // Publik: URL template tidak bocor, tetapi status terkonfigurasi tetap.
        let (v, configured) = setting_view_for(
            "kontrak_template_spk",
            "file",
            None,
            url.clone(),
            SettingViewer::Public,
        );
        assert_eq!(v, Value::Null);
        assert!(configured);
        // Admin tetap melihat URL-nya.
        let (v, configured) = setting_view_for(
            "kontrak_template_spk",
            "file",
            None,
            url.clone(),
            SettingViewer::Admin,
        );
        assert_eq!(v, json!("http://x/storage/9/template.docx"));
        assert!(configured);
        // Key file tak dikenal juga privat untuk publik.
        let (v, _) = setting_view_for(
            "berkas_lain",
            "file",
            None,
            url.clone(),
            SettingViewer::Authenticated,
        );
        assert_eq!(v, Value::Null);
        // Logo/favicon/cover login tetap publik.
        for key in ["logo", "favicon", "login_cover"] {
            let (v, _) = setting_view_for(key, "file", None, url.clone(), SettingViewer::Public);
            assert_eq!(v, json!("http://x/storage/9/template.docx"), "{key}");
        }
    }

    #[test]
    fn maintenance_payload_matches_status_payload() {
        assert_eq!(
            maintenance_payload(false, false),
            json!({ "enabled": false, "bypass": false, "message": null, "can_access": true })
        );
        assert_eq!(
            maintenance_payload(true, false),
            json!({
                "enabled": true,
                "bypass": false,
                "message": "Aplikasi sedang maintenance. Hanya akun bypass yang dapat mengakses.",
                "can_access": false
            })
        );
        assert_eq!(maintenance_payload(true, true)["can_access"], true);
    }

    #[test]
    fn tag_resource_has_laravel_keys() {
        let t = TagRow {
            id: 3,
            name: "Air".into(),
            slug: "air".into(),
            color: Some("#00aaff".into()),
            created_at: None,
            updated_at: None,
        };
        let v = tag_resource(&t);
        assert_eq!(v["slug"], "air");
        assert_eq!(v["created_at"], Value::Null);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DocumentTypeRow {
    pub id: u64,
    pub name: String,
    pub code: String,
    pub format_template: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

/// `DocumentType::all()` di-serialisasi langsung oleh Eloquent (tanpa Resource).
pub fn document_type_json(d: &DocumentTypeRow) -> Value {
    json!({
        "id": d.id,
        "name": d.name,
        "code": d.code,
        "format_template": d.format_template,
        "created_at": carbon_json(d.created_at),
        "updated_at": carbon_json(d.updated_at),
    })
}

pub async fn document_types(pool: &MySqlPool) -> Result<Vec<DocumentTypeRow>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT id, name, code, format_template, created_at, updated_at FROM tbl_document_types ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    rows.iter()
        .map(|r| {
            Ok(DocumentTypeRow {
                id: r.try_get("id")?,
                name: r.try_get("name")?,
                code: r.try_get("code")?,
                format_template: r.try_get("format_template")?,
                created_at: r.try_get("created_at")?,
                updated_at: r.try_get("updated_at")?,
            })
        })
        .collect()
}

/// `GET /api/document-types` (butuh login): array langsung, tanpa pembungkus `data`.
pub async fn document_types_index(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_auth(&state, &headers).await?;
    let rows = document_types(&state.pool).await.map_err(internal)?;
    let items: Vec<Value> = rows.iter().map(document_type_json).collect();
    Ok(Json(Value::Array(items)))
}
