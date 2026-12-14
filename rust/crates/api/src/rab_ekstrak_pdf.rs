//! Ekstraksi teks PDF untuk RAB: membaca text layer PDF memakai crate `prasasti`.
//!
//! Endpoint ini bukan OCR. PDF hasil scan tanpa text layer menghasilkan `lines` kosong
//! dengan `empty: true` (bukan error), supaya frontend bisa beralih ke OCR di sisi klien.
//! Berkas tidak disimpan dan isi dokumen tidak dicatat ke log; prosesnya stateless.

use axum::{
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;

use crate::{rab_analisa, require_auth, AppState};

/// Batas jumlah halaman yang diekstrak dalam satu permintaan.
const MAKS_HALAMAN: usize = 200;
/// Penanda awal berkas PDF dicari pada 1 KB pertama (PDF boleh punya awalan sebelum `%PDF-`).
const JENDELA_MAGIC: usize = 1024;

#[derive(Debug, PartialEq)]
pub struct HasilEkstrak {
    pub lines: Vec<String>,
    pub page_count: usize,
}

/// Memastikan bytes adalah PDF dari magic bytes-nya, bukan dari nama/ekstensi berkas.
fn pastikan_pdf(bytes: &[u8]) -> Result<(), ApiError> {
    let jendela = &bytes[..bytes.len().min(JENDELA_MAGIC)];
    if jendela.windows(5).any(|w| w == b"%PDF-") {
        Ok(())
    } else {
        Err(ApiError::new(StatusCode::BAD_REQUEST, "Berkas bukan PDF."))
    }
}

fn petakan_error(e: prasasti::Error) -> ApiError {
    match e {
        prasasti::Error::Encrypted(_) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "PDF terenkripsi atau berpassword, teksnya tidak bisa diekstrak.",
        ),
        prasasti::Error::Parse(_) | prasasti::Error::Unsupported(_) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "PDF rusak atau tidak terbaca.",
        ),
        prasasti::Error::PageOutOfRange(_) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "PDF rusak atau tidak terbaca.",
        ),
        prasasti::Error::Io(_) => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Gagal membaca berkas PDF.",
        ),
    }
}

/// Mengekstrak baris teks datar dari seluruh halaman PDF.
///
/// Baris di-trim dan baris kosong dibuang. PDF tanpa text layer (mis. hasil scan)
/// menghasilkan `lines` kosong, bukan error.
pub fn ekstrak_lines(bytes: Vec<u8>) -> Result<HasilEkstrak, ApiError> {
    pastikan_pdf(&bytes)?;
    let doc = prasasti::Document::from_bytes(bytes).map_err(petakan_error)?;
    let page_count = doc.page_count();
    if page_count > MAKS_HALAMAN {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("PDF lebih dari {MAKS_HALAMAN} halaman, teksnya tidak diekstrak."),
        ));
    }
    let lines = doc
        .extract_text()
        .iter()
        .flat_map(|halaman| halaman.lines())
        .map(str::trim)
        .filter(|baris| !baris.is_empty())
        .map(str::to_string)
        .collect();
    Ok(HasilEkstrak { lines, page_count })
}

/// `POST /api/rab/ekstrak-pdf`: multipart dengan field `file` (berkas PDF).
///
/// Respons 200: `{"lines": [...], "pageCount": n, "empty": bool}`.
pub async fn ekstrak_pdf(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: axum::extract::Multipart,
) -> Result<Json<Value>, ApiError> {
    require_auth(&state, &headers).await?;

    let mut file: Option<Vec<u8>> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?
    {
        if field.name() == Some("file") {
            file = Some(
                field
                    .bytes()
                    .await
                    .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))?
                    .to_vec(),
            );
        }
    }

    let bytes = match file {
        Some(bytes) if !bytes.is_empty() => bytes,
        _ => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Unggah berkas PDF pada field file.",
            ))
        }
    };

    // Ekstraksi bersifat sinkron dan bisa berat untuk PDF besar; jalankan di thread blocking.
    let hasil = tokio::task::spawn_blocking(move || ekstrak_lines(bytes))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Gagal mengekstrak teks PDF.",
            )
        })??;

    Ok(Json(json!({
        "lines": hasil.lines,
        "pageCount": hasil.page_count,
        "empty": hasil.lines.is_empty(),
    })))
}

/// Pembatas ukuran body untuk rute ekstraksi PDF, sama dengan analisa RAB (20 MB).
pub fn body_limit() -> DefaultBodyLimit {
    rab_analisa::body_limit()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PDF satu halaman minimal dengan xref yang benar; `isi` adalah content stream-nya.
    fn pdf_satu_halaman(isi: &str) -> Vec<u8> {
        let objek: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] /Contents 4 0 R \
             /Resources << /Font << /F1 5 0 R >> >> >>"
                .to_string(),
            format!("<< /Length {} >>\nstream\n{isi}\nendstream", isi.len()),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
                .to_string(),
        ];

        let mut pdf = String::from("%PDF-1.4\n");
        let mut offset = Vec::new();
        for (i, badan) in objek.iter().enumerate() {
            offset.push(pdf.len());
            pdf.push_str(&format!("{} 0 obj\n{badan}\nendobj\n", i + 1));
        }
        let awal_xref = pdf.len();
        pdf.push_str(&format!("xref\n0 {}\n", objek.len() + 1));
        pdf.push_str("0000000000 65535 f \n");
        for o in &offset {
            pdf.push_str(&format!("{o:010} 00000 n \n"));
        }
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{awal_xref}\n%%EOF\n",
            objek.len() + 1
        ));
        pdf.into_bytes()
    }

    #[test]
    fn pdf_dengan_teks_menghasilkan_baris() {
        let pdf = pdf_satu_halaman("BT /F1 12 Tf 72 720 Td (Pekerjaan Persiapan) Tj ET");
        let hasil = ekstrak_lines(pdf).expect("PDF valid harus terbaca");
        assert_eq!(hasil.page_count, 1);
        assert!(
            hasil
                .lines
                .iter()
                .any(|l| l.contains("Pekerjaan Persiapan")),
            "lines tidak mengandung teks halaman: {:?}",
            hasil.lines
        );
    }

    #[test]
    fn pdf_tanpa_teks_menghasilkan_kosong_bukan_error() {
        let hasil = ekstrak_lines(pdf_satu_halaman("")).expect("PDF kosong tetap valid");
        assert_eq!(hasil.page_count, 1);
        assert!(hasil.lines.is_empty());
    }

    #[test]
    fn bukan_pdf_ditolak() {
        let err = ekstrak_lines(b"ini bukan pdf".to_vec()).expect_err("bukan PDF harus ditolak");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }
}
