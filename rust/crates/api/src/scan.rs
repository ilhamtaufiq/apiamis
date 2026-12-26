//! `POST /api/scan/halaman` — ubah foto satu halaman menjadi hasil seperti
//! scan: empat sudut kertas dideteksi model DocAligner LCNet100 (ONNX,
//! inferensi CPU di dalam proses ini lewat crate `ort`), kertas dipotong
//! dan diluruskan dengan warp perspektif, pencahayaan diratakan, kertas
//! diputihkan, dan teks ditajamkan. Yang dikembalikan hanya kertasnya,
//! tanpa objek lain di latar. Tidak ada layanan scan terpisah.
//!
//! Bobot model ada di `models/docaligner-lcnet100.onnx` di repo (lihat
//! `models/NOTICE.md` untuk sumber, lisensi, dan checksum); path bisa
//! dioverride env `SCAN_MODEL_PATH`. Model dimuat sekali secara lazy
//! (pool session sejumlah konkurensi) dan dipanaskan saat startup dari
//! `main.rs`; bila gagal dimuat, endpoint membalas 503 dan fitur lain
//! tetap hidup. `GET /api/health` melaporkan status termuatnya.
//!
//! Body multipart:
//! - `image` (wajib; `file` diterima sebagai alias): gambar JPEG/PNG maks
//!   5 MiB. Klien mengompres dulu (sisi panjang 2480px, JPEG q85).
//! - `mode` (opsional): `warna` (bawaan), `abu`, atau `hitam-putih`.
//! - `corners` (opsional): JSON 4 titik `[x, y]` ternormalisasi 0..1,
//!   urutan kiri-atas, kanan-atas, kanan-bawah, kiri-bawah, untuk koreksi
//!   manual; bila ada, deteksi sudut dilewati.
//!
//! Respons sukses: JPEG hasil bersih (sisi panjang maks 2480px, q85)
//! dengan header `X-Scan-Deteksi-Ms`, `X-Scan-Warp-Ms`, `X-Scan-Rapi-Ms`,
//! `X-Scan-Total-Ms`, `X-Scan-Model`, `X-Scan-Confidence`, dan
//! `X-Scan-Sudut` (JSON 4 sudut ternormalisasi). Galat berbentuk
//! `{"message": "...", "kode": "..."}`: 413 terlalu besar, 422 gambar/
//! mode/corners tidak valid, 422 `dokumen_tidak_terdeteksi` (pesannya bisa
//! ditampilkan UI untuk foto ulang), 429 sibuk/rate, 503 model gagal
//! dimuat, 504 timeout.
//!
//! Perlindungan mengikuti pola OCR tesseract: semafor global sendiri
//! (terpisah dari VLM/tesseract, ukuran env `SCAN_KONKURENSI` bawaan 4)
//! dan rate limit per user dengan kunci sendiri; kelebihan ditolak 429
//! tanpa antre panjang. Kuota rate longgar untuk scan berlanjut belasan
//! halaman. Inferensi dan proses gambar berjalan di `spawn_blocking`.
//! Berkas tidak disimpan dan isi dokumen tidak dicatat; log hanya status,
//! mode, ukuran, dan waktu proses.
//!
//! Catatan tahap ini: sudut hasil model tidak di-snap ke tepi klasik
//! (kontur) karena error sudut model pada benchmark sudah kecil dan snap
//! berisiko menggeser sudut pada latar kontras rendah. UVDoc untuk
//! halaman melengkung belum masuk; itu tahap berikut.

use std::io::Cursor;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    extract::{Multipart, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage};
use serde_json::{json, Value};
use shared::ApiError;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{media, ratelimit::Limiter, require_auth, AppState};

/// Batas body: berkas 5 MiB + ruang bagian multipart lain.
pub const BODY_LIMIT: usize = 5 * 1024 * 1024 + 1024 * 1024;
/// Ukuran maksimum gambar per halaman (5 MiB).
const MAKS_FILE_BYTES: usize = 5 * 1024 * 1024;
/// Resolusi maksimum gambar masuk; di atas ini ditolak sebelum decode penuh.
const MAKS_PIKSEL: u64 = 40_000_000;
/// Permintaan maksimum per user dalam satu jendela rate limit. Satu sesi
/// scan berlanjut bisa belasan halaman plus pengulangan, jadi jauh lebih
/// longgar dari kuota OCR.
const RATE_MAKS: usize = 120;
/// Jendela rate limit per user.
const RATE_JENDELA: Duration = Duration::from_secs(5 * 60);
/// Timeout satu halaman termasuk antre pool session. Proses normal di
/// bawah satu detik; batas ini hanya untuk proses yang macet.
const TIMEOUT_PROSES: Duration = Duration::from_secs(45);
/// Sisi panjang hasil scan maksimum.
const SISI_PANJANG_MAKS: u32 = 2480;
/// Sisi panjang hasil scan minimum (foto jauh tetap terbaca); hasil tidak
/// di-upscale melewati batas ini.
const SISI_PANJANG_MIN: u32 = 1600;
/// Ambang kepercayaan deteksi. Pada benchmark sintetis 16 kasus, rata-rata
/// kepercayaan LCNet100 berkisar 0,91-0,95; foto bukan dokumen jauh di
/// bawah itu. Ambang longgar supaya foto asli yang sulit tetap dicoba,
/// sedangkan quad yang jelas bukan kertas ditolak cek geometri.
const CONF_RATA_MIN: f32 = 0.45;
const CONF_SUDUT_MIN: f32 = 0.25;
/// Rasio panjang/lebar format kertas yang dikenal: A4, F4, Letter.
const RASIO_FORMAT: [f32; 3] = [297.0 / 210.0, 330.0 / 215.0, 279.4 / 215.9];

/// Galat scan dengan kode yang bisa dibedakan UI dari galat 422 lain.
#[derive(Debug)]
struct GalatScan {
    status: StatusCode,
    kode: &'static str,
    pesan: String,
}

impl GalatScan {
    fn new(status: StatusCode, kode: &'static str, pesan: impl Into<String>) -> Self {
        Self {
            status,
            kode,
            pesan: pesan.into(),
        }
    }
}

impl IntoResponse for GalatScan {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({ "message": self.pesan, "kode": self.kode })),
        )
            .into_response()
    }
}

fn galat_422(kode: &'static str, pesan: impl Into<String>) -> GalatScan {
    GalatScan::new(StatusCode::UNPROCESSABLE_ENTITY, kode, pesan)
}

/// Konkurensi scan dari env `SCAN_KONKURENSI`, bawaan 4, dibatasi 1..=16.
fn konkurensi() -> usize {
    std::env::var("SCAN_KONKURENSI")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 16)
}

/// Normalisasi `mode` dari form. Kosong berarti bawaan `warna`.
fn normalisasi_mode(raw: &str) -> Option<&'static str> {
    match raw.trim().to_lowercase().as_str() {
        "" | "warna" => Some("warna"),
        "abu" => Some("abu"),
        "hitam-putih" => Some("hitam-putih"),
        _ => None,
    }
}

