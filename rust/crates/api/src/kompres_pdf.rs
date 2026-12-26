//! Kompres PDF bersama untuk buku kontrak dan berkas individual.
//!
//! Satu semaphore untuk semua kompres: maksimal satu proses berjalan
//! bersamaan, supaya kompres besar tidak memakan CPU untuk request lain.
//! Pemanggil menentukan perilaku saat sibuk — simpan buku kontrak melewati
//! kompres dan menyimpan file asli, sedangkan kompres berkas individual
//! (klik eksplisit) mengantre sebentar lalu menolak dengan pesan jelas.

use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use tokio::sync::Semaphore;

/// PDF di bawah ukuran ini tidak dikompres: penghematannya kecil dan tidak
/// sebanding dengan waktu CPU-nya.
pub(crate) const AMBANG_KOMPRES_BYTES: usize = 1024 * 1024;

/// Batas waktu satu kompres. Lewat dari ini pemanggil memakai file asli;
/// task blocking yang ditinggal tetap berjalan sampai selesai (dan tetap
/// memegang permit semaphore), tetapi request tidak ikut menunggu.
const BATAS_KOMPRES: Duration = Duration::from_secs(120);

/// Hemat minimum kompres berkas individual agar file asli diganti, dalam
/// persen. Di bawah ini kualitas gambar tidak sebanding dengan hematnya.
pub(crate) const HEMAT_MINIMUM_PERSEN: u64 = 5;

fn semaphore_kompres() -> &'static Arc<Semaphore> {
    static SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(1)))
}

/// Isi berkas adalah PDF: penanda `%PDF-` dicari pada 1024 byte pertama
/// (spesifikasi PDF membolehkan penanda ini tidak persis di byte pertama).
pub(crate) fn adalah_pdf(isi: &[u8]) -> bool {
    isi[..isi.len().min(1024)].windows(5).any(|w| w == b"%PDF-")
}

fn mengandung(isi: &[u8], penanda: &[u8]) -> bool {
    isi.windows(penanda.len()).any(|w| w == penanda)
}

/// PDF membawa tanda tangan digital: kamus `/Type /Sig`, field formulir
/// `/FT /Sig`, kunci `/ByteRange`, atau `SigFlags` dengan bit
/// SignaturesExist pada AcroForm katalog. Pemeriksaan struktural lewat
/// lopdf (objek di dalam object stream ikut terbaca); bila parsing gagal,
/// penanda byte dipakai sebagai cadangan. Kompres menulis ulang struktur
/// PDF, jadi berkas seperti ini tidak boleh dikompres agar tanda tangan
/// elektroniknya tidak batal.
pub(crate) fn pdf_bertanda_tangan(isi: &[u8]) -> bool {
    if let Ok(doc) = lopdf::Document::load_mem(isi) {
        // SigFlags pada AcroForm katalog: bit 1 = SignaturesExist.
        if let Ok(katalog) = doc.catalog() {
            if let Ok(acroform) = katalog.get(b"AcroForm") {
                let acroform = match acroform {
                    lopdf::Object::Reference(id) => doc.get_object(*id).ok(),
                    lain => Some(lain),
                };
                if let Some(flags) = acroform
                    .and_then(|o| o.as_dict().ok())
                    .and_then(|d| d.get(b"SigFlags").ok())
                    .and_then(|o| o.as_i64().ok())
                {
                    if flags & 1 == 1 {
                        return true;
                    }
                }
            }
        }
        for objek in doc.objects.values() {
            let kamus = match objek {
                lopdf::Object::Dictionary(d) => Some(d),
                lopdf::Object::Stream(s) => Some(&s.dict),
                _ => None,
            };
            let Some(kamus) = kamus else { continue };
            if kamus.get(b"ByteRange").is_ok() {
                return true;
            }
            let tipe_sig = kamus
                .get(b"Type")
                .ok()
                .and_then(|o| o.as_name().ok())
                .is_some_and(|n| n == b"Sig");
            let field_sig = kamus
                .get(b"FT")
                .ok()
                .and_then(|o| o.as_name().ok())
                .is_some_and(|n| n == b"Sig");
            if tipe_sig || field_sig {
                return true;
            }
        }
        return false;
    }
    mengandung(isi, b"/ByteRange")
        || mengandung(isi, b"/Type/Sig")
        || mengandung(isi, b"/Type /Sig")
        || mengandung(isi, b"/FT/Sig")
        || mengandung(isi, b"/FT /Sig")
}

/// PDF terenkripsi/terkunci: trailer membawa kamus `/Encrypt`. Pemeriksaan
/// struktural lewat lopdf; PDF yang terkunci password buka gagal di-parse,
/// jadi penanda byte dipakai sebagai cadangan untuk kasus itu. Kompres
/// tidak dijalankan pada berkas seperti ini: hasilnya bisa membuang
/// enkripsi atau gagal di tengah, dan file asli harus tetap utuh.
pub(crate) fn pdf_terenkripsi(isi: &[u8]) -> bool {
    match lopdf::Document::load_mem(isi) {
        Ok(doc) => doc.trailer.get(b"Encrypt").is_ok(),
        Err(_) => mengandung(isi, b"/Encrypt"),
    }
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

/// Jalankan kompres di task blocking dengan permit yang sudah dipegang,
/// dibatasi `BATAS_KOMPRES`.
async fn jalankan_kompres(
    permit: tokio::sync::OwnedSemaphorePermit,
    isi: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let tugas = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        kompres_pdf(&isi)
    });
    match tokio::time::timeout(BATAS_KOMPRES, tugas).await {
        Ok(Ok(hasil)) => hasil,
        Ok(Err(galat)) => Err(format!("task kompres berhenti: {galat}")),
        Err(_) => Err(format!(
            "kompres melewati batas {} detik",
            BATAS_KOMPRES.as_secs()
        )),
    }
}

