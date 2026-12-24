//! Buku kontrak: konversi dokumen non-PDF ke PDF untuk digabung di browser, dan
//! simpan hasil gabungannya sebagai berkas pekerjaan. Hanya admin.

use axum::{
    extract::{Multipart, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use shared::ApiError;

use crate::{berkas, media, notifications::require_admin, onlyoffice, require_auth, AppState};

/// Jenis dokumen hasil buku kontrak. Ditetapkan server, tidak diambil dari klien.
pub(crate) const JENIS_BUKU_KONTRAK: &str = "Buku Kontrak";

/// `POST /api/buku-kontrak/konversi` (multipart `file`): kembalikan PDF.
/// PDF dikembalikan apa adanya. Dokumen lain dikonversi lewat ONLYOFFICE.
pub async fn konversi(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;

    let mut berkas: Option<(String, Vec<u8>)> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?
    {
        if field.name() == Some("file") {
            let nama = field.file_name().unwrap_or("berkas").to_string();
            let isi = field
                .bytes()
                .await
                .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;
            berkas = Some((nama, isi.to_vec()));
        }
    }
    let Some((nama, isi)) = berkas else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Berkas wajib diisi.",
        ));
    };
    if isi.len() > media::MAX_FILE_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Berkas melebihi batas 50 MB.",
        ));
    }

    let ext = nama
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    if ext == "pdf" {
        return Ok(([(header::CONTENT_TYPE, "application/pdf")], isi).into_response());
    }

    let Some(pdf) = onlyoffice::convert_upload_to_pdf(&state.app_url, &isi, &ext, &nama).await
    else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Berkas .{ext} tidak bisa dikonversi ke PDF. Pastikan ONLYOFFICE aktif dan format didukung."),
        ));
    };
    Ok(([(header::CONTENT_TYPE, "application/pdf")], pdf).into_response())
}

/// Isi berkas adalah PDF: penanda `%PDF-` di awal berkas (spesifikasi PDF
/// membolehkan penanda ini tidak persis di byte pertama, jadi dicari pada
/// 1024 byte pertama).
fn adalah_pdf(isi: &[u8]) -> bool {
    isi[..isi.len().min(1024)].windows(5).any(|w| w == b"%PDF-")
}

/// `POST /api/buku-kontrak/simpan` (multipart `pekerjaan_id`, `file`): simpan
/// PDF hasil gabungan buku kontrak sebagai berkas pekerjaan, jenis dokumen
/// `Buku Kontrak` dari server.
///
/// Tanpa batas ukuran upload di aplikasi: hasil gabungan banyak dokumen bisa
/// melewati batas 50 MB upload berkas biasa. Hanya admin, dan otorisasi
/// diperiksa sebelum body multipart dibaca. File ditahan di memori selama
/// simpan, sama seperti upload berkas biasa.
pub async fn simpan(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;

    let mut pekerjaan_id: Option<i64> = None;
    let mut upload: Option<media::Upload> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?
    {
        match field.name() {
            Some("pekerjaan_id") => {
                let teks = field
                    .text()
                    .await
                    .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;
                pekerjaan_id = teks.trim().parse::<i64>().ok();
            }
            Some("file") => {
                let nama = field.file_name().unwrap_or("Buku Kontrak.pdf").to_string();
                let isi = field
                    .bytes()
                    .await
                    .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;
                if !isi.is_empty() {
                    upload = Some(media::Upload {
                        original_name: nama,
                        bytes: isi.to_vec(),
                    });
                }
            }
            _ => {
                // Field lain (termasuk jenis_dokumen dari klien) diabaikan.
                let _ = field.bytes().await;
            }
        }
    }

    let Some(pekerjaan_id) = pekerjaan_id else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Pekerjaan tujuan wajib diisi.",
        ));
    };
    let Some(upload) = upload else {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Berkas buku kontrak wajib diisi.",
        ));
    };
    if !adalah_pdf(&upload.bytes) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Hasil buku kontrak harus berupa file PDF.",
        ));
    }

    berkas::ensure_pekerjaan_exists(&state.pool, pekerjaan_id).await?;
    let data = berkas::simpan_berkas_baru(
        &state,
        &headers,
        user.user_id,
        pekerjaan_id,
        None,
        JENIS_BUKU_KONTRAK,
        &upload,
    )
    .await?;
    Ok(Json(json!({ "data": data })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_dikenali_dari_penanda_isi() {
        assert!(adalah_pdf(b"%PDF-1.7\nisi"));
        assert!(adalah_pdf(b"\xef\xbb\xbf%PDF-1.4"));
        assert!(!adalah_pdf(b"PK\x03\x04 dokumen zip"));
        assert!(!adalah_pdf(b""));
        assert!(!adalah_pdf(b"%PDF"));
    }

    #[test]
    fn jenis_buku_kontrak_tetap_dari_server() {
        assert_eq!(JENIS_BUKU_KONTRAK, "Buku Kontrak");
    }
}
