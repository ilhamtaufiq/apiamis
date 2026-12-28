//! Autentikasi token Sanctum.
//!
//! Format token yang diberikan ke klien: `{id}|{plain}`. Di tabel
//! `personal_access_tokens`, kolom `token` berisi `sha256(plain)` dalam hex.
//! Alur sama dengan Sanctum: cari baris berdasarkan `id`, cocokkan hash,
//! cek kedaluwarsa, lalu pastikan user pemilik token ada.

pub mod login;
pub mod permission;

use sha2::{Digest, Sha256};
use sqlx::{MySqlPool, Row};
use subtle::ConstantTimeEq;

/// Nilai `tokenable_type` untuk token milik user (`App\Models\User`).
pub const USER_TOKENABLE_TYPE: &str = r"App\Models\User";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// Token kosong, format salah, tidak cocok, atau user tidak ada. Respon 401.
    #[error("Unauthenticated.")]
    Invalid,
    /// Token cocok tetapi sudah kedaluwarsa. Respon 401.
    #[error("Unauthenticated.")]
    Expired,
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

/// Identitas yang sudah terverifikasi dari token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthUser {
    pub user_id: u64,
    pub token_id: u64,
    pub abilities: Vec<String>,
}

/// Umur maksimum token dalam menit, dari `SANCTUM_TOKEN_EXPIRATION` (default 720 seperti Laravel).
/// `None` berarti tanpa batas, sama dengan `expiration => null` di Sanctum.
pub fn token_max_age_minutes() -> Option<i64> {
    match std::env::var("SANCTUM_TOKEN_EXPIRATION") {
        Ok(v) if v.trim().is_empty() || v.trim() == "null" => None,
        Ok(v) => match v.trim().parse::<i64>() {
            Ok(0) => None,
            Ok(n) if n > 0 => Some(n),
            _ => Some(720),
        },
        Err(_) => Some(720),
    }
}

/// Memverifikasi header `Authorization: Bearer <token>` (nilai tanpa prefix).
pub async fn authenticate(pool: &MySqlPool, bearer: &str) -> Result<AuthUser, AuthError> {
    let (token_id, plain) = parse_token(bearer).ok_or(AuthError::Invalid)?;

    // Laravel menyimpan `created_at`/`expires_at` dalam UTC (`app.timezone` = UTC), jadi
    // pembandingan memakai UTC_TIMESTAMP(), bukan NOW() yang mengikuti zona server DB.
    let max_age = token_max_age_minutes();
    // Satu query: token + keberadaan user pemiliknya (LEFT JOIN), menggantikan
    // SELECT token lalu SELECT 1 users. Urutan penolakan di `check_token_row`
    // sama seperti sebelumnya: tipe/hash salah -> Invalid, kedaluwarsa ->
    // Expired, user hilang -> Invalid.
    let row = sqlx::query(
        "SELECT t.token, t.tokenable_type, t.tokenable_id, t.abilities, \
         CAST((t.expires_at IS NOT NULL AND t.expires_at < UTC_TIMESTAMP()) \
           OR (? IS NOT NULL AND t.created_at <= UTC_TIMESTAMP() - INTERVAL ? MINUTE) AS SIGNED) AS expired, \
         CAST(u.id IS NOT NULL AS SIGNED) AS user_exists \
         FROM personal_access_tokens t \
         LEFT JOIN users u ON u.id = t.tokenable_id \
         WHERE t.id = ?",
    )
    .bind(max_age)
    .bind(max_age.unwrap_or(0))
    .bind(token_id)
    .fetch_optional(pool)
    .await?
    .ok_or(AuthError::Invalid)?;

    let stored_hash: String = row.try_get("token")?;
    let tokenable_type: String = row.try_get("tokenable_type")?;
    let user_id: u64 = row.try_get("tokenable_id")?;
    let abilities_raw: Option<String> = row.try_get("abilities")?;
    let expired: i64 = row.try_get("expired")?;
    let user_exists: i64 = row.try_get("user_exists")?;

    check_token_row(
        &tokenable_type,
        &stored_hash,
        plain,
        expired != 0,
        user_exists != 0,
    )?;

    let abilities = abilities_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
        .unwrap_or_default();

    Ok(AuthUser {
        user_id,
        token_id,
        abilities,
    })
}

/// Urutan penolakan baris token, sama seperti alur dua query sebelumnya:
/// tipe/hash salah lebih dulu, lalu kedaluwarsa, lalu user yang hilang.
/// Token kedaluwarsa milik user yang sudah dihapus tetap `Expired`.
fn check_token_row(
    tokenable_type: &str,
    stored_hash: &str,
    plain: &str,
    expired: bool,
    user_exists: bool,
) -> Result<(), AuthError> {
    if tokenable_type != USER_TOKENABLE_TYPE || !verify_token(stored_hash, plain) {
        return Err(AuthError::Invalid);
    }
    if expired {
        return Err(AuthError::Expired);
    }
    if !user_exists {
        return Err(AuthError::Invalid);
    }
    Ok(())
}

/// Memecah `{id}|{plain}`. Mengembalikan `None` jika format tidak sesuai.
pub fn parse_token(raw: &str) -> Option<(u64, &str)> {
    let (id, plain) = raw.split_once('|')?;
    let id: u64 = id.parse().ok()?;
    if plain.is_empty() {
        return None;
    }
    Some((id, plain))
}

/// Hash yang disimpan di database: `sha256(plain)` dalam hex huruf kecil.
pub fn hash_token(plain: &str) -> String {
    hex::encode(Sha256::digest(plain.as_bytes()))
}

/// Membandingkan hash tersimpan dengan token dari klien, tanpa bocor waktu.
pub fn verify_token(stored_hash: &str, plain: &str) -> bool {
    let candidate = hash_token(plain);
    stored_hash.as_bytes().ct_eq(candidate.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_id_and_plain() {
        assert_eq!(parse_token("12|abc"), Some((12, "abc")));
    }

    #[test]
    fn rejects_malformed_tokens() {
        assert_eq!(parse_token("abc"), None);
        assert_eq!(parse_token("x|abc"), None);
        assert_eq!(parse_token("12|"), None);
    }

    #[test]
    fn hash_matches_known_sha256_vector() {
        assert_eq!(
            hash_token("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_accepts_matching_token_only() {
        let stored = hash_token("secret-token");
        assert!(verify_token(&stored, "secret-token"));
        assert!(!verify_token(&stored, "other-token"));
    }

    #[test]
    fn token_row_rejection_order_matches_two_query_flow() {
        let stored = hash_token("secret-token");
        // Token sah, user ada.
        assert!(check_token_row(USER_TOKENABLE_TYPE, &stored, "secret-token", false, true).is_ok());
        // Hash salah: Invalid walaupun kedaluwarsa dan user hilang.
        assert!(matches!(
            check_token_row(USER_TOKENABLE_TYPE, &stored, "salah", true, false),
            Err(AuthError::Invalid)
        ));
        // Tipe tokenable salah: Invalid.
        assert!(matches!(
            check_token_row("App\\Models\\Lain", &stored, "secret-token", false, true),
            Err(AuthError::Invalid)
        ));
        // Kedaluwarsa dinilai sebelum user hilang.
        assert!(matches!(
            check_token_row(USER_TOKENABLE_TYPE, &stored, "secret-token", true, false),
            Err(AuthError::Expired)
        ));
        // User hilang (token dicabut lewat penghapusan user): Invalid.
        assert!(matches!(
            check_token_row(USER_TOKENABLE_TYPE, &stored, "secret-token", false, false),
            Err(AuthError::Invalid)
        ));
    }
}