/// Parse `corners` koreksi manual: JSON 4 titik `[x, y]` ternormalisasi
/// 0..1. `None` bila tidak valid; geometri bidang dicek setelah decode
/// karena butuh ukuran gambar.
fn parse_corners(raw: &str) -> Option<[(f32, f32); 4]> {
    let data: Value = serde_json::from_str(raw).ok()?;
    let titik = data.as_array()?;
    if titik.len() != 4 {
        return None;
    }
    let mut hasil = [(0.0f32, 0.0f32); 4];
    for (i, p) in titik.iter().enumerate() {
        let xy = p.as_array()?;
        if xy.len() != 2 {
            return None;
        }
        let mut pasangan = [0.0f32; 2];
        for (j, v) in xy.iter().enumerate() {
            let n = v.as_f64()?;
            if !n.is_finite() || !(-0.001..=1.001).contains(&n) {
                return None;
            }
            pasangan[j] = n.clamp(0.0, 1.0) as f32;
        }
        hasil[i] = (pasangan[0], pasangan[1]);
    }
    Some(hasil)
}

// --- Model DocAligner (ort) ---

/// Path model: env `SCAN_MODEL_PATH` bila diisi; selain itu kandidat
/// pertama yang ada dari `models/...` relatif direktori kerja (image
/// Docker dan jalan dari akar repo) dan relatif folder repo saat
/// pengembangan (`rust/crates/api` ke akar repo). Bila tidak ada yang
/// ada, kandidat pertama dipakai supaya pesan galat menyebut path yang
/// diharapkan.
fn model_path() -> PathBuf {
    if let Ok(path) = std::env::var("SCAN_MODEL_PATH") {
        let path = path.trim();
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    let kandidat = [
        PathBuf::from("models/docaligner-lcnet100.onnx"),
        PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../models/docaligner-lcnet100.onnx"
        )),
    ];
    for path in &kandidat {
        if path.is_file() {
            return path.clone();
        }
    }
    kandidat[0].clone()
}

/// Pool session ONNX. `Session::run` di crate `ort` butuh `&mut`, jadi
/// konkurensi dicapai dengan beberapa session (model hanya 4,6 MB) yang
/// dipinjam bergantian, bukan satu session yang dikunci serial.
struct PoolModel {
    sesi: Mutex<Vec<ort::session::Session>>,
    tersedia: Condvar,
    nama: String,
}

impl PoolModel {
    /// Pinjam satu session, antre paling lama `batas`. `None` bila antre
    /// terlalu lama (pemanggil membalas 429).
    fn pinjam(&self, batas: Duration) -> Option<ort::session::Session> {
        let mulai = Instant::now();
        let mut sesi = self.sesi.lock().unwrap();
        loop {
            if let Some(s) = sesi.pop() {
                return Some(s);
            }
            let sisa = batas.checked_sub(mulai.elapsed())?;
            let (guard, hasil) = self.tersedia.wait_timeout(sesi, sisa).unwrap();
            sesi = guard;
            if hasil.timed_out() && sesi.is_empty() {
                return None;
            }
        }
    }

    fn kembalikan(&self, sesi: ort::session::Session) {
        self.sesi.lock().unwrap().push(sesi);
        self.tersedia.notify_one();
    }
}

/// Path library ONNX Runtime yang dimuat dinamis: env `ORT_DYLIB_PATH`
/// bila diisi; selain itu lokasi image Docker, lalu nama library saja
/// (dicari loader sistem) untuk pengembangan lokal.
fn dylib_path() -> PathBuf {
    if let Ok(path) = std::env::var("ORT_DYLIB_PATH") {
        let path = path.trim();
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    let bawaan_image = PathBuf::from("/usr/local/lib/libonnxruntime.so");
    if bawaan_image.is_file() {
        return bawaan_image;
    }
    PathBuf::from("libonnxruntime.so")
}

fn muat_pool() -> Result<Arc<PoolModel>, String> {
    let path = model_path();
    let dylib = dylib_path();
    let env = ort::init_from(&dylib)
        .map_err(|e| {
            format!(
                "library ONNX Runtime gagal dimuat dari {}: {e}",
                dylib.display()
            )
        })?
        .with_name("apiamis-scan")
        .with_telemetry(false)
        .build()
        .map_err(|e| format!("environment ONNX Runtime gagal dibuat: {e}"))?;
    let jumlah = konkurensi();
    let mut sesi = Vec::with_capacity(jumlah);
    for _ in 0..jumlah {
        let gagal = |e: ort::Error| format!("model scan gagal dimuat dari {}: {e}", path.display());
        let session = ort::session::Session::builder(&env)
            .map_err(|e| gagal(e.into()))?
            .with_intra_threads(2)
            .map_err(|e| gagal(e.into()))?
            .with_inter_threads(1)
            .map_err(|e| gagal(e.into()))?
            .commit_from_file(&path)
            .map_err(gagal)?;
        sesi.push(session);
    }
    let nama = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "docaligner-lcnet100".to_string());
    tracing::info!(
        model = %nama,
        path = %path.display(),
        session = jumlah,
        "model scan dokumen termuat"
    );
    Ok(Arc::new(PoolModel {
        sesi: Mutex::new(sesi),
        tersedia: Condvar::new(),
        nama,
    }))
}

static POOL_MODEL: OnceLock<Result<Arc<PoolModel>, String>> = OnceLock::new();

/// Pool model global, dimuat sekali pada pemakaian pertama (atau saat
/// startup lewat [`panaskan_model`]). Kegagalan load diingat supaya
/// endpoint konsisten membalas 503 tanpa mencoba load berulang-ulang.
fn pool_model() -> Result<Arc<PoolModel>, String> {
    POOL_MODEL
        .get_or_init(|| {
            let hasil = muat_pool();
            if let Err(e) = &hasil {
                tracing::warn!(error = %e, "model scan dokumen tidak tersedia, endpoint scan membalas 503");
            }
            hasil
        })
        .clone()
}

/// Muat model di awal (dipanggil dari `main.rs` di thread blocking) supaya
/// kegagalan load terlihat di log startup, bukan menunggu permintaan
/// pertama. Tidak pernah menggagalkan startup apiamis.
pub fn panaskan_model() {
    let _ = pool_model();
}

/// Status model untuk `/api/health` tanpa memicu load: `None` bila belum
/// pernah dimuat, `Some(true)` termuat, `Some(false)` gagal dimuat.
pub fn status_model() -> Option<bool> {
    POOL_MODEL.get().map(|hasil| hasil.is_ok())
}

/// Urutkan empat titik menjadi kiri-atas, kanan-atas, kanan-bawah,
/// kiri-bawah (cara yang sama dengan benchmark: jumlah dan selisih
/// koordinat terkecil/terbesar).
fn urutkan_quad(pts: [(f32, f32); 4]) -> [(f32, f32); 4] {
    let idx = |f: &dyn Fn(&(f32, f32)) -> f32, maks: bool| {
        let mut terbaik = 0;
        for i in 1..4 {
            if (maks && f(&pts[i]) > f(&pts[terbaik])) || (!maks && f(&pts[i]) < f(&pts[terbaik])) {
                terbaik = i;
            }
        }
        terbaik
    };
    [
        pts[idx(&|(x, y)| x + y, false)],
        pts[idx(&|(x, y)| y - x, false)],
        pts[idx(&|(x, y)| x + y, true)],
        pts[idx(&|(x, y)| y - x, true)],
    ]
}