/// Pilih bytes yang disimpan dari hasil kompres buku kontrak: hanya hasil
/// yang benar-benar lebih kecil dari asli yang dipakai. Mengembalikan bytes
/// terpilih dan keterangan alasannya untuk log.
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

/// Kompres hasil gabungan buku kontrak sebelum disimpan, dengan fallback
/// file asli pada semua kegagalan: simpan tidak boleh gagal gara-gara
/// kompres, dan kompres lain yang sedang berjalan berarti kompres ini
/// dilewati, bukan diantrekan.
pub(crate) async fn kompres_untuk_simpan(isi: Vec<u8>) -> Vec<u8> {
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
            "kompres PDF lain sedang berjalan, buku kontrak disimpan apa adanya"
        );
        return isi;
    };

    let mulai = Instant::now();
    let hasil = jalankan_kompres(permit, isi.clone()).await;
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

/// Kompres eksplisit satu berkas: antre semaphore maksimal `antre`, lewat
/// itu `Err(())` (sibuk) supaya pemanggil bisa menolak dengan pesan jelas.
/// Hasil kompresnya sendiri tetap `Result` seperti jalur buku kontrak.
pub(crate) async fn kompres_dengan_antre(
    isi: Vec<u8>,
    antre: Duration,
) -> Result<Result<Vec<u8>, String>, ()> {
    let permit = tokio::time::timeout(antre, semaphore_kompres().clone().acquire_owned())
        .await
        .map_err(|_| ())?
        .map_err(|_| ())?;
    Ok(jalankan_kompres(permit, isi).await)
}

/// Persen hemat hasil kompres terhadap ukuran awal, dibulatkan satu
/// desimal. `None` bila hematnya di bawah `HEMAT_MINIMUM_PERSEN`
/// (termasuk hasil yang tidak lebih kecil): file asli tidak diganti.
pub(crate) fn hemat_persen_cukup(ukuran_awal: usize, ukuran_hasil: usize) -> Option<f64> {
    if ukuran_awal == 0 {
        return None;
    }
    // Perbandingan bilangan bulat agar batas 5% persis tidak bergeser
    // karena pembulatan float: hasil <= 95% dari awal.
    let batas = (ukuran_awal as u128) * (100 - HEMAT_MINIMUM_PERSEN as u128) / 100;
    if (ukuran_hasil as u128) > batas {
        return None;
    }
    let persen = 100.0 * (1.0 - ukuran_hasil as f64 / ukuran_awal as f64);
    Some((persen * 10.0).round() / 10.0)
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

    #[test]
    fn hemat_minimum_lima_persen() {
        // Tepat 5% cukup, di bawahnya tidak.
        assert_eq!(hemat_persen_cukup(1000, 950), Some(5.0));
        assert_eq!(hemat_persen_cukup(1000, 951), None);
        assert_eq!(hemat_persen_cukup(1000, 1000), None);
        assert_eq!(hemat_persen_cukup(1000, 1200), None);
        assert_eq!(hemat_persen_cukup(0, 0), None);
        assert_eq!(hemat_persen_cukup(12_400_000, 5_100_000), Some(58.9));
    }

    /// PDF sintetis satu halaman; `tambahan` disisipkan sebagai objek
    /// tambahan dan `trailer_tambahan` ke kamus trailer, untuk meniru
    /// tanda tangan digital dan enkripsi tanpa fixture biner.
    fn pdf_sintetis(tambahan: &[u8], trailer_tambahan: &[u8]) -> Vec<u8> {
        let objek: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 595 842] >>".to_vec(),
            tambahan.to_vec(),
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
        pdf.extend(b"trailer\n<< /Size 5 /Root 1 0 R ");
        pdf.extend(trailer_tambahan);
        pdf.extend(format!(">>\nstartxref\n{xref}\n%%EOF\n").bytes());
        pdf
    }

    #[test]
    fn pdf_biasa_tidak_bertanda_tangan_dan_tidak_terenkripsi() {
        let pdf = pdf_sintetis(b"<< /Type /Annot /Subtype /Text >>", b"");
        assert!(!pdf_bertanda_tangan(&pdf));
        assert!(!pdf_terenkripsi(&pdf));
    }

    #[test]
    fn pdf_bertanda_tangan_terdeteksi() {
        let sig = pdf_sintetis(
            b"<< /Type /Sig /Filter /Adobe.PPKLite /ByteRange [0 100 200 300] \
               /Contents <00> >>",
            b"",
        );
        assert!(pdf_bertanda_tangan(&sig));

        let field = pdf_sintetis(b"<< /FT /Sig /T (TandaTangan) >>", b"");
        assert!(pdf_bertanda_tangan(&field));
    }

    #[test]
    fn pdf_terenkripsi_terdeteksi() {
        let pdf = pdf_sintetis(
            b"<< /Filter /Standard /V 2 /R 3 /O <00> /U <00> /P -4 >>",
            b"/Encrypt 4 0 R ",
        );
        assert!(pdf_terenkripsi(&pdf));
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
