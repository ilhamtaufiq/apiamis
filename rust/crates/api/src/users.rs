//! `UserResource` untuk relasi `user` pada tiket dan komentar.
//! Bentuknya sama dengan `user_resource` di login, lalu avatar memakai URL disk `public`.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::{MySqlPool, Row};

use crate::auth_routes::user_resource;

/// User dengan roles, permissions, bidangs efektif, dan avatar. `None` bila user tidak ada.
pub async fn resource(
    pool: &MySqlPool,
    app_url: &str,
    user_id: u64,
) -> Result<Option<Value>, sqlx::Error> {
    Ok(resources_many(pool, app_url, &[user_id])
        .await?
        .remove(&user_id))
}

/// `UserResource` banyak user sekaligus untuk daftar: lima query batch
/// (users, roles, permissions, bidang, avatar) per chunk 1000 id, bukan
/// lima query per user. Bentuk dan urutan relasi sama seperti `resource`
/// per user; id yang tidak ditemukan tidak ada di hasil.
pub async fn resources_many(
    pool: &MySqlPool,
    app_url: &str,
    user_ids: &[u64],
) -> Result<HashMap<u64, Value>, sqlx::Error> {
    let mut uniq: Vec<u64> = user_ids.to_vec();
    uniq.sort_unstable();
    uniq.dedup();
    let mut out = HashMap::with_capacity(uniq.len());
    for chunk in uniq.chunks(1000) {
        let in_list = crate::pekerjaan_rel::in_placeholders(chunk.len());

        // Baris user.
        let sql = format!(
            "SELECT id, name, email, whatsapp, avatar, gender, nip, jabatan, unit_kerja, \
             pangkat_golongan, email_verified_at, password, created_at, updated_at \
             FROM users WHERE id IN ({in_list})"
        );
        let mut q = sqlx::query(&sql);
        for id in chunk {
            q = q.bind(id);
        }
        let mut users: HashMap<u64, auth::login::UserRow> = HashMap::new();
        for r in &q.fetch_all(pool).await? {
            let user = auth::login::UserRow {
                id: r.try_get("id")?,
                name: r.try_get("name")?,
                email: r.try_get("email")?,
                whatsapp: r.try_get("whatsapp")?,
                avatar: r.try_get("avatar")?,
                gender: r.try_get("gender")?,
                nip: r.try_get("nip")?,
                jabatan: r.try_get("jabatan")?,
                unit_kerja: r.try_get("unit_kerja")?,
                pangkat_golongan: r.try_get("pangkat_golongan")?,
                email_verified_at: r.try_get("email_verified_at")?,
                password: r.try_get("password")?,
                created_at: r.try_get("created_at")?,
                updated_at: r.try_get("updated_at")?,
            };
            users.insert(user.id, user);
        }
        if users.is_empty() {
            continue;
        }
        let found: Vec<u64> = chunk.iter().copied().filter(|id| users.contains_key(id)).collect();
        let in_found = crate::pekerjaan_rel::in_placeholders(found.len());

        // Roles per user, urut id role di dalam kelompoknya.
        let sql = format!(
            "SELECT CAST(m.model_id AS UNSIGNED) AS user_id, r.id, r.name \
             FROM model_has_roles m JOIN roles r ON r.id = m.role_id \
             WHERE m.model_type = 'App\\\\Models\\\\User' AND m.model_id IN ({in_found}) \
             ORDER BY m.model_id, r.id"
        );
        let mut q = sqlx::query(&sql);
        for id in &found {
            q = q.bind(id);
        }
        let mut roles_map: HashMap<u64, Vec<(u64, String)>> =
            found.iter().map(|id| (*id, Vec::new())).collect();
        for r in &q.fetch_all(pool).await? {
            let user_id: u64 = r.try_get("user_id")?;
            if let Some(list) = roles_map.get_mut(&user_id) {
                list.push((r.try_get("id")?, r.try_get("name")?));
            }
        }

        // Permissions langsung per user, urut id.
        let sql = format!(
            "SELECT CAST(m.model_id AS UNSIGNED) AS user_id, p.id, p.name \
             FROM model_has_permissions m JOIN permissions p ON p.id = m.permission_id \
             WHERE m.model_type = 'App\\\\Models\\\\User' AND m.model_id IN ({in_found}) \
             ORDER BY m.model_id, p.id"
        );
        let mut q = sqlx::query(&sql);
        for id in &found {
            q = q.bind(id);
        }
        let mut permissions_map: HashMap<u64, Vec<(u64, String)>> =
            found.iter().map(|id| (*id, Vec::new())).collect();
        for r in &q.fetch_all(pool).await? {
            let user_id: u64 = r.try_get("user_id")?;
            if let Some(list) = permissions_map.get_mut(&user_id) {
                list.push((r.try_get("id")?, r.try_get("name")?));
            }
        }

        // Bidang efektif (admin semua bidang aktif, selain itu penugasan).
        let users_roles: Vec<(u64, Vec<(u64, String)>)> = found
            .iter()
            .map(|id| (*id, roles_map.get(id).cloned().unwrap_or_default()))
            .collect();
        let mut bidangs_map = crate::bidang::bidangs_of_users(pool, &users_roles).await?;

        // Avatar pertama per user, urut order_column lalu id.
        let sql = format!(
            "SELECT CAST(model_id AS UNSIGNED) AS user_id, id, disk, file_name FROM media \
             WHERE model_type = 'App\\\\Models\\\\User' AND model_id IN ({in_found}) \
             AND collection_name = 'avatar' ORDER BY model_id, order_column, id"
        );
        let mut q = sqlx::query(&sql);
        for id in &found {
            q = q.bind(id);
        }
        let mut avatar_map: HashMap<u64, (u64, String, String)> = HashMap::new();
        for r in &q.fetch_all(pool).await? {
            let user_id: u64 = r.try_get("user_id")?;
            avatar_map.entry(user_id).or_insert((
                r.try_get("id")?,
                r.try_get("disk")?,
                r.try_get("file_name")?,
            ));
        }

        for id in &found {
            let user = &users[id];
            let roles = roles_map.get(id).map(Vec::as_slice).unwrap_or(&[]);
            let permissions = permissions_map.get(id).map(Vec::as_slice).unwrap_or(&[]);
            let bidangs = bidangs_map.remove(id).unwrap_or_default();
            let avatar_url = avatar_map.remove(id).and_then(|(media_id, disk, file_name)| {
                (disk == "public").then(|| {
                    format!(
                        "{}/storage/{media_id}/{file_name}",
                        app_url.trim_end_matches('/')
                    )
                })
            });
            out.insert(
                *id,
                user_resource(user, roles, permissions, avatar_url, &bidangs),
            );
        }
    }
    Ok(out)
}