fn luas_quad(quad: &[(f32, f32); 4]) -> f32 {
    let mut luas = 0.0f32;
    for i in 0..4 {
        let (x1, y1) = quad[i];
        let (x2, y2) = quad[(i + 1) % 4];
        luas += x1 * y2 - x2 * y1;
    }
    (luas / 2.0).abs()
}

fn jarak(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

/// Cek quad masuk akal sebagai selembar kertas: di dalam frame (boleh
/// sedikit keluar), luas wajar, cembung, dan sisi terpendek tidak sangat
/// pendek dibanding sisi terpanjang.
fn quad_wajar(quad: &[(f32, f32); 4], w: u32, h: u32, luas_min: f32) -> bool {
    let (wf, hf) = (w as f32, h as f32);
    if quad.iter().any(|(x, y)| !x.is_finite() || !y.is_finite()) {
        return false;
    }
    if quad
        .iter()
        .any(|(x, y)| *x < -0.08 * wf || *x > 1.08 * wf || *y < -0.08 * hf || *y > 1.08 * hf)
    {
        return false;
    }
    let luas = luas_quad(quad);
    if luas < luas_min * wf * hf || luas > 1.02 * wf * hf {
        return false;
    }
    // Cembung: semua belokan searah (tanda cross product sama).
    let mut tanda = 0.0f32;
    for i in 0..4 {
        let a = quad[i];
        let b = quad[(i + 1) % 4];
        let c = quad[(i + 2) % 4];
        let cross = (b.0 - a.0) * (c.1 - b.1) - (b.1 - a.1) * (c.0 - b.0);
        if cross.abs() < f32::EPSILON {
            return false;
        }
        if tanda == 0.0 {
            tanda = cross.signum();
        } else if cross.signum() != tanda {
            return false;
        }
    }
    let sisi: Vec<f32> = (0..4).map(|i| jarak(quad[i], quad[(i + 1) % 4])).collect();
    let terpendek = sisi.iter().copied().fold(f32::INFINITY, f32::min);
    let terpanjang = sisi.iter().copied().fold(0.0f32, f32::max);
    terpendek >= 0.12 * terpanjang && terpendek >= 40.0
}

/// Deteksi empat sudut dengan DocAligner. Preprocessing dan
/// postprocessing mengikuti benchmark yang terbukti: gambar di-resize
/// 256x256, dinormalisasi 0..1 urutan kanal RGB (NCHW); sudut diambil
/// dari puncak tiap kanal heatmap 128x128 dengan soft-argmax lokal 5x5
/// untuk ketelitian subpiksel. Mengembalikan quad piksel terurut dan
/// kepercayaan per sudut.
fn deteksi_sudut(
    pool: &PoolModel,
    img: &RgbImage,
) -> Result<([(f32, f32); 4], [f32; 4]), GalatScan> {
    let (w, h) = img.dimensions();
    let kecil = image::imageops::resize(img, 256, 256, image::imageops::FilterType::Triangle);
    let mut data = vec![0.0f32; 3 * 256 * 256];
    for (i, piksel) in kecil.pixels().enumerate() {
        for kanal in 0..3 {
            data[kanal * 256 * 256 + i] = piksel[kanal] as f32 / 255.0;
        }
    }
    let tensor =
        ort::value::Tensor::from_array((vec![1usize, 3, 256, 256], data)).map_err(|e| {
            GalatScan::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "galat_server",
                format!("tensor masukan model gagal dibuat: {e}"),
            )
        })?;

    let mut sesi = pool.pinjam(Duration::from_secs(10)).ok_or_else(|| {
        GalatScan::new(
            StatusCode::TOO_MANY_REQUESTS,
            "sibuk",
            "layanan scan sedang sibuk, coba lagi sebentar lagi",
        )
    })?;
    // Keluaran meminjam session, jadi heatmap disalin keluar di dalam
    // blok ini dan session selalu dikembalikan ke pool sesudahnya,
    // termasuk pada jalur galat.
    let hasil_heatmap: Result<Vec<f32>, GalatScan> = (|| {
        let keluaran = sesi.run(ort::inputs![tensor]).map_err(|e| {
            GalatScan::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "galat_server",
                format!("inferensi model scan gagal: {e}"),
            )
        })?;
        let (bentuk, data) = keluaran[0].try_extract_tensor::<f32>().map_err(|e| {
            GalatScan::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "galat_server",
                format!("keluaran model scan tidak terbaca: {e}"),
            )
        })?;
        let dims: Vec<i64> = bentuk.iter().copied().collect();
        if dims.len() != 4 || dims[1] != 4 || dims[2] != 128 || dims[3] != 128 {
            return Err(GalatScan::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "galat_server",
                format!("bentuk keluaran model scan tidak dikenal: {dims:?}"),
            ));
        }
        Ok(data.to_vec())
    })();
    pool.kembalikan(sesi);
    let heatmap = hasil_heatmap?;

    let mut titik = [(0.0f32, 0.0f32); 4];
    let mut conf = [0.0f32; 4];
    for kanal in 0..4 {
        let hm = &heatmap[kanal * 128 * 128..(kanal + 1) * 128 * 128];
        let (mut puncak, mut nilai_puncak) = (0usize, f32::NEG_INFINITY);
        for (i, v) in hm.iter().enumerate() {
            if *v > nilai_puncak {
                nilai_puncak = *v;
                puncak = i;
            }
        }
        let (py, px) = ((puncak / 128) as i32, (puncak % 128) as i32);
        // Soft-argmax lokal 5x5 di sekitar puncak.
        let (mut jumlah, mut cx, mut cy) = (0.0f64, 0.0f64, 0.0f64);
        for y in (py - 2).max(0)..=(py + 2).min(127) {
            for x in (px - 2).max(0)..=(px + 2).min(127) {
                let v = hm[(y * 128 + x) as usize] as f64;
                let bobot = ((v - nilai_puncak as f64) * 18.0).exp();
                jumlah += bobot;
                cx += bobot * x as f64;
                cy += bobot * y as f64;
            }
        }
        let (cx, cy) = (cx / jumlah, cy / jumlah);
        titik[kanal] = (
            ((cx + 0.5) / 128.0 * w as f64) as f32,
            ((cy + 0.5) / 128.0 * h as f64) as f32,
        );
        conf[kanal] = nilai_puncak;
    }
    Ok((urutkan_quad(titik), conf))
}

/// Ukuran hasil warp: rasio di-snap ke A4/F4/Letter bila dekat (selisih
/// relatif sampai 20%, karena perspektif foto memampatkan rasio tampak
/// kertas sehingga toleransi sempit hampir tidak pernah kena dan teks
/// hasil warp melebar); dokumen yang rasionya jauh dari format kertas
/// memakai rasio tampak apa adanya. Sisi panjang dibatasi 2480px.
fn ukuran_keluaran(quad: &[(f32, f32); 4]) -> (u32, u32) {
    let lebar = (jarak(quad[0], quad[1]) + jarak(quad[3], quad[2])) / 2.0;
    let tinggi = (jarak(quad[0], quad[3]) + jarak(quad[1], quad[2])) / 2.0;
    let lebar = lebar.max(1.0);
    let tinggi = tinggi.max(1.0);
    let potret = tinggi >= lebar;
    let mut rasio = if potret {
        tinggi / lebar
    } else {
        lebar / tinggi
    };
    let terdekat = RASIO_FORMAT
        .iter()
        .copied()
        .min_by(|a, b| {
            ((a - rasio) / a)
                .abs()
                .partial_cmp(&((b - rasio) / b).abs())
                .unwrap()
        })
        .unwrap();
    if (terdekat - rasio).abs() / terdekat <= 0.20 {
        rasio = terdekat;
    }
    let sisi_panjang =
        (lebar.max(tinggi).round() as u32).clamp(SISI_PANJANG_MIN, SISI_PANJANG_MAKS);
    let sisi_pendek = ((sisi_panjang as f32 / rasio).round() as u32).max(1);
    if potret {
        (sisi_pendek, sisi_panjang)
    } else {
        (sisi_panjang, sisi_pendek)
    }
}

