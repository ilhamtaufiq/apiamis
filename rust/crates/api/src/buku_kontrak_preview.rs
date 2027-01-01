//! Buku kontrak server-side tahap 1: gabung + preview dari berkas yang
//! sudah ada di server, tanpa browser mengunduh semua sumber lalu
//! mengunggah hasil gabungan utuh.
//!
//! Alur: klien mengirim manifest susunan (`kontrak_id` + daftar
//! `berkas_id` urut gabung + halaman terpilih), server membaca file
//! langsung dari storage media, mengonversi non-PDF (ONLYOFFICE untuk
//! dokumen/spreadsheet, tanam gambar untuk jpg/png/webp/gif/bmp),
//! meluruskan halaman scan miring kecil pada PDF sumber (deskew,
//! bawaan aktif, bisa dimatikan lewat field manifest `deskew`),
//! menggabungkan dengan lopdf, mengompres preset `less` yang sama dengan
//! jalur simpan lama, lalu menyimpan hasil sebagai preview sementara
//! bertoken di direktori non-publik. Simpan mempromosikan file preview
//! itu apa adanya, jadi yang di-preview persis yang tersimpan. Jalur
//! `buat-simpan` memakai pipeline yang sama lalu langsung menyimpan
//! hasilnya sebagai berkas, tanpa preview dan tanpa token. Hasil simpan
//! adalah berkas shared kontrak itu (satu baris, `kontrak_id` terisi,
//! `pekerjaan_id` primer anggota) dan menimpa buku kontrak shared lama
//! kontrak yang sama.
//!
//! Hanya admin. Setiap `berkas_id` wajib milik kontrak tujuan atau
//! pekerjaan anggotanya (utama maupun pivot); berkas kontrak lain jadi
//! peringatan dan tidak ikut tergabung. `pekerjaan_id` lama tetap
//! diterima untuk kompatibilitas (lingkup pekerjaan seperti sebelumnya,
//! tanpa shared dan tanpa timpa); bila keduanya dikirim, `kontrak_id`
//! yang dipakai. Token preview terikat user dan kontraknya. Jalur
//! browser lama (edit halaman, manual upload) tetap ada; modul ini tidak
//! mengubah data existing selain timpa shared di atas dan tanpa migrasi.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use lopdf::{dictionary, Document, LoadOptions, Object, ObjectId, Stream};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use shared::ApiError;
use tokio::sync::Semaphore;

use crate::{
    berkas,
    buku_kontrak::{adalah_pdf, kompres_untuk_simpan, JENIS_BUKU_KONTRAK},
    deskew_pdf::deskew_pdf,
    media,
    notifications::require_admin,
    onlyoffice, require_auth, AppState,
};

/// Batas susunan satu preview. Generous untuk buku kontrak nyata, tetapi
/// menahan manifest raksasa yang tidak masuk akal sebelum file dibaca.
const MAKS_ITEM: usize = 100;
const MAKS_TOTAL_BYTES_SUMBER: u64 = 1024 * 1024 * 1024; // 1 GiB
const MAKS_TOTAL_HALAMAN: usize = 5000;

/// Umur token preview. Lewat dari ini file sementara dihapus dan klien
/// harus membuat preview ulang.
const UMUR_PREVIEW: Duration = Duration::from_secs(60 * 60);

/// Antrean pipeline gabung: maksimal satu proses bersamaan supaya gabung
/// buku kontrak besar tidak memakan CPU untuk request lain. Request
/// berikutnya menunggu sampai batas ini, lalu ditolak dengan pesan coba
/// lagi (bukan diantrekan tanpa batas).
const TUNGGU_PIPELINE: Duration = Duration::from_secs(30);

fn semaphore_pipeline() -> &'static Arc<Semaphore> {
    static SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(1)))
}

/// Satu item manifest: berkas server dan halaman yang ikut digabung.
/// `halaman: null` berarti semua halaman; nomor halaman berbasis nol,
/// urutan daftar adalah urutan halaman di hasil gabungan.
#[derive(Debug, Clone, Deserialize)]
pub struct ItemManifest {
    pub berkas_id: i64,
    #[serde(default)]
    pub halaman: Option<Vec<u32>>,
}

#[derive(Debug, Deserialize)]
pub struct PreviewRequest {
    /// Kontrak tujuan (jalur utama berbasis kontrak).
    #[serde(default)]
    pub kontrak_id: Option<i64>,
    /// Pekerjaan tujuan lama, hanya untuk kompatibilitas.
    #[serde(default)]
    pub pekerjaan_id: Option<i64>,
    pub items: Vec<ItemManifest>,
    /// Luruskan halaman scan miring kecil pada PDF sumber sebelum
    /// digabung. Tidak dikirim berarti aktif (frontend lama tetap
    /// mendapat deskew); kirim `false` untuk mematikan.
    #[serde(default)]
    pub deskew: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SimpanPreviewRequest {
    pub token: String,
    /// Nama file hasil. Jenis dokumen tetap dari server; keterangan
    /// kategori belum ada hanya ditampilkan klien dan tidak disimpan,
    /// sama seperti flow lama.
    #[serde(default)]
    pub nama_file: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct BuatSimpanRequest {
    /// Kontrak tujuan (jalur utama berbasis kontrak).
    #[serde(default)]
    pub kontrak_id: Option<i64>,
    /// Pekerjaan tujuan lama, hanya untuk kompatibilitas.
    #[serde(default)]
    pub pekerjaan_id: Option<i64>,
    pub items: Vec<ItemManifest>,
    /// Nama file hasil. Jenis dokumen tetap dari server.
    #[serde(default)]
    pub nama_file: Option<String>,
    /// Luruskan halaman scan miring kecil pada PDF sumber sebelum
    /// digabung. Tidak dikirim berarti aktif.
    #[serde(default)]
    pub deskew: Option<bool>,
}

/// Deskew aktif kecuali manifest eksplisit mengirim `false`.
fn deskew_aktif(deskew: Option<bool>) -> bool {
    deskew.unwrap_or(true)
}

/// Tujuan buku kontrak dari request: kontrak adalah jalur utama;
/// `pekerjaan_id` lama hanya dipakai bila `kontrak_id` tidak dikirim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tujuan {
    Kontrak(i64),
    Pekerjaan(i64),
}

fn tujuan_dari(kontrak_id: Option<i64>, pekerjaan_id: Option<i64>) -> Result<Tujuan, ApiError> {
    match (kontrak_id, pekerjaan_id) {
        (Some(kid), _) => Ok(Tujuan::Kontrak(kid)),
        (None, Some(pid)) => Ok(Tujuan::Pekerjaan(pid)),
        (None, None) => Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Kontrak tujuan wajib diisi.",
        )),
    }
}

/// Tujuan yang sudah divalidasi ke database. Untuk kontrak,
/// `pekerjaan_id` adalah pekerjaan primer anggota (untuk baris shared);
/// untuk jalur lama, `kontrak_id` kosong dan `pekerjaan_id` pekerjaan
/// tujuannya sendiri.
#[derive(Debug, Clone, Copy)]
struct TujuanTerselesaikan {
    kontrak_id: Option<i64>,
    pekerjaan_id: i64,
}

async fn selesaikan_tujuan(
    state: &AppState,
    tujuan: Tujuan,
) -> Result<TujuanTerselesaikan, ApiError> {
    match tujuan {
        Tujuan::Kontrak(kid) => Ok(TujuanTerselesaikan {
            kontrak_id: Some(kid),
            pekerjaan_id: berkas::pekerjaan_primer_kontrak(&state.pool, kid).await?,
        }),
        Tujuan::Pekerjaan(pid) => {
            berkas::ensure_pekerjaan_exists(&state.pool, pid).await?;
            Ok(TujuanTerselesaikan {
                kontrak_id: None,
                pekerjaan_id: pid,
            })
        }
    }
}

