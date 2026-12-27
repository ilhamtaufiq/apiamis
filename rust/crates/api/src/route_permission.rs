//! Middleware route permission untuk `/api/*`, setara `check.route.permission` di Laravel.
//!
//! Tanpa token yang valid, request diteruskan: handler yang butuh login akan
//! mengembalikan 401 sendiri, seperti Laravel (`auth:sanctum` dijalankan dulu).
//!
//! Token dan role diautentikasi satu kali di sini lalu disimpan di request
//! extensions (dicerminkan ke task-local `request_context` untuk handler lama
//! yang hanya menerima `HeaderMap`), supaya `require_auth`/`require_admin`/
//! `access_for` tidak mengulang query yang sama. Keputusan yang tidak
//! bergantung rule DB (admin, whitelist, layanan mandiri, mutasi admin-only)
//! tidak mengambil rule; sisanya memakai rule aktif dari cache per method
//! (TTL 45 detik, diinvalidasi saat rule ditulis/di-sync lewat API).

use auth::permission::{self, Decision};
use axum::{
    body::Body,
    extract::{Request, State},
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::{request_context, AppState};

pub async fn check(State(state): State<AppState>, mut req: Request<Body>, next: Next) -> Response {
    let raw_path = req.uri().path().to_string();
    if !raw_path.starts_with("/api/") {
        return next.run(req).await;
    }
    let method = req.method().as_str().to_string();

    let Some(token) = crate::session::token_from_headers(req.headers(), &state.session) else {
        return next.run(req).await;
    };
    let Ok(user) = auth::authenticate(&state.pool, &token).await else {
        return next.run(req).await;
    };

    let roles = match permission::user_role_names(&state.pool, user.user_id).await {
        Ok(r) => r,
        Err(e) => return server_error(e),
    };
    let is_admin = roles.iter().any(|r| r == "admin");

    // Konteks request: extensions untuk handler baru, task-local untuk
    // handler lama. Keduanya hanya hidup selama request ini.
    let ctx = request_context::RequestAuth::new(user, roles.clone(), &token);
    req.extensions_mut().insert(ctx.clone());

    if let Some(decision) = permission::decide_without_rules(is_admin, &raw_path, &method) {
        return match decision {
            Decision::Allow => request_context::scope(ctx, next.run(req)).await,
            denied => deny(denied, &method, &raw_path, roles),
        };
    }

    let rules = match state.baseline_cache.rules(&method) {
        Some(cached) => cached,
        None => match permission::active_rules(&state.pool, &method).await {
            Ok(fetched) => state.baseline_cache.store_rules(&method, fetched),
            Err(e) => return server_error(e),
        },
    };

    let decision = permission::decide(is_admin, &roles, &raw_path, &method, &rules);
    match decision {
        Decision::Allow => request_context::scope(ctx, next.run(req)).await,
        denied => deny(denied, &method, &raw_path, roles),
    }
}

fn deny(decision: Decision, method: &str, raw_path: &str, roles: Vec<String>) -> Response {
    let route = format!("{method} {}", permission::normalize_path(raw_path));
    match decision {
        Decision::Allow => unreachable!("deny hanya untuk keputusan penolakan"),
        Decision::DenyRule { required_roles } => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "message": "Akses ditolak. Anda tidak memiliki permission untuk mengakses route ini.",
                "required_roles": required_roles,
                "your_roles": roles,
            })),
        )
            .into_response(),
        Decision::DenyAdminOnly => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "message": "Akses ditolak. Route ini hanya dapat diakses oleh admin.",
                "route": route,
                "your_roles": roles,
            })),
        )
            .into_response(),
        Decision::DenyMutationWithoutRule => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "message": "Akses ditolak. Route mutasi ini memerlukan permission eksplisit.",
                "route": route,
                "your_roles": roles,
            })),
        )
            .into_response(),
    }
}

fn server_error(e: sqlx::Error) -> Response {
    crate::desa::internal(e).into_response()
}