/// Selesaikan homografi yang memetakan titik tujuan ke titik sumber
/// (pemetaan terbalik untuk warp): 8 persamaan linear dari 4 pasangan
/// titik, diselesaikan dengan eliminasi Gauss. `None` bila singular.
fn homografi_tujuan_ke_sumber(
    tujuan: &[(f32, f32); 4],
    sumber: &[(f32, f32); 4],
) -> Option<[f64; 8]> {
    // Untuk tiap pasangan (x, y) -> (u, v):
    //   a x + b y + c - u (g x + h y) = u
    //   d x + e y + f - v (g x + h y) = v
    let mut m = [[0.0f64; 9]; 8];
    for i in 0..4 {
        let (x, y) = (tujuan[i].0 as f64, tujuan[i].1 as f64);
        let (u, v) = (sumber[i].0 as f64, sumber[i].1 as f64);
        m[2 * i] = [x, y, 1.0, 0.0, 0.0, 0.0, -u * x, -u * y, u];
        m[2 * i + 1] = [0.0, 0.0, 0.0, x, y, 1.0, -v * x, -v * y, v];
    }
    for kolom in 0..8 {
        // Pivot parsial.
        let mut pivot = kolom;
        for baris in kolom + 1..8 {
            if m[baris][kolom].abs() > m[pivot][kolom].abs() {
                pivot = baris;
            }
        }
        if m[pivot][kolom].abs() < 1e-12 {
            return None;
        }
        m.swap(kolom, pivot);
        let pembagi = m[kolom][kolom];
        for j in kolom..9 {
            m[kolom][j] /= pembagi;
        }
        for baris in 0..8 {
            if baris != kolom && m[baris][kolom] != 0.0 {
                let faktor = m[baris][kolom];
                for j in kolom..9 {
                    m[baris][j] -= faktor * m[kolom][j];
                }
            }
        }
    }
    Some([
        m[0][8], m[1][8], m[2][8], m[3][8], m[4][8], m[5][8], m[6][8], m[7][8],
    ])
}