/// Peringatan per berkas, dilaporkan ke klien supaya user memutuskan
/// di dialog preview; tidak diam-diam hilang. `ikut_tergabung`
/// membedakan dua arti yang dulu tercampur di `warnings`: `false`
/// berarti berkas tidak ikut tergabung (tidak ditemukan, format tak
/// didukung, tidak bisa dibaca/dikonversi, PDF rusak, halaman di luar
/// rentang), sedangkan `true` berarti berkas tetap tergabung apa
/// adanya dan hanya deskew-nya yang dilewati (bertanda tangan
/// digital, format gambar scan tak terdeteksi, dan sejenisnya).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct PeringatanBerkas {
    pub berkas_id: i64,
    pub nama: String,
    pub alasan: String,
    pub ikut_tergabung: bool,
}

/// Validasi manifest murni (tanpa database): tidak kosong, tidak melebihi
/// batas item, tidak ada `berkas_id` duplikat, daftar halaman tidak
/// kosong dan tidak duplikat. Rentang halaman diperiksa sesudah konversi,
/// saat jumlah halaman sumber diketahui.
fn validasi_manifest(items: &[ItemManifest]) -> Result<(), ApiError> {
    let galat = |pesan: String| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, pesan);
    if items.is_empty() {
        return Err(galat("Susunan berkas kosong.".into()));
    }
    if items.len() > MAKS_ITEM {
        return Err(galat(format!("Susunan melebihi batas {MAKS_ITEM} berkas.")));
    }
    let mut terlihat = HashSet::new();
    for item in items {
        if !terlihat.insert(item.berkas_id) {
            return Err(galat(format!(
                "Berkas {} muncul lebih dari sekali dalam susunan.",
                item.berkas_id
            )));
        }
        if let Some(halaman) = &item.halaman {
            if halaman.is_empty() {
                return Err(galat(format!(
                    "Daftar halaman berkas {} kosong; kosongkan field halaman untuk semua halaman.",
                    item.berkas_id
                )));
            }
            let mut halaman_terlihat = HashSet::new();
            for h in halaman {
                if !halaman_terlihat.insert(*h) {
                    return Err(galat(format!(
                        "Halaman {} berkas {} muncul lebih dari sekali.",
                        h + 1,
                        item.berkas_id
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Ekstensi yang dikonversi lewat ONLYOFFICE, sama dengan jalur browser.
const EKSTENSI_DOKUMEN: &[&str] = &[
    "docx", "doc", "odt", "rtf", "txt", "pptx", "ppt", "odp", "ods", "xlsx", "xls", "csv",
];
/// Ekstensi gambar yang ditanam jadi satu halaman A4.
const EKSTENSI_GAMBAR: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];

fn ekstensi_didukung(ext: &str) -> bool {
    ext == "pdf" || EKSTENSI_DOKUMEN.contains(&ext) || EKSTENSI_GAMBAR.contains(&ext)
}

/// Ekstensi efektif satu berkas: dari `file_name` tersimpan bila didukung,
/// selain itu dari mime media (nama file lama kadang tidak punya ekstensi
/// yang benar, misalnya titik di tengah nama). `None` bila format tidak
/// didukung buku kontrak.
fn ekstensi_efektif(file_name: &str, mime_type: &str) -> Option<String> {
    let dari_nama = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if ekstensi_didukung(&dari_nama) {
        return Some(dari_nama);
    }
    let dari_mime = match mime_type.trim().to_ascii_lowercase().as_str() {
        "application/pdf" => "pdf",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "application/vnd.ms-excel" => "xls",
        "text/csv" => "csv",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => "pptx",
        "application/vnd.ms-powerpoint" => "ppt",
        "application/vnd.oasis.opendocument.text" => "odt",
        "application/vnd.oasis.opendocument.spreadsheet" => "ods",
        "application/vnd.oasis.opendocument.presentation" => "odp",
        "application/rtf" | "text/rtf" => "rtf",
        "text/plain" => "txt",
        _ => return None,
    };
    Some(dari_mime.to_string())
}

/// Path file media di disk. `file_name` berasal dari database, tetapi
/// tetap divalidasi satu komponen nama file supaya nilai aneh di database
/// tidak bisa keluar dari direktori media itu.
fn path_file_media(media: &media::MediaInfo) -> Option<PathBuf> {
    let nama = &media.file_name;
    if nama.is_empty() || nama.contains('/') || nama.contains('\\') || nama == "." || nama == ".." {
        return None;
    }
    Some(media::media_dir(media.id).join(nama))
}

/// Satu gambar jadi PDF satu halaman A4 (landscape bila gambar melebar),
/// diperkecil agar muat dengan margin, sama seperti jalur browser.
/// Gambar di-decode lalu di-encode ulang JPEG kualitas 85 di atas latar
/// putih (alpha diratakan), jadi jpg/png/webp/gif/bmp satu jalur.
fn gambar_ke_pdf(isi: &[u8]) -> Result<Vec<u8>, String> {
    let gambar =
        image::load_from_memory(isi).map_err(|e| format!("gambar tidak bisa dibaca: {e}"))?;
    let (lebar, tinggi) = (gambar.width(), gambar.height());
    if lebar == 0 || tinggi == 0 {
        return Err("gambar kosong".into());
    }
    let rgba = gambar.to_rgba8();
    let mut rgb = image::RgbImage::new(lebar, tinggi);
    for (tujuan, sumber) in rgb.pixels_mut().zip(rgba.pixels()) {
        let alpha = sumber[3] as u32;
        for kanal in 0..3 {
            tujuan[kanal] = ((sumber[kanal] as u32 * alpha + 255 * (255 - alpha)) / 255) as u8;
        }
    }
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
        .encode_image(&rgb)
        .map_err(|e| format!("gambar tidak bisa di-encode: {e}"))?;

    let (halaman_lebar, halaman_tinggi) = if lebar > tinggi {
        (841.89f32, 595.28f32)
    } else {
        (595.28f32, 841.89f32)
    };
    let margin = 24f32;
    let skala = ((halaman_lebar - 2.0 * margin) / lebar as f32)
        .min((halaman_tinggi - 2.0 * margin) / tinggi as f32);
    let gambar_lebar = lebar as f32 * skala;
    let gambar_tinggi = tinggi as f32 * skala;
    let x = (halaman_lebar - gambar_lebar) / 2.0;
    let y = (halaman_tinggi - gambar_tinggi) / 2.0;

    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    let gambar_id = doc.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => lebar as i64,
            "Height" => tinggi as i64,
            "ColorSpace" => "DeviceRGB",
            "BitsPerComponent" => 8,
            "Filter" => "DCTDecode",
        },
        jpeg,
    ));
    let isi_halaman =
        format!("q {gambar_lebar:.2} 0 0 {gambar_tinggi:.2} {x:.2} {y:.2} cm /Im1 Do Q");
    let konten_id = doc.add_object(Stream::new(dictionary! {}, isi_halaman.into_bytes()));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), halaman_lebar.into(), halaman_tinggi.into()],
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Im1" => gambar_id },
        },
        "Contents" => konten_id,
    });
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut hasil = Vec::new();
    doc.save_to(&mut hasil)
        .map_err(|e| format!("PDF gambar tidak bisa dibuat: {e}"))?;
    Ok(hasil)
}

