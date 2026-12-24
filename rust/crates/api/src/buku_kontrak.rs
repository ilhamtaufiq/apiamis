//! Buku kontrak: konversi dokumen non-PDF ke PDF untuk digabung di browser, dan
//! simpan hasil gabungannya sebagai berkas pekerjaan. Hanya admin.

use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use axum::{
    extract::{Multipart, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use shared::ApiError;
use tokio::sync::Semaphore;

use crate::{berkas, media, notifications::require_admin, onlyoffice, require_auth, AppState};

/// Jenis dokumen hasil buku kontrak. Ditetapkan server, tidak diambil dari klien.
pub(crate) const JENIS_BUKU_KONTRAK: &str = "Buku Kontrak";

/// Hasil gabungan di bawah ukuran ini tidak dikompres: penghematannya kecil
/// dan tidak sebanding dengan waktu CPU-nya.
const AMBANG_KOMPRES_BYTES: usize = 1024 * 1024;

/// Batas waktu kompres. Lewat dari ini file asli yang disimpan; task blocking
/// yang ditinggal tetap berjalan sampai selesai (dan tetap memegang permit
/// semaphore), tetapi request simpan tidak ikut menunggu.
const BATAS_KOMPRES: Duration = Duration::from_secs(120);

/// Maksimal satu kompres berjalan bersamaan, supaya simpan buku kontrak besar
/// tidak memakan CPU untuk request lain. Bila sedang sibuk, kompres dilewati
/// dan file asli disimpan, bukan diantrekan.
fn semaphore_kompres() -> &'static Arc<Semaphore> {
    static SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(1)))
}

/// Kompres satu PDF dengan preset `less` compress-pdf (gambar diturunkan ke
/// 200 dpi hanya bila di atas 400 dpi, JPEG kualitas 75, metadata tidak
/// dibuang), supaya gambar teknis dan stempel/tanda tangan tetap terbaca.
/// Verifikasi struktural crate memeriksa hasil dengan parser independen.
fn kompres_pdf(isi: &[u8]) -> Result<Vec<u8>, String> {
    let config = compress_pdf::config::Config::preset(compress_pdf::config::Preset::Less);
    compress_pdf::compress::compress(isi, &config, compress_pdf::compress::Verify::Structural)
        .map(|hasil| hasil.output)
        .map_err(|ditolak| ditolak.to_string())
}

/// Pilih bytes yang disimpan dari hasil kompres: hanya hasil yang benar-benar
/// lebih kecil dari asli yang dipakai. Mengembalikan bytes terpilih dan
/// keterangan alasannya untuk log.
fn pilih_hasil_kompres(asli: Vec<u8>, hasil: Result<Vec<u8>, String>) -> (Vec<u8>, String) {
    match hasil {
        Ok(terkompres) if terkompres.len() < asli.len() => {
            let persen = 100.0 * (1.0 - terkompres.len() as f64 / asli.len() as f64);
            (terkompres, format!("terkompres, hemat {persen:.1}%"))
        }
        Ok(_) => (asli, "hasil kompres tidak lebih kecil".to_string()),
        Err(alasan) => (asli, format!("kompres gagal: {alasan}")),
    }
}

