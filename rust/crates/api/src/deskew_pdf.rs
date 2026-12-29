//! Deskew halaman scan pada pipeline buku kontrak: halaman yang
//! didominasi satu gambar besar (scan) dan miring kecil (maksimal ±5°)
//! diluruskan sebelum digabung dan dikompres.
//!
//! Tanpa rasterisasi ulang: sudut kemiringan dideteksi dari gambar
//! terbesar halaman yang diperkecil (grayscale, binarisasi Otsu, profil
//! proyeksi horizontal), lalu seluruh content stream halaman dibungkus
//! matriks rotasi (`q ... cm ... Q`, rotasi terhadap titik tengah
//! halaman terlihat, skala 0,99 agar sudut tidak terpotong mediabox).
//! Byte gambar asli tidak berubah. Hanya kemiringan kecil, bukan
//! auto-rotate 90°.
//!
//! Konservatif: halaman teks digital, halaman dengan `/Rotate` bukan
//! nol, geometri gambar ambigu (mirroring, anisotropi besar, gambar
//! tidak mendominasi halaman), dan deteksi tanpa keyakinan jelas
//! dilewati apa adanya. Berkas bertanda tangan digital dilewati
//! seluruhnya (deteksi existing di `kompres_pdf`) agar tanda tangan
//! tetap valid. Gambar scan bi-level JBIG2Decode/CCITTFaxDecode
//! di-decode untuk deteksi saja memakai hayro-jbig2/hayro-ccitt
//! (pure-Rust); gambar yang tetap tidak bisa di-decode (JPEG2000 dan
//! sejenisnya, atau stream rusak) dilewati dengan peringatan per
//! berkas.
//! Berkas sumber di storage tidak pernah diubah; yang berubah hanya
//! salinan yang masuk hasil buku kontrak. Kegagalan deskew tidak
//! menggagalkan generate.

use lopdf::{content::Content, dictionary, Document, LoadOptions, Object, ObjectId, Stream};

use crate::kompres_pdf::pdf_bertanda_tangan;

/// Kemiringan di bawah ambang ini dianggap lurus dan tidak diputar.
const AMBANG_SUDUT_DERAJAT: f64 = 0.3;
/// Kisaran deteksi kemiringan kecil; di luar ini bukan deskew.
const MAKS_SUDUT_DERAJAT: f64 = 5.0;
/// Skala saat memutar agar sudut halaman tidak terpotong mediabox.
const SKALA_PUTAR: f64 = 0.99;
/// Cakupan gambar terbesar terhadap luas halaman terlihat minimum agar
/// halaman dianggap halaman scan.
const CAKUPAN_MINIMUM: f64 = 0.65;
/// Lebar gambar deteksi maksimum; gambar sumber diperkecil dulu.
const LEBAR_DETEKSI_MAKS: u32 = 800;
const TINGGI_DETEKSI_MAKS: u32 = 2000;
/// Batas piksel gambar yang mau di-decode untuk deteksi.
const MAKS_PIKSEL_GAMBAR: u64 = 100_000_000;
/// Teks terlihat lebih dari ini berarti halaman teks digital (atau scan
/// berstempel teks besar); halaman seperti itu tidak diputar. Teks tak
/// terlihat (render mode 3, lapisan OCR) tidak dihitung karena ikut
/// berputar bersama gambarnya dan tetap selaras.
const MAKS_TEKS_TERLIHAT: usize = 32;
/// Perbaikan skor profil proyeksi minimum terhadap sudut 0° agar
/// kemiringan dianggap nyata, bukan derau halaman lurus/foto.
const PERBAIKAN_SKOR_MINIMUM: f64 = 1.15;
/// Batas content stream satu halaman yang mau dibaca untuk deskew.
const MAKS_CONTENT_BYTES: usize = 64 * 1024 * 1024;
/// Batas stream JBIG2Globals sesudah dibuka filternya (kamus simbol
/// bersama scan nyata jauh di bawah ini).
const MAKS_JBIG2_GLOBALS_BYTES: usize = 64 * 1024 * 1024;

/// Hasil deskew satu berkas sumber.
pub(crate) struct HasilDeskew {
    /// PDF yang diteruskan ke penggabungan: hasil deskew bila ada
    /// halaman diluruskan, selain itu byte asli apa adanya.
    pub pdf: Vec<u8>,
    pub halaman_dideskew: usize,
    /// Alasan deskew dilewati (bertanda tangan, gambar tak terdekode,
    /// dan sejenisnya) untuk peringatan per berkas existing. Berkas
    /// tetap ikut digabung.
    pub peringatan: Option<String>,
}

fn lewati(isi: &[u8], peringatan: Option<String>) -> HasilDeskew {
    HasilDeskew {
        pdf: isi.to_vec(),
        halaman_dideskew: 0,
        peringatan,
    }
}

/// Deskew halaman terpilih satu berkas PDF sumber (`halaman_terpilih`
/// berbasis nol, `None` berarti semua halaman). Tidak pernah gagal:
/// semua kegagalan mengembalikan byte asli plus peringatan bila
/// penyebabnya layak dilaporkan ke user.
pub(crate) fn deskew_pdf(isi: &[u8], halaman_terpilih: Option<&[u32]>) -> HasilDeskew {
    if pdf_bertanda_tangan(isi) {
        return lewati(
            isi,
            Some(
                "bertanda tangan digital; deskew dilewati agar tanda tangan tetap valid, berkas tetap digabung apa adanya".into(),
            ),
        );
    }
    let opsi = LoadOptions {
        password: Some(String::new()),
        max_decompressed_size: Some(256 * 1024 * 1024),
        ..Default::default()
    };
    let mut doc = match Document::load_mem_with_options(isi, opsi) {
        Ok(doc) => doc,
        // PDF rusak/terkunci dilaporkan tahap gabung sebagai peringatan
        // berkas tidak bisa dibaca; deskew tidak menambah peringatan.
        Err(_) => return lewati(isi, None),
    };
    let halaman_sumber = doc.get_pages();
    let ids: Vec<ObjectId> = match halaman_terpilih {
        None => halaman_sumber.values().copied().collect(),
        Some(daftar) => {
            let mut ids = Vec::with_capacity(daftar.len());
            for h in daftar {
                match halaman_sumber.get(&(h + 1)) {
                    Some(id) => ids.push(*id),
                    // Halaman di luar rentang dilaporkan tahap gabung.
                    None => return lewati(isi, None),
                }
            }
            ids
        }
    };

    let mut dideskew = 0usize;
    let mut kegagalan: Vec<String> = Vec::new();
    for id in ids {
        match deskew_halaman(&mut doc, id) {
            Ok(true) => dideskew += 1,
            Ok(false) => {}
            Err(alasan) => kegagalan.push(alasan),
        }
    }
    let peringatan = if kegagalan.is_empty() {
        None
    } else {
        Some(format!(
            "deskew dilewati pada {} halaman ({}); halaman tetap digabung apa adanya",
            kegagalan.len(),
            kegagalan[0]
        ))
    };
    if dideskew == 0 {
        return HasilDeskew {
            pdf: isi.to_vec(),
            halaman_dideskew: 0,
            peringatan,
        };
    }
    let mut bytes = Vec::new();
    match doc.save_to(&mut bytes) {
        Ok(()) => HasilDeskew {
            pdf: bytes,
            halaman_dideskew: dideskew,
            peringatan,
        },
        Err(e) => lewati(
            isi,
            Some(format!(
                "hasil deskew tidak bisa ditulis ({e}); berkas tetap digabung apa adanya"
            )),
        ),
    }
}

/// Atribut halaman yang bisa diwarisi node Pages induk (MediaBox,
/// CropBox, Resources, Rotate): nilai terdekat dari halaman ke atas.
fn atribut_warisan<'a>(doc: &'a Document, page_id: ObjectId, kunci: &[u8]) -> Option<&'a Object> {
    let mut id = Some(page_id);
    let mut langkah = 0;
    while let Some(sekarang) = id {
        langkah += 1;
        if langkah > 32 {
            return None; // rantai Parent melingkar di PDF rusak
        }
        let dict = doc.get_object(sekarang).ok()?.as_dict().ok()?;
        if let Ok(nilai) = dict.get(kunci) {
            return Some(nilai);
        }
        id = dict.get(b"Parent").ok().and_then(|o| o.as_reference().ok());
    }
    None
}

fn angka(objek: &Object) -> Option<f64> {
    objek
        .as_i64()
        .map(|n| n as f64)
        .or_else(|_| objek.as_f32().map(|n| n as f64))
        .ok()
        .filter(|n| n.is_finite())
}