/// Sumber yang sudah jadi PDF dan siap digabung.
struct SumberSiap {
    berkas_id: i64,
    nama: String,
    pdf: Vec<u8>,
    halaman: Option<Vec<u32>>,
    /// Deskew halaman scan berkas ini sebelum digabung. Hanya untuk
    /// PDF sumber yang sudah ada; hasil konversi ONLYOFFICE dan gambar
    /// yang ditanam adalah halaman digital/gambar utuh, tidak dideskew.
    deskew: bool,
}

/// Atribut halaman yang bisa diwarisi dari node Pages induk. Dimaterialkan
/// ke halaman terpilih sebelum node induk sumber dibuang, supaya mediabox,
/// cropbox, resources, dan rotasi tidak hilang saat digabung.
const ATRIBUT_WARISAN: &[&[u8]] = &[b"MediaBox", b"CropBox", b"Resources", b"Rotate"];

fn materialkan_warisan(doc: &mut Document, page_id: ObjectId) {
    let mut warisan: Vec<(&[u8], Object)> = Vec::new();
    let mut induk = doc
        .get_object(page_id)
        .ok()
        .and_then(|o| o.as_dict().ok())
        .and_then(|d| d.get(b"Parent").ok())
        .and_then(|o| o.as_reference().ok());
    let mut langkah = 0;
    while let Some(id) = induk {
        langkah += 1;
        if langkah > 32 {
            break; // rantai Parent melingkar di PDF rusak
        }
        let Some(dict) = doc.get_object(id).ok().and_then(|o| o.as_dict().ok()) else {
            break;
        };
        for kunci in ATRIBUT_WARISAN {
            if let Ok(nilai) = dict.get(kunci) {
                if !warisan.iter().any(|(k, _)| k == kunci) {
                    warisan.push((kunci, nilai.clone()));
                }
            }
        }
        induk = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }
    if warisan.is_empty() {
        return;
    }
    if let Ok(dict) = doc.get_object_mut(page_id).and_then(|o| o.as_dict_mut()) {
        for (kunci, nilai) in warisan {
            if dict.get(kunci).is_err() {
                dict.set(kunci, nilai);
            }
        }
    }
}

/// Gabungkan halaman terpilih semua sumber sesuai urutan manifest.
/// Sumber PDF yang ditandai deskew diluruskan dulu per berkas (halaman
/// terpilihnya saja) sebelum digabung, supaya peringatan deskew bisa
/// per berkas; kegagalan deskew tidak menggagalkan gabungan. Sumber
/// yang gagal dibaca (rusak, terkunci password, halaman di luar
/// rentang) jadi peringatan dan dilewati; galat hanya bila tidak ada satu
/// halaman pun yang berhasil atau total halaman melewati batas.
/// Mengembalikan (bytes, total halaman, peringatan, halaman dideskew).
fn gabungkan_pdf(
    sumber: Vec<SumberSiap>,
) -> Result<(Vec<u8>, usize, Vec<PeringatanBerkas>, usize), String> {
    let mut hasil = Document::with_version("1.7");
    let mut max_id = 1u32;
    let mut halaman_ids: Vec<ObjectId> = Vec::new();
    let mut peringatan = Vec::new();
    let mut halaman_dideskew = 0usize;

    for mut satu in sumber {
        // Indeks peringatan deskew berkas ini, bila ada. Deskew yang
        // dilewati berarti berkas tetap digabung apa adanya, tetapi
        // bila tahap gabung sesudahnya tetap gagal (PDF rusak, halaman
        // di luar rentang), peringatan itu dibetulkan jadi tidak ikut
        // tergabung supaya klien tidak salah membaca.
        let mut indeks_peringatan_deskew: Option<usize> = None;
        if satu.deskew {
            let hasil_deskew = deskew_pdf(&satu.pdf, satu.halaman.as_deref());
            halaman_dideskew += hasil_deskew.halaman_dideskew;
            if let Some(alasan) = hasil_deskew.peringatan {
                indeks_peringatan_deskew = Some(peringatan.len());
                peringatan.push(PeringatanBerkas {
                    berkas_id: satu.berkas_id,
                    nama: satu.nama.clone(),
                    alasan,
                    ikut_tergabung: true,
                });
            }
            satu.pdf = hasil_deskew.pdf;
        }
        // Password kosong membuka PDF yang hanya terkunci izin
        // (owner password); yang terkunci password buka akan gagal di sini.
        let opsi = LoadOptions {
            password: Some(String::new()),
            // Batas decompression bomb per stream saat parsing.
            max_decompressed_size: Some(256 * 1024 * 1024),
            ..Default::default()
        };
        let mut doc = match Document::load_mem_with_options(&satu.pdf, opsi) {
            Ok(doc) => doc,
            Err(e) => {
                if let Some(indeks) = indeks_peringatan_deskew {
                    peringatan[indeks].ikut_tergabung = false;
                }
                peringatan.push(PeringatanBerkas {
                    berkas_id: satu.berkas_id,
                    nama: satu.nama.clone(),
                    alasan: format!("PDF tidak bisa dibaca (rusak atau terkunci): {e}"),
                    ikut_tergabung: false,
                });
                continue;
            }
        };
        let halaman_sumber = doc.get_pages();
        let terpilih: Vec<u32> = match &satu.halaman {
            None => halaman_sumber.keys().copied().collect(),
            Some(daftar) => daftar.iter().map(|h| h + 1).collect(),
        };
        if terpilih.is_empty() || terpilih.iter().any(|h| !halaman_sumber.contains_key(h)) {
            if let Some(indeks) = indeks_peringatan_deskew {
                peringatan[indeks].ikut_tergabung = false;
            }
            peringatan.push(PeringatanBerkas {
                berkas_id: satu.berkas_id,
                nama: satu.nama.clone(),
                alasan: format!(
                    "halaman terpilih di luar rentang (berkas punya {} halaman)",
                    halaman_sumber.len()
                ),
                ikut_tergabung: false,
            });
            continue;
        }
        if halaman_ids.len() + terpilih.len() > MAKS_TOTAL_HALAMAN {
            return Err(format!(
                "Hasil gabungan melebihi batas {MAKS_TOTAL_HALAMAN} halaman."
            ));
        }

        let ids_terpilih: Vec<ObjectId> = terpilih.iter().map(|h| halaman_sumber[h]).collect();
        for id in &ids_terpilih {
            materialkan_warisan(&mut doc, *id);
        }
        doc.renumber_objects_with(max_id);
        max_id = doc.max_id + 1;
        // Object id halaman berubah sesudah renumber; ambil ulang dari
        // peta halaman dokumen yang sudah dinomori ulang.
        let halaman_baru = doc.get_pages();
        for h in &terpilih {
            halaman_ids.push(halaman_baru[h]);
        }
        for (id, objek) in doc.objects {
            // Catalog/Pages/outline sumber dibuang; hasil gabungan punya
            // catalog dan pages sendiri. Object lain (termasuk halaman
            // tidak terpilih) ikut tersalin lalu dibersihkan prune di
            // akhir bila tidak dirujuk halaman terpilih.
            match objek.type_name().unwrap_or(b"") {
                b"Catalog" | b"Pages" | b"Outlines" | b"Outline" => {}
                _ => {
                    hasil.objects.insert(id, objek);
                }
            }
        }
    }

    if halaman_ids.is_empty() {
        return Err("tidak ada halaman yang berhasil digabung".into());
    }
    let total_halaman = halaman_ids.len();
    // Object sumber sudah memakai id sampai max_id-1; tanpa ini
    // new_object_id mulai dari 1 dan menimpa object halaman sumber.
    hasil.max_id = max_id.saturating_sub(1);
    let pages_id = hasil.new_object_id();
    for id in &halaman_ids {
        if let Ok(dict) = hasil.get_object_mut(*id).and_then(|o| o.as_dict_mut()) {
            dict.set("Parent", pages_id);
        }
    }
    hasil.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => halaman_ids.iter().map(|id| Object::Reference(*id)).collect::<Vec<_>>(),
            "Count" => total_halaman as i64,
        }),
    );
    let catalog_id = hasil.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    hasil.trailer.set("Root", catalog_id);
    hasil.prune_objects();
    hasil.renumber_objects();
    hasil.compress();
    let mut bytes = Vec::new();
    hasil
        .save_to(&mut bytes)
        .map_err(|e| format!("hasil gabungan tidak bisa ditulis: {e}"))?;
    Ok((bytes, total_halaman, peringatan, halaman_dideskew))
}