/// Kompres hasil gabungan sebelum disimpan, dengan fallback file asli pada
/// semua kegagalan: simpan tidak boleh gagal gara-gara kompres.
async fn kompres_untuk_simpan(isi: Vec<u8>) -> Vec<u8> {
    let ukuran_asli = isi.len();
    if ukuran_asli < AMBANG_KOMPRES_BYTES {
        tracing::info!(
            ukuran_asli,
            "buku kontrak di bawah ambang kompres, disimpan apa adanya"
        );
        return isi;
    }
    let Ok(permit) = semaphore_kompres().clone().try_acquire_owned() else {
        tracing::warn!(
            ukuran_asli,
            "kompres buku kontrak lain sedang berjalan, disimpan apa adanya"
        );
        return isi;
    };

    let mulai = Instant::now();
    let salinan = isi.clone();
    let tugas = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        kompres_pdf(&salinan)
    });
    let hasil = match tokio::time::timeout(BATAS_KOMPRES, tugas).await {
        Ok(Ok(hasil)) => hasil,
        Ok(Err(galat)) => Err(format!("task kompres berhenti: {galat}")),
        Err(_) => Err(format!(
            "kompres melewati batas {} detik",
            BATAS_KOMPRES.as_secs()
        )),
    };
    let (terpilih, keterangan) = pilih_hasil_kompres(isi, hasil);
    tracing::info!(
        ukuran_asli,
        ukuran_tersimpan = terpilih.len(),
        durasi_ms = mulai.elapsed().as_millis() as u64,
        keterangan,
        "kompres buku kontrak selesai"
    );
    terpilih
}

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
/// simpan, sama seperti upload berkas biasa. Sebelum disimpan, PDF di atas
/// ambang dikompres preset `less` (lihat `kompres_untuk_simpan`); yang
/// terupload tetap utuh, kompres hanya menghemat storage.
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
    let Some(mut upload) = upload else {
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
    // Kompres sebelum disimpan supaya storage tidak membengkak oleh hasil
    // gabungan tanpa batas ukuran. Gagal kompres berarti file asli disimpan.
    upload.bytes = kompres_untuk_simpan(upload.bytes).await;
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

    #[test]
    fn hasil_kompres_lebih_kecil_dipakai() {
        let (terpilih, keterangan) = pilih_hasil_kompres(vec![0; 100], Ok(vec![0; 40]));
        assert_eq!(terpilih.len(), 40);
        assert!(keterangan.contains("hemat 60.0%"), "{keterangan}");
    }

    #[test]
    fn hasil_kompres_tidak_lebih_kecil_fallback_asli() {
        let asli = vec![7; 100];
        let (terpilih, _) = pilih_hasil_kompres(asli.clone(), Ok(vec![0; 100]));
        assert_eq!(terpilih, asli);
        let (terpilih, _) = pilih_hasil_kompres(asli.clone(), Ok(vec![0; 150]));
        assert_eq!(terpilih, asli);
    }

    #[test]
    fn kompres_gagal_fallback_asli() {
        let asli = vec![7; 100];
        let (terpilih, keterangan) =
            pilih_hasil_kompres(asli.clone(), Err("pdf rusak".to_string()));
        assert_eq!(terpilih, asli);
        assert!(keterangan.contains("pdf rusak"), "{keterangan}");
    }

    /// PDF satu halaman A4 berisi satu gambar JPEG noise 2480x3508 (300 dpi)
    /// kualitas 92, meniru halaman scan. Dibuat di kode, tanpa fixture biner.
    fn pdf_bergambar_contoh() -> Vec<u8> {
        let (lebar, tinggi) = (2480u32, 3508u32);
        let mut benih = 0x2545_F491_4F6C_DD1Du64;
        let mut acak = move || {
            benih ^= benih << 13;
            benih ^= benih >> 7;
            benih ^= benih << 17;
            (benih >> 32) as u8
        };
        let piksel: Vec<u8> = (0..lebar * tinggi * 3).map(|_| acak()).collect();
        let gambar = image::RgbImage::from_raw(lebar, tinggi, piksel).unwrap();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 92)
            .encode_image(&gambar)
            .unwrap();

        let isi_halaman = b"q 595 0 0 842 0 0 cm /Im1 Do Q";
        let objek: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] \
              /Resources << /XObject << /Im1 4 0 R >> >> /Contents 5 0 R >>"
                .to_vec(),
            [
                format!(
                    "<< /Type /XObject /Subtype /Image /Width {lebar} /Height {tinggi} \
                     /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode \
                     /Length {} >>\nstream\n",
                    jpeg.len()
                )
                .into_bytes(),
                jpeg,
                b"\nendstream".to_vec(),
            ]
            .concat(),
            [
                format!("<< /Length {} >>\nstream\n", isi_halaman.len()).into_bytes(),
                isi_halaman.to_vec(),
                b"\nendstream".to_vec(),
            ]
            .concat(),
        ];

        let mut pdf = b"%PDF-1.7\n".to_vec();
        let mut offset = Vec::new();
        for (i, isi) in objek.iter().enumerate() {
            offset.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n", i + 1).bytes());
            pdf.extend(isi);
            pdf.extend(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend(format!("xref\n0 {}\n", objek.len() + 1).bytes());
        pdf.extend(b"0000000000 65535 f \n");
        for o in offset {
            pdf.extend(format!("{o:010} 00000 n \n").bytes());
        }
        pdf.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objek.len() + 1
            )
            .bytes(),
        );
        pdf
    }

    #[test]
    fn kompres_pdf_bergambar_mengecil_dan_tetap_pdf() {
        let contoh = pdf_bergambar_contoh();
        let mulai = Instant::now();
        let hasil = kompres_pdf(&contoh).expect("kompres PDF contoh");
        println!(
            "contoh {} byte -> {} byte dalam {:?}",
            contoh.len(),
            hasil.len(),
            mulai.elapsed()
        );
        assert!(adalah_pdf(&hasil));
        assert!(
            hasil.len() < contoh.len(),
            "hasil {} tidak lebih kecil dari contoh {}",
            hasil.len(),
            contoh.len()
        );
    }
}