/// Kotak halaman terlihat `[x0, y0, x1, y1]`: CropBox bila ada, selain
/// itu MediaBox. `None` bila tidak ada/aneh (termasuk CropBox yang
/// keluar dari MediaBox), yang berarti halaman dilewati aman.
fn kotak_terlihat(doc: &Document, page_id: ObjectId) -> Option<[f64; 4]> {
    let kotak = |kunci: &[u8]| -> Option<[f64; 4]> {
        let array = atribut_warisan(doc, page_id, kunci)?.as_array().ok()?;
        if array.len() != 4 {
            return None;
        }
        let mut hasil = [0.0; 4];
        for (i, nilai) in array.iter().enumerate() {
            hasil[i] = angka(nilai)?;
        }
        if hasil[2] <= hasil[0] || hasil[3] <= hasil[1] {
            return None;
        }
        Some(hasil)
    };
    let media = kotak(b"MediaBox")?;
    match kotak(b"CropBox") {
        Some(crop) => {
            let toleransi = 1.0;
            if crop[0] < media[0] - toleransi
                || crop[1] < media[1] - toleransi
                || crop[2] > media[2] + toleransi
                || crop[3] > media[3] + toleransi
            {
                None
            } else {
                Some(crop)
            }
        }
        None => Some(media),
    }
}

/// Selesaikan objek yang mungkin reference menjadi kamus/stream-nya.
fn selesaikan<'a>(doc: &'a Document, objek: &'a Object) -> Option<&'a Object> {
    match objek {
        Object::Reference(id) => doc.get_object(*id).ok(),
        lain => Some(lain),
    }
}

/// Matriks transformasi PDF `[a b c d e f]`: x' = a·x + c·y + e,
/// y' = b·x + d·y + f.
type Matriks = [f64; 6];

fn kalikan_matriks(luar: &Matriks, dalam: &Matriks) -> Matriks {
    // Hasil menerapkan `dalam` dulu, lalu `luar`.
    [
        luar[0] * dalam[0] + luar[2] * dalam[1],
        luar[1] * dalam[0] + luar[3] * dalam[1],
        luar[0] * dalam[2] + luar[2] * dalam[3],
        luar[1] * dalam[2] + luar[3] * dalam[3],
        luar[0] * dalam[4] + luar[2] * dalam[5] + luar[4],
        luar[1] * dalam[4] + luar[3] * dalam[5] + luar[5],
    ]
}

/// Gambar yang ditempatkan di halaman lewat operator `Do`, beserta CTM
/// saat penempatan (unit square gambar dipetakan CTM ke halaman).
struct GambarTerpasang {
    nama: Vec<u8>,
    ctm: Matriks,
}