/// Satu preview sementara yang menunggu disimpan. Token terikat user
/// pemilik dan kontrak tujuannya (`kontrak_id` kosong hanya untuk preview
/// jalur lama per pekerjaan); simpan-preview menyimpan shared sesuai
/// kontrak token ini, bukan kontrak dari request simpan.
#[derive(Clone)]
struct EntriPreview {
    user_id: u64,
    kontrak_id: Option<i64>,
    pekerjaan_id: i64,
    path: PathBuf,
    halaman: usize,
    ukuran: u64,
    kedaluwarsa: Instant,
}

fn registry() -> &'static Mutex<HashMap<String, EntriPreview>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, EntriPreview>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Direktori preview sementara: non-publik (bukan storage `/storage`),
/// bisa diarahkan lewat env untuk volume khusus.
fn dir_preview() -> PathBuf {
    std::env::var_os("BUKU_KONTRAK_PREVIEW_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("apiamis-buku-kontrak-preview"))
}

/// Buang entri kedaluwarsa beserta filenya. Dipanggil oportunistik di
/// setiap akses registry, jadi tidak butuh job terjadwal; restart proses
/// juga mengosongkan registry (file yatim di temp dibersihkan sistem).
fn sapu_kedaluwarsa() {
    let sekarang = Instant::now();
    let basi: Vec<PathBuf> = {
        let mut reg = registry().lock().unwrap();
        let token_basi: Vec<String> = reg
            .iter()
            .filter(|(_, e)| e.kedaluwarsa <= sekarang)
            .map(|(t, _)| t.clone())
            .collect();
        token_basi
            .iter()
            .filter_map(|t| reg.remove(t).map(|e| e.path))
            .collect()
    };
    for path in basi {
        let _ = std::fs::remove_file(path);
    }
}

fn token_baru() -> String {
    rand::thread_rng()
        .sample_iter(&rand::distributions::Alphanumeric)
        .take(48)
        .map(char::from)
        .collect()
}

fn daftarkan_preview(entri: EntriPreview) -> String {
    sapu_kedaluwarsa();
    let token = token_baru();
    registry().lock().unwrap().insert(token.clone(), entri);
    token
}

/// Ambil entri milik user ini tanpa menghabiskannya (untuk GET preview).
/// Token tidak dikenal, bukan milik user, atau kedaluwarsa sama-sama 410
/// dengan pesan buat preview ulang, tanpa membocorkan keberadaan token
/// milik user lain.
fn entri_milik(token: &str, user_id: u64) -> Result<EntriPreview, ApiError> {
    sapu_kedaluwarsa();
    let reg = registry().lock().unwrap();
    match reg.get(token) {
        Some(entri) if entri.user_id == user_id => Ok(entri.clone()),
        _ => Err(ApiError::new(
            StatusCode::GONE,
            "Preview sudah kedaluwarsa atau tidak ditemukan. Buat preview lagi.",
        )),
    }
}

/// Klaim entri untuk disimpan: dikeluarkan dari registry supaya token
/// sekali pakai dan simpan ganda tidak membuat dua berkas. Bila simpan
/// gagal, pemanggil mendaftarkannya kembali dengan token yang sama.
fn klaim_preview(token: &str, user_id: u64) -> Result<EntriPreview, ApiError> {
    sapu_kedaluwarsa();
    let mut reg = registry().lock().unwrap();
    match reg.get(token) {
        Some(entri) if entri.user_id == user_id => Ok(reg.remove(token).unwrap()),
        _ => Err(ApiError::new(
            StatusCode::GONE,
            "Preview sudah kedaluwarsa atau tidak ditemukan. Buat preview lagi.",
        )),
    }
}

fn kembalikan_preview(token: &str, entri: EntriPreview) {
    if entri.kedaluwarsa > Instant::now() {
        registry().lock().unwrap().insert(token.to_string(), entri);
    } else {
        let _ = std::fs::remove_file(&entri.path);
    }
}

/// Hasil pipeline gabung: PDF final yang sudah terkompres, siap dijadikan
/// preview bertoken atau langsung disimpan sebagai berkas.
struct HasilGabungan {
    bytes: Vec<u8>,
    halaman: usize,
    ukuran: u64,
    warnings: Vec<PeringatanBerkas>,
    halaman_dideskew: usize,
}

/// Pipeline bersama preview dan buat-simpan: validasi manifest dan lingkup
/// berkas, baca file dari storage, konversi non-PDF, gabung lopdf, kompres
/// preset `less`. Pada jalur kontrak setiap berkas wajib milik kontrak itu
/// atau pekerjaan anggotanya; berkas kontrak lain jadi `warnings`
/// dengan `ikut_tergabung: false`, sedangkan deskew yang dilewati jadi
/// `warnings` dengan `ikut_tergabung: true` (berkas tetap tergabung
/// apa adanya). Hanya gagal bila tidak ada satu pun berkas yang
/// berhasil digabung atau batas pipeline dilanggar.
async fn gabung_dari_manifest(
    state: &AppState,
    tujuan: &TujuanTerselesaikan,
    items: &[ItemManifest],
    deskew: bool,
) -> Result<HasilGabungan, ApiError> {
    validasi_manifest(items)?;

    // Selesaikan berkas + media dalam lingkup tujuan. Yang tidak
    // ditemukan jadi peringatan, bukan bocoran keberadaan berkas
    // kontrak/pekerjaan lain.
    let mut peringatan: Vec<PeringatanBerkas> = Vec::new();
    let mut antrean: Vec<(ItemManifest, String, media::MediaInfo)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for item in items {
        let ditemukan = match tujuan.kontrak_id {
            Some(kid) => {
                berkas::berkas_dalam_lingkup_kontrak(&state.pool, kid, item.berkas_id).await?
            }
            None => {
                berkas::berkas_dalam_lingkup_pekerjaan(
                    &state.pool,
                    tujuan.pekerjaan_id,
                    item.berkas_id,
                )
                .await?
            }
        };
        match ditemukan {
            Some((row, media_info)) => {
                total_bytes = total_bytes.saturating_add(media_info.size);
                let nama = if media_info.name.trim().is_empty() {
                    media_info.file_name.clone()
                } else {
                    media_info.name.clone()
                };
                let _ = row;
                antrean.push((item.clone(), nama, media_info));
            }
            None => peringatan.push(PeringatanBerkas {
                berkas_id: item.berkas_id,
                nama: format!("berkas {}", item.berkas_id),
                alasan: if tujuan.kontrak_id.is_some() {
                    "tidak ditemukan di berkas kontrak ini".into()
                } else {
                    "tidak ditemukan di berkas pekerjaan ini".into()
                },
                ikut_tergabung: false,
            }),
        }
    }
    if total_bytes > MAKS_TOTAL_BYTES_SUMBER {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "Total ukuran berkas sumber melebihi batas {} MB.",
                MAKS_TOTAL_BYTES_SUMBER / (1024 * 1024)
            ),
        ));
    }
    if antrean.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Tidak ada berkas yang bisa digabung. Periksa susunannya.",
        ));
    }

    let _permit = tokio::time::timeout(
        TUNGGU_PIPELINE,
        semaphore_pipeline().clone().acquire_owned(),
    )
    .await
    .map_err(|_| {
        ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Server sedang menggabungkan buku kontrak lain. Coba lagi sebentar lagi.",
        )
    })?
    .map_err(|_| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "pipeline gabung tertutup",
        )
    })?;

    // Baca + konversi per berkas. Dokumen/spreadsheet lewat ONLYOFFICE
    // internal (tanpa fallback gambar ulang browser: gagal konversi jadi
    // peringatan per berkas), gambar ditanam server, PDF apa adanya.
    let mut siap: Vec<SumberSiap> = Vec::new();
    for (item, nama, media_info) in antrean {
        let gagal = |alasan: String| PeringatanBerkas {
            berkas_id: item.berkas_id,
            nama: nama.clone(),
            alasan,
            ikut_tergabung: false,
        };
        let Some(ext) = ekstensi_efektif(&media_info.file_name, &media_info.mime_type) else {
            peringatan.push(gagal("format berkas belum didukung buku kontrak".into()));
            continue;
        };
        let Some(path) = path_file_media(&media_info) else {
            peringatan.push(gagal("path berkas di server tidak valid".into()));
            continue;
        };
        let isi = match tokio::fs::read(&path).await {
            Ok(isi) => isi,
            Err(e) => {
                peringatan.push(gagal(format!("berkas tidak bisa dibaca di server: {e}")));
                continue;
            }
        };
        let mut deskew_berkas = false;
        let pdf = if ext == "pdf" {
            if adalah_pdf(&isi) {
                deskew_berkas = deskew;
                Some(isi)
            } else {
                peringatan.push(gagal("isi berkas bukan PDF".into()));
                None
            }
        } else if EKSTENSI_GAMBAR.contains(&ext.as_str()) {
            match tokio::task::spawn_blocking(move || gambar_ke_pdf(&isi)).await {
                Ok(Ok(pdf)) => Some(pdf),
                Ok(Err(alasan)) => {
                    peringatan.push(gagal(alasan));
                    None
                }
                Err(e) => {
                    peringatan.push(gagal(format!("konversi gambar berhenti: {e}")));
                    None
                }
            }
        } else {
            match onlyoffice::convert_upload_to_pdf(
                &state.app_url,
                &isi,
                &ext,
                &media_info.file_name,
            )
            .await
            {
                Some(pdf) => Some(pdf),
                None => {
                    peringatan.push(gagal(format!(
                        "berkas .{ext} tidak bisa dikonversi ke PDF (ONLYOFFICE tidak aktif atau format ditolak)"
                    )));
                    None
                }
            }
        };
        if let Some(pdf) = pdf {
            siap.push(SumberSiap {
                berkas_id: item.berkas_id,
                nama,
                pdf,
                halaman: item.halaman.clone(),
                deskew: deskew_berkas,
            });
        }
    }
    if siap.is_empty() {
        let alasan: Vec<String> = peringatan
            .iter()
            .map(|p| format!("{}: {}", p.nama, p.alasan))
            .collect();
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "Tidak ada berkas yang berhasil digabung. {}",
                alasan.join("; ")
            ),
        ));
    }

    let (gabungan, total_halaman, peringatan_gabung, halaman_dideskew) =
        tokio::task::spawn_blocking(move || gabungkan_pdf(siap))
            .await
            .map_err(|e| {
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("proses gabung berhenti: {e}"),
                )
            })?
            .map_err(|alasan| {
                let mut semua: Vec<String> = peringatan
                    .iter()
                    .map(|p| format!("{}: {}", p.nama, p.alasan))
                    .collect();
                semua.push(alasan);
                ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("Buku kontrak tidak bisa digabung. {}", semua.join("; ")),
                )
            })?;
    peringatan.extend(peringatan_gabung);

    // Kompres di akhir pipeline: yang di-preview persis yang tersimpan,
    // dan jalur buat-simpan menyimpan bytes yang sama.
    let hasil = kompres_untuk_simpan(gabungan).await;
    let ukuran = hasil.len() as u64;
    Ok(HasilGabungan {
        bytes: hasil,
        halaman: total_halaman,
        ukuran,
        warnings: peringatan,
        halaman_dideskew,
    })
}