/// Warp perspektif quad kertas menjadi persegi panjang, sampling bilinear
/// dengan tepi direplikasi (koordinat di-clamp ke dalam gambar).
fn warp(img: &RgbImage, quad: &[(f32, f32); 4]) -> RgbImage {
    let (w_keluar, h_keluar) = ukuran_keluaran(quad);
    let tujuan = [
        (0.0, 0.0),
        (w_keluar as f32 - 1.0, 0.0),
        (w_keluar as f32 - 1.0, h_keluar as f32 - 1.0),
        (0.0, h_keluar as f32 - 1.0),
    ];
    let h = homografi_tujuan_ke_sumber(&tujuan, quad)
        .expect("quad yang lolos quad_wajar tidak singular");
    let (w, tinggi) = img.dimensions();
    let mentah = img.as_raw();
    let mut keluar = RgbImage::new(w_keluar, h_keluar);
    let keluar_mentah = keluar.as_mut();
    for y in 0..h_keluar {
        for x in 0..w_keluar {
            let (xf, yf) = (x as f64, y as f64);
            let penyebut = h[6] * xf + h[7] * yf + 1.0;
            let u = ((h[0] * xf + h[1] * yf + h[2]) / penyebut) as f32;
            let v = ((h[3] * xf + h[4] * yf + h[5]) / penyebut) as f32;
            let u = u.clamp(0.0, w as f32 - 1.0);
            let v = v.clamp(0.0, tinggi as f32 - 1.0);
            let (x0, y0) = (u.floor() as u32, v.floor() as u32);
            let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(tinggi - 1));
            let (fx, fy) = (u - x0 as f32, v - y0 as f32);
            let idx = |px: u32, py: u32, kanal: usize| {
                mentah[((py * w + px) * 3) as usize + kanal] as f32
            };
            let dasar = ((y * w_keluar + x) * 3) as usize;
            for kanal in 0..3 {
                let atas = idx(x0, y0, kanal) * (1.0 - fx) + idx(x1, y0, kanal) * fx;
                let bawah = idx(x0, y1, kanal) * (1.0 - fx) + idx(x1, y1, kanal) * fx;
                keluar_mentah[dasar + kanal] =
                    (atas * (1.0 - fy) + bawah * fy).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    keluar
}

/// Box blur separabel pada data mentah `kanal` kanal, tepi di-clamp.
/// Dipakai berurutan beberapa kali sebagai pendekatan Gaussian.
fn box_blur(data: &[u8], w: u32, h: u32, kanal: usize, radius: u32) -> Vec<u8> {
    if radius == 0 {
        return data.to_vec();
    }
    let (w, h, r) = (w as i32, h as i32, radius as i32);
    let lebar_jendela = (2 * r + 1) as u32;
    let mut antara = vec![0u8; data.len()];
    // Horizontal.
    for y in 0..h {
        for k in 0..kanal {
            let mut jumlah: u32 = 0;
            for x in -r..=r {
                let px = x.clamp(0, w - 1);
                jumlah += data[((y * w + px) as usize) * kanal + k] as u32;
            }
            for x in 0..w {
                antara[((y * w + x) as usize) * kanal + k] =
                    ((jumlah + lebar_jendela / 2) / lebar_jendela) as u8;
                let keluar = (x - r).clamp(0, w - 1);
                let masuk = (x + r + 1).clamp(0, w - 1);
                jumlah -= data[((y * w + keluar) as usize) * kanal + k] as u32;
                jumlah += data[((y * w + masuk) as usize) * kanal + k] as u32;
            }
        }
    }
    // Vertikal.
    let mut keluar = vec![0u8; data.len()];
    for x in 0..w {
        for k in 0..kanal {
            let mut jumlah: u32 = 0;
            for y in -r..=r {
                let py = y.clamp(0, h - 1);
                jumlah += antara[((py * w + x) as usize) * kanal + k] as u32;
            }
            for y in 0..h {
                keluar[((y * w + x) as usize) * kanal + k] =
                    ((jumlah + lebar_jendela / 2) / lebar_jendela) as u8;
                let keluar_y = (y - r).clamp(0, h - 1);
                let masuk_y = (y + r + 1).clamp(0, h - 1);
                jumlah -= antara[((keluar_y * w + x) as usize) * kanal + k] as u32;
                jumlah += antara[((masuk_y * w + x) as usize) * kanal + k] as u32;
            }
        }
    }
    keluar
}

/// Ratakan pencahayaan data mentah: bagi gambar dengan latar hasil blur
/// besar (dihitung di ukuran seperempat lalu diperbesar lagi), sehingga
/// kertas mendekati putih merata dan bayangan gradasi hilang. Skala 245
/// menyisakan sedikit nada kertas, tidak memutihkan sampai jenuh.
fn ratakan(data: &[u8], w: u32, h: u32, kanal: usize) -> Vec<u8> {
    let (kw, kh) = ((w / 4).max(1), (h / 4).max(1));
    let kecil: Vec<u8> = if kanal == 3 {
        let img = RgbImage::from_raw(w, h, data.to_vec()).expect("ukuran data cocok");
        image::imageops::resize(&img, kw, kh, image::imageops::FilterType::Triangle).into_raw()
    } else {
        let img = image::GrayImage::from_raw(w, h, data.to_vec()).expect("ukuran data cocok");
        image::imageops::resize(&img, kw, kh, image::imageops::FilterType::Triangle).into_raw()
    };
    let mut latar_kecil = kecil;
    for _ in 0..3 {
        latar_kecil = box_blur(&latar_kecil, kw, kh, kanal, 12);
    }
    let latar: Vec<u8> = if kanal == 3 {
        let img = RgbImage::from_raw(kw, kh, latar_kecil).expect("ukuran data cocok");
        image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle).into_raw()
    } else {
        let img = image::GrayImage::from_raw(kw, kh, latar_kecil).expect("ukuran data cocok");
        image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle).into_raw()
    };
    data.iter()
        .zip(latar.iter())
        .map(|(piksel, latar)| {
            ((*piksel as f32) * 245.0 / (*latar as f32).max(1.0))
                .round()
                .clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// Tajamkan teks dengan unsharp mask ringan: 1,4 x gambar - 0,4 x blur.
fn tajamkan(data: &[u8], w: u32, h: u32, kanal: usize) -> Vec<u8> {
    let blur = box_blur(data, w, h, kanal, 2);
    data.iter()
        .zip(blur.iter())
        .map(|(piksel, blur)| {
            (1.4 * *piksel as f32 - 0.4 * *blur as f32)
                .round()
                .clamp(0.0, 255.0) as u8
        })
        .collect()
}

fn ke_abu(img: &RgbImage) -> Vec<u8> {
    img.pixels()
        .map(|p| {
            (0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32)
                .round()
                .clamp(0.0, 255.0) as u8
        })
        .collect()
}

/// Threshold adaptif mode hitam-putih: piksel lebih terang dari rata-rata
/// jendela 51x51 dikurangi 18 menjadi putih, selain itu hitam. Rata-rata
/// dihitung dengan integral image.
fn threshold_adaptif(abu: &[u8], w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let mut integral = vec![0u64; (w + 1) * (h + 1)];
    for y in 0..h {
        let mut jumlah_baris = 0u64;
        for x in 0..w {
            jumlah_baris += abu[y * w + x] as u64;
            integral[(y + 1) * (w + 1) + x + 1] = integral[y * (w + 1) + x + 1] + jumlah_baris;
        }
    }
    let r = 25i32;
    let mut keluar = vec![0u8; w * h];
    for y in 0..h as i32 {
        let y0 = (y - r).max(0) as usize;
        let y1 = (y + r + 1).min(h as i32) as usize;
        for x in 0..w as i32 {
            let x0 = (x - r).max(0) as usize;
            let x1 = (x + r + 1).min(w as i32) as usize;
            // Urutan kurung penting: pengurangan u64 berurutan bisa
            // underflow di tengah walaupun hasil akhirnya positif.
            let jumlah = (integral[y1 * (w + 1) + x1] + integral[y0 * (w + 1) + x0])
                - (integral[y0 * (w + 1) + x1] + integral[y1 * (w + 1) + x0]);
            let rata = jumlah as f32 / ((x1 - x0) * (y1 - y0)) as f32;
            keluar[y as usize * w + x as usize] =
                if abu[y as usize * w + x as usize] as f32 > rata - 18.0 {
                    255
                } else {
                    0
                };
        }
    }
    keluar
}

/// Rapikan hasil warp sesuai mode, kembalikan (data mentah, jumlah kanal).
fn rapikan(warped: &RgbImage, mode: &str) -> (Vec<u8>, usize) {
    let (w, h) = warped.dimensions();
    match mode {
        "hitam-putih" => {
            let abu = ke_abu(warped);
            let rata = ratakan(&abu, w, h, 1);
            (threshold_adaptif(&rata, w, h), 1)
        }
        "abu" => {
            let abu = ke_abu(warped);
            (tajamkan(&ratakan(&abu, w, h, 1), w, h, 1), 1)
        }
        _ => (tajamkan(&ratakan(warped.as_raw(), w, h, 3), w, h, 3), 3),
    }
}

fn encode_jpeg(data: &[u8], w: u32, h: u32, kanal: usize) -> Result<Vec<u8>, GalatScan> {
    let mut jpeg = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85);
    let tipe = if kanal == 3 {
        image::ExtendedColorType::Rgb8
    } else {
        image::ExtendedColorType::L8
    };
    use image::ImageEncoder;
    encoder.write_image(data, w, h, tipe).map_err(|e| {
        GalatScan::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "galat_server",
            format!("hasil scan gagal dibuat: {e}"),
        )
    })?;
    Ok(jpeg)
}

/// Decode JPEG/PNG dengan orientasi EXIF diterapkan. Dimensi dicek
/// sebelum decode penuh supaya gambar raksasa ditolak murah.
fn decode_gambar(bytes: &[u8]) -> Result<RgbImage, GalatScan> {
    let tidak_valid = || galat_422("gambar_tidak_valid", "gambar tidak bisa dibaca");
    let pembaca = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| tidak_valid())?;
    let mut decoder = pembaca.into_decoder().map_err(|_| tidak_valid())?;
    let (w, h) = decoder.dimensions();
    if w as u64 * h as u64 > MAKS_PIKSEL {
        return Err(galat_422(
            "gambar_tidak_valid",
            "resolusi gambar terlalu besar",
        ));
    }
    let orientasi = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder).map_err(|_| tidak_valid())?;
    img.apply_orientation(orientasi);
    Ok(img.to_rgb8())
}

#[derive(Debug)]
struct HasilScan {
    jpeg: Vec<u8>,
    deteksi_ms: f64,
    warp_ms: f64,
    rapi_ms: f64,
    model: String,
    confidence: f32,
    sudut: [(f32, f32); 4],
}