/// Pindai content stream: gambar terpasang dan jumlah karakter teks
/// terlihat. `None` bila content tidak bisa di-parse (halaman dilewati).
fn pindai_content(content: &[u8]) -> Option<(Vec<GambarTerpasang>, usize)> {
    let terdekode = Content::decode(content).ok()?;
    let mut ctm: Matriks = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut tumpukan: Vec<Matriks> = Vec::new();
    let mut gambar = Vec::new();
    let mut teks_terlihat = 0usize;
    let mut render_mode = 0i64;
    for operasi in &terdekode.operations {
        match operasi.operator.as_str() {
            "q" => tumpukan.push(ctm),
            "Q" => {
                if let Some(sebelum) = tumpukan.pop() {
                    ctm = sebelum;
                }
            }
            "cm" if operasi.operands.len() == 6 => {
                let mut m = [0.0; 6];
                let mut valid = true;
                for (i, operand) in operasi.operands.iter().enumerate() {
                    match angka(operand) {
                        Some(n) => m[i] = n,
                        None => valid = false,
                    }
                }
                if valid {
                    ctm = kalikan_matriks(&ctm, &m);
                }
            }
            "Do" => {
                if let Some(nama) = operasi.operands.first().and_then(|o| o.as_name().ok()) {
                    gambar.push(GambarTerpasang {
                        nama: nama.to_vec(),
                        ctm,
                    });
                }
            }
            "Tr" => {
                if let Some(mode) = operasi.operands.first().and_then(|o| o.as_i64().ok()) {
                    render_mode = mode;
                }
            }
            "Tj" | "'" | "\"" if render_mode != 3 => {
                if let Some(teks) = operasi.operands.last().and_then(|o| o.as_str().ok()) {
                    teks_terlihat += teks.len();
                }
            }
            "TJ" if render_mode != 3 => {
                if let Some(array) = operasi.operands.first().and_then(|o| o.as_array().ok()) {
                    for bagian in array {
                        if let Ok(teks) = bagian.as_str() {
                            teks_terlihat += teks.len();
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Some((gambar, teks_terlihat))
}

/// Stream XObject gambar bernama `nama` pada resources halaman
/// (termasuk warisan), bila memang subtype Image.
fn stream_gambar<'a>(doc: &'a Document, page_id: ObjectId, nama: &[u8]) -> Option<&'a Stream> {
    let resources = selesaikan(doc, atribut_warisan(doc, page_id, b"Resources")?)?;
    let xobject = selesaikan(doc, resources.as_dict().ok()?.get(b"XObject").ok()?)?;
    let objek = selesaikan(doc, xobject.as_dict().ok()?.get(nama).ok()?)?;
    let stream = objek.as_stream().ok()?;
    let subtype = stream.dict.get(b"Subtype").ok()?.as_name().ok()?;
    if subtype != b"Image" {
        return None;
    }
    Some(stream)
}

/// Kandidat gambar dominan yang lolos pemeriksaan geometri.
struct Kandidat<'a> {
    stream: &'a Stream,
    lebar: u32,
    tinggi: u32,
    /// Rasio ukuran piksel vertikal/horizontal di halaman; sudut
    /// terdeteksi di gambar dikoreksi faktor ini.
    rasio_piksel: f64,
}

/// Pilih gambar terbesar yang mendominasi halaman dan geometrinya
/// masuk akal untuk deskew: penempatan hampir sejajar sumbu, tanpa
/// mirroring, anisotropi piksel terbatas, dan sebagian besar gambar
/// berada di dalam halaman terlihat.
fn kandidat_dominan<'a>(
    doc: &'a Document,
    page_id: ObjectId,
    terpasang: &[GambarTerpasang],
    kotak: [f64; 4],
) -> Option<Kandidat<'a>> {
    let luas_halaman = (kotak[2] - kotak[0]) * (kotak[3] - kotak[1]);
    let mut terbaik: Option<(f64, Kandidat<'a>)> = None;
    for satu in terpasang {
        let Some(stream) = stream_gambar(doc, page_id, &satu.nama) else {
            continue;
        };
        if stream
            .dict
            .get(b"ImageMask")
            .ok()
            .and_then(|o| o.as_bool().ok())
            .unwrap_or(false)
        {
            continue;
        }
        let (Some(lebar), Some(tinggi)) = (
            stream.dict.get(b"Width").ok().and_then(|o| o.as_i64().ok()),
            stream
                .dict
                .get(b"Height")
                .ok()
                .and_then(|o| o.as_i64().ok()),
        ) else {
            continue;
        };
        if lebar < 200 || tinggi < 200 {
            continue;
        }
        let [a, b, c, d, e, f] = satu.ctm;
        // Tanpa mirroring dan hampir sejajar sumbu (gambar yang sudah
        // diputar penempatannya adalah kasus ambigu).
        if a <= 0.0 || d <= 0.0 || (b / a).abs() > 0.176 || (c / d).abs() > 0.176 {
            continue;
        }
        let determinan = a * d - b * c;
        if determinan <= 0.0 {
            continue;
        }
        let cakupan = determinan / luas_halaman;
        if cakupan < CAKUPAN_MINIMUM {
            continue;
        }
        // Bounding box penempatan harus sebagian besar di dalam halaman.
        let sudut = [
            (e, f),
            (e + a, f + b),
            (e + c, f + d),
            (e + a + c, f + b + d),
        ];
        let (mut min_x, mut min_y) = (f64::MAX, f64::MAX);
        let (mut max_x, mut max_y) = (f64::MIN, f64::MIN);
        for (x, y) in sudut {
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        let irisan_x = (max_x.min(kotak[2]) - min_x.max(kotak[0])).max(0.0);
        let irisan_y = (max_y.min(kotak[3]) - min_y.max(kotak[1])).max(0.0);
        let luas_bbox = (max_x - min_x) * (max_y - min_y);
        if luas_bbox <= 0.0 || irisan_x * irisan_y / luas_bbox < 0.8 {
            continue;
        }
        let piksel_x = (a * a + b * b).sqrt() / lebar as f64;
        let piksel_y = (c * c + d * d).sqrt() / tinggi as f64;
        if piksel_x <= 0.0 || piksel_y <= 0.0 {
            continue;
        }
        let rasio_piksel = piksel_y / piksel_x;
        if !(0.8..=1.25).contains(&rasio_piksel) {
            continue;
        }
        let kandidat = Kandidat {
            stream,
            lebar: lebar as u32,
            tinggi: tinggi as u32,
            rasio_piksel,
        };
        if terbaik
            .as_ref()
            .is_none_or(|(terbesar, _)| cakupan > *terbesar)
        {
            terbaik = Some((cakupan, kandidat));
        }
    }
    terbaik.map(|(_, kandidat)| kandidat)
}

/// Jumlah komponen warna dari ColorSpace gambar: nama device, ICCBased
/// (dari `/N` profil), atau Indexed (satu komponen indeks). `None`
/// untuk ruang warna yang tidak ditangani deteksi.
fn komponen_warna(doc: &Document, stream: &Stream) -> Option<(usize, Option<Vec<u8>>)> {
    let ruang = selesaikan(doc, stream.dict.get(b"ColorSpace").ok()?)?;
    if let Ok(nama) = ruang.as_name() {
        return match nama {
            b"DeviceGray" => Some((1, None)),
            b"DeviceRGB" => Some((3, None)),
            b"DeviceCMYK" => Some((4, None)),
            _ => None,
        };
    }
    let array = ruang.as_array().ok()?;
    let jenis = array.first()?.as_name().ok()?;
    match jenis {
        b"ICCBased" => {
            let profil = selesaikan(doc, array.get(1)?)?.as_stream().ok()?;
            let n = profil.dict.get(b"N").ok()?.as_i64().ok()?;
            if (1..=4).contains(&n) {
                Some((n as usize, None))
            } else {
                None
            }
        }
        b"Indexed" | b"I" => {
            // Lookup bisa string byte atau stream; komponen basis dari
            // nama basisnya (DeviceGray/DeviceRGB/DeviceCMYK).
            let basis = array.get(1)?.as_name().ok()?;
            let komponen_basis = match basis {
                b"DeviceGray" => 1,
                b"DeviceRGB" => 3,
                b"DeviceCMYK" => 4,
                _ => return None,
            };
            let lookup_objek = selesaikan(doc, array.get(3)?)?;
            let lookup = if let Ok(teks) = lookup_objek.as_str() {
                teks.to_vec()
            } else if let Ok(stream_lookup) = lookup_objek.as_stream() {
                stream_lookup
                    .decompressed_content_with_limit(1024 * 1024)
                    .ok()?
            } else {
                return None;
            };
            if lookup.len() < komponen_basis {
                return None;
            }
            Some((komponen_basis, Some(lookup)))
        }
        b"CalGray" => Some((1, None)),
        b"CalRGB" | b"Lab" => Some((3, None)),
        _ => None,
    }
}

/// Pasangan Decode per komponen (bawaan 0..1). Nilai sampel dipetakan
/// lewat pasangan ini sebelum jadi grayscale, jadi gambar terbalik
/// (mis. `[1 0]`) tetap terbaca benar.
fn pasangan_decode(stream: &Stream, komponen: usize) -> Vec<(f64, f64)> {
    let bawaan = vec![(0.0, 1.0); komponen];
    let Ok(array) = stream.dict.get(b"Decode").and_then(|o| o.as_array()) else {
        return bawaan;
    };
    if array.len() != komponen * 2 {
        return bawaan;
    }
    let mut hasil = Vec::with_capacity(komponen);
    for pasangan in array.chunks(2) {
        match (angka(&pasangan[0]), angka(&pasangan[1])) {
            (Some(min), Some(maks)) => hasil.push((min, maks)),
            _ => return bawaan,
        }
    }
    hasil
}

/// Decode gambar dominan jadi grayscale diperkecil untuk deteksi.
/// `Err` berisi alasan layak peringatan (format tak terdekode dan
/// sejenisnya); pemanggil melewati halaman itu.
fn gambar_ke_abu_deteksi(
    doc: &Document,
    kandidat: &Kandidat,
) -> Result<(Vec<u8>, u32, u32), String> {
    let stream = kandidat.stream;
    let (lebar, tinggi) = (kandidat.lebar, kandidat.tinggi);
    if lebar as u64 * tinggi as u64 > MAKS_PIKSEL_GAMBAR {
        return Err(format!(
            "gambar scan {lebar}x{tinggi} terlalu besar untuk deteksi deskew"
        ));
    }
    let filters: Vec<&[u8]> = stream.filters().unwrap_or_default();
    let abu_penuh: Vec<u8> = if filters == [b"DCTDecode".as_slice()] {
        let gambar = image::load_from_memory(&stream.content)
            .map_err(|e| format!("gambar JPEG scan tidak bisa di-decode: {e}"))?;
        if gambar.width() != lebar || gambar.height() != tinggi {
            return Err("ukuran gambar JPEG tidak sama dengan kamus gambar".into());
        }
        gambar.to_luma8().into_raw()
    } else if filters == [b"JBIG2Decode".as_slice()] {
        abu_dari_jbig2(doc, kandidat)?
    } else if filters == [b"CCITTFaxDecode".as_slice()] || filters == [b"CCF".as_slice()] {
        abu_dari_ccitt(doc, kandidat)?
    } else if filters.iter().all(|f| {
        matches!(
            *f,
            b"FlateDecode"
                | b"LZWDecode"
                | b"RunLengthDecode"
                | b"ASCII85Decode"
                | b"ASCIIHexDecode"
        )
    }) {
        abu_dari_sampel_raw(doc, kandidat)?
    } else {
        let nama = filters
            .iter()
            .map(|f| String::from_utf8_lossy(f).into_owned())
            .collect::<Vec<_>>()
            .join("+");
        return Err(format!(
            "format gambar scan {nama} tidak didukung deteksi deskew"
        ));
    };
    Ok(perkecil_abu(&abu_penuh, lebar, tinggi))
}

/// Kamus DecodeParms gambar (atau DP): kamus langsung, reference ke
/// kamus, atau elemen pertama array sejajar Filter. `None` bila tidak
/// ada/bukan kamus, yang berarti semua parameter memakai bawaan PDF.
fn parameter_decode<'a>(doc: &'a Document, stream: &'a Stream) -> Option<&'a lopdf::Dictionary> {
    let objek = stream
        .dict
        .get(b"DecodeParms")
        .or_else(|_| stream.dict.get(b"DP"))
        .ok()?;
    let objek = selesaikan(doc, objek)?;
    if let Ok(array) = objek.as_array() {
        return selesaikan(doc, array.first()?)?.as_dict().ok();
    }
    objek.as_dict().ok()
}

fn parameter_i64(params: Option<&lopdf::Dictionary>, kunci: &[u8]) -> Option<i64> {
    params?.get(kunci).ok()?.as_i64().ok()
}

fn parameter_bool(params: Option<&lopdf::Dictionary>, kunci: &[u8]) -> Option<bool> {
    params?.get(kunci).ok()?.as_bool().ok()
}

/// Nilai grayscale untuk sampel bi-level 0 dan 1 gambar JBIG2/CCITT,
/// mengikuti ruang warna dan array Decode gambar: DeviceGray (atau
/// tanpa ColorSpace) lewat pasangan Decode (bawaan `[0 1]`, terbalik
/// `[1 0]` tetap terbaca benar), Indexed lewat lookup indeks 0/1.
/// Sampel di sini adalah nilai sampel PDF: untuk JBIG2 hitam = 0 dan
/// putih = 1 (kebalikan bit T.88), untuk CCITT mengikuti BlackIs1
/// (lihat `abu_dari_ccitt`).
fn nilai_sampel_bilevel(doc: &Document, stream: &Stream) -> Result<[u8; 2], String> {
    let bpc = stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(1);
    if bpc != 1 {
        return Err(format!(
            "BitsPerComponent {bpc} gambar scan bi-level tidak didukung deteksi deskew"
        ));
    }
    if stream.dict.get(b"ColorSpace").is_err() {
        let (min, maks) = pasangan_decode(stream, 1)[0];
        return Ok(
            [0.0, 1.0].map(|s| ((min + (maks - min) * s).clamp(0.0, 1.0) * 255.0).round() as u8)
        );
    }
    match komponen_warna(doc, stream) {
        Some((1, None)) => {
            let (min, maks) = pasangan_decode(stream, 1)[0];
            Ok(
                [0.0, 1.0]
                    .map(|s| ((min + (maks - min) * s).clamp(0.0, 1.0) * 255.0).round() as u8),
            )
        }
        Some((komponen_basis, Some(lookup))) => {
            let mut nilai = [0u8; 2];
            for (sampel, slot) in nilai.iter_mut().enumerate() {
                let awal = sampel * komponen_basis;
                if lookup.len() < awal + komponen_basis {
                    return Err(
                        "lookup Indexed gambar scan tidak lengkap untuk deteksi deskew".into(),
                    );
                }
                let ambil = |k: usize| lookup[awal + k] as f64 / 255.0;
                *slot = (luma_dari_komponen(komponen_basis, &ambil) * 255.0).round() as u8;
            }
            Ok(nilai)
        }
        _ => Err("ruang warna gambar scan tidak didukung deteksi deskew".into()),
    }
}

/// Penampung hasil decode bi-level jadi grayscale penuh. Alokasi
/// tetap sebesar kamus gambar (sudah dibatasi `MAKS_PIKSEL_GAMBAR`
/// pemanggil); piksel/baris berlebih dari stream jahat hanya ditandai
/// `kelebihan` dan dibuang, tidak pernah memperbesar alokasi.
struct PenampungBilevel {
    abu: Vec<u8>,
    nilai: [u8; 2],
    lebar: u32,
    kolom: u32,
    baris: u32,
    total: u64,
    kelebihan: bool,
}

impl PenampungBilevel {
    fn new(lebar: u32, tinggi: u32, nilai: [u8; 2]) -> Self {
        Self {
            abu: vec![255u8; lebar as usize * tinggi as usize],
            nilai,
            lebar,
            kolom: 0,
            baris: 0,
            total: 0,
            kelebihan: false,
        }
    }

    fn dorong(&mut self, sampel: u8, jumlah: u32) {
        let sisa_baris = self.lebar.saturating_sub(self.kolom);
        let ambil = jumlah.min(sisa_baris);
        if ambil < jumlah {
            self.kelebihan = true;
        }
        let awal = self.total as usize;
        let akhir = awal + ambil as usize;
        if akhir > self.abu.len() {
            self.kelebihan = true;
            return;
        }
        self.abu[awal..akhir].fill(self.nilai[sampel as usize]);
        self.total += ambil as u64;
        self.kolom += ambil;
    }

    fn baris_selesai(&mut self) {
        if self.kolom != self.lebar {
            self.kelebihan = true;
        }
        self.baris += 1;
        self.kolom = 0;
    }

    /// Grayscale penuh hanya bila hasil decode persis sebesar kamus
    /// gambar; selain itu alasan peringatan.
    fn selesai(self, lebar: u32, tinggi: u32, nama: &str) -> Result<Vec<u8>, String> {
        if self.kelebihan || self.baris != tinggi || self.total != lebar as u64 * tinggi as u64 {
            return Err(format!(
                "hasil decode {nama} tidak sama dengan ukuran kamus gambar ({lebar}x{tinggi})"
            ));
        }
        Ok(self.abu)
    }
}

impl hayro_jbig2::Decoder for PenampungBilevel {
    fn push_pixel(&mut self, black: bool) {
        // Bit JBIG2 1 = hitam, nilai sampel PDF hitam = 0.
        self.dorong(u8::from(!black), 1);
    }

    fn push_pixel_chunk(&mut self, black: bool, chunk_count: u32) {
        self.dorong(u8::from(!black), chunk_count.saturating_mul(8));
    }

    fn next_line(&mut self) {
        self.baris_selesai();
    }
}

impl hayro_ccitt::Decoder for PenampungBilevel {
    fn push_pixels(&mut self, white: bool, count: u32) {
        // Dengan invert_black = BlackIs1 (lihat abu_dari_ccitt),
        // `white` yang dilaporkan persis nilai sampel PDF-nya:
        // BlackIs1=false putih = 1, BlackIs1=true hitam = 1.
        self.dorong(u8::from(white), count);
    }

    fn next_line(&mut self) {
        self.baris_selesai();
    }
}

/// Grayscale dari gambar JBIG2Decode, decode untuk deteksi saja.
/// Dimensi segmen page information diverifikasi terhadap kamus
/// gambar sebelum decode agar bitmap internal decoder ikut terbatas
/// batas piksel pemanggil.
fn abu_dari_jbig2(doc: &Document, kandidat: &Kandidat) -> Result<Vec<u8>, String> {
    let stream = kandidat.stream;
    let nilai = nilai_sampel_bilevel(doc, stream)?;
    let params = parameter_decode(doc, stream);
    let globals = match params.and_then(|p| p.get(b"JBIG2Globals").ok()) {
        Some(objek) => {
            let stream_globals = selesaikan(doc, objek)
                .and_then(|o| o.as_stream().ok())
                .ok_or("JBIG2Globals gambar scan bukan stream")?;
            Some(
                stream_globals
                    .decompressed_content_with_limit(MAKS_JBIG2_GLOBALS_BYTES)
                    .map_err(|e| format!("JBIG2Globals gambar scan tidak bisa dibuka: {e}"))?,
            )
        }
        None => None,
    };
    let gambar = hayro_jbig2::Image::new_embedded(&stream.content, globals.as_deref())
        .map_err(|e| format!("gambar JBIG2Decode scan tidak bisa di-decode: {e}"))?;
    if gambar.width() != kandidat.lebar || gambar.height() != kandidat.tinggi {
        return Err(format!(
            "ukuran gambar JBIG2Decode {}x{} tidak sama dengan kamus gambar {}x{}",
            gambar.width(),
            gambar.height(),
            kandidat.lebar,
            kandidat.tinggi
        ));
    }
    let mut penampung = PenampungBilevel::new(kandidat.lebar, kandidat.tinggi, nilai);
    gambar
        .decode(&mut penampung)
        .map_err(|e| format!("gambar JBIG2Decode scan tidak bisa di-decode: {e}"))?;
    penampung.selesai(kandidat.lebar, kandidat.tinggi, "JBIG2Decode")
}

/// Grayscale dari gambar CCITTFaxDecode, decode untuk deteksi saja,
/// mengikuti DecodeParms PDF: K (<0 Group 4, 0 Group 3 1D, >0
/// Group 3 2D), Columns/Rows, BlackIs1, EndOfLine, EncodedByteAlign,
/// EndOfBlock.
fn abu_dari_ccitt(doc: &Document, kandidat: &Kandidat) -> Result<Vec<u8>, String> {
    let stream = kandidat.stream;
    let nilai = nilai_sampel_bilevel(doc, stream)?;
    let params = parameter_decode(doc, stream);
    let columns = parameter_i64(params, b"Columns").unwrap_or(kandidat.lebar as i64);
    if columns != kandidat.lebar as i64 {
        return Err(format!(
            "Columns CCITTFaxDecode {columns} tidak sama dengan lebar kamus gambar {}",
            kandidat.lebar
        ));
    }
    let rows = parameter_i64(params, b"Rows").unwrap_or(0);
    let rows = if rows > 0 {
        rows
    } else {
        kandidat.tinggi as i64
    };
    if rows > u32::MAX as i64 {
        return Err("Rows CCITTFaxDecode tidak masuk akal".into());
    }
    let k = parameter_i64(params, b"K").unwrap_or(0);
    let settings = hayro_ccitt::DecodeSettings {
        columns: kandidat.lebar,
        rows: rows as u32,
        end_of_block: parameter_bool(params, b"EndOfBlock").unwrap_or(true),
        end_of_line: parameter_bool(params, b"EndOfLine").unwrap_or(false),
        rows_are_byte_aligned: parameter_bool(params, b"EncodedByteAlign").unwrap_or(false),
        encoding: if k < 0 {
            hayro_ccitt::EncodingMode::Group4
        } else if k == 0 {
            hayro_ccitt::EncodingMode::Group3_1D
        } else {
            hayro_ccitt::EncodingMode::Group3_2D {
                k: k.min(u32::MAX as i64) as u32,
            }
        },
        invert_black: parameter_bool(params, b"BlackIs1").unwrap_or(false),
    };
    let mut penampung = PenampungBilevel::new(kandidat.lebar, kandidat.tinggi, nilai);
    let mut konteks = hayro_ccitt::DecoderContext::new(settings);
    hayro_ccitt::decode(&stream.content, &mut penampung, &mut konteks)
        .map_err(|e| format!("gambar CCITTFaxDecode scan tidak bisa di-decode: {e}"))?;
    penampung.selesai(kandidat.lebar, kandidat.tinggi, "CCITTFaxDecode")
}

/// Grayscale dari sampel raw (tanpa filter atau sesudah filter yang
/// bisa dibuka lopdf): DeviceGray/RGB/CMYK/ICCBased/Indexed dengan
/// BitsPerComponent 1/2/4/8/16.
fn abu_dari_sampel_raw(doc: &Document, kandidat: &Kandidat) -> Result<Vec<u8>, String> {
    let stream = kandidat.stream;
    let (lebar, tinggi) = (kandidat.lebar as usize, kandidat.tinggi as usize);
    let (komponen_basis, lookup) = komponen_warna(doc, stream)
        .ok_or_else(|| "ruang warna gambar scan tidak didukung deteksi deskew".to_string())?;
    let komponen_sampel = if lookup.is_some() { 1 } else { komponen_basis };
    let bpc = stream
        .dict
        .get(b"BitsPerComponent")
        .ok()
        .and_then(|o| o.as_i64().ok())
        .unwrap_or(8);
    if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
        return Err(format!(
            "BitsPerComponent {bpc} gambar scan tidak didukung deteksi deskew"
        ));
    }
    let bpc = bpc as usize;
    let stride = (lebar * komponen_sampel * bpc).div_ceil(8);
    let batas = stride
        .checked_mul(tinggi)
        .ok_or_else(|| "ukuran gambar scan tidak masuk akal".to_string())?;
    let data = stream
        .decompressed_content_with_limit(batas.max(1))
        .map_err(|e| format!("data gambar scan tidak bisa dibuka: {e}"))?;
    if data.len() < batas {
        return Err("data gambar scan lebih pendek dari ukuran kamusnya".into());
    }
    let decode = pasangan_decode(stream, komponen_sampel);
    let maks_sampel = ((1u32 << bpc) - 1) as f64;
    let sampel = |x: usize, y: usize, komponen: usize| -> f64 {
        let bit = (x * komponen_sampel + komponen) * bpc;
        let byte = y * stride + bit / 8;
        let nilai = match bpc {
            8 => data[byte] as u32,
            16 => data[byte] as u32, // byte tinggi cukup untuk deteksi
            _ => {
                let geser = 8 - bpc - (bit % 8);
                ((data[byte] >> geser) & ((1u8 << bpc) - 1)) as u32
            }
        };
        let (min, maks) = decode[komponen];
        let ternormalisasi = if bpc == 16 {
            nilai as f64 / 255.0
        } else {
            nilai as f64 / maks_sampel
        };
        (min + (maks - min) * ternormalisasi).clamp(0.0, 1.0)
    };

    let mut abu = vec![0u8; lebar * tinggi];
    for y in 0..tinggi {
        for x in 0..lebar {
            let nilai = if let Some(lookup) = &lookup {
                let indeks = (sampel(x, y, 0) * 255.0).round() as usize;
                let awal = indeks * komponen_basis;
                let ambil = |k: usize| -> f64 {
                    lookup
                        .get(awal + k)
                        .map(|v| *v as f64 / 255.0)
                        .unwrap_or(0.0)
                };
                luma_dari_komponen(komponen_basis, &ambil)
            } else {
                luma_dari_komponen(komponen_basis, &|k| sampel(x, y, k))
            };
            abu[y * lebar + x] = (nilai * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    Ok(abu)
}

/// Luminansi pendekatan dari komponen ternormalisasi 0..1.
fn luma_dari_komponen(komponen: usize, ambil: &dyn Fn(usize) -> f64) -> f64 {
    match komponen {
        1 => ambil(0),
        3 => 0.299 * ambil(0) + 0.587 * ambil(1) + 0.114 * ambil(2),
        4 => {
            // DeviceCMYK: 1 berarti tinta penuh.
            let (c, m, y, k) = (ambil(0), ambil(1), ambil(2), ambil(3));
            let r = (1.0 - c) * (1.0 - k);
            let g = (1.0 - m) * (1.0 - k);
            let b = (1.0 - y) * (1.0 - k);
            0.299 * r + 0.587 * g + 0.114 * b
        }
        _ => ambil(0),
    }
}

/// Perkecil grayscale dengan rata-rata blok sampai lebar/tinggi deteksi.
fn perkecil_abu(abu: &[u8], lebar: u32, tinggi: u32) -> (Vec<u8>, u32, u32) {
    let faktor = (lebar.div_ceil(LEBAR_DETEKSI_MAKS))
        .max(tinggi.div_ceil(TINGGI_DETEKSI_MAKS))
        .max(1);
    if faktor == 1 {
        return (abu.to_vec(), lebar, tinggi);
    }
    let lebar_baru = lebar.div_ceil(faktor);
    let tinggi_baru = tinggi.div_ceil(faktor);
    let mut hasil = vec![0u8; (lebar_baru * tinggi_baru) as usize];
    for y in 0..tinggi_baru {
        for x in 0..lebar_baru {
            let (x0, y0) = (x * faktor, y * faktor);
            let (x1, y1) = ((x0 + faktor).min(lebar), (y0 + faktor).min(tinggi));
            let mut jumlah = 0u32;
            for yy in y0..y1 {
                for xx in x0..x1 {
                    jumlah += abu[(yy * lebar + xx) as usize] as u32;
                }
            }
            hasil[(y * lebar_baru + x) as usize] = (jumlah / ((x1 - x0) * (y1 - y0))) as u8;
        }
    }
    (hasil, lebar_baru, tinggi_baru)
}

/// Ambang Otsu grayscale; `None` bila gambar praktis satu warna.
fn ambang_otsu(abu: &[u8]) -> Option<u8> {
    let mut histogram = [0u64; 256];
    for nilai in abu {
        histogram[*nilai as usize] += 1;
    }
    let total = abu.len() as f64;
    let jumlah_total: f64 = histogram
        .iter()
        .enumerate()
        .map(|(i, n)| i as f64 * *n as f64)
        .sum();
    let (mut bobot_latar, mut jumlah_latar) = (0f64, 0f64);
    let (mut varians_maks, mut ambang) = (0f64, None);
    for (i, n) in histogram.iter().enumerate() {
        bobot_latar += *n as f64;
        if bobot_latar == 0.0 {
            continue;
        }
        let bobot_depan = total - bobot_latar;
        if bobot_depan == 0.0 {
            break;
        }
        jumlah_latar += i as f64 * *n as f64;
        let rata_latar = jumlah_latar / bobot_latar;
        let rata_depan = (jumlah_total - jumlah_latar) / bobot_depan;
        let varians = bobot_latar * bobot_depan * (rata_latar - rata_depan).powi(2);
        if varians > varians_maks {
            varians_maks = varians;
            ambang = Some(i as u8);
        }
    }
    ambang
}

/// Skor profil proyeksi horizontal pada sudut kemiringan dugaan
/// `sudut_derajat` (positif = teks miring searah jarum jam di gambar,
/// sisi kanan lebih rendah): jumlah kuadrat hitungan tinta per baris
/// sesudah titik tinta diluruskan sudut itu. Maksimum saat sudut dugaan
/// sama dengan kemiringan sebenarnya.
fn skor_profil(titik: &[(f32, f32)], tinggi: u32, lebar: u32, sudut_derajat: f64) -> f64 {
    let radian = sudut_derajat.to_radians();
    let (sin, cos) = (radian.sin() as f32, radian.cos() as f32);
    let geser = (lebar as f32 * 0.1) + 2.0;
    let jumlah_bin = (tinggi as f32 + lebar as f32 * 0.2 + 5.0) as usize;
    let mut bin = vec![0u32; jumlah_bin];
    for (x, y) in titik {
        let baris = (-x * sin + y * cos + geser).round();
        if baris >= 0.0 && (baris as usize) < jumlah_bin {
            bin[baris as usize] += 1;
        }
    }
    bin.iter().map(|n| (*n as f64).powi(2)).sum()
}

/// Deteksi kemiringan teks pada gambar grayscale kecil. Mengembalikan
/// sudut kemiringan derajat (positif searah jarum jam) hanya bila
/// kemiringannya melewati ambang, di dalam kisaran ±5°, dan perbaikan
/// skor profil terhadap 0° jelas; selain itu `None` (halaman dianggap
/// lurus atau tidak yakin, tidak diputar).
fn deteksi_sudut(abu: &[u8], lebar: u32, tinggi: u32) -> Option<f64> {
    if lebar < 100 || tinggi < 100 || abu.len() != (lebar * tinggi) as usize {
        return None;
    }
    let ambang = ambang_otsu(abu)?;
    let mut titik: Vec<(f32, f32)> = Vec::new();
    let (mut jumlah_tinta, mut jumlah_nilai_tinta) = (0u64, 0u64);
    let (mut jumlah_latar, mut jumlah_nilai_latar) = (0u64, 0u64);
    for y in 0..tinggi {
        for x in 0..lebar {
            let nilai = abu[(y * lebar + x) as usize];
            if nilai <= ambang {
                jumlah_tinta += 1;
                jumlah_nilai_tinta += nilai as u64;
                titik.push((x as f32 - lebar as f32 / 2.0, y as f32));
            } else {
                jumlah_latar += 1;
                jumlah_nilai_latar += nilai as u64;
            }
        }
    }
    let fraksi_tinta = jumlah_tinta as f64 / abu.len() as f64;
    if !(0.0005..=0.4).contains(&fraksi_tinta) || jumlah_tinta < 500 {
        return None;
    }
    // Kontras tinta/latar harus nyata; foto bergradasi lembut ditolak.
    let rata_tinta = jumlah_nilai_tinta as f64 / jumlah_tinta.max(1) as f64;
    let rata_latar = jumlah_nilai_latar as f64 / jumlah_latar.max(1) as f64;
    if rata_latar - rata_tinta < 30.0 {
        return None;
    }
    // Subsample titik tinta agar pencarian sudut tetap ringan.
    let langkah = (titik.len() / 150_000).max(1);
    let titik: Vec<(f32, f32)> = titik.into_iter().step_by(langkah).collect();

    let cari = |dari: f64, sampai: f64, langkah: f64| -> (f64, f64) {
        let mut terbaik = (dari, f64::MIN);
        let mut sudut = dari;
        while sudut <= sampai + 1e-9 {
            let skor = skor_profil(&titik, tinggi, lebar, sudut);
            if skor > terbaik.1 {
                terbaik = (sudut, skor);
            }
            sudut += langkah;
        }
        terbaik
    };
    let (kasar, _) = cari(-MAKS_SUDUT_DERAJAT, MAKS_SUDUT_DERAJAT, 0.25);
    let (sedang, _) = cari(kasar - 0.25, kasar + 0.25, 0.05);
    let (sudut, skor_terbaik) = cari(sedang - 0.05, sedang + 0.05, 0.01);
    if sudut.abs() < AMBANG_SUDUT_DERAJAT || sudut.abs() >= MAKS_SUDUT_DERAJAT - 0.1 {
        return None;
    }
    let skor_nol = skor_profil(&titik, tinggi, lebar, 0.0);
    if skor_nol <= 0.0 || skor_terbaik / skor_nol < PERBAIKAN_SKOR_MINIMUM {
        return None;
    }
    Some(sudut)
}

/// Deskew satu halaman di tempat. `Ok(true)` halaman diluruskan,
/// `Ok(false)` dilewati diam-diam (bukan scan, lurus, atau ambigu),
/// `Err` dilewati dengan alasan peringatan (gambar dominan ada tetapi
/// tidak bisa di-decode untuk deteksi).
fn deskew_halaman(doc: &mut Document, page_id: ObjectId) -> Result<bool, String> {
    // /Rotate bukan nol: arah koreksi ambigu terhadap gambar mentah,
    // dilewati aman.
    if let Some(rotasi) = atribut_warisan(doc, page_id, b"Rotate").and_then(angka) {
        if rotasi.rem_euclid(360.0) != 0.0 {
            return Ok(false);
        }
    }
    let Some(kotak) = kotak_terlihat(doc, page_id) else {
        return Ok(false);
    };
    let content = match doc.get_page_content_with_limit(page_id, MAKS_CONTENT_BYTES) {
        Ok(content) if !content.is_empty() => content,
        _ => return Ok(false),
    };
    let Some((terpasang, teks_terlihat)) = pindai_content(&content) else {
        return Ok(false);
    };
    if teks_terlihat > MAKS_TEKS_TERLIHAT {
        return Ok(false);
    }
    let Some(kandidat) = kandidat_dominan(doc, page_id, &terpasang, kotak) else {
        return Ok(false);
    };
    let (abu, lebar, tinggi) = gambar_ke_abu_deteksi(doc, &kandidat)?;
    let Some(sudut_gambar) = deteksi_sudut(&abu, lebar, tinggi) else {
        return Ok(false);
    };
    // Sudut di halaman memperhitungkan anisotropi piksel penempatan.
    let sudut_halaman = (sudut_gambar.to_radians().tan() * kandidat.rasio_piksel)
        .atan()
        .to_degrees();
    if sudut_halaman.abs() < AMBANG_SUDUT_DERAJAT {
        return Ok(false);
    }

    // Teks miring searah jarum jam sebesar sudut_halaman di halaman
    // (koordinat PDF y ke atas) diluruskan rotasi berlawanan jarum jam
    // sebesar sudut yang sama, terhadap titik tengah halaman terlihat,
    // diskala 0,99. Seluruh content dibungkus; byte gambar utuh.
    let radian = sudut_halaman.to_radians();
    let (sin, cos) = (radian.sin(), radian.cos());
    let a = SKALA_PUTAR * cos;
    let b = SKALA_PUTAR * sin;
    let c = -SKALA_PUTAR * sin;
    let d = SKALA_PUTAR * cos;
    let tengah_x = (kotak[0] + kotak[2]) / 2.0;
    let tengah_y = (kotak[1] + kotak[3]) / 2.0;
    let e = tengah_x - (a * tengah_x + c * tengah_y);
    let f = tengah_y - (b * tengah_x + d * tengah_y);
    let mut content_baru = format!("q {a:.6} {b:.6} {c:.6} {d:.6} {e:.4} {f:.4} cm\n").into_bytes();
    content_baru.extend_from_slice(&content);
    content_baru.extend_from_slice(b"\nQ\n");
    let content_id = doc.add_object(Stream::new(dictionary! {}, content_baru));
    let dict = doc
        .get_object_mut(page_id)
        .and_then(|o| o.as_dict_mut())
        .map_err(|e| format!("kamus halaman tidak bisa diubah: {e}"))?;
    dict.set("Contents", content_id);
    tracing::debug!(
        sudut_derajat = sudut_halaman,
        "halaman scan buku kontrak diluruskan (deskew)"
    );
    Ok(true)
}

/// PDF scan contoh satu halaman A4: gambar JPEG garis-garis teks
/// (blok kata) miring `miring_derajat` (positif searah jarum jam,
/// sisi kanan lebih rendah), ditempatkan memenuhi halaman. Dipakai
/// test modul ini dan test pipeline buku kontrak. Mengembalikan
/// (pdf, byte JPEG gambarnya) agar test bisa membuktikan byte gambar
/// asli tidak berubah sesudah deskew.
#[cfg(test)]
pub(crate) fn pdf_scan_contoh(miring_derajat: f64) -> (Vec<u8>, Vec<u8>) {
    let (lebar, tinggi) = (1240u32, 1754u32);
    let abu = abu_teks_miring(lebar, tinggi, miring_derajat);
    let rgb = image::RgbImage::from_fn(lebar, tinggi, |x, y| {
        let nilai = abu[(y * lebar + x) as usize];
        image::Rgb([nilai, nilai, nilai])
    });
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
        .encode_image(&rgb)
        .unwrap();
    (
        pdf_dengan_gambar(jpeg.clone(), lebar, tinggi, "DCTDecode"),
        jpeg,
    )
}

/// Grayscale contoh: baris-baris blok kata hitam di atas putih,
/// diputar miring terhadap titik tengah.
#[cfg(test)]
fn abu_teks_miring(lebar: u32, tinggi: u32, miring_derajat: f64) -> Vec<u8> {
    let radian = miring_derajat.to_radians();
    let (sin, cos) = (radian.sin(), radian.cos());
    let (tengah_x, tengah_y) = (lebar as f64 / 2.0, tinggi as f64 / 2.0);
    let mut abu = vec![255u8; (lebar * tinggi) as usize];
    for y in 0..tinggi {
        for x in 0..lebar {
            // Koordinat dalam kerangka teks yang lurus.
            let dx = x as f64 - tengah_x;
            let dy = y as f64 - tengah_y;
            let lurus_x = dx * cos + dy * sin + tengah_x;
            let lurus_y = -dx * sin + dy * cos + tengah_y;
            let dalam_margin = lurus_x > 110.0
                && lurus_x < lebar as f64 - 110.0
                && lurus_y > 130.0
                && lurus_y < tinggi as f64 - 130.0;
            let baris = (lurus_y % 52.0) < 20.0;
            // Blok kata: pola celah antar kata bergeser per baris.
            let geser_baris = ((lurus_y / 52.0) as i64 % 5) * 37;
            let kata = ((lurus_x as i64 + geser_baris) % 150) < 105;
            if dalam_margin && baris && kata {
                abu[(y * lebar + x) as usize] = 20;
            }
        }
    }
    abu
}

/// Stream CCITT Group 4 contoh 620x840: pola blok kata yang sama
/// dengan `abu_teks_miring(620, 840, 2.0)` (miring 2° searah jarum
/// jam) dibinarisasi, lalu di-encode lokal dengan Pillow/libtiff
/// (TIFF compression=group4, strip tunggal diambil apa adanya;
/// gambar dibalik sebelum encode karena libtiff mengkode bit 1
/// sebagai hitam, sehingga hasil decode hitam = teks dan putih =
/// latar, polaritas PDF normal BlackIs1=false). Dibangkitkan
/// 2026-12-29 untuk test ini; bukan salinan fixture pihak lain.
/// Stream yang sama dibungkus segmen JBIG2 generic region MMR oleh
/// `jbig2_contoh`, jadi satu fixture menguji kedua filter.
#[cfg(test)]
const CCITT_GROUP4_CONTOH_B64: &str = concat!(
    "/////////////////////////O1kFGQ0mRPkE/INBv/IFZsV8geCg205A8G1ul/8ggKK8gSLpK5A",
    "8GJGesgeDbIX6/qQQGP8hs2K/X/S////8y1Cfx/h/lcWA8J8txwVvluBgx8f/JsqgeDHJvWBJybg",
    "gF+P5ZYcf//5kNhcg2G4rIHs3nIHg1mxZIHg2mwpkEfkGtuX5BaXWuQPDKXMcgeDauH/yCBlfkCf",
    "ZV8HX/+v6//1zIsA8M3WV/A9dSuKhqfLccfx+W62B4anJsDA8Xk2VA2+TeoH4/lkFwaZZXo///zI",
    "wD5DbNxaQPGb0kDw1DYtkDwbTYoyCD8hqNwfIHpda5A8M1cC5A8G1ev/kEDN/ILOyv4f//////8y",
    "KwPDL+V+Bm+VxQGteW5q/jXLdaA8GtZNgYHupNlMGzk31C8e8sgsDRLKPx///OyQC+QJGSJA8GDc",
    "XkDwbTfT5BAY8gqt1XkDwjcJyB4a663w/kECfkNeQr8gfSn8geDVss+//////zIgDwI+ZFQG/yvg",
    "GPj/5bpAPAxy3WQLOTYuDTybKVx5NywDwUSyeBXLIKhmyymqj//+dqQZeQJ2S0QPFN1WuQQMryBO",
    "bV8geGduScgeDa3Gv+QQM/5BkXf5A8EkLfIHg2yp////////MkAqfMikMfH/yuZgeGOW5MFPlusA",
    "34/k3DA8G8m5WCxLJwZsf//87CgzMhpMiTIIXkNM3RyDObBXIHhmGyfkDwbTbF9KQQMz8gULjfUg",
    "eGxePRA8NqQV/+iChs/pf//////+ZHL+P8r2B4aXyuNgeXyuZA2/LcmH+P/k2CgPBOTcgGTk3Kgz",
    "8fx///zIIGMgqG5VIHiG5EgeGqbBcgeDabFuQQTyGq3J8gfrmXIHg0rjfIHg2rg/IJ/kGiSF5BZ2",
    "Ff6/r+v6/r/MhcDwMfK8AWfK40DV8rpd8fluSAeDVybJwPuTYKDW5N0BOPDyyCQZcf//8yGBnyCu",
    "blcgeHNw5A8Gw2Ur5BA/kGxuk5A81zPkDw0lxLkDwbVyfkEP8hpSR8gWbUv////X/+vmQsB4N15X",
    "cFj5XAwzaWP+pbqoHhm8m1YHhvybAoafJucfHlksDiWQbDKj///Oy0MzILDJ8geGw3LJA8G03CfI",
    "IGzyCk3WeQPB25jkDwbW4//IID/kNuRV8geLIj5A8Gvap//////+ZTA8E+ZCoMvyuOGj4/+W4QDw",
    "0ct1QCjk2qDK4r5NxcDwIlkgDeWQaAxH//87KLINTILSC0yTkDxm5nkE/INJsp8gVmwPkDwLt1rk",
    "DwbW5T/yCAX/IEi//IHgxIr+QPBtkn///////B/mXhr/MhQL8fh+V1oDwvLcGCty3VAY4/k3mB4E",
    "SbiwG8sjgXj///Oxd5BqZBeHyCBPIa5vVyB7NlRKQPBqNgmiB4bRtp5BH6kGpuP6IMy4r8geGWv/",
    "yB4Nslr/+QQNn///////nZUDR/MuX8f5kaAeDR8rmAPXyushq/LcuL8fk20A8NXk2LAPF5N5ht8m",
    "4qGOP4///////////////////////ABABA==",
);

#[cfg(test)]
fn ccitt_group4_contoh() -> Vec<u8> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(CCITT_GROUP4_CONTOH_B64)
        .unwrap()
}

/// Satu segmen JBIG2 embedded (T.88 7.2): nomor, tipe, tanpa
/// referred-to segment, asosiasi halaman 1, panjang data, data.
#[cfg(test)]
fn segmen_jbig2(nomor: u32, tipe: u8, data: &[u8]) -> Vec<u8> {
    let mut hasil = Vec::new();
    hasil.extend_from_slice(&nomor.to_be_bytes());
    hasil.extend_from_slice(&[tipe, 0, 1]);
    hasil.extend_from_slice(&(data.len() as u32).to_be_bytes());
    hasil.extend_from_slice(data);
    hasil
}

/// JBIG2 embedded contoh dari stream Group 4 yang sama: segmen
/// page information 620x840 (tipe 48) dan immediate generic region
/// (tipe 38) berkode MMR (flags bit 0) berisi stream itu.
/// Mengembalikan (segmen page information, segmen generic region)
/// agar test bisa menaruh yang pertama di JBIG2Globals.
#[cfg(test)]
fn jbig2_contoh() -> (Vec<u8>, Vec<u8>) {
    let mut page_info = Vec::new();
    page_info.extend_from_slice(&620u32.to_be_bytes());
    page_info.extend_from_slice(&840u32.to_be_bytes());
    page_info.extend_from_slice(&0u32.to_be_bytes()); // resolusi X
    page_info.extend_from_slice(&0u32.to_be_bytes()); // resolusi Y
    page_info.push(0); // flags halaman
    page_info.extend_from_slice(&0u16.to_be_bytes()); // striping
    let mut generic = Vec::new();
    generic.extend_from_slice(&620u32.to_be_bytes());
    generic.extend_from_slice(&840u32.to_be_bytes());
    generic.extend_from_slice(&0u32.to_be_bytes()); // lokasi X
    generic.extend_from_slice(&0u32.to_be_bytes()); // lokasi Y
    generic.push(0); // operator kombinasi OR
    generic.push(0x01); // flags generic region: MMR
    generic.extend_from_slice(&ccitt_group4_contoh());
    (
        segmen_jbig2(1, 48, &page_info),
        segmen_jbig2(2, 38, &generic),
    )
}

/// Zlib blok tersimpan (tanpa kompresi) untuk stream FlateDecode
/// contoh kecil, agar test tidak butuh encoder flate.
#[cfg(test)]
fn zlib_tersimpan(data: &[u8]) -> Vec<u8> {
    let mut hasil = vec![0x78, 0x01, 0x01];
    hasil.extend_from_slice(&(data.len() as u16).to_le_bytes());
    hasil.extend_from_slice(&(!(data.len() as u16)).to_le_bytes());
    hasil.extend_from_slice(data);
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + *byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    hasil.extend_from_slice(&((b << 16) | a).to_be_bytes());
    hasil
}

/// PDF satu halaman A4 dengan gambar bi-level 620x840 memenuhi
/// halaman. `globals` (byte segmen JBIG2) dipasang sebagai stream
/// JBIG2Globals ter-FlateDecode di DecodeParms.
#[cfg(test)]
fn pdf_scan_bilevel(
    gambar: Vec<u8>,
    filter: &str,
    mut params: lopdf::Dictionary,
    decode: Option<Vec<Object>>,
    globals: Option<Vec<u8>>,
) -> Vec<u8> {
    let mut doc = Document::with_version("1.7");
    let pages_id = doc.new_object_id();
    if let Some(globals) = globals {
        let globals_id = doc.add_object(Stream::new(
            dictionary! { "Filter" => "FlateDecode" },
            zlib_tersimpan(&globals),
        ));
        params.set("JBIG2Globals", globals_id);
    }
    let mut dict_gambar = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Image",
        "Width" => 620,
        "Height" => 840,
        "ColorSpace" => "DeviceGray",
        "BitsPerComponent" => 1,
        "Filter" => filter,
        "DecodeParms" => params,
    };
    if let Some(decode) = decode {
        dict_gambar.set("Decode", decode);
    }
    let gambar_id = doc.add_object(Stream::new(dict_gambar, gambar));
    let konten_id = doc.add_object(Stream::new(
        dictionary! {},
        b"q 595 0 0 842 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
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
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

/// PDF satu halaman A4 dengan satu gambar memenuhi halaman.
#[cfg(test)]
fn pdf_dengan_gambar(gambar: Vec<u8>, lebar: u32, tinggi: u32, filter: &str) -> Vec<u8> {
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
            "Filter" => filter,
        },
        gambar,
    ));
    let konten_id = doc.add_object(Stream::new(
        dictionary! {},
        b"q 595 0 0 842 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page_id = doc.add_object(dictionary! {
        "Type" => "Page",
        "Parent" => pages_id,
        "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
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
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Operand `b` matriks `cm` pertama content halaman pertama hasil
    /// deskew: positif berarti rotasi berlawanan jarum jam (koreksi
    /// untuk teks miring searah jarum jam).
    fn b_matriks_pertama(pdf: &[u8]) -> f64 {
        let doc = Document::load_mem(pdf).unwrap();
        let page_id = *doc.get_pages().values().next().unwrap();
        let content = String::from_utf8(doc.get_page_content(page_id)).unwrap();
        let baris_pertama = content.lines().next().unwrap().to_string();
        let bagian: Vec<&str> = baris_pertama.split_whitespace().collect();
        assert_eq!(bagian[0], "q", "content tidak dibungkus q: {baris_pertama}");
        assert_eq!(bagian[7], "cm", "bukan matriks cm: {baris_pertama}");
        bagian[2].parse().unwrap()
    }

    #[test]
    fn deteksi_sudut_miring_dua_arah_dan_lurus() {
        for miring in [2.0, -1.5] {
            let abu = abu_teks_miring(1240, 1754, miring);
            let (kecil, lebar, tinggi) = perkecil_abu(&abu, 1240, 1754);
            let terdeteksi = deteksi_sudut(&kecil, lebar, tinggi)
                .unwrap_or_else(|| panic!("kemiringan {miring} tidak terdeteksi"));
            assert!(
                (terdeteksi - miring).abs() < 0.25,
                "miring {miring} terdeteksi {terdeteksi}"
            );
        }
        // Halaman lurus tidak menghasilkan sudut untuk diputar.
        let abu = abu_teks_miring(1240, 1754, 0.0);
        let (kecil, lebar, tinggi) = perkecil_abu(&abu, 1240, 1754);
        assert_eq!(deteksi_sudut(&kecil, lebar, tinggi), None);
        // Halaman kosong/putih juga tidak.
        assert_eq!(deteksi_sudut(&vec![255u8; 800 * 1000], 800, 1000), None);
    }

    #[test]
    fn scan_miring_diluruskan_byte_gambar_utuh() {
        let (pdf, jpeg) = pdf_scan_contoh(2.0);
        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 1);
        assert_eq!(hasil.peringatan, None);
        // Koreksi teks miring searah jarum jam adalah rotasi
        // berlawanan jarum jam: b = 0,99·sin(2°) positif.
        let b = b_matriks_pertama(&hasil.pdf);
        assert!(b > 0.02 && b < 0.05, "b matriks {b}");
        // Byte JPEG asli utuh di hasil (tanpa rasterisasi ulang).
        assert!(
            hasil
                .pdf
                .windows(jpeg.len())
                .any(|jendela| jendela == jpeg.as_slice()),
            "byte gambar asli berubah"
        );

        let (pdf, _) = pdf_scan_contoh(-1.5);
        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 1);
        let b = b_matriks_pertama(&hasil.pdf);
        assert!(b < -0.015 && b > -0.04, "b matriks {b}");
    }

    #[test]
    fn scan_lurus_tidak_diputar_byte_sama() {
        let (pdf, _) = pdf_scan_contoh(0.0);
        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 0);
        assert_eq!(hasil.peringatan, None);
        assert_eq!(hasil.pdf, pdf);
    }

    #[test]
    fn halaman_teks_digital_tidak_disentuh() {
        // Halaman teks digital tanpa gambar besar: banyak operator Tj.
        let mut doc = Document::with_version("1.7");
        let pages_id = doc.new_object_id();
        let mut isi = String::from("BT /F1 12 Tf 50 800 Td ");
        for _ in 0..40 {
            isi.push_str("(Baris teks digital yang cukup panjang untuk halaman ini) Tj 0 -16 Td ");
        }
        isi.push_str("ET");
        let konten_id = doc.add_object(Stream::new(dictionary! {}, isi.into_bytes()));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Resources" => dictionary! {
                "Font" => dictionary! {
                    "F1" => dictionary! {
                        "Type" => "Font",
                        "Subtype" => "Type1",
                        "BaseFont" => "Helvetica",
                    },
                },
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
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();

        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 0);
        assert_eq!(hasil.peringatan, None);
        assert_eq!(hasil.pdf, pdf);
    }

    #[test]
    fn berkas_bertanda_tangan_dilewati() {
        // Scan miring plus kamus tanda tangan sintetis (pola yang sama
        // dengan test kompres_pdf): guard keputusan deskew melewati
        // berkas ini seluruhnya.
        let (pdf, _) = pdf_scan_contoh(2.0);
        let mut doc = Document::load_mem(&pdf).unwrap();
        doc.add_object(dictionary! {
            "Type" => "Sig",
            "Filter" => "Adobe.PPKLite",
            "ByteRange" => vec![0.into(), 100.into(), 200.into(), 300.into()],
        });
        let mut bertanda = Vec::new();
        doc.save_to(&mut bertanda).unwrap();
        assert!(pdf_bertanda_tangan(&bertanda));

        let hasil = deskew_pdf(&bertanda, None);
        assert_eq!(hasil.halaman_dideskew, 0);
        assert_eq!(hasil.pdf, bertanda);
        assert!(
            hasil
                .peringatan
                .as_deref()
                .is_some_and(|p| p.contains("agar tanda tangan tetap valid")),
            "{:?}",
            hasil.peringatan
        );
    }

    #[test]
    fn scan_jbig2_miring_diluruskan_byte_gambar_utuh() {
        // Kasus laporan user: NPHD dengan gambar JBIG2Decode dulu
        // dilewati; sekarang terdeteksi dan diluruskan.
        let (page_info, generic) = jbig2_contoh();
        let mut jbig2 = page_info;
        jbig2.extend_from_slice(&generic);
        let pdf = pdf_scan_bilevel(
            jbig2.clone(),
            "JBIG2Decode",
            lopdf::Dictionary::new(),
            None,
            None,
        );
        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 1, "{:?}", hasil.peringatan);
        assert_eq!(hasil.peringatan, None);
        let b = b_matriks_pertama(&hasil.pdf);
        assert!(b > 0.02 && b < 0.05, "b matriks {b}");
        assert!(
            hasil
                .pdf
                .windows(jbig2.len())
                .any(|jendela| jendela == jbig2.as_slice()),
            "byte gambar JBIG2 asli berubah"
        );
    }

    #[test]
    fn scan_jbig2_globals_terflate_diluruskan() {
        // Segmen page information dipindah ke JBIG2Globals
        // ter-FlateDecode; stream utama hanya generic region.
        let (page_info, generic) = jbig2_contoh();
        let pdf = pdf_scan_bilevel(
            generic,
            "JBIG2Decode",
            lopdf::Dictionary::new(),
            None,
            Some(page_info),
        );
        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 1, "{:?}", hasil.peringatan);
        assert_eq!(hasil.peringatan, None);
    }

    #[test]
    fn scan_ccitt_group4_miring_diluruskan() {
        let pdf = pdf_scan_bilevel(
            ccitt_group4_contoh(),
            "CCITTFaxDecode",
            dictionary! {
                "K" => -1,
                "Columns" => 620,
                "Rows" => 840,
            },
            None,
            None,
        );
        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 1, "{:?}", hasil.peringatan);
        assert_eq!(hasil.peringatan, None);
        let b = b_matriks_pertama(&hasil.pdf);
        assert!(b > 0.02 && b < 0.05, "b matriks {b}");

        // Polaritas terbalik ganda: BlackIs1=true membalik nilai
        // sampel, array Decode [1 0] membaliknya lagi, gambar yang
        // terbaca tetap teks hitam di latar putih.
        let pdf = pdf_scan_bilevel(
            ccitt_group4_contoh(),
            "CCITTFaxDecode",
            dictionary! {
                "K" => -1,
                "Columns" => 620,
                "Rows" => 840,
                "BlackIs1" => true,
            },
            Some(vec![1.into(), 0.into()]),
            None,
        );
        let hasil = deskew_pdf(&pdf, None);
        assert_eq!(hasil.halaman_dideskew, 1, "{:?}", hasil.peringatan);
        assert_eq!(hasil.peringatan, None);
    }

    #[test]
    fn gambar_bilevel_rusak_jadi_peringatan_bukan_gagal() {
        // Stream CCITT/JBIG2 rusak: halaman dilewati dengan
        // peringatan, generate tidak gagal, byte asli utuh.
        for filter in ["CCITTFaxDecode", "JBIG2Decode"] {
            let params = if filter == "CCITTFaxDecode" {
                dictionary! { "K" => -1, "Columns" => 620, "Rows" => 840 }
            } else {
                lopdf::Dictionary::new()
            };
            let pdf = pdf_scan_bilevel(vec![0u8; 4096], filter, params, None, None);
            let hasil = deskew_pdf(&pdf, None);
            assert_eq!(hasil.halaman_dideskew, 0, "{filter}");
            assert_eq!(hasil.pdf, pdf, "{filter}");
            assert!(
                hasil
                    .peringatan
                    .as_deref()
                    .is_some_and(|p| p.contains(filter)),
                "{filter}: {:?}",
                hasil.peringatan
            );
        }
    }

    #[test]
    fn halaman_terpilih_saja_yang_dideskew() {
        // Dua halaman scan miring; hanya halaman kedua dipilih.
        let (satu, _) = pdf_scan_contoh(2.0);
        let mut doc = Document::load_mem(&satu).unwrap();
        let page_id = *doc.get_pages().values().next().unwrap();
        let halaman_kedua = doc.add_object(doc.get_object(page_id).unwrap().clone());
        let pages_id = doc
            .get_object(page_id)
            .unwrap()
            .as_dict()
            .unwrap()
            .get(b"Parent")
            .unwrap()
            .as_reference()
            .unwrap();
        let pages = doc.get_object_mut(pages_id).unwrap().as_dict_mut().unwrap();
        pages.set(
            "Kids",
            vec![Object::Reference(page_id), Object::Reference(halaman_kedua)],
        );
        pages.set("Count", 2);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();

        let hasil = deskew_pdf(&pdf, Some(&[1]));
        assert_eq!(hasil.halaman_dideskew, 1);
        let hasil_semua = deskew_pdf(&pdf, None);
        assert_eq!(hasil_semua.halaman_dideskew, 2);
    }
}