/// Simpan hasil gabungan sesuai tujuan: jalur kontrak menyimpan shared
/// sekali (jenis `Buku Kontrak` dari server, `kontrak_id` terisi,
/// `pekerjaan_id` primer) dan menimpa shared lama kontrak yang sama;
/// jalur lama per pekerjaan seperti sebelumnya, tanpa timpa.
async fn simpan_hasil(
    state: &AppState,
    headers: &HeaderMap,
    user_id: u64,
    tujuan: &TujuanTerselesaikan,
    upload: &media::Upload,
) -> Result<serde_json::Value, ApiError> {
    match tujuan.kontrak_id {
        Some(kid) => {
            berkas::simpan_berkas_shared_kontrak(
                state,
                headers,
                user_id,
                tujuan.pekerjaan_id,
                kid,
                JENIS_BUKU_KONTRAK,
                upload,
                &[],
            )
            .await
        }
        None => {
            berkas::simpan_berkas_baru(
                state,
                headers,
                user_id,
                tujuan.pekerjaan_id,
                None,
                JENIS_BUKU_KONTRAK,
                upload,
            )
            .await
        }
    }
}

/// `POST /api/buku-kontrak/preview` (JSON manifest): gabungkan berkas
/// server sesuai susunan dan buat preview sementara bertoken. Hanya admin.
pub async fn preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<PreviewRequest>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let tujuan = selesaikan_tujuan(&state, tujuan_dari(req.kontrak_id, req.pekerjaan_id)?).await?;
    let hasil = gabung_dari_manifest(&state, &tujuan, &req.items, deskew_aktif(req.deskew)).await?;

    let dir = dir_preview();
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("direktori preview tidak bisa dibuat: {e}"),
        )
    })?;
    let token_sementara = token_baru();
    let path = dir.join(format!("{token_sementara}.pdf"));
    tokio::fs::write(&path, &hasil.bytes).await.map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("preview tidak bisa ditulis: {e}"),
        )
    })?;
    let kedaluwarsa_unix = chrono::Utc::now().timestamp() + UMUR_PREVIEW.as_secs() as i64;
    let token = daftarkan_preview(EntriPreview {
        user_id: user.user_id,
        kontrak_id: tujuan.kontrak_id,
        pekerjaan_id: tujuan.pekerjaan_id,
        path,
        halaman: hasil.halaman,
        ukuran: hasil.ukuran,
        kedaluwarsa: Instant::now() + UMUR_PREVIEW,
    });

    Ok(Json(json!({
        "data": {
            "token": token,
            "kontrak_id": tujuan.kontrak_id,
            "pekerjaan_id": tujuan.pekerjaan_id,
            "halaman": hasil.halaman,
            "ukuran": hasil.ukuran,
            "warnings": hasil.warnings,
            "halaman_dideskew": hasil.halaman_dideskew,
            "kedaluwarsa_unix": kedaluwarsa_unix,
        }
    }))
    .into_response())
}