/// Pipeline satu halaman di thread blocking: decode, deteksi (atau
/// corners manual), warp, rapikan, encode.
fn proses_halaman(
    bytes: &[u8],
    mode: &str,
    corners: Option<[(f32, f32); 4]>,
) -> Result<HasilScan, GalatScan> {
    let img = decode_gambar(bytes)?;
    let (w, h) = img.dimensions();

    let mulai_deteksi = Instant::now();
    let (quad, confidence, nama_model) = match corners {
        Some(titik) => {
            let quad = titik.map(|(x, y)| (x * w as f32, y * h as f32));
            if !quad_wajar(&quad, w, h, 0.02) {
                return Err(galat_422(
                    "corners_tidak_valid",
                    "corners tidak membentuk bidang kertas yang wajar",
                ));
            }
            (quad, 1.0, "manual".to_string())
        }
        None => {
            let pool = pool_model().map_err(|e| {
                GalatScan::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "model_tidak_tersedia",
                    format!("model deteksi dokumen tidak tersedia: {e}"),
                )
            })?;
            let (quad, conf) = deteksi_sudut(&pool, &img)?;
            let rata = conf.iter().sum::<f32>() / 4.0;
            let terendah = conf.iter().copied().fold(f32::INFINITY, f32::min);
            if rata < CONF_RATA_MIN || terendah < CONF_SUDUT_MIN || !quad_wajar(&quad, w, h, 0.05) {
                return Err(galat_422(
                    "dokumen_tidak_terdeteksi",
                    "dokumen tidak terdeteksi, coba foto ulang dengan seluruh \
                     kertas terlihat dan latar yang kontras",
                ));
            }
            (quad, rata, pool.nama.clone())
        }
    };
    let deteksi_ms = mulai_deteksi.elapsed().as_secs_f64() * 1000.0;

    // Kecilkan quad hasil deteksi sedikit ke arah tengah supaya sisa
    // latar di tepi kertas tidak ikut terbawa. Corners manual persis.
    let quad_warp = if corners.is_some() {
        quad
    } else {
        let tengah = (
            quad.iter().map(|p| p.0).sum::<f32>() / 4.0,
            quad.iter().map(|p| p.1).sum::<f32>() / 4.0,
        );
        quad.map(|p| {
            (
                tengah.0 + (p.0 - tengah.0) * 0.9965,
                tengah.1 + (p.1 - tengah.1) * 0.9965,
            )
        })
    };

    let mulai_warp = Instant::now();
    let warped = warp(&img, &quad_warp);
    let warp_ms = mulai_warp.elapsed().as_secs_f64() * 1000.0;

    let mulai_rapi = Instant::now();
    let (data, kanal) = rapikan(&warped, mode);
    let (ww, wh) = warped.dimensions();
    let jpeg = encode_jpeg(&data, ww, wh, kanal)?;
    let rapi_ms = mulai_rapi.elapsed().as_secs_f64() * 1000.0;

    Ok(HasilScan {
        jpeg,
        deteksi_ms,
        warp_ms,
        rapi_ms,
        model: nama_model,
        confidence,
        sudut: quad.map(|(x, y)| (x / w as f32, y / h as f32)),
    })
}

/// Semafor global pembatas scan bersamaan, terpisah dari semafor OCR
/// VLM/tesseract supaya ketiganya tidak saling memblokir.
fn semafor() -> Arc<Semaphore> {
    static SEMAFOR: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEMAFOR
        .get_or_init(|| Arc::new(Semaphore::new(konkurensi())))
        .clone()
}

/// Ambil izin konkurensi tanpa antre; penuh → 429.
fn coba_izin(sem: Arc<Semaphore>) -> Result<OwnedSemaphorePermit, GalatScan> {
    sem.try_acquire_owned().map_err(|_| {
        GalatScan::new(
            StatusCode::TOO_MANY_REQUESTS,
            "sibuk",
            "layanan scan sedang sibuk, coba lagi sebentar lagi",
        )
    })
}

/// Rate limit per user memakai limiter bersama AppState; kelebihan → 429.
fn cek_rate(limiter: &Limiter, user_id: u64) -> Result<(), GalatScan> {
    limiter
        .hit(&format!("scan:{user_id}"), RATE_MAKS, RATE_JENDELA)
        .map_err(|detik| {
            GalatScan::new(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limit",
                format!(
                    "terlalu banyak permintaan scan (maks {RATE_MAKS} per 5 menit), coba lagi dalam {detik} detik"
                ),
            )
        })
}

