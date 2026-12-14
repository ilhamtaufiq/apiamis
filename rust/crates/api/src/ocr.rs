//! `POST /api/ocr/ekstrak` — kirim gambar ke layanan VLM lokal (`qwen-vl`, llama.cpp OpenAI-compatible)
//! lalu balikan field terstruktur.
//!
//! Layanan VLM berjalan di arumanis-host sebagai kontainer `qwen-vl` (lihat skill `arumanis-ocr-service`),
//! dijangkau lewat jaringan docker `coolify` dengan nama `http://qwen-vl:8080`. Alamat bisa dioverride
//! lewat env `OCR_BASE_URL`.
//!
//! Body multipart:
//! - `file` (wajib): gambar JPEG/PNG
//! - `jenis` (opsional): `spk` untuk dokumen kontrak, kosong/`teks` untuk OCR biasa.
//!
//! Respons: `{ jenis, fields, raw, ms }`. `fields` = `null` bila model tidak balas JSON valid.

use std::time::Duration;

use axum::{
    extract::{Multipart, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use shared::ApiError;

use crate::{media, require_auth, AppState};

/// Batas body: berkas 10 MB + ruang bagian multipart lain.
pub const BODY_LIMIT: usize = media::MAX_FILE_BYTES + 1024 * 1024;

const MAX_TOKENS: u32 = 700;

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

fn base_url() -> String {
    std::env::var("OCR_BASE_URL").unwrap_or_else(|_| "http://qwen-vl:8080".to_string())
}

/// Instruksi per jenis dokumen. Kalimat "null bila tidak terbaca" wajib: tanpa itu model mengarang
/// nilai untuk kolom yang terpotong/kosong.
fn prompt(jenis: &str) -> &'static str {
    match jenis {
        "spk" => "Baca dokumen kontrak/SPK pada gambar. Jawab HANYA JSON tanpa penjelasan dengan kunci: \
                 nomor_spk, tanggal_spk, nilai_kontrak, pelaksana, waktu_pelaksanaan, lokasi, sumber_dana. \
                 Salin persis seperti tertulis; null bila tidak terbaca.",
        _ => "Tuliskan semua teks yang terlihat pada gambar, persis apa adanya, satu baris per baris. \
              Jangan menambah penjelasan.",
    }
}

/// Buang pagar markdown ```json … ``` yang kadang ditambahkan model.
fn bersihkan(content: &str) -> &str {
    let t = content.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    t.trim().trim_end_matches("```").trim()
}

pub async fn ekstrak(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;

    let mut file: Option<Vec<u8>> = None;
    let mut jenis = String::from("teks");

    while let Some(field) = multipart.next_field().await.map_err(internal)? {
        match field.name() {
            Some("file") => {
                file = Some(field.bytes().await.map_err(internal)?.to_vec());
            }
            Some("jenis") => {
                jenis = field.text().await.map_err(internal)?.trim().to_lowercase();
            }
            _ => {}
        }
    }

    let bytes = file.ok_or_else(|| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "berkas wajib ada"))?;
    if bytes.is_empty() {
        return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "berkas kosong"));
    }
    let mime = media::image_mime(&bytes)
        .ok_or_else(|| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "berkas bukan gambar JPEG/PNG"))?;

    let body = json!({
        "temperature": 0.1,
        "max_tokens": MAX_TOKENS,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": prompt(&jenis) },
                { "type": "image_url", "image_url": {
                    "url": format!("data:{mime};base64,{}", B64.encode(&bytes))
                }}
            ]
        }]
    });

    let started = std::time::Instant::now();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(internal)?;
    let resp = client
        .post(format!("{}/v1/chat/completions", base_url().trim_end_matches('/')))
        .json(&body)
        .send()
        .await
        .map_err(|e| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, format!("layanan OCR tidak terjangkau: {e}")))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let teks = resp.text().await.unwrap_or_default();
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            format!("layanan OCR menolak: {status} {}", teks.chars().take(200).collect::<String>()),
        ));
    }
    let hasil: Value = resp.json().await.map_err(internal)?;
    let content = hasil["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let ms = started.elapsed().as_millis() as u64;
    let bersih = bersihkan(&content);
    let fields: Value = serde_json::from_str(bersih).unwrap_or(Value::Null);

    Ok(Json(json!({
        "jenis": jenis,
        "fields": fields,
        "raw": bersih,
        "ms": ms,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::bersihkan;

    #[test]
    fn strips_json_fence() {
        assert_eq!(bersihkan("```json\n{\"a\":1}\n```"), "{\"a\":1}");
        assert_eq!(bersihkan("{\"a\":1}"), "{\"a\":1}");
    }
}