/// `POST /api/buku-kontrak/buat-simpan` (JSON manifest + `nama_file`):
/// gabungkan berkas server sesuai susunan lalu langsung simpan hasilnya
/// sebagai berkas shared kontrak jenis `Buku Kontrak` (menimpa shared
/// lama kontrak yang sama), tanpa preview dan tanpa token. Hanya admin.
/// Respons membawa berkas tersimpan beserta jumlah halaman, ukuran, dan
/// `warnings` per berkas; field `ikut_tergabung` pada tiap peringatan
/// membedakan berkas yang tidak ikut tergabung (`false`) dari berkas
/// yang tetap tergabung apa adanya karena deskew dilewati (`true`).
pub async fn buat_simpan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<BuatSimpanRequest>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let tujuan = selesaikan_tujuan(&state, tujuan_dari(req.kontrak_id, req.pekerjaan_id)?).await?;
    let hasil = gabung_dari_manifest(&state, &tujuan, &req.items, deskew_aktif(req.deskew)).await?;

    let nama_file = req
        .nama_file
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or("Buku Kontrak.pdf")
        .to_string();
    let upload = media::Upload {
        original_name: nama_file,
        bytes: hasil.bytes,
    };
    let data = simpan_hasil(&state, &headers, user.user_id, &tujuan, &upload).await?;
    tracing::info!(
        kontrak_id = tujuan.kontrak_id,
        pekerjaan_id = tujuan.pekerjaan_id,
        halaman = hasil.halaman,
        ukuran = hasil.ukuran,
        peringatan = hasil.warnings.len(),
        halaman_dideskew = hasil.halaman_dideskew,
        "buku kontrak server-side dibuat dan langsung disimpan"
    );
    Ok(Json(json!({
        "data": data,
        "halaman": hasil.halaman,
        "ukuran": hasil.ukuran,
        "warnings": hasil.warnings,
        "halaman_dideskew": hasil.halaman_dideskew,
    }))
    .into_response())
}

/// `GET /api/buku-kontrak/preview/{token}`: bytes PDF preview untuk
/// ditampilkan klien sebagai blob. Hanya admin pemilik token.
pub async fn ambil_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let entri = entri_milik(&token, user.user_id)?;
    let isi = tokio::fs::read(&entri.path).await.map_err(|_| {
        ApiError::new(
            StatusCode::GONE,
            "Preview sudah kedaluwarsa atau tidak ditemukan. Buat preview lagi.",
        )
    })?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        isi,
    )
        .into_response())
}