pub async fn halaman(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Response, Response> {
    let mulai = Instant::now();
    let hasil = halaman_dalam(state, headers, &mut multipart, mulai).await;
    match &hasil {
        Ok((status, mode, masuk, keluar, _)) => {
            tracing::info!(
                status = status.as_u16(),
                mode = %mode,
                masuk,
                keluar,
                total_ms = mulai.elapsed().as_secs_f64() * 1000.0,
                "scan halaman"
            );
        }
        Err((galat, mode, masuk)) => {
            tracing::info!(
                status = galat.status.as_u16(),
                kode = galat.kode,
                mode = %mode,
                masuk,
                total_ms = mulai.elapsed().as_secs_f64() * 1000.0,
                "scan halaman gagal"
            );
        }
    }
    match hasil {
        Ok((_, _, _, _, respons)) => Ok(respons),
        Err((galat, _, _)) => Err(galat.into_response()),
    }
}

type HasilHandler =
    Result<(StatusCode, String, usize, usize, Response), (GalatScan, String, usize)>;

async fn halaman_dalam(
    state: AppState,
    headers: HeaderMap,
    multipart: &mut Multipart,
    mulai: Instant,
) -> HasilHandler {
    let mut mode_log = "warna".to_string();
    let mut masuk_log = 0usize;
    let bungkus = |galat: GalatScan, mode: &str, masuk: usize| (galat, mode.to_string(), masuk);

    let user = require_auth(&state, &headers)
        .await
        .map_err(|e: ApiError| {
            bungkus(
                GalatScan::new(e.status, "tidak_login", e.message),
                &mode_log,
                masuk_log,
            )
        })?;

    let mut file: Option<Vec<u8>> = None;
    let mut mode_raw = String::new();
    let mut corners_raw: Option<String> = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => {
                return Err(bungkus(
                    GalatScan::new(
                        StatusCode::BAD_REQUEST,
                        "multipart_tidak_valid",
                        format!("body multipart tidak terbaca: {e}"),
                    ),
                    &mode_log,
                    masuk_log,
                ));
            }
        };
        match field.name() {
            Some("image") | Some("file") => {
                let bytes = field.bytes().await.map_err(|e| {
                    bungkus(
                        GalatScan::new(
                            StatusCode::BAD_REQUEST,
                            "multipart_tidak_valid",
                            format!("gambar tidak terbaca: {e}"),
                        ),
                        &mode_log,
                        masuk_log,
                    )
                })?;
                masuk_log = bytes.len();
                file = Some(bytes.to_vec());
            }
            Some("mode") => {
                mode_raw = field.text().await.unwrap_or_default();
            }
            Some("corners") => {
                let teks = field.text().await.unwrap_or_default();
                if !teks.trim().is_empty() {
                    corners_raw = Some(teks);
                }
            }
            _ => {}
        }
    }

    let mode = match normalisasi_mode(&mode_raw) {
        Some(mode) => mode,
        None => {
            return Err(bungkus(
                galat_422(
                    "mode_tidak_valid",
                    "mode harus salah satu dari: warna, abu, hitam-putih",
                ),
                &mode_log,
                masuk_log,
            ));
        }
    };
    mode_log = mode.to_string();

    let corners = match &corners_raw {
        Some(raw) => match parse_corners(raw) {
            Some(corners) => Some(corners),
            None => {
                return Err(bungkus(
                    galat_422(
                        "corners_tidak_valid",
                        "corners harus JSON 4 titik [x, y] ternormalisasi 0 sampai 1",
                    ),
                    &mode_log,
                    masuk_log,
                ));
            }
        },
        None => None,
    };

    let bytes = match file {
        Some(bytes) if !bytes.is_empty() => bytes,
        _ => {
            return Err(bungkus(
                galat_422("gambar_tidak_valid", "gambar wajib ada"),
                &mode_log,
                masuk_log,
            ));
        }
    };
    if bytes.len() > MAKS_FILE_BYTES {
        return Err(bungkus(
            GalatScan::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "terlalu_besar",
                "gambar melebihi 5 MB, kompres dulu sebelum kirim",
            ),
            &mode_log,
            masuk_log,
        ));
    }
    if media::image_mime(&bytes).is_none() {
        return Err(bungkus(
            galat_422("gambar_tidak_valid", "gambar bukan JPEG/PNG"),
            &mode_log,
            masuk_log,
        ));
    }

    // Izin konkurensi dulu, baru rate limit, seperti OCR: penolakan 429
    // tidak menghabiskan kuota rate user. Izin dipegang sampai proses
    // selesai; bila timeout, tugas blocking yang tersisa dibatasi pool
    // session dan antre pinjamnya membalas 429 untuk permintaan lain.
    let _izin = coba_izin(semafor()).map_err(|e| bungkus(e, &mode_log, masuk_log))?;
    cek_rate(&state.limiter, user.user_id).map_err(|e| bungkus(e, &mode_log, masuk_log))?;

    let mode_proses = mode.to_string();
    let tugas = tokio::task::spawn_blocking(move || proses_halaman(&bytes, &mode_proses, corners));
    let hasil = match tokio::time::timeout(TIMEOUT_PROSES, tugas).await {
        Ok(Ok(hasil)) => hasil,
        Ok(Err(e)) => Err(GalatScan::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "galat_server",
            format!("proses scan gagal: {e}"),
        )),
        Err(_) => Err(GalatScan::new(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "proses scan melebihi batas waktu",
        )),
    };
    let hasil = hasil.map_err(|e| bungkus(e, &mode_log, masuk_log))?;

    let total_ms = mulai.elapsed().as_secs_f64() * 1000.0;
    let sudut_json = serde_json::to_string(
        &hasil
            .sudut
            .iter()
            .map(|(x, y)| {
                [
                    (x * 100_000.0).round() / 100_000.0,
                    (y * 100_000.0).round() / 100_000.0,
                ]
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_string());
    let keluar = hasil.jpeg.len();
    let respons = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header("x-scan-deteksi-ms", format!("{:.1}", hasil.deteksi_ms))
        .header("x-scan-warp-ms", format!("{:.1}", hasil.warp_ms))
        .header("x-scan-rapi-ms", format!("{:.1}", hasil.rapi_ms))
        .header("x-scan-total-ms", format!("{total_ms:.1}"))
        .header("x-scan-model", hasil.model.clone())
        .header("x-scan-confidence", format!("{:.3}", hasil.confidence))
        .header("x-scan-sudut", sudut_json)
        .body(axum::body::Body::from(hasil.jpeg))
        .expect("header respons scan valid");
    Ok((StatusCode::OK, mode_log, masuk_log, keluar, respons))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_dikenal_dan_tidak() {
        assert_eq!(normalisasi_mode(""), Some("warna"));
        assert_eq!(normalisasi_mode("warna"), Some("warna"));
        assert_eq!(normalisasi_mode(" Abu "), Some("abu"));
        assert_eq!(normalisasi_mode("HITAM-PUTIH"), Some("hitam-putih"));
        assert_eq!(normalisasi_mode("sepia"), None);
    }

    #[test]
    fn corners_valid_dan_tidak() {
        assert!(parse_corners("[[0.1,0.2],[0.9,0.15],[0.85,0.95],[0.12,0.9]]").is_some());
        assert!(parse_corners("[[0,0],[1,0],[1,1],[0,1]]").is_some());
        for raw in [
            "bukan json",
            "[[0,0],[1,0],[1,1]]",
            "[[0,0],[1,0],[1,1],[0]]",
            "[[0,0],[1.5,0],[1,1],[0,1]]",
            "[[0,0],[-0.5,0],[1,1],[0,1]]",
        ] {
            assert!(parse_corners(raw).is_none(), "{raw}");
        }
    }

    #[test]
    fn urutkan_quad_dan_geometri() {
        let quad = urutkan_quad([
            (900.0, 100.0),
            (100.0, 900.0),
            (100.0, 100.0),
            (900.0, 900.0),
        ]);
        assert_eq!(
            quad,
            [
                (100.0, 100.0),
                (900.0, 100.0),
                (900.0, 900.0),
                (100.0, 900.0)
            ]
        );
        assert!(quad_wajar(&quad, 1000, 1000, 0.05));
        // Quad kecil sekali dan quad berpotongan sendiri ditolak.
        let kecil = [(0.0, 0.0), (50.0, 0.0), (50.0, 50.0), (0.0, 50.0)];
        assert!(!quad_wajar(&kecil, 1000, 1000, 0.05));
        let silang = [
            (100.0, 100.0),
            (900.0, 900.0),
            (900.0, 100.0),
            (100.0, 900.0),
        ];
        assert!(!quad_wajar(&silang, 1000, 1000, 0.05));
    }

    #[test]
    fn ukuran_keluaran_snap_format_dan_batas() {
        // A4 potret tampak terkompresi perspektif tetap di-snap ke Letter/A4.
        let quad = [
            (200.0, 100.0),
            (800.0, 100.0),
            (800.0, 900.0),
            (200.0, 900.0),
        ];
        let (w, h) = ukuran_keluaran(&quad);
        assert_eq!(h, SISI_PANJANG_MIN);
        assert!(w < h);
        // Sisi panjang tidak melewati 2480.
        let besar = [(0.0, 0.0), (2000.0, 0.0), (2000.0, 3000.0), (0.0, 3000.0)];
        let (w, h) = ukuran_keluaran(&besar);
        assert_eq!(h, SISI_PANJANG_MAKS);
        assert!(w < h);
    }

    #[test]
    fn rate_limit_longgar_untuk_scan_berlanjut() {
        let limiter = Limiter::default();
        for _ in 0..RATE_MAKS {
            assert!(cek_rate(&limiter, 7).is_ok());
        }
        let err = cek_rate(&limiter, 7).unwrap_err();
        assert_eq!(err.status, StatusCode::TOO_MANY_REQUESTS);
        assert!(cek_rate(&limiter, 8).is_ok());
    }

    #[test]
    fn konkurensi_dibatasi_tanpa_antre() {
        let sem = Arc::new(Semaphore::new(2));
        let _izin1 = coba_izin(sem.clone()).unwrap();
        let izin2 = coba_izin(sem.clone()).unwrap();
        let err = coba_izin(sem.clone()).unwrap_err();
        assert_eq!(err.status, StatusCode::TOO_MANY_REQUESTS);
        drop(izin2);
        assert!(coba_izin(sem).is_ok());
    }

    /// Gambar sintetis sederhana: kertas putih miring di latar gelap,
    /// dengan garis teks hitam. Cukup untuk membuktikan model termuat dan
    /// pipeline utuh jalan di VM tanpa data benchmark eksternal.
    fn gambar_dokumen_sintetis() -> Vec<u8> {
        let (w, h) = (1200u32, 900u32);
        let mut img = RgbImage::from_pixel(w, h, image::Rgb([45, 45, 55]));
        // Kertas: quad (300,90) (920,140) (880,820) (260,760), diisi per
        // baris dengan interpolasi tepi kiri/kanan.
        let quad = [
            (300.0f32, 90.0f32),
            (920.0, 140.0),
            (880.0, 820.0),
            (260.0, 760.0),
        ];
        for y in 0..h {
            let t = y as f32 / h as f32;
            let kiri = quad[0].0 + (quad[3].0 - quad[0].0) * t;
            let kanan = quad[1].0 + (quad[2].0 - quad[1].0) * t;
            let atas = quad[0].1 + (quad[1].1 - quad[0].1) * 0.5;
            let bawah = quad[3].1 + (quad[2].1 - quad[3].1) * 0.5;
            if (y as f32) < atas || (y as f32) > bawah {
                continue;
            }
            for x in 0..w {
                if (x as f32) >= kiri && (x as f32) <= kanan {
                    let garis_teks = (y % 56) < 10 && x > kiri as u32 + 60 && x < kanan as u32 - 60;
                    img.put_pixel(
                        x,
                        y,
                        if garis_teks {
                            image::Rgb([25, 25, 30])
                        } else {
                            image::Rgb([248, 248, 245])
                        },
                    );
                }
            }
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&img)
            .unwrap();
        jpeg
    }

    #[test]
    fn pipeline_model_asli_semua_mode() {
        let bytes = gambar_dokumen_sintetis();
        for mode in ["warna", "abu", "hitam-putih"] {
            let hasil = proses_halaman(&bytes, mode, None)
                .unwrap_or_else(|e| panic!("mode {mode} gagal: {} {}", e.kode, e.pesan));
            assert_eq!(&hasil.jpeg[..3], &[0xFF, 0xD8, 0xFF], "mode {mode}");
            assert_eq!(hasil.model, "docaligner-lcnet100");
            assert!(
                hasil.confidence > 0.5,
                "mode {mode} conf {}",
                hasil.confidence
            );
            // Sudut kiri-atas dekat (300/1200, 90/900) = (0.25, 0.10).
            let (x, y) = hasil.sudut[0];
            assert!(
                (x - 0.25).abs() < 0.06 && (y - 0.10).abs() < 0.06,
                "sudut {x} {y}"
            );
        }
        // Corners manual melewati deteksi.
        let corners = parse_corners("[[0.25,0.1],[0.767,0.156],[0.733,0.911],[0.217,0.844]]");
        let hasil = proses_halaman(&bytes, "warna", corners).unwrap();
        assert_eq!(hasil.model, "manual");
        assert_eq!(hasil.confidence, 1.0);
    }

    #[test]
    fn bukan_dokumen_ditolak_422() {
        // Gradasi polos tanpa kertas.
        let mut img = RgbImage::new(800, 600);
        for (x, y, piksel) in img.enumerate_pixels_mut() {
            let v = ((x + y) % 200 + 30) as u8;
            *piksel = image::Rgb([v, v, v]);
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
            .encode_image(&img)
            .unwrap();
        let err = proses_halaman(&jpeg, "warna", None).unwrap_err();
        assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(err.kode, "dokumen_tidak_terdeteksi");
    }

    /// Uji data benchmark sintetis 16 kasus dari luar repo. Jalankan
    /// manual dengan:
    /// `SCAN_UJI_DATA=~/workspace/benchmark-scan-ml/data \
    ///  SCAN_UJI_CONTOH=~/workspace/scan-dokumen/contoh \
    ///  cargo test -p api --lib scan:: -- --ignored --nocapture`
    /// Mencetak timing dan error sudut vs ground truth per kasus, dan
    /// menyimpan contoh sebelum/sesudah untuk kasus terpilih.
    #[test]
    #[ignore = "butuh data benchmark sintetis di luar repo"]
    fn benchmark_sintetis_16_kasus() {
        let data_dir = std::env::var("SCAN_UJI_DATA").expect("SCAN_UJI_DATA wajib diisi");
        let contoh_dir = std::env::var("SCAN_UJI_CONTOH").ok();
        let gt: Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{data_dir}/ground_truth.json")).unwrap(),
        )
        .unwrap();
        // Pemanasan model supaya kasus pertama tidak menanggung load.
        let _ = pool_model();
        for kasus in gt.as_array().unwrap() {
            let nama = kasus["case"].as_str().unwrap();
            let berkas = kasus["file"].as_str().unwrap();
            let bytes = std::fs::read(berkas).unwrap();
            let mulai = Instant::now();
            let hasil = proses_halaman(&bytes, "warna", None)
                .unwrap_or_else(|e| panic!("kasus {nama} gagal: {} {}", e.kode, e.pesan));
            let total_ms = mulai.elapsed().as_secs_f64() * 1000.0;
            let (w, h) = (kasus["w"].as_f64().unwrap(), kasus["h"].as_f64().unwrap());
            let diag = (w * w + h * h).sqrt();
            let mut err_maks = 0.0f64;
            let mut err_jumlah = 0.0f64;
            for (i, titik) in kasus["gt_corners"].as_array().unwrap().iter().enumerate() {
                let (gx, gy) = (titik[0].as_f64().unwrap(), titik[1].as_f64().unwrap());
                let (px, py) = (hasil.sudut[i].0 as f64 * w, hasil.sudut[i].1 as f64 * h);
                let err = ((px - gx).powi(2) + (py - gy).powi(2)).sqrt() / diag * 100.0;
                err_maks = err_maks.max(err);
                err_jumlah += err;
            }
            println!(
                "{nama:28} total_ms={total_ms:7.1} deteksi_ms={:6.1} warp_ms={:6.1} rapi_ms={:6.1} conf={:.3} err_rata_pct={:.3} err_maks_pct={:.3} keluar_kb={}",
                hasil.deteksi_ms,
                hasil.warp_ms,
                hasil.rapi_ms,
                hasil.confidence,
                err_jumlah / 4.0,
                err_maks,
                hasil.jpeg.len() / 1024
            );
            if let Some(dir) = &contoh_dir {
                if [
                    "01_meja_gelap",
                    "02_meja_putih",
                    "07_miring_kuat",
                    "08_melengkung",
                ]
                .contains(&nama)
                {
                    std::fs::create_dir_all(dir).unwrap();
                    std::fs::write(format!("{dir}/sebelum_{nama}.jpg"), &bytes).unwrap();
                    std::fs::write(format!("{dir}/sesudah_{nama}.jpg"), &hasil.jpeg).unwrap();
                    if nama == "02_meja_putih" {
                        for mode in ["abu", "hitam-putih"] {
                            let hasil_mode = proses_halaman(&bytes, mode, None).unwrap();
                            std::fs::write(
                                format!("{dir}/sesudah_{nama}_{mode}.jpg"),
                                &hasil_mode.jpeg,
                            )
                            .unwrap();
                        }
                    }
                    if nama == "07_miring_kuat" {
                        let corners: Vec<[f64; 2]> = kasus["gt_corners"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|t| [t[0].as_f64().unwrap() / w, t[1].as_f64().unwrap() / h])
                            .collect();
                        let corners = parse_corners(&serde_json::to_string(&corners).unwrap());
                        let hasil_manual = proses_halaman(&bytes, "warna", corners).unwrap();
                        std::fs::write(
                            format!("{dir}/sesudah_{nama}_manual.jpg"),
                            &hasil_manual.jpeg,
                        )
                        .unwrap();
                    }
                }
            }
        }
    }
}