/// `POST /api/buku-kontrak/simpan-preview` (JSON token): promosikan file
/// preview jadi berkas shared kontrak token itu jenis `Buku Kontrak`
/// (menimpa shared lama kontrak yang sama), tanpa gabung ulang dan tanpa
/// upload ulang. Token sekali pakai dan terikat user+kontrak; bila simpan
/// gagal token dikembalikan selama belum kedaluwarsa supaya bisa dicoba
/// lagi, dan shared lama tetap utuh.
pub async fn simpan_preview(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<SimpanPreviewRequest>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let entri = klaim_preview(&req.token, user.user_id)?;

    let hasil = async {
        let isi = tokio::fs::read(&entri.path).await.map_err(|_| {
            ApiError::new(
                StatusCode::GONE,
                "Preview sudah kedaluwarsa atau tidak ditemukan. Buat preview lagi.",
            )
        })?;
        if !adalah_pdf(&isi) {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Hasil buku kontrak harus berupa file PDF.",
            ));
        }
        // Tujuan dari token, divalidasi ulang: kontrak harus masih ada
        // dan beranggota, pekerjaan primer ditentukan segar.
        let tujuan = selesaikan_tujuan(
            &state,
            tujuan_dari(entri.kontrak_id, Some(entri.pekerjaan_id))?,
        )
        .await?;
        let nama_file = req
            .nama_file
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or("Buku Kontrak.pdf")
            .to_string();
        let upload = media::Upload {
            original_name: nama_file,
            bytes: isi,
        };
        simpan_hasil(&state, &headers, user.user_id, &tujuan, &upload).await
    }
    .await;

    match hasil {
        Ok(data) => {
            tracing::info!(
                kontrak_id = entri.kontrak_id,
                pekerjaan_id = entri.pekerjaan_id,
                halaman = entri.halaman,
                ukuran = entri.ukuran,
                "preview buku kontrak server-side disimpan"
            );
            let _ = tokio::fs::remove_file(&entri.path).await;
            Ok(Json(json!({ "data": data })).into_response())
        }
        Err(e) => {
            kembalikan_preview(&req.token, entri);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PDF contoh: tiap halaman lebar MediaBox-nya beda (100, 200, ...)
    /// supaya urutan hasil gabungan bisa dibuktikan dari lebar halaman.
    /// Rotasi ditaruh di node Pages (warisan), bukan di halaman.
    fn pdf_contoh(jumlah_halaman: usize, rotasi_warisan: Option<i64>) -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let mut kids = Vec::new();
        for i in 0..jumlah_halaman {
            let lebar = 100 * (i + 1) as i64;
            let page_id = doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "MediaBox" => vec![0.into(), 0.into(), lebar.into(), 842.into()],
            });
            kids.push(page_id.into());
        }
        let mut pages = dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => jumlah_halaman as i64,
        };
        if let Some(rotasi) = rotasi_warisan {
            pages.set("Rotate", rotasi);
        }
        doc.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn lebar_halaman(pdf: &[u8]) -> Vec<i64> {
        let doc = Document::load_mem(pdf).unwrap();
        doc.get_pages()
            .values()
            .map(|id| {
                let dict = doc.get_object(*id).unwrap().as_dict().unwrap();
                match &dict.get(b"MediaBox").unwrap().as_array().unwrap()[2] {
                    Object::Integer(n) => *n,
                    Object::Real(n) => n.round() as i64,
                    lain => panic!("MediaBox lebar bukan angka: {lain:?}"),
                }
            })
            .collect()
    }

    fn sumber(id: i64, pdf: Vec<u8>, halaman: Option<Vec<u32>>) -> SumberSiap {
        SumberSiap {
            berkas_id: id,
            nama: format!("berkas-{id}.pdf"),
            pdf,
            halaman,
            deskew: false,
        }
    }

    #[test]
    fn gabung_urutan_dan_subset_halaman() {
        let (hasil, total, peringatan, dideskew) = gabungkan_pdf(vec![
            sumber(1, pdf_contoh(3, None), Some(vec![2, 0])),
            sumber(2, pdf_contoh(2, None), None),
        ])
        .unwrap();
        assert_eq!(total, 4);
        assert_eq!(dideskew, 0);
        assert!(peringatan.is_empty(), "{peringatan:?}");
        // Sumber 1 halaman 3 lalu 1 (lebar 300, 100), sumber 2 semua (100, 200).
        assert_eq!(lebar_halaman(&hasil), vec![300, 100, 100, 200]);
        assert!(adalah_pdf(&hasil));
    }

    #[test]
    fn gabung_rotasi_warisan_tetap() {
        let (hasil, total, _, _) =
            gabungkan_pdf(vec![sumber(1, pdf_contoh(2, Some(90)), None)]).unwrap();
        assert_eq!(total, 2);
        let doc = Document::load_mem(&hasil).unwrap();
        for id in doc.get_pages().values() {
            let dict = doc.get_object(*id).unwrap().as_dict().unwrap();
            assert_eq!(dict.get(b"Rotate").unwrap().as_i64().unwrap(), 90);
        }
    }

    #[test]
    fn gabung_pdf_rusak_jadi_peringatan_bukan_gagal_total() {
        let (hasil, total, peringatan, dideskew) = gabungkan_pdf(vec![
            sumber(1, b"%PDF-1.7 ini bukan pdf beneran".to_vec(), None),
            sumber(2, pdf_contoh(1, None), None),
        ])
        .unwrap();
        assert_eq!(total, 1);
        assert_eq!(dideskew, 0);
        assert_eq!(peringatan.len(), 1);
        assert_eq!(peringatan[0].berkas_id, 1);
        assert!(!peringatan[0].ikut_tergabung);
        assert_eq!(lebar_halaman(&hasil), vec![100]);
    }

    #[test]
    fn gabung_semua_rusak_gagal() {
        let hasil = gabungkan_pdf(vec![sumber(1, b"bukan pdf".to_vec(), None)]);
        assert!(hasil.is_err());
    }

    #[test]
    fn gabung_halaman_di_luar_rentang_jadi_peringatan() {
        let (_, total, peringatan, _) = gabungkan_pdf(vec![
            sumber(1, pdf_contoh(2, None), Some(vec![5])),
            sumber(2, pdf_contoh(1, None), None),
        ])
        .unwrap();
        assert_eq!(total, 1);
        assert_eq!(peringatan.len(), 1);
        assert!(peringatan[0].alasan.contains("di luar rentang"));
        assert!(!peringatan[0].ikut_tergabung);
    }

    #[test]
    fn gabung_deskew_scan_miring_dihitung_dan_bisa_dimatikan() {
        let (scan_miring, jpeg) = crate::deskew_pdf::pdf_scan_contoh(2.0);
        let mut aktif = sumber(1, scan_miring.clone(), None);
        aktif.deskew = true;
        let (hasil, total, peringatan, dideskew) =
            gabungkan_pdf(vec![aktif, sumber(2, pdf_contoh(1, None), None)]).unwrap();
        assert_eq!(total, 2);
        assert_eq!(dideskew, 1);
        assert!(peringatan.is_empty(), "{peringatan:?}");
        assert!(adalah_pdf(&hasil));
        // Byte gambar scan asli tetap utuh di hasil gabungan.
        assert!(hasil
            .windows(jpeg.len())
            .any(|jendela| jendela == jpeg.as_slice()));

        // Deskew mati: halaman scan digabung apa adanya.
        let (_, total, peringatan, dideskew) =
            gabungkan_pdf(vec![sumber(1, scan_miring, None)]).unwrap();
        assert_eq!(total, 1);
        assert_eq!(dideskew, 0);
        assert!(peringatan.is_empty(), "{peringatan:?}");
    }

    #[test]
    fn gabung_deskew_dilewati_bertanda_tangan_tetap_tergabung() {
        // Berkas bertanda tangan digital: deskew dilewati, tetapi
        // halamannya tetap masuk hasil gabungan dan peringatannya
        // ditandai ikut_tergabung supaya klien tidak melabelinya
        // "tidak tersimpan".
        let (scan_miring, _) = crate::deskew_pdf::pdf_scan_contoh(2.0);
        let mut doc = Document::load_mem(&scan_miring).unwrap();
        doc.add_object(dictionary! {
            "Type" => "Sig",
            "Filter" => "Adobe.PPKLite",
            "ByteRange" => vec![0.into(), 100.into(), 200.into(), 300.into()],
        });
        let mut bertanda = Vec::new();
        doc.save_to(&mut bertanda).unwrap();

        let mut sumber_bertanda = sumber(1, bertanda, None);
        sumber_bertanda.deskew = true;
        let (hasil, total, peringatan, dideskew) =
            gabungkan_pdf(vec![sumber_bertanda, sumber(2, pdf_contoh(1, None), None)]).unwrap();
        // Halaman berkas bertanda tangan tetap masuk: total 2 halaman.
        assert_eq!(total, 2);
        assert_eq!(dideskew, 0);
        assert_eq!(peringatan.len(), 1, "{peringatan:?}");
        assert_eq!(peringatan[0].berkas_id, 1);
        assert!(peringatan[0].alasan.contains("bertanda tangan digital"));
        assert!(peringatan[0].ikut_tergabung);
        assert!(adalah_pdf(&hasil));
    }

    #[test]
    fn gabung_deskew_dilewati_lalu_gagal_gabung_jadi_tidak_tergabung() {
        // Deskew dilewati (bertanda tangan) tetapi halaman terpilih di
        // luar rentang: berkas akhirnya tidak ikut tergabung, jadi
        // kedua peringatannya harus ikut_tergabung false.
        let (scan_miring, _) = crate::deskew_pdf::pdf_scan_contoh(2.0);
        let mut doc = Document::load_mem(&scan_miring).unwrap();
        doc.add_object(dictionary! {
            "Type" => "Sig",
            "Filter" => "Adobe.PPKLite",
            "ByteRange" => vec![0.into(), 100.into(), 200.into(), 300.into()],
        });
        let mut bertanda = Vec::new();
        doc.save_to(&mut bertanda).unwrap();

        let mut sumber_bertanda = sumber(1, bertanda, Some(vec![5]));
        sumber_bertanda.deskew = true;
        let (_, total, peringatan, _) =
            gabungkan_pdf(vec![sumber_bertanda, sumber(2, pdf_contoh(1, None), None)]).unwrap();
        assert_eq!(total, 1);
        assert_eq!(peringatan.len(), 2, "{peringatan:?}");
        assert!(peringatan.iter().all(|p| !p.ikut_tergabung));
    }

    #[test]
    fn gambar_jpg_png_gif_bmp_jadi_pdf_satu_halaman() {
        let gambar = image::RgbImage::from_pixel(40, 20, image::Rgb([200, 30, 30]));
        let mut jpg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 90)
            .encode_image(&gambar)
            .unwrap();
        use image::ImageEncoder;
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(gambar.as_raw(), 40, 20, image::ExtendedColorType::Rgb8)
            .unwrap();
        let mut gif = Vec::new();
        image::codecs::gif::GifEncoder::new(&mut gif)
            .write_image(gambar.as_raw(), 40, 20, image::ExtendedColorType::Rgb8)
            .unwrap();
        let mut bmp = Vec::new();
        image::codecs::bmp::BmpEncoder::new(&mut bmp)
            .write_image(gambar.as_raw(), 40, 20, image::ExtendedColorType::Rgb8)
            .unwrap();
        for isi in [jpg, png, gif, bmp] {
            let pdf = gambar_ke_pdf(&isi).unwrap();
            assert!(adalah_pdf(&pdf));
            let doc = Document::load_mem(&pdf).unwrap();
            assert_eq!(doc.get_pages().len(), 1);
            // Gambar melebar (40x20) jadi halaman landscape.
            assert_eq!(lebar_halaman(&pdf), vec![842]);
        }
        assert!(gambar_ke_pdf(b"bukan gambar").is_err());
    }

    /// Kontrak request buat-simpan yang dipakai frontend: `kontrak_id`
    /// plus manifest sama dengan preview dan `nama_file`; `halaman: null`
    /// berarti semua halaman. Bentuk `warnings` respons juga dikunci di
    /// sini.
    #[test]
    fn kontrak_request_buat_simpan() {
        let req: BuatSimpanRequest = serde_json::from_value(json!({
            "kontrak_id": 42,
            "items": [
                { "berkas_id": 7, "halaman": null },
                { "berkas_id": 8, "halaman": [0, 2] },
            ],
            "nama_file": "Buku Kontrak.pdf",
        }))
        .unwrap();
        assert_eq!(req.kontrak_id, Some(42));
        assert_eq!(req.pekerjaan_id, None);
        assert_eq!(req.items.len(), 2);
        assert_eq!(req.items[0].halaman, None);
        assert_eq!(req.items[1].halaman, Some(vec![0, 2]));
        assert_eq!(req.nama_file.as_deref(), Some("Buku Kontrak.pdf"));
        assert!(validasi_manifest(&req.items).is_ok());
        // Field deskew tidak dikirim (frontend lama): bawaan aktif.
        assert_eq!(req.deskew, None);
        assert!(deskew_aktif(req.deskew));
        assert!(deskew_aktif(Some(true)));
        assert!(!deskew_aktif(Some(false)));
        let req_mati: BuatSimpanRequest = serde_json::from_value(json!({
            "kontrak_id": 42,
            "items": [{ "berkas_id": 7, "halaman": null }],
            "deskew": false,
        }))
        .unwrap();
        assert!(!deskew_aktif(req_mati.deskew));
        let preview_mati: PreviewRequest = serde_json::from_value(json!({
            "kontrak_id": 42,
            "items": [{ "berkas_id": 7, "halaman": null }],
            "deskew": false,
        }))
        .unwrap();
        assert!(!deskew_aktif(preview_mati.deskew));

        let warnings = serde_json::to_value(vec![
            PeringatanBerkas {
                berkas_id: 7,
                nama: "spk.pdf".into(),
                alasan: "isi berkas bukan PDF".into(),
                ikut_tergabung: false,
            },
            PeringatanBerkas {
                berkas_id: 8,
                nama: "nib.pdf".into(),
                alasan: "bertanda tangan digital; deskew dilewati agar tanda tangan tetap valid, berkas tetap digabung apa adanya".into(),
                ikut_tergabung: true,
            },
        ])
        .unwrap();
        assert_eq!(
            warnings,
            json!([
                { "berkas_id": 7, "nama": "spk.pdf", "alasan": "isi berkas bukan PDF", "ikut_tergabung": false },
                { "berkas_id": 8, "nama": "nib.pdf", "alasan": "bertanda tangan digital; deskew dilewati agar tanda tangan tetap valid, berkas tetap digabung apa adanya", "ikut_tergabung": true },
            ])
        );
    }

    #[test]
    fn tujuan_kontrak_jalur_utama_pekerjaan_lama_kompatibel() {
        assert_eq!(tujuan_dari(Some(9), None).unwrap(), Tujuan::Kontrak(9));
        // Keduanya dikirim: kontrak yang dipakai.
        assert_eq!(tujuan_dari(Some(9), Some(42)).unwrap(), Tujuan::Kontrak(9));
        // Jalur lama per pekerjaan tetap diterima.
        assert_eq!(tujuan_dari(None, Some(42)).unwrap(), Tujuan::Pekerjaan(42));
        assert!(tujuan_dari(None, None).is_err());

        // Request preview lama (hanya pekerjaan_id) tetap terparse, dan
        // request baru (hanya kontrak_id) juga.
        let lama: PreviewRequest = serde_json::from_value(json!({
            "pekerjaan_id": 42,
            "items": [{ "berkas_id": 7, "halaman": null }],
        }))
        .unwrap();
        assert_eq!(lama.kontrak_id, None);
        assert_eq!(lama.pekerjaan_id, Some(42));
        let baru: PreviewRequest = serde_json::from_value(json!({
            "kontrak_id": 9,
            "items": [{ "berkas_id": 7, "halaman": null }],
        }))
        .unwrap();
        assert_eq!(baru.kontrak_id, Some(9));
        assert_eq!(baru.pekerjaan_id, None);
    }

    #[test]
    fn manifest_validasi() {
        let item = |id: i64, halaman: Option<Vec<u32>>| ItemManifest {
            berkas_id: id,
            halaman,
        };
        assert!(validasi_manifest(&[]).is_err());
        assert!(validasi_manifest(&[item(1, None), item(2, Some(vec![0, 2]))]).is_ok());
        assert!(validasi_manifest(&[item(1, None), item(1, None)]).is_err());
        assert!(validasi_manifest(&[item(1, Some(vec![]))]).is_err());
        assert!(validasi_manifest(&[item(1, Some(vec![1, 1]))]).is_err());
        let banyak: Vec<_> = (0..=MAKS_ITEM as i64).map(|i| item(i, None)).collect();
        assert!(validasi_manifest(&banyak).is_err());
    }

    #[test]
    fn ekstensi_dari_nama_lalu_mime() {
        assert_eq!(
            ekstensi_efektif("SPK.pdf", "application/pdf").as_deref(),
            Some("pdf")
        );
        assert_eq!(
            ekstensi_efektif("SUKET DESA KEC. X", "application/pdf").as_deref(),
            Some("pdf")
        );
        assert_eq!(
            ekstensi_efektif("nego", "application/vnd.ms-excel").as_deref(),
            Some("xls")
        );
        assert_eq!(ekstensi_efektif("arsip.zip", "application/zip"), None);
    }

    #[test]
    fn path_media_anti_traversal() {
        let media = |file_name: &str| media::MediaInfo {
            id: 9,
            file_name: file_name.into(),
            name: "x".into(),
            mime_type: "application/pdf".into(),
            size: 1,
        };
        assert!(path_file_media(&media("berkas.pdf")).is_some());
        assert!(path_file_media(&media("../rahasia.pdf")).is_none());
        assert!(path_file_media(&media("sub/berkas.pdf")).is_none());
        assert!(path_file_media(&media("..")).is_none());
        assert!(path_file_media(&media("")).is_none());
    }

    fn entri_contoh(user_id: u64, umur: Duration) -> (EntriPreview, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "buku-kontrak-preview-test-{}-{}.pdf",
            std::process::id(),
            token_baru()
        ));
        std::fs::write(&path, b"%PDF-1.7 contoh").unwrap();
        (
            EntriPreview {
                user_id,
                kontrak_id: Some(9),
                pekerjaan_id: 42,
                path: path.clone(),
                halaman: 3,
                ukuran: 14,
                kedaluwarsa: Instant::now() + umur,
            },
            path,
        )
    }

    #[test]
    fn token_pemilik_sekali_pakai_dan_kedaluwarsa() {
        let (entri, path) = entri_contoh(7, UMUR_PREVIEW);
        let token = daftarkan_preview(entri);
        // Bukan pemilik: sama seperti tidak ditemukan.
        assert!(entri_milik(&token, 8).is_err());
        assert!(klaim_preview(&token, 8).is_err());
        // Pemilik bisa membaca tanpa menghabiskan token.
        assert_eq!(entri_milik(&token, 7).unwrap().halaman, 3);
        // Klaim sekali pakai, dan token terikat kontraknya: simpan-preview
        // menyimpan shared kontrak 9 dari token, bukan dari request.
        let diklaim = klaim_preview(&token, 7).unwrap();
        assert_eq!(diklaim.kontrak_id, Some(9));
        assert_eq!(diklaim.pekerjaan_id, 42);
        assert!(klaim_preview(&token, 7).is_err());
        // Dikembalikan (simpan gagal) bisa diklaim lagi.
        kembalikan_preview(&token, diklaim);
        assert!(klaim_preview(&token, 7).is_ok());
        let _ = std::fs::remove_file(&path);

        // Kedaluwarsa: disapu beserta filenya.
        let (entri_basi, path_basi) = entri_contoh(7, Duration::ZERO);
        let token_basi = daftarkan_preview(entri_basi);
        assert!(entri_milik(&token_basi, 7).is_err());
        assert!(!path_basi.exists());
    }
}
