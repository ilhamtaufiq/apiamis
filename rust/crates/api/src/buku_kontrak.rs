//! Buku kontrak berbasis kontrak: daftar kontrak untuk picker (semua
//! kontrak beranggota, termasuk satu pekerjaan; daftar konsolidasi lama
//! dipertahankan), konversi dokumen non-PDF ke PDF, simpan hasil gabungan
//! browser sebagai berkas shared kontrak (satu baris, tampil di kontrak
//! dan mirror di semua pekerjaan anggota; buat ulang menimpa shared lama
//! kontrak yang sama), dan kompres hasil gabungan. Jalur gabung+preview
//! server-side ada di `buku_kontrak_preview`. Hanya admin.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::{
    extract::{Multipart, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::Row;

use chrono::{DateTime, Utc};

use crate::{
    berkas, format::iso8601_utc, media, notifications::require_admin, onlyoffice,
    require_auth, AppState,
};

/// Kompres hasil gabungan dan penanda PDF tinggal di modul bersama
/// `kompres_pdf` (semaphore yang sama dengan kompres berkas individual);
/// nama lama dipertahankan untuk pemanggil di modul ini dan preview.
pub(crate) use crate::kompres_pdf::{adalah_pdf, kompres_untuk_simpan};

/// Jenis dokumen hasil buku kontrak. Ditetapkan server, tidak diambil dari klien.
pub(crate) const JENIS_BUKU_KONTRAK: &str = "Buku Kontrak";

/// Batas hasil daftar konsolidasi sekali muat. Picker mempersempit lewat
/// pencarian; respons menyatakan `terpotong` bila totalnya melebihi batas.
const BATAS_KONSOLIDASI: u64 = 50;
const BATAS_KONSOLIDASI_MAKS: u64 = 100;

/// Normalisasi teks seperti susun otomatis di frontend: huruf kecil, tanda
/// baca jadi spasi, spasi diringkas.
fn normalisasi_teks(teks: &str) -> String {
    let mut hasil = String::with_capacity(teks.len());
    let mut spasi_terakhir = true;
    for c in teks.chars() {
        if c.is_ascii_alphanumeric() {
            hasil.push(c.to_ascii_lowercase());
            spasi_terakhir = false;
        } else if !spasi_terakhir {
            hasil.push(' ');
            spasi_terakhir = true;
        }
    }
    hasil.trim_end().to_string()
}

/// Berkas ini berkas SPK, dengan aturan yang sama seperti kategori SPK pada
/// susun otomatis buku kontrak di frontend: jenis dokumen persis `spk`, atau
/// jenis/nama file mengandung `spk`/`surat perjanjian`. `SPMK` dan `SPPBJ`
/// tidak mengandung `spk` sebagai rangkaian huruf, jadi tidak ikut terhitung.
/// Fungsi ini cerminan aturan untuk test; query daftar memakai padanan SQL-nya
/// (`SPK_PREDIKAT_SQL`) supaya pengecekan tidak N+1 dari frontend.
fn adalah_berkas_spk(jenis_dokumen: &str, nama_file: Option<&str>) -> bool {
    let jenis = normalisasi_teks(jenis_dokumen);
    if jenis == "spk" {
        return true;
    }
    let teks = normalisasi_teks(&format!(
        "{} {}",
        jenis_dokumen,
        nama_file.unwrap_or_default()
    ));
    teks.contains("spk") || teks.contains("surat perjanjian")
}

/// Predikat SQL berkas SPK pada alias `tbl_berkas b`, padanan SQL dari
/// `adalah_berkas_spk`: nama file diambil dari media berkas
/// (`name`/`file_name`), dan `surat perjanjian` dicocokkan dengan pemisah
/// bukan alfanumerik apa pun (strip, garis bawah, dan sebagainya) seperti
/// normalisasi frontend. `SPMK`/`SPPBJ` tidak mengandung `spk`, jadi tidak
/// ikut terhitung.
const SPK_PREDIKAT_SQL: &str = "(LOWER(b.jenis_dokumen) LIKE '%spk%' \
        OR LOWER(b.jenis_dokumen) REGEXP 'surat[^a-z0-9]+perjanjian' \
        OR EXISTS (SELECT 1 FROM media m \
                   WHERE m.model_type = 'App\\\\Models\\\\Berkas' \
                     AND m.model_id = b.id \
                     AND m.collection_name = 'berkas/dokumen' \
                     AND (LOWER(COALESCE(m.name, '')) LIKE '%spk%' \
                       OR LOWER(COALESCE(m.file_name, '')) LIKE '%spk%' \
                       OR LOWER(COALESCE(m.name, '')) REGEXP 'surat[^a-z0-9]+perjanjian' \
                       OR LOWER(COALESCE(m.file_name, '')) REGEXP 'surat[^a-z0-9]+perjanjian')))";

/// Jumlah berkas SPK satu kontrak `k`: berkas milik kontrak itu sendiri
/// (`tbl_berkas.kontrak_id`, mirror satu sumber) maupun berkas pekerjaan
/// anggotanya (pivot `kontrak_pekerjaan` dan pekerjaan utama
/// `tbl_kontrak.id_pekerjaan`), sama seperti klausa berkas satu kontrak di
/// modul berkas.
fn spk_count_kontrak_sql() -> String {
    format!(
        "(SELECT COUNT(*) FROM tbl_berkas b \
         WHERE (b.kontrak_id = k.id \
            OR b.pekerjaan_id IN (SELECT kp2.pekerjaan_id FROM kontrak_pekerjaan kp2 \
                                  WHERE kp2.kontrak_id = k.id) \
            OR (k.id_pekerjaan IS NOT NULL AND k.id_pekerjaan <> 0 \
                AND b.pekerjaan_id = k.id_pekerjaan)) \
           AND {SPK_PREDIKAT_SQL})"
    )
}

/// Jumlah berkas SPK satu pekerjaan `p`: berkas milik pekerjaan itu sendiri
/// maupun mirror kontraknya (berkas berkontrak dari kontrak yang memuat
/// pekerjaan itu, utama atau pivot), sama seperti lingkup daftar berkas
/// pekerjaan. Aturan SPK-nya sama persis dengan hitungan per kontrak.
fn spk_count_pekerjaan_sql() -> String {
    format!(
        "(SELECT COUNT(*) FROM tbl_berkas b \
         WHERE (b.pekerjaan_id = p.id \
            OR (b.kontrak_id IS NOT NULL AND b.kontrak_id IN \
                (SELECT id FROM tbl_kontrak WHERE id_pekerjaan = p.id \
                 UNION SELECT kontrak_id FROM kontrak_pekerjaan \
                       WHERE pekerjaan_id = p.id))) \
           AND {SPK_PREDIKAT_SQL})"
    )
}

/// Filter "hanya yang sudah ada berkas SPK": aktif secara default, mati hanya
/// bila klien mengirim `hanya_spk=0`/`false`/`tidak`.
fn parse_hanya_spk(nilai: Option<&str>) -> bool {
    !matches!(
        nilai.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "tidak")
    )
}

/// Satu kategori kelengkapan buku kontrak: kunci dan label untuk respons,
/// jenis dokumen persis (tahap A) dan kata mengandung di jenis/nama file
/// (tahap B), keduanya sudah ternormalisasi.
struct KategoriKelengkapan {
    kunci: &'static str,
    label: &'static str,
    jenis: &'static [&'static str],
    mengandung: &'static [&'static str],
}

/// Sembilan kategori buku kontrak, urutan dan aturan pencocokannya sama
/// persis dengan susun otomatis di frontend (`susun-otomatis.ts`):
/// pencocokan dua tahap agar `jenis_dokumen` menang atas nama file, SPSE
/// dan Penawaran hanya dari jenis (tanpa tahap B), sehingga berkas jenis
/// SPSE bernama "Berita Acara Negosiasi" tetap SPSE, bukan Nego. NPHD,
/// Suket Desa, dan Uji Kualitas tidak punya jenis persis; ketiganya
/// dicari dari kata yang terkandung di jenis atau nama file.
const KATEGORI_KELENGKAPAN: [KategoriKelengkapan; 9] = [
    KategoriKelengkapan {
        kunci: "cover",
        label: "Cover",
        jenis: &["cover kontrak", "cover"],
        mengandung: &["cover"],
    },
    KategoriKelengkapan {
        kunci: "spk",
        label: "SPK",
        jenis: &["spk"],
        mengandung: &["spk", "surat perjanjian"],
    },
    KategoriKelengkapan {
        kunci: "nego",
        label: "Nego",
        jenis: &["nego", "hasil negosiasi"],
        mengandung: &["nego"],
    },
    KategoriKelengkapan {
        kunci: "spse",
        label: "SPSE",
        jenis: &["spse"],
        mengandung: &[],
    },
    KategoriKelengkapan {
        kunci: "penawaran",
        label: "Penawaran",
        jenis: &["penawaran"],
        mengandung: &[],
    },
    KategoriKelengkapan {
        kunci: "gambar",
        label: "Gambar",
        jenis: &["gambar"],
        mengandung: &["gambar"],
    },
    KategoriKelengkapan {
        kunci: "nphd",
        label: "NPHD",
        jenis: &[],
        mengandung: &["nphd", "naskah perjanjian hibah"],
    },
    KategoriKelengkapan {
        kunci: "suket_desa",
        label: "Suket Desa",
        jenis: &[],
        mengandung: &["suket", "keterangan desa"],
    },
    KategoriKelengkapan {
        kunci: "uji_kualitas",
        label: "Uji Kualitas",
        jenis: &[],
        mengandung: &["uji kualitas", "uji mutu"],
    },
];

/// Indeks kategori satu berkas menurut susun otomatis frontend, atau
/// `None` bila tidak masuk kategori mana pun. Berkas hasil gabungan
/// (jenis ternormalisasi `buku kontrak`, shared maupun lama menempel
/// pekerjaan) tidak pernah jadi kategori. Tahap A: jenis persis salah
/// satu kategori. Tahap B: kata terkandung di gabungan jenis, nama asli,
/// dan nama file tersimpan, prioritas urutan kategori.
fn kategori_berkas(
    jenis_dokumen: &str,
    original_name: Option<&str>,
    file_name: Option<&str>,
) -> Option<usize> {
    let jenis = normalisasi_teks(jenis_dokumen);
    if jenis == normalisasi_teks(JENIS_BUKU_KONTRAK) {
        return None;
    }
    if let Some(i) = KATEGORI_KELENGKAPAN
        .iter()
        .position(|k| k.jenis.contains(&jenis.as_str()))
    {
        return Some(i);
    }
    let teks = normalisasi_teks(&format!(
        "{} {} {}",
        jenis_dokumen,
        original_name.unwrap_or_default(),
        file_name.unwrap_or_default()
    ));
    KATEGORI_KELENGKAPAN
        .iter()
        .position(|k| k.mengandung.iter().any(|kata| teks.contains(kata)))
}

/// Filter kelengkapan (`hanya_belum_spk`/`hanya_kumplit`/
/// `hanya_belum_buku`/`hanya_perlu_generate_ulang`): mati secara
/// default, aktif hanya bila klien mengirim `1`/`true`/`ya`/`on`.
fn parse_filter_aktif(nilai: Option<&str>) -> bool {
    matches!(
        nilai.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "ya" | "on")
    )
}

/// Satu berkas dalam lingkup satu kontrak, untuk hitungan kelengkapan dan
/// status buku kontrak. `kontrak_id` adalah pemilik shared berkas itu
/// (`tbl_berkas.kontrak_id`); `None` berarti berkas pekerjaan biasa,
/// termasuk buku kontrak lama yang menempel pekerjaan.
struct BerkasKelengkapan {
    id: i64,
    jenis_dokumen: String,
    original_name: Option<String>,
    file_name: Option<String>,
    kontrak_id: Option<i64>,
    tanggal: Option<DateTime<Utc>>,
    ukuran_byte: Option<i64>,
}

/// Kelengkapan satu kontrak: jumlah berkas per kategori (urutan
/// `KATEGORI_KELENGKAPAN`), tanggal tiap berkas sumber berkategori
/// (indeks kategori, tanggal) untuk deteksi berkas yang lebih baru
/// dari buku kontrak, dan buku kontrak shared-nya bila ada
/// (id berkas, tanggal, ukuran byte).
#[derive(Default)]
struct KelengkapanKontrak {
    jumlah: [i64; 9],
    tanggal_sumber: Vec<(usize, Option<DateTime<Utc>>)>,
    buku_kontrak: Option<(i64, Option<DateTime<Utc>>, Option<i64>)>,
}

impl KelengkapanKontrak {
    /// Jumlah berkas kategori SPK kelengkapan. Inilah angka badge
    /// "Ada SPK" dan filter `hanya_spk` daftar kontrak, supaya keduanya
    /// selalu sama dengan kotak kategori SPK di tabel: berkas kategori
    /// lain (SPSE/Penawaran/Cover/dll) yang nama filenya mengandung
    /// "spk" dan berkas Buku Kontrak bernama SPK tidak terhitung.
    fn jumlah_spk(&self) -> i64 {
        let indeks = KATEGORI_KELENGKAPAN
            .iter()
            .position(|k| k.kunci == "spk")
            .expect("kategori spk ada");
        self.jumlah[indeks]
    }

    /// Jumlah kategori yang ada berkasnya, dari 9.
    fn skor(&self) -> i64 {
        self.jumlah.iter().filter(|j| **j > 0).count() as i64
    }

    fn kelengkapan_json(&self) -> Value {
        json!({
            "skor": self.skor(),
            "total": KATEGORI_KELENGKAPAN.len(),
            "kategori": KATEGORI_KELENGKAPAN.iter().zip(self.jumlah).map(|(k, jumlah)| json!({
                "kunci": k.kunci,
                "label": k.label,
                "jumlah": jumlah,
                "ada": jumlah > 0,
            })).collect::<Vec<_>>(),
        })
    }

    /// Ringkasan berkas sumber berkategori yang tanggalnya lebih baru
    /// dari buku kontrak shared: jumlah per kategori (urutan
    /// `KATEGORI_KELENGKAPAN`), jumlah totalnya, dan berkas pemicu
    /// terbaru (indeks kategori, tanggal). Tanpa buku kontrak, buku
    /// tanpa tanggal, atau tidak ada berkas sumber yang lebih baru
    /// berarti semuanya kosong. Perbandingan dilakukan terhadap
    /// tanggal buku final, jadi urutan baris berkas/buku tidak
    /// berpengaruh.
    fn ringkasan_lebih_baru(&self) -> ([i64; 9], i64, Option<(usize, DateTime<Utc>)>) {
        let mut per_kategori = [0i64; 9];
        let mut total = 0i64;
        let mut terbaru: Option<(usize, DateTime<Utc>)> = None;
        let Some((_, Some(tanggal_buku), _)) = &self.buku_kontrak else {
            return (per_kategori, total, terbaru);
        };
        for (indeks, tanggal) in &self.tanggal_sumber {
            let Some(tanggal) = tanggal else { continue };
            if tanggal > tanggal_buku {
                per_kategori[*indeks] += 1;
                total += 1;
                if terbaru.is_none_or(|(_, t)| *tanggal > t) {
                    terbaru = Some((*indeks, *tanggal));
                }
            }
        }
        (per_kategori, total, terbaru)
    }

    /// Buku kontrak sudah ada tetapi ada berkas sumber berkategori
    /// yang lebih baru darinya, jadi isinya ketinggalan dan perlu
    /// di-generate ulang.
    fn perlu_generate_ulang(&self) -> bool {
        self.ringkasan_lebih_baru().1 > 0
    }

    fn buku_kontrak_json(&self) -> Value {
        let (per_kategori, jumlah_lebih_baru, terbaru) = self.ringkasan_lebih_baru();
        let kategori_lebih_baru: Vec<Value> = KATEGORI_KELENGKAPAN
            .iter()
            .zip(per_kategori)
            .filter(|(_, jumlah)| *jumlah > 0)
            .map(|(k, jumlah)| {
                json!({
                    "kunci": k.kunci,
                    "label": k.label,
                    "jumlah": jumlah,
                })
            })
            .collect();
        let berkas_terbaru = match terbaru {
            Some((indeks, tanggal)) => json!({
                "kunci": KATEGORI_KELENGKAPAN[indeks].kunci,
                "label": KATEGORI_KELENGKAPAN[indeks].label,
                "tanggal": iso8601_utc(Some(tanggal)),
            }),
            None => Value::Null,
        };
        match &self.buku_kontrak {
            Some((berkas_id, tanggal, ukuran_byte)) => json!({
                "ada": true,
                "berkas_id": berkas_id,
                "tanggal": iso8601_utc(*tanggal),
                "ukuran_byte": ukuran_byte,
                "perlu_generate_ulang": jumlah_lebih_baru > 0,
                "jumlah_berkas_lebih_baru": jumlah_lebih_baru,
                "kategori_lebih_baru": kategori_lebih_baru,
                "berkas_lebih_baru_terbaru": berkas_terbaru,
            }),
            None => json!({
                "ada": false,
                "berkas_id": null,
                "tanggal": null,
                "ukuran_byte": null,
                "perlu_generate_ulang": false,
                "jumlah_berkas_lebih_baru": 0,
                "kategori_lebih_baru": [],
                "berkas_lebih_baru_terbaru": null,
            }),
        }
    }
}

/// Hitung kelengkapan per kontrak dari baris `(kontrak tujuan, berkas)`
/// lingkup kontrak itu (berkas shared kontraknya dan berkas semua
/// pekerjaan anggotanya). Satu berkas hanya dihitung sekali per kontrak
/// tujuan (dedupe per id berkas, mirror tidak dobel) dan hanya masuk
/// satu kategori. Status buku kontrak hanya dari berkas shared kontrak
/// tujuan itu sendiri (`kontrak_id` sama dengan tujuan, jenis Buku
/// Kontrak); buku kontrak lama menempel pekerjaan (`kontrak_id` kosong)
/// dan shared kontrak lain yang ikut lewat pekerjaan anggota tidak
/// dihitung ada. Bila shared-nya lebih dari satu (buat ulang menimpa,
/// jadi seharusnya satu), yang terbaru yang dilaporkan.
fn hitung_kelengkapan(
    baris: impl IntoIterator<Item = (i64, BerkasKelengkapan)>,
) -> HashMap<i64, KelengkapanKontrak> {
    let mut hasil: HashMap<i64, KelengkapanKontrak> = HashMap::new();
    let mut terlihat: HashSet<(i64, i64)> = HashSet::new();
    for (kontrak_id, berkas) in baris {
        if !terlihat.insert((kontrak_id, berkas.id)) {
            continue;
        }
        let entri = hasil.entry(kontrak_id).or_default();
        if berkas.kontrak_id == Some(kontrak_id)
            && normalisasi_teks(&berkas.jenis_dokumen) == normalisasi_teks(JENIS_BUKU_KONTRAK)
        {
            let lebih_baru = match &entri.buku_kontrak {
                None => true,
                Some((id_lama, tanggal_lama, _)) => {
                    (berkas.tanggal, berkas.id) > (*tanggal_lama, *id_lama)
                }
            };
            if lebih_baru {
                entri.buku_kontrak = Some((berkas.id, berkas.tanggal, berkas.ukuran_byte));
            }
            continue;
        }
        if let Some(i) = kategori_berkas(
            &berkas.jenis_dokumen,
            berkas.original_name.as_deref(),
            berkas.file_name.as_deref(),
        ) {
            entri.jumlah[i] += 1;
            entri.tanggal_sumber.push((i, berkas.tanggal));
        }
    }
    hasil
}

/// Kontrak lolos filter kelengkapan: `hanya_spk` berarti kategori SPK
/// kelengkapan ada berkasnya (aturan yang sama dengan badge, bukan
/// hitungan longgar nama mengandung "spk"), `hanya_belum_spk` berarti
/// kategori SPK kelengkapan belum ada berkasnya (persis kebalikan
/// `hanya_spk`, aturan kategori yang sama; kontrak tanpa berkas sama
/// sekali terhitung belum SPK), `hanya_kumplit` berarti
/// skor 9/9, `hanya_belum_buku` berarti belum ada buku kontrak shared,
/// `hanya_perlu_generate_ulang` berarti buku kontraknya ada tetapi
/// ada berkas sumber berkategori yang lebih baru darinya. Kontrak
/// tanpa berkas sama sekali skornya 0 dan belum ada buku kontraknya.
fn lolos_filter_kelengkapan(
    kelengkapan: Option<&KelengkapanKontrak>,
    hanya_spk: bool,
    hanya_belum_spk: bool,
    hanya_kumplit: bool,
    hanya_belum_buku: bool,
    hanya_perlu_generate_ulang: bool,
) -> bool {
    let skor = kelengkapan.map_or(0, KelengkapanKontrak::skor);
    let jumlah_spk = kelengkapan.map_or(0, KelengkapanKontrak::jumlah_spk);
    let ada_buku = kelengkapan.is_some_and(|k| k.buku_kontrak.is_some());
    let perlu_generate_ulang = kelengkapan.is_some_and(KelengkapanKontrak::perlu_generate_ulang);
    (!hanya_spk || jumlah_spk > 0)
        && (!hanya_belum_spk || jumlah_spk == 0)
        && (!hanya_kumplit || skor == KATEGORI_KELENGKAPAN.len() as i64)
        && (!hanya_belum_buku || !ada_buku)
        && (!hanya_perlu_generate_ulang || perlu_generate_ulang)
}

/// Kelengkapan dan status buku kontrak untuk sekumpulan kontrak dalam
/// query batch (dipotong per 200 kontrak), bukan satu query per kontrak.
/// Lingkup berkas satu kontrak sama dengan daftar berkas kontrak
/// (`kontrak_clause` di modul berkas): berkas shared kontrak itu
/// (`tbl_berkas.kontrak_id`) atau berkas pekerjaan anggotanya (utama
/// `id_pekerjaan` dan pivot `kontrak_pekerjaan`). Nama dan ukuran dari
/// media pertama koleksi berkas, sama seperti resource berkas; baris
/// diurutkan media pertama dulu dan dedupe di `hitung_kelengkapan`
/// mengambil yang pertama per berkas.
async fn kelengkapan_kontrak(
    pool: &sqlx::MySqlPool,
    kontrak_ids: &[i64],
) -> Result<HashMap<i64, KelengkapanKontrak>, ApiError> {
    let mut baris: Vec<(i64, BerkasKelengkapan)> = Vec::new();
    for potong in kontrak_ids.chunks(200) {
        let placeholders = potong.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let sql = format!(
            "SELECT CAST(lingkup.kontrak_id AS SIGNED) AS kontrak_tujuan, \
                    CAST(lingkup.id AS SIGNED) AS id, lingkup.jenis_dokumen, \
                    CAST(lingkup.pemilik_kontrak_id AS SIGNED) AS pemilik_kontrak_id, \
                    lingkup.tanggal, m.name AS original_name, m.file_name, \
                    CAST(m.size AS SIGNED) AS ukuran_byte \
             FROM ( \
                 SELECT b.kontrak_id AS kontrak_id, b.id AS id, \
                        b.jenis_dokumen AS jenis_dokumen, \
                        b.kontrak_id AS pemilik_kontrak_id, \
                        COALESCE(b.updated_at, b.created_at) AS tanggal, \
                        b.pekerjaan_id AS pekerjaan_id \
                 FROM tbl_berkas b WHERE b.kontrak_id IN ({placeholders}) \
                 UNION ALL \
                 SELECT anggota.kontrak_id AS kontrak_id, b.id AS id, \
                        b.jenis_dokumen AS jenis_dokumen, \
                        b.kontrak_id AS pemilik_kontrak_id, \
                        COALESCE(b.updated_at, b.created_at) AS tanggal, \
                        b.pekerjaan_id AS pekerjaan_id \
                 FROM tbl_berkas b \
                 JOIN ( \
                     SELECT kp.kontrak_id AS kontrak_id, kp.pekerjaan_id AS pekerjaan_id \
                     FROM kontrak_pekerjaan kp WHERE kp.kontrak_id IN ({placeholders}) \
                     UNION \
                     SELECT k.id AS kontrak_id, k.id_pekerjaan AS pekerjaan_id \
                     FROM tbl_kontrak k WHERE k.id IN ({placeholders}) \
                       AND k.id_pekerjaan IS NOT NULL AND k.id_pekerjaan <> 0 \
                 ) anggota ON anggota.pekerjaan_id = b.pekerjaan_id \
             ) lingkup \
             LEFT JOIN media m \
               ON m.model_type = 'App\\\\Models\\\\Berkas' \
              AND m.model_id = lingkup.id \
              AND m.collection_name = 'berkas/dokumen' \
             ORDER BY kontrak_tujuan, lingkup.id, m.order_column, m.id"
        );
        let mut q = sqlx::query(&sql);
        for _ in 0..3 {
            for id in potong {
                q = q.bind(id);
            }
        }
        for r in q.fetch_all(pool).await.map_err(media::internal)? {
            let kontrak_tujuan: i64 = r.try_get("kontrak_tujuan").map_err(media::internal)?;
            baris.push((
                kontrak_tujuan,
                BerkasKelengkapan {
                    id: r.try_get("id").map_err(media::internal)?,
                    jenis_dokumen: r.try_get("jenis_dokumen").map_err(media::internal)?,
                    original_name: r.try_get("original_name").map_err(media::internal)?,
                    file_name: r.try_get("file_name").map_err(media::internal)?,
                    kontrak_id: r.try_get("pemilik_kontrak_id").map_err(media::internal)?,
                    tanggal: r.try_get("tanggal").map_err(media::internal)?,
                    ukuran_byte: r.try_get("ukuran_byte").map_err(media::internal)?,
                },
            ));
        }
    }
    Ok(hitung_kelengkapan(baris))
}

/// Batas hasil dari query, dijepit ke rentang wajar.
fn parse_limit(nilai: Option<&str>) -> u64 {
    nilai
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 1)
        .map(|v| v.min(BATAS_KONSOLIDASI_MAKS))
        .unwrap_or(BATAS_KONSOLIDASI)
}

/// Paginasi daftar kontrak berbasis kontrak: `page` bawaan 1,
/// `per_page` bawaan 20 dan dijepit 1..=100. Nilai tidak valid kembali
/// ke bawaan. `limit` lama diterima sebagai alias `per_page` bila
/// `per_page` tidak dikirim, supaya klien lama tidak berubah perilakunya.
fn parse_paginasi(query: &HashMap<String, String>) -> (u64, u64) {
    let page = query
        .get("page")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v >= 1)
        .map(|v| v.min(1_000_000))
        .unwrap_or(1);
    let per_page = match query.get("per_page") {
        Some(v) => v
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|v| *v >= 1)
            .map(|v| v.min(BATAS_KONSOLIDASI_MAKS))
            .unwrap_or(20),
        None => match query.get("limit") {
            Some(v) => parse_limit(Some(v)),
            None => 20,
        },
    };
    (page, per_page)
}

/// Total halaman dan offset SQL untuk satu halaman. Total 0 berarti
/// total_pages 0; halaman di luar rentang offset-nya melewati total
/// sehingga hasilnya kosong tetapi total/total_pages tetap benar.
fn rentang_halaman(total: i64, page: u64, per_page: u64) -> (u64, u64) {
    let total = total.max(0) as u64;
    let total_pages = if total == 0 {
        0
    } else {
        total.div_ceil(per_page.max(1))
    };
    ((page.saturating_sub(1)) * per_page, total_pages)
}

/// Tahun anggaran dari query: kosong/`0` berarti tanpa filter tahun (sama
/// seperti daftar kontrak), selain itu harus tahun yang masuk akal.
fn parse_tahun(nilai: Option<&str>) -> Result<Option<String>, ApiError> {
    match nilai.map(str::trim).filter(|v| !v.is_empty() && *v != "0") {
        None => Ok(None),
        Some(v) => match v.parse::<i64>() {
            Ok(tahun) if (2000..=2100).contains(&tahun) => Ok(Some(tahun.to_string())),
            _ => Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Tahun anggaran tidak valid.",
            )),
        },
    }
}

/// Escape karakter khusus LIKE pada kata pencarian pengguna.
fn escape_like(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Mode daftar kontrak picker buku kontrak. `Konsolidasi` adalah daftar
/// lama (kontrak multi-paket pada pivot); `Semua` adalah daftar berbasis
/// kontrak (semua kontrak beranggota, termasuk satu pekerjaan).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeDaftarKontrak {
    Konsolidasi,
    Semua,
}

/// Jumlah pekerjaan anggota satu kontrak `k`: gabungan pekerjaan utama
/// (`tbl_kontrak.id_pekerjaan`, hanya bila baris pekerjaannya benar-benar
/// ada) dan pivot `kontrak_pekerjaan`, tanpa duplikat bila utama juga ada
/// di pivot. Dihitung sebagai pivot + 1 untuk utama valid di luar pivot,
/// supaya tidak butuh derived table berkorelasi yang tidak didukung MySQL.
fn jumlah_anggota_kontrak_sql() -> &'static str {
    "((SELECT COUNT(*) FROM kontrak_pekerjaan kp \
       JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
       WHERE kp.kontrak_id = k.id) \
      + (CASE WHEN k.id_pekerjaan IS NOT NULL AND k.id_pekerjaan <> 0 \
               AND EXISTS (SELECT 1 FROM tbl_pekerjaan p WHERE p.id = k.id_pekerjaan) \
               AND NOT EXISTS (SELECT 1 FROM kontrak_pekerjaan kp \
                               WHERE kp.kontrak_id = k.id \
                                 AND kp.pekerjaan_id = k.id_pekerjaan) \
              THEN 1 ELSE 0 END))"
}

/// Klausa WHERE daftar kontrak beserta bind-nya. Mode konsolidasi berarti
/// kontrak memuat lebih dari satu pekerjaan pada pivot `kontrak_pekerjaan`,
/// sama seperti `pekerjaans` pada detail kontrak; mode semua berarti
/// kontrak punya minimal satu pekerjaan anggota (utama atau pivot),
/// termasuk kontrak satu pekerjaan. Filter tahun mengikuti daftar kontrak
/// existing: lewat `tbl_kegiatan.tahun_anggaran` dari `k.id_kegiatan`.
/// Pencarian mencakup nomor SPK, kode paket/RUP, nama paket pekerjaan
/// anggota (pivot, dan pada mode semua juga pekerjaan utama), dan nama
/// penyedia.
fn kontrak_clauses(
    query: &HashMap<String, String>,
    mode: ModeDaftarKontrak,
) -> Result<(String, Vec<String>, bool, bool, u64), ApiError> {
    let mut clauses: Vec<String> = vec![match mode {
        ModeDaftarKontrak::Konsolidasi => {
            "(SELECT COUNT(*) FROM kontrak_pekerjaan kp WHERE kp.kontrak_id = k.id) > 1".into()
        }
        ModeDaftarKontrak::Semua => format!("{} >= 1", jumlah_anggota_kontrak_sql()),
    }];
    let mut binds: Vec<String> = Vec::new();
    if let Some(tahun) = parse_tahun(query.get("tahun").map(String::as_str))? {
        clauses.push(
            "k.id_kegiatan IN (SELECT kg.id FROM tbl_kegiatan kg WHERE kg.tahun_anggaran = ?)"
                .into(),
        );
        binds.push(tahun);
    }
    if let Some(term) = query
        .get("search")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let like = format!("%{}%", escape_like(term));
        match mode {
            ModeDaftarKontrak::Konsolidasi => {
                clauses.push(
                    "(k.spk LIKE ? OR k.kode_paket LIKE ? OR k.kode_rup LIKE ? \
                     OR k.id IN (SELECT kp.kontrak_id FROM kontrak_pekerjaan kp \
                                 JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
                                 WHERE p.nama_paket LIKE ?) \
                     OR k.id_penyedia IN (SELECT py.id FROM tbl_penyedia py WHERE py.nama LIKE ?))"
                        .into(),
                );
                binds.extend([like.clone(), like.clone(), like.clone(), like.clone(), like]);
            }
            ModeDaftarKontrak::Semua => {
                clauses.push(
                    "(k.spk LIKE ? OR k.kode_paket LIKE ? OR k.kode_rup LIKE ? \
                     OR k.id IN (SELECT kp.kontrak_id FROM kontrak_pekerjaan kp \
                                 JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
                                 WHERE p.nama_paket LIKE ?) \
                     OR EXISTS (SELECT 1 FROM tbl_pekerjaan p \
                                WHERE p.id = k.id_pekerjaan AND p.nama_paket LIKE ?) \
                     OR k.id_penyedia IN (SELECT py.id FROM tbl_penyedia py WHERE py.nama LIKE ?))"
                        .into(),
                );
                binds.extend([
                    like.clone(),
                    like.clone(),
                    like.clone(),
                    like.clone(),
                    like.clone(),
                    like,
                ]);
            }
        }
    }
    // Filter belum ada SPK hanya daftar berbasis kontrak; daftar
    // konsolidasi lama dipertahankan apa adanya.
    let hanya_belum_spk = mode == ModeDaftarKontrak::Semua
        && parse_filter_aktif(query.get("hanya_belum_spk").map(String::as_str));
    // `hanya_spk` aktif secara default, tetapi filter belum SPK yang
    // dikirim tanpa `hanya_spk` eksplisit mematikan default itu —
    // kalau tidak, pra-saring SQL di bawah membuang semua kontrak
    // yang justru dicari. Bila keduanya eksplisit aktif, keduanya
    // berlaku dan hasilnya kosong; frontend mencegah kombinasi itu
    // dengan saling meniadakan kedua ceklisnya.
    let hanya_spk = if query.contains_key("hanya_spk") {
        parse_hanya_spk(query.get("hanya_spk").map(String::as_str))
    } else {
        !hanya_belum_spk
    };
    if hanya_spk {
        // Pra-saring longgar saja: berkas kategori SPK selalu mengandung
        // "spk"/"surat perjanjian" di jenis atau nama file, jadi lolos
        // predikat SQL ini; keputusan akhir filter `hanya_spk` diambil
        // dari kategori SPK kelengkapan di `daftar_kontrak`, supaya
        // berkas kategori lain bernama SPK tidak ikut lolos.
        clauses.push(format!("{} > 0", spk_count_kontrak_sql()));
    }
    let limit = parse_limit(query.get("limit").map(String::as_str));
    Ok((
        format!(" WHERE {}", clauses.join(" AND ")),
        binds,
        hanya_spk,
        hanya_belum_spk,
        limit,
    ))
}

/// `GET /api/buku-kontrak/konsolidasi?tahun=&search=&hanya_spk=1&limit=`:
/// kontrak konsolidasi (lebih dari satu paket anggota) untuk picker buku
/// kontrak. Endpoint lama dipertahankan apa adanya; picker berbasis
/// kontrak memakai `GET /api/buku-kontrak/kontrak`.
pub async fn konsolidasi(
    state: State<AppState>,
    headers: HeaderMap,
    query: Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    daftar_kontrak(state, headers, query, ModeDaftarKontrak::Konsolidasi).await
}

/// `GET /api/buku-kontrak/kontrak?tahun=&search=&hanya_spk=1&hanya_belum_spk=&hanya_kumplit=&hanya_belum_buku=&hanya_perlu_generate_ulang=&page=&per_page=`:
/// semua kontrak yang punya minimal satu pekerjaan anggota (utama
/// `tbl_kontrak.id_pekerjaan` atau pivot `kontrak_pekerjaan`), termasuk
/// kontrak satu pekerjaan, untuk picker/tabel buku kontrak berbasis
/// kontrak. `pekerjaans` adalah gabungan utama+pivot tanpa duplikat dan
/// `jumlah_paket` jumlah anggota gabungan itu. Tiap item ditambah
/// `kelengkapan` (skor dari 9 kategori susun otomatis beserta jumlah
/// berkas per kategori) dan `buku_kontrak` (status buku kontrak shared
/// kontrak itu, termasuk `perlu_generate_ulang` bila ada berkas sumber
/// berkategori yang tanggalnya lebih baru dari buku kontraknya).
/// Filter `hanya_belum_spk=1` hanya menampilkan yang kategori SPK
/// kelengkapannya belum ada berkasnya (kebalikan `hanya_spk`, aturan
/// yang sama dengan badge; tanpa `hanya_spk` eksplisit ia mematikan
/// default ceklis SPK, bila keduanya eksplisit aktif hasilnya
/// kosong), `hanya_kumplit=1` hanya menampilkan skor 9/9,
/// `hanya_belum_buku=1` hanya yang belum ada buku kontrak shared-nya,
/// dan `hanya_perlu_generate_ulang=1` hanya yang perlu di-generate
/// ulang; semuanya bergabung dengan pencarian dan ceklis SPK.
pub async fn kontrak(
    state: State<AppState>,
    headers: HeaderMap,
    query: Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    daftar_kontrak(state, headers, query, ModeDaftarKontrak::Semua).await
}

/// Daftar kontrak picker buku kontrak beserta pekerjaan anggotanya dan
/// jumlah berkas SPK-nya, dalam query batch (total, daftar, anggota,
/// kelengkapan) — bukan satu query per kontrak.
///
/// Default hanya kontrak yang sudah ada berkas SPK yang ditampilkan
/// (`hanya_spk` aktif); kirim `hanya_spk=0` untuk melihat semua kontrak,
/// yang belum ada SPK ditandai `ada_berkas_spk=false`. Jumlah berkas SPK
/// adalah jumlah kategori SPK kelengkapan (satu berkas satu kategori,
/// jenis menang atas nama file), sama persis dengan kotak kategori SPK
/// di tabel: berkas SPSE/Penawaran/Cover/dll yang nama filenya
/// mengandung "spk" dan berkas Buku Kontrak bernama SPK tidak
/// terhitung, dan filter `hanya_spk` memakai angka yang sama.
/// `SPMK`/`SPPBJ` bukan SPK. Hasil dibatasi `limit`
/// (default 50, maks 100); `meta.terpotong` menyatakan totalnya melebihi
/// yang dikembalikan. Hanya admin, sama seperti endpoint buku kontrak
/// lain. Data existing tidak diubah.
///
/// Mode semua (`GET /api/buku-kontrak/kontrak`) menambah `kelengkapan`
/// dan `buku_kontrak` per item, dihitung server dari berkas shared
/// kontrak dan semua pekerjaan anggotanya dengan aturan susun otomatis
/// frontend yang sama persis (lihat `KATEGORI_KELENGKAPAN`), dedupe per
/// id berkas. Filter `hanya_belum_spk`/`hanya_kumplit`/
/// `hanya_belum_buku`/`hanya_perlu_generate_ulang` disaring dari
/// hitungan itu sebelum
/// `limit` dan sebelum `meta.total`/`terpotong`, jadi kandidat yang
/// lolos filter lain diambil dulu lalu kelengkapannya dihitung batch
/// untuk semuanya; tanpa filter itu kelengkapan hanya dihitung untuk
/// halaman hasil. Daftar konsolidasi lama tidak berubah.
async fn daftar_kontrak(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    mode: ModeDaftarKontrak,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;

    let (where_sql, binds, hanya_spk, hanya_belum_spk, limit_lama) =
        kontrak_clauses(&query, mode)?;
    // Paginasi hanya daftar berbasis kontrak; konsolidasi lama tetap
    // memakai limit seperti sebelumnya (page 1, per_page = limit).
    let (page, per_page) = if mode == ModeDaftarKontrak::Semua {
        parse_paginasi(&query)
    } else {
        (1, limit_lama)
    };
    let limit = per_page;
    let offset = (page.saturating_sub(1)) * per_page;
    // Filter kelengkapan hanya untuk daftar berbasis kontrak; daftar
    // konsolidasi lama dipertahankan apa adanya.
    let hanya_kumplit = mode == ModeDaftarKontrak::Semua
        && parse_filter_aktif(query.get("hanya_kumplit").map(String::as_str));
    let hanya_belum_buku = mode == ModeDaftarKontrak::Semua
        && parse_filter_aktif(query.get("hanya_belum_buku").map(String::as_str));
    let hanya_perlu_generate_ulang = mode == ModeDaftarKontrak::Semua
        && parse_filter_aktif(query.get("hanya_perlu_generate_ulang").map(String::as_str));
    // Filter SPK disaring eksak dari kategori kelengkapan, jadi sama
    // seperti filter kelengkapan lain ia butuh hitungan semua kandidat
    // sebelum paginasi/total. Klausa SQL di `kontrak_clauses` hanya
    // pra-saring longgar (superset kategori SPK).
    let saring_kelengkapan = hanya_spk
        || hanya_belum_spk
        || hanya_kumplit
        || hanya_belum_buku
        || hanya_perlu_generate_ulang;

    // Total sesudah filter kelengkapan baru diketahui setelah hitungan
    // batch-nya, jadi query total dilewati bila filter itu aktif.
    let mut total: i64 = if saring_kelengkapan {
        0
    } else {
        let count_sql = format!("SELECT COUNT(*) FROM tbl_kontrak k{where_sql}");
        let mut q = sqlx::query_scalar::<_, i64>(&count_sql);
        for b in &binds {
            q = q.bind(b);
        }
        q.fetch_one(&state.pool).await.map_err(media::internal)?
    };

    // Jumlah paket: mode konsolidasi menghitung pivot saja (perilaku
    // lama), mode semua menghitung gabungan utama+pivot tanpa duplikat.
    let jumlah_paket_sql = match mode {
        ModeDaftarKontrak::Konsolidasi => {
            "(SELECT COUNT(*) FROM kontrak_pekerjaan kp WHERE kp.kontrak_id = k.id)".to_string()
        }
        ModeDaftarKontrak::Semua => jumlah_anggota_kontrak_sql().to_string(),
    };
    // Filter kelengkapan disaring sebelum limit, jadi kandidatnya diambil
    // tanpa LIMIT dulu (urutan sama) lalu dipotong sesudah penyaringan.
    let batas_sql = if saring_kelengkapan {
        ""
    } else {
        " LIMIT ? OFFSET ?"
    };
    let sql = format!(
        "SELECT CAST(k.id AS SIGNED) AS id, k.kode_paket, k.kode_rup, k.spk, \
                CAST(k.tgl_spk AS CHAR) AS tgl_spk, py.nama AS penyedia_nama, \
                CAST({jumlah_paket_sql} AS SIGNED) AS jumlah_paket, \
                CAST({} AS SIGNED) AS jumlah_berkas_spk \
         FROM tbl_kontrak k \
         LEFT JOIN tbl_penyedia py ON py.id = k.id_penyedia{where_sql} \
         ORDER BY jumlah_berkas_spk DESC, k.tgl_spk DESC, k.id DESC{batas_sql}",
        spk_count_kontrak_sql()
    );
    let mut rows = {
        let mut q = sqlx::query(&sql);
        for b in &binds {
            q = q.bind(b);
        }
        if !saring_kelengkapan {
            q = q.bind(limit).bind(offset);
        }
        q.fetch_all(&state.pool).await.map_err(media::internal)?
    };

    let mut ids: Vec<i64> = Vec::with_capacity(rows.len());
    for r in &rows {
        ids.push(r.try_get("id").map_err(media::internal)?);
    }

    // Kelengkapan dan status buku kontrak, satu query batch untuk
    // kandidat/halaman hasil (bukan per kontrak). Mode konsolidasi ikut
    // dihitung supaya badge dan filter SPK-nya sama dengan kategori,
    // walaupun field kelengkapannya tidak ditampilkan.
    let kelengkapan = kelengkapan_kontrak(&state.pool, &ids).await?;
    if saring_kelengkapan {
        let mut lolos: Vec<bool> = Vec::with_capacity(rows.len());
        for id in &ids {
            lolos.push(lolos_filter_kelengkapan(
                kelengkapan.get(id),
                hanya_spk,
                hanya_belum_spk,
                hanya_kumplit,
                hanya_belum_buku,
                hanya_perlu_generate_ulang,
            ));
        }
        let mut i = 0;
        rows.retain(|_| {
            let keep = lolos[i];
            i += 1;
            keep
        });
        total = rows.len() as i64;
        // Urutan sama seperti ORDER BY query, tetapi jumlah SPK-nya
        // kategori kelengkapan (bukan hitungan longgar SQL), lalu
        // tanggal SPK dan id menurun sebagai penentu stabil.
        rows.sort_by(|a, b| {
            let kunci = |r: &sqlx::mysql::MySqlRow| {
                let id: i64 = r.try_get("id").unwrap_or_default();
                let jumlah_spk = kelengkapan
                    .get(&id)
                    .map_or(0, KelengkapanKontrak::jumlah_spk);
                let tgl_spk: Option<String> = r.try_get("tgl_spk").unwrap_or_default();
                (jumlah_spk, tgl_spk, id)
            };
            kunci(b).cmp(&kunci(a))
        });
        rows = rows
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .collect();
        ids = rows
            .iter()
            .map(|r| r.try_get("id").map_err(media::internal))
            .collect::<Result<Vec<i64>, ApiError>>()?;
    }

    // Pekerjaan anggota semua kontrak hasil dalam satu query. Mode semua
    // menggabungkan pivot dan pekerjaan utama dengan UNION, jadi utama
    // yang juga ada di pivot hanya muncul sekali.
    let mut anggota: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    if !ids.is_empty() {
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
        let (sql_anggota, kali_bind) = match mode {
            ModeDaftarKontrak::Konsolidasi => (
                format!(
                    "SELECT CAST(kp.kontrak_id AS SIGNED) AS kontrak_id, \
                            CAST(p.id AS SIGNED) AS id, p.nama_paket, p.kode_rekening \
                     FROM kontrak_pekerjaan kp \
                     JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
                     WHERE kp.kontrak_id IN ({placeholders}) \
                     ORDER BY kp.kontrak_id, p.id"
                ),
                1,
            ),
            ModeDaftarKontrak::Semua => (
                format!(
                    "SELECT CAST(kontrak_id AS SIGNED) AS kontrak_id, \
                            CAST(id AS SIGNED) AS id, nama_paket, kode_rekening FROM ( \
                        SELECT kp.kontrak_id AS kontrak_id, p.id AS id, \
                               p.nama_paket AS nama_paket, p.kode_rekening AS kode_rekening \
                        FROM kontrak_pekerjaan kp \
                        JOIN tbl_pekerjaan p ON p.id = kp.pekerjaan_id \
                        WHERE kp.kontrak_id IN ({placeholders}) \
                        UNION \
                        SELECT k.id AS kontrak_id, p.id AS id, \
                               p.nama_paket AS nama_paket, p.kode_rekening AS kode_rekening \
                        FROM tbl_kontrak k \
                        JOIN tbl_pekerjaan p ON p.id = k.id_pekerjaan \
                        WHERE k.id IN ({placeholders}) \
                          AND k.id_pekerjaan IS NOT NULL AND k.id_pekerjaan <> 0 \
                     ) anggota ORDER BY kontrak_id, id"
                ),
                2,
            ),
        };
        let mut q = sqlx::query(&sql_anggota);
        for _ in 0..kali_bind {
            for id in &ids {
                q = q.bind(id);
            }
        }
        for r in q.fetch_all(&state.pool).await.map_err(media::internal)? {
            let kontrak_id: i64 = r.try_get("kontrak_id").map_err(media::internal)?;
            anggota.entry(kontrak_id).or_default().push(json!({
                "id": r.try_get::<i64, _>("id").map_err(media::internal)?,
                "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(media::internal)?,
                "kode_rekening": r.try_get::<Option<String>, _>("kode_rekening").map_err(media::internal)?,
            }));
        }
    }

    let kosong = KelengkapanKontrak::default();
    let mut data: Vec<Value> = Vec::with_capacity(rows.len());
    for r in &rows {
        let id: i64 = r.try_get("id").map_err(media::internal)?;
        // Badge SPK dari kategori kelengkapan, bukan kolom hitungan
        // longgar SQL (kolom itu hanya untuk pra-saring/urutan awal).
        let jumlah_berkas_spk = kelengkapan
            .get(&id)
            .map_or(0, KelengkapanKontrak::jumlah_spk);
        let mut item = json!({
            "id": id,
            "kode_paket": r.try_get::<Option<String>, _>("kode_paket").map_err(media::internal)?,
            "kode_rup": r.try_get::<Option<String>, _>("kode_rup").map_err(media::internal)?,
            "spk": r.try_get::<Option<String>, _>("spk").map_err(media::internal)?,
            "tgl_spk": r.try_get::<Option<String>, _>("tgl_spk").map_err(media::internal)?,
            "penyedia_nama": r.try_get::<Option<String>, _>("penyedia_nama").map_err(media::internal)?,
            "jumlah_paket": r.try_get::<i64, _>("jumlah_paket").map_err(media::internal)?,
            "jumlah_berkas_spk": jumlah_berkas_spk,
            "ada_berkas_spk": jumlah_berkas_spk > 0,
            "pekerjaans": anggota.remove(&id).unwrap_or_default(),
        });
        if mode == ModeDaftarKontrak::Semua {
            let k = kelengkapan.get(&id).unwrap_or(&kosong);
            item["kelengkapan"] = k.kelengkapan_json();
            item["buku_kontrak"] = k.buku_kontrak_json();
        }
        data.push(item);
    }

    let (_, total_pages) = rentang_halaman(total, page, per_page);
    Ok(Json(json!({
        "data": data,
        "total": total,
        "page": page,
        "per_page": per_page,
        "total_pages": total_pages,
        "meta": {
            "total": total,
            "limit": limit,
            "page": page,
            "per_page": per_page,
            "total_pages": total_pages,
            "hanya_spk": hanya_spk,
            "hanya_belum_spk": hanya_belum_spk,
            "hanya_kumplit": hanya_kumplit,
            "hanya_belum_buku": hanya_belum_buku,
            "hanya_perlu_generate_ulang": hanya_perlu_generate_ulang,
            "terpotong": total > offset as i64 + data.len() as i64,
        },
    }))
    .into_response())
}

/// Klausa WHERE daftar pekerjaan picker buku kontrak beserta bind-nya:
/// pekerjaan aktif (status NULL dihitung aktif, sama seperti daftar
/// pekerjaan existing), filter tahun lewat kegiatan, pencarian nama paket
/// dan kode rekening, dan filter hanya yang sudah ada berkas SPK yang
/// disaring di server sebelum limit.
fn pekerjaan_clauses(
    query: &HashMap<String, String>,
) -> Result<(String, Vec<String>, bool, u64), ApiError> {
    let mut clauses: Vec<String> = vec!["(p.status IS NULL OR p.status != 'canceled')".into()];
    let mut binds: Vec<String> = Vec::new();
    if let Some(tahun) = parse_tahun(query.get("tahun").map(String::as_str))? {
        clauses
            .push("p.kegiatan_id IN (SELECT id FROM tbl_kegiatan WHERE tahun_anggaran = ?)".into());
        binds.push(tahun);
    }
    if let Some(term) = query
        .get("search")
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
    {
        let like = format!("%{}%", escape_like(term));
        clauses.push("(p.nama_paket LIKE ? OR p.kode_rekening LIKE ?)".into());
        binds.extend([like.clone(), like]);
    }
    let hanya_spk = parse_hanya_spk(query.get("hanya_spk").map(String::as_str));
    if hanya_spk {
        clauses.push(format!("{} > 0", spk_count_pekerjaan_sql()));
    }
    let limit = parse_limit(query.get("limit").map(String::as_str));
    Ok((
        format!(" WHERE {}", clauses.join(" AND ")),
        binds,
        hanya_spk,
        limit,
    ))
}

/// `GET /api/buku-kontrak/pekerjaan?tahun=&search=&hanya_spk=1&limit=`:
/// daftar pekerjaan aktif untuk picker buku kontrak mode Pekerjaan
/// (non-konsolidasi), beserta jumlah berkas SPK-nya, supaya ceklis "Hanya
/// yang sudah ada berkas SPK" bekerja sama seperti mode Konsolidasi.
/// Jumlah SPK dihitung dari berkas milik pekerjaan itu maupun mirror
/// kontraknya, aturan yang sama dengan daftar konsolidasi; penyaringan
/// `hanya_spk` dilakukan di server sebelum limit. Urutan sama dengan
/// daftar pekerjaan existing (terbaru dulu). Hasil dibatasi `limit`
/// (default 50, maks 100); `meta.terpotong` menyatakan totalnya melebihi
/// yang dikembalikan. Hanya admin. Data existing tidak diubah.
pub async fn pekerjaan(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;

    let (where_sql, binds, _hanya_spk, limit) = pekerjaan_clauses(&query)?;

    let count_sql = format!("SELECT COUNT(*) FROM tbl_pekerjaan p{where_sql}");
    let total: i64 = {
        let mut q = sqlx::query_scalar::<_, i64>(&count_sql);
        for b in &binds {
            q = q.bind(b);
        }
        q.fetch_one(&state.pool).await.map_err(media::internal)?
    };

    let sql = format!(
        "SELECT CAST(p.id AS SIGNED) AS id, p.nama_paket, p.kode_rekening, \
                CAST({} AS SIGNED) AS jumlah_berkas_spk \
         FROM tbl_pekerjaan p{where_sql} \
         ORDER BY p.created_at DESC, p.id DESC LIMIT ?",
        spk_count_pekerjaan_sql()
    );
    let rows = {
        let mut q = sqlx::query(&sql);
        for b in &binds {
            q = q.bind(b);
        }
        q.bind(limit)
            .fetch_all(&state.pool)
            .await
            .map_err(media::internal)?
    };

    let mut data: Vec<Value> = Vec::with_capacity(rows.len());
    for r in &rows {
        data.push(json!({
            "id": r.try_get::<i64, _>("id").map_err(media::internal)?,
            "nama_paket": r.try_get::<Option<String>, _>("nama_paket").map_err(media::internal)?,
            "kode_rekening": r.try_get::<Option<String>, _>("kode_rekening").map_err(media::internal)?,
            "jumlah_berkas_spk": r.try_get::<i64, _>("jumlah_berkas_spk").map_err(media::internal)?,
        }));
    }

    Ok(Json(json!({
        "data": data,
        "meta": {
            "total": total,
            "terpotong": total > data.len() as i64,
        },
    }))
    .into_response())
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

/// `POST /api/buku-kontrak/simpan` (multipart `kontrak_id`, `file`): simpan
/// PDF hasil gabungan buku kontrak sebagai berkas shared kontrak itu —
/// satu baris `tbl_berkas` berjenis `Buku Kontrak` dari server, dengan
/// `kontrak_id` terisi dan `pekerjaan_id` pekerjaan primer anggota,
/// sehingga tampil sekali di halaman kontrak dan sebagai mirror di tab
/// Berkas tiap pekerjaan anggota. Buat ulang menimpa buku kontrak shared
/// lama kontrak yang sama. Field `pekerjaan_id` lama tetap diterima untuk
/// kompatibilitas (jalur lama per pekerjaan, tanpa timpa); bila keduanya
/// dikirim, `kontrak_id` yang dipakai.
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

    let mut kontrak_id: Option<i64> = None;
    let mut pekerjaan_id: Option<i64> = None;
    let mut upload: Option<media::Upload> = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?
    {
        match field.name() {
            Some("kontrak_id") => {
                let teks = field
                    .text()
                    .await
                    .map_err(|e| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;
                kontrak_id = teks.trim().parse::<i64>().ok();
            }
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

    if kontrak_id.is_none() && pekerjaan_id.is_none() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Kontrak tujuan wajib diisi.",
        ));
    }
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

    // Kontrak jalur utama: validasi kontrak ada dan beranggota, tentukan
    // pekerjaan primer. Jalur lama per pekerjaan tetap seperti sebelumnya.
    let primer = match kontrak_id {
        Some(kid) => Some(berkas::pekerjaan_primer_kontrak(&state.pool, kid).await?),
        None => {
            berkas::ensure_pekerjaan_exists(&state.pool, pekerjaan_id.unwrap()).await?;
            None
        }
    };
    // Kompres sebelum disimpan supaya storage tidak membengkak oleh hasil
    // gabungan tanpa batas ukuran. Gagal kompres berarti file asli disimpan.
    upload.bytes = kompres_untuk_simpan(upload.bytes).await;
    let data = match (kontrak_id, primer) {
        (Some(kid), Some(primer)) => {
            berkas::simpan_berkas_shared_kontrak(
                &state,
                &headers,
                user.user_id,
                primer,
                kid,
                JENIS_BUKU_KONTRAK,
                &upload,
                &[],
            )
            .await?
        }
        _ => {
            berkas::simpan_berkas_baru(
                &state,
                &headers,
                user.user_id,
                pekerjaan_id.unwrap(),
                None,
                JENIS_BUKU_KONTRAK,
                &upload,
            )
            .await?
        }
    };
    Ok(Json(json!({ "data": data })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn berkas_spk_dikenali_seperti_susun_otomatis() {
        assert!(adalah_berkas_spk("SPK", None));
        assert!(adalah_berkas_spk("spk", Some("scan.pdf")));
        assert!(adalah_berkas_spk("Lainnya", Some("SPK Paket A.pdf")));
        assert!(adalah_berkas_spk(
            "Surat Perjanjian",
            Some("perjanjian.pdf")
        ));
        assert!(adalah_berkas_spk(
            "Lainnya",
            Some("Surat-Perjanjian_Kerja.pdf")
        ));
        // SPMK/SPPBJ bukan SPK dan tidak boleh ikut terhitung.
        assert!(!adalah_berkas_spk("SPMK", Some("SPMK.pdf")));
        assert!(!adalah_berkas_spk("SPPBJ", Some("sppbj.pdf")));
        assert!(!adalah_berkas_spk("Penawaran", Some("penawaran.pdf")));
        assert!(!adalah_berkas_spk("Buku Kontrak", Some("buku-kontrak.pdf")));
    }

    #[test]
    fn filter_hanya_spk_aktif_secara_default() {
        assert!(parse_hanya_spk(None));
        assert!(parse_hanya_spk(Some("1")));
        assert!(parse_hanya_spk(Some("true")));
        assert!(!parse_hanya_spk(Some("0")));
        assert!(!parse_hanya_spk(Some(" false ")));
        assert!(!parse_hanya_spk(Some("tidak")));
    }

    #[test]
    fn paginasi_dijepit_dan_total_halaman_benar() {
        let q = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect::<HashMap<_, _>>()
        };
        assert_eq!(parse_paginasi(&q(&[])), (1, 20));
        assert_eq!(
            parse_paginasi(&q(&[("page", "3"), ("per_page", "50")])),
            (3, 50)
        );
        assert_eq!(
            parse_paginasi(&q(&[("page", "0"), ("per_page", "9999")])),
            (1, 100)
        );
        assert_eq!(
            parse_paginasi(&q(&[("page", "abc"), ("per_page", "0")])),
            (1, 20)
        );
        // limit lama tetap diterima sebagai alias per_page.
        assert_eq!(parse_paginasi(&q(&[("limit", "10")])), (1, 10));
        assert_eq!(rentang_halaman(0, 1, 20), (0, 0));
        assert_eq!(rentang_halaman(41, 3, 20), (40, 3));
        // Halaman di luar rentang: offset melewati total, total_pages tetap.
        assert_eq!(rentang_halaman(41, 9, 20), (160, 3));
    }

    #[test]
    fn limit_dan_tahun_konsolidasi_divalidasi() {
        assert_eq!(parse_limit(None), BATAS_KONSOLIDASI);
        assert_eq!(parse_limit(Some("10")), 10);
        assert_eq!(parse_limit(Some("9999")), BATAS_KONSOLIDASI_MAKS);
        assert_eq!(parse_limit(Some("0")), BATAS_KONSOLIDASI);
        assert_eq!(parse_limit(Some("abc")), BATAS_KONSOLIDASI);
        assert_eq!(parse_tahun(None).unwrap(), None);
        assert_eq!(parse_tahun(Some("0")).unwrap(), None);
        assert_eq!(parse_tahun(Some("2026")).unwrap(), Some("2026".into()));
        assert!(parse_tahun(Some("26")).is_err());
        assert!(parse_tahun(Some("tahun")).is_err());
    }

    #[test]
    fn klausa_konsolidasi_hanya_kontrak_multi_paket() {
        let query: HashMap<String, String> = [
            ("tahun".into(), "2026".into()),
            ("search".into(), "paket_a".into()),
        ]
        .into_iter()
        .collect();
        let (where_sql, binds, hanya_spk, hanya_belum_spk, limit) =
            kontrak_clauses(&query, ModeDaftarKontrak::Konsolidasi).unwrap();
        // Konsolidasi: lebih dari satu pekerjaan pada pivot.
        assert!(where_sql.contains("kontrak_pekerjaan kp"), "{where_sql}");
        assert!(where_sql.contains("> 1"), "{where_sql}");
        // Tahun lewat kegiatan, sama seperti daftar kontrak existing.
        assert!(where_sql.contains("tahun_anggaran = ?"), "{where_sql}");
        // Default hanya yang sudah ada berkas SPK.
        assert!(hanya_spk);
        assert!(!hanya_belum_spk);
        assert!(where_sql.contains("tbl_berkas b"), "{where_sql}");
        assert_eq!(limit, BATAS_KONSOLIDASI);
        // Garis bawah pada pencarian di-escape agar bukan wildcard LIKE.
        assert!(binds.iter().any(|b| b == "%paket\\_a%"), "{binds:?}");
        assert_eq!(binds[0], "2026");

        let query: HashMap<String, String> =
            [("hanya_spk".into(), "0".into())].into_iter().collect();
        let (where_sql, binds, hanya_spk, hanya_belum_spk, _) =
            kontrak_clauses(&query, ModeDaftarKontrak::Konsolidasi).unwrap();
        assert!(!hanya_spk);
        assert!(!hanya_belum_spk);
        assert!(!where_sql.contains("tbl_berkas"), "{where_sql}");
        assert!(binds.is_empty());
    }

    #[test]
    fn klausa_daftar_kontrak_minimal_satu_anggota() {
        let query: HashMap<String, String> = [
            ("tahun".into(), "2026".into()),
            ("search".into(), "paket_a".into()),
        ]
        .into_iter()
        .collect();
        let (where_sql, binds, hanya_spk, hanya_belum_spk, limit) =
            kontrak_clauses(&query, ModeDaftarKontrak::Semua).unwrap();
        // Semua kontrak beranggota, termasuk satu pekerjaan: >= 1 anggota
        // gabungan utama+pivot, bukan > 1 pivot seperti konsolidasi.
        assert!(where_sql.contains(">= 1"), "{where_sql}");
        assert!(!where_sql.contains("> 1"), "{where_sql}");
        // Anggota gabungan: pivot dan pekerjaan utama, utama yang juga di
        // pivot tidak dihitung dua kali.
        assert!(where_sql.contains("kontrak_pekerjaan kp"), "{where_sql}");
        assert!(where_sql.contains("k.id_pekerjaan"), "{where_sql}");
        assert!(
            where_sql.contains("kp.pekerjaan_id = k.id_pekerjaan"),
            "{where_sql}"
        );
        // Tahun, pencarian (termasuk nama paket pekerjaan utama), dan
        // filter SPK sama pola dengan konsolidasi.
        assert!(where_sql.contains("tahun_anggaran = ?"), "{where_sql}");
        assert!(
            where_sql.contains("p.id = k.id_pekerjaan AND p.nama_paket LIKE ?"),
            "{where_sql}"
        );
        assert!(hanya_spk);
        assert!(!hanya_belum_spk);
        assert!(where_sql.contains("tbl_berkas b"), "{where_sql}");
        assert_eq!(limit, BATAS_KONSOLIDASI);
        assert_eq!(binds[0], "2026");
        // Enam bind pencarian: spk, kode paket, kode RUP, anggota pivot,
        // pekerjaan utama, penyedia.
        assert_eq!(binds.len(), 1 + 6, "{binds:?}");
        assert!(binds.iter().any(|b| b == "%paket\\_a%"), "{binds:?}");

        let query: HashMap<String, String> =
            [("hanya_spk".into(), "0".into())].into_iter().collect();
        let (where_sql, binds, hanya_spk, hanya_belum_spk, _) =
            kontrak_clauses(&query, ModeDaftarKontrak::Semua).unwrap();
        assert!(!hanya_spk);
        assert!(!hanya_belum_spk);
        assert!(!where_sql.contains("tbl_berkas"), "{where_sql}");
        assert!(where_sql.contains(">= 1"), "{where_sql}");
        assert!(binds.is_empty());
    }

    #[test]
    fn klausa_pekerjaan_filter_spk_di_server() {
        let query: HashMap<String, String> = [
            ("tahun".into(), "2026".into()),
            ("search".into(), "paket_a".into()),
            ("hanya_spk".into(), "1".into()),
            ("limit".into(), "9999".into()),
        ]
        .into_iter()
        .collect();
        let (where_sql, binds, hanya_spk, limit) = pekerjaan_clauses(&query).unwrap();
        // Hanya pekerjaan aktif, status NULL dihitung aktif.
        assert!(
            where_sql.contains("(p.status IS NULL OR p.status != 'canceled')"),
            "{where_sql}"
        );
        assert!(where_sql.contains("tahun_anggaran = ?"), "{where_sql}");
        // Pencarian nama paket dan kode rekening, garis bawah di-escape.
        assert!(where_sql.contains("p.nama_paket LIKE ?"), "{where_sql}");
        assert!(where_sql.contains("p.kode_rekening LIKE ?"), "{where_sql}");
        assert!(binds.iter().any(|b| b == "%paket\\_a%"), "{binds:?}");
        // Filter SPK disaring di WHERE sebelum limit, hitungan dari berkas
        // milik pekerjaan maupun mirror kontraknya.
        assert!(hanya_spk);
        assert!(where_sql.contains("b.pekerjaan_id = p.id"), "{where_sql}");
        assert!(
            where_sql.contains("b.kontrak_id IS NOT NULL"),
            "{where_sql}"
        );
        assert!(where_sql.contains("> 0"), "{where_sql}");
        assert_eq!(limit, BATAS_KONSOLIDASI_MAKS);

        let query: HashMap<String, String> =
            [("hanya_spk".into(), "0".into())].into_iter().collect();
        let (where_sql, binds, hanya_spk, _) = pekerjaan_clauses(&query).unwrap();
        assert!(!hanya_spk);
        assert!(!where_sql.contains("tbl_berkas"), "{where_sql}");
        assert!(binds.is_empty());
    }

    fn berkas_contoh(
        id: i64,
        jenis_dokumen: &str,
        original_name: Option<&str>,
        kontrak_id: Option<i64>,
    ) -> BerkasKelengkapan {
        BerkasKelengkapan {
            id,
            jenis_dokumen: jenis_dokumen.into(),
            original_name: original_name.map(str::to_string),
            file_name: None,
            kontrak_id,
            tanggal: None,
            ukuran_byte: None,
        }
    }

    fn kunci_kategori(indeks: Option<usize>) -> Option<&'static str> {
        indeks.map(|i| KATEGORI_KELENGKAPAN[i].kunci)
    }

    #[test]
    fn kategori_kelengkapan_sama_susun_otomatis_frontend() {
        // Tahap A jenis persis menang atas nama file: SPSE bernama berita
        // acara negosiasi tetap SPSE, bukan nego. SPSE/Penawaran hanya
        // dari jenis, nama mengandung tidak cukup.
        assert_eq!(
            kunci_kategori(kategori_berkas(
                "SPSE",
                Some("Berita Acara Negosiasi.pdf"),
                None
            )),
            Some("spse")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Penawaran", Some("nego.pdf"), None)),
            Some("penawaran")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Lainnya", Some("SPSE paket.pdf"), None)),
            None
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Lainnya", Some("penawaran.pdf"), None)),
            None
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Cover Kontrak", None, None)),
            Some("cover")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Hasil Negosiasi", None, None)),
            Some("nego")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("SPK", Some("cover.pdf"), None)),
            Some("spk")
        );
        // Tahap B nama mengandung: nphd/suket/uji kualitas dan padanannya.
        assert_eq!(
            kunci_kategori(kategori_berkas("Lainnya", Some("NPHD Desa.pdf"), None)),
            Some("nphd")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas(
                "Lainnya",
                Some("Naskah Perjanjian Hibah.pdf"),
                None
            )),
            Some("nphd")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Lainnya", Some("SUKET DESA X.pdf"), None)),
            Some("suket_desa")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas(
                "Lainnya",
                Some("Surat Keterangan Desa.pdf"),
                None
            )),
            Some("suket_desa")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas(
                "Lainnya",
                Some("Hasil Uji-Kualitas Beton.pdf"),
                None
            )),
            Some("uji_kualitas")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Lainnya", Some("uji mutu.pdf"), None)),
            Some("uji_kualitas")
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("Lainnya", None, Some("gambar-denah.pdf"))),
            Some("gambar")
        );
        // Buku kontrak hasil gabungan tidak pernah jadi kategori.
        assert_eq!(
            kunci_kategori(kategori_berkas("Buku Kontrak", Some("cover spk.pdf"), None)),
            None
        );
        assert_eq!(
            kunci_kategori(kategori_berkas("buku-kontrak", None, None)),
            None
        );
    }

    #[test]
    fn kelengkapan_dedupe_mirror_dan_status_shared() {
        let mut shared = berkas_contoh(10, "Buku Kontrak", Some("buku.pdf"), Some(1));
        shared.ukuran_byte = Some(12345);
        let hasil = hitung_kelengkapan([
            (1, berkas_contoh(2, "Cover Kontrak", None, Some(1))),
            (1, berkas_contoh(2, "Cover Kontrak", None, Some(1))),
            (1, berkas_contoh(3, "SPK", None, None)),
            (1, shared),
            // Kontrak 2: buku kontrak lama menempel pekerjaan (kontrak_id
            // kosong) bukan kategori dan tidak dihitung ada; shared
            // kontrak 1 yang ikut lewat pekerjaan anggota juga tidak.
            (
                2,
                berkas_contoh(10, "Buku Kontrak", Some("buku.pdf"), Some(1)),
            ),
            (2, berkas_contoh(11, "Buku Kontrak", Some("lama.pdf"), None)),
            (2, berkas_contoh(12, "Gambar", None, None)),
        ]);
        let k1 = &hasil[&1];
        assert_eq!(k1.skor(), 2);
        assert_eq!(k1.jumlah[0], 1, "cover mirror tidak dobel");
        assert_eq!(k1.jumlah[1], 1);
        let buku1 = k1.buku_kontrak_json();
        assert_eq!(buku1["ada"], true);
        assert_eq!(buku1["berkas_id"], 10);
        assert_eq!(buku1["ukuran_byte"], 12345);

        let k2 = &hasil[&2];
        assert_eq!(k2.skor(), 1, "hanya gambar; buku kontrak bukan kategori");
        let buku2 = k2.buku_kontrak_json();
        assert_eq!(buku2["ada"], false);
        assert_eq!(buku2["berkas_id"], Value::Null);
        assert_eq!(buku2["tanggal"], Value::Null);
        assert_eq!(buku2["ukuran_byte"], Value::Null);
    }

    #[test]
    fn badge_dan_filter_spk_sama_kategori_kelengkapan() {
        // Kasus screenshot: berkas kategori lain yang nama filenya
        // mengandung "spk" tidak boleh membuat badge "Ada SPK" sementara
        // kategori SPK kosong.
        let hasil = hitung_kelengkapan([
            (
                1,
                berkas_contoh(1, "SPSE", Some("SPK 000.3.2-1005-2026.pdf"), None),
            ),
            (
                1,
                berkas_contoh(2, "Penawaran", Some("penawaran spk.pdf"), None),
            ),
            (
                1,
                berkas_contoh(3, "Cover Kontrak", Some("cover-spk.pdf"), None),
            ),
            (
                1,
                berkas_contoh(
                    4,
                    "Buku Kontrak",
                    Some("Buku Kontrak - SPK 000.3.2.pdf"),
                    Some(1),
                ),
            ),
            // Kontrak 2: SPK sungguhan dari jenis dan dari nama surat
            // perjanjian tanpa jenis kategori lain.
            (2, berkas_contoh(5, "SPK", Some("scan.pdf"), None)),
            (
                2,
                berkas_contoh(6, "Lainnya", Some("Surat Perjanjian Kerja.pdf"), None),
            ),
        ]);
        assert_eq!(hasil[&1].jumlah_spk(), 0);
        assert!(!lolos_filter_kelengkapan(
            Some(&hasil[&1]),
            true,
            false,
            false,
            false,
            false
        ));
        assert_eq!(hasil[&2].jumlah_spk(), 2);
        assert!(lolos_filter_kelengkapan(
            Some(&hasil[&2]),
            true,
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn kelengkapan_json_sembilan_kategori_berurutan() {
        let baris: Vec<(i64, BerkasKelengkapan)> = [
            "Cover Kontrak",
            "SPK",
            "Nego",
            "SPSE",
            "Penawaran",
            "Gambar",
        ]
        .iter()
        .enumerate()
        .map(|(i, jenis)| (7, berkas_contoh(i as i64 + 1, jenis, None, None)))
        .chain([
            (7, berkas_contoh(20, "Lainnya", Some("nphd.pdf"), None)),
            (
                7,
                berkas_contoh(21, "Lainnya", Some("suket desa.pdf"), None),
            ),
            (
                7,
                berkas_contoh(22, "Lainnya", Some("uji kualitas.pdf"), None),
            ),
        ])
        .collect();
        let hasil = hitung_kelengkapan(baris);
        let json = hasil[&7].kelengkapan_json();
        assert_eq!(json["skor"], 9);
        assert_eq!(json["total"], 9);
        let kunci: Vec<&str> = json["kategori"]
            .as_array()
            .unwrap()
            .iter()
            .map(|k| k["kunci"].as_str().unwrap())
            .collect();
        assert_eq!(
            kunci,
            [
                "cover",
                "spk",
                "nego",
                "spse",
                "penawaran",
                "gambar",
                "nphd",
                "suket_desa",
                "uji_kualitas"
            ]
        );
        assert!(json["kategori"]
            .as_array()
            .unwrap()
            .iter()
            .all(|k| k["ada"] == true && k["jumlah"] == 1));
    }

    #[test]
    fn filter_kumplit_dan_belum_buku() {
        assert!(parse_filter_aktif(Some("1")));
        assert!(parse_filter_aktif(Some(" true ")));
        assert!(!parse_filter_aktif(None));
        assert!(!parse_filter_aktif(Some("0")));
        assert!(!parse_filter_aktif(Some("tidak")));

        let kumplit = KelengkapanKontrak {
            jumlah: [1; 9],
            tanggal_sumber: Vec::new(),
            buku_kontrak: None,
        };
        assert!(lolos_filter_kelengkapan(
            Some(&kumplit),
            false,
            false,
            true,
            false,
            false
        ));
        assert!(lolos_filter_kelengkapan(
            Some(&kumplit),
            true,
            false,
            true,
            true,
            false
        ));
        let kurang = KelengkapanKontrak {
            jumlah: [1, 1, 1, 1, 1, 1, 1, 1, 0],
            tanggal_sumber: Vec::new(),
            buku_kontrak: Some((5, None, Some(10))),
        };
        assert!(!lolos_filter_kelengkapan(
            Some(&kurang),
            false,
            false,
            true,
            false,
            false
        ));
        assert!(!lolos_filter_kelengkapan(
            Some(&kurang),
            false,
            false,
            false,
            true,
            false
        ));
        assert!(lolos_filter_kelengkapan(
            Some(&kurang),
            true,
            false,
            false,
            false,
            false
        ));
        assert!(!lolos_filter_kelengkapan(
            None, true, false, false, false, false
        ));
        assert!(lolos_filter_kelengkapan(
            None, false, false, false, true, false
        ));
        // Tanpa berkas sumber yang lebih baru, filter perlu generate
        // ulang tidak meloloskan siapa pun.
        assert!(!lolos_filter_kelengkapan(
            Some(&kurang),
            false,
            false,
            false,
            false,
            true
        ));
        assert!(!lolos_filter_kelengkapan(
            None, false, false, false, false, true
        ));
    }

    #[test]
    fn filter_belum_spk_kebalikan_hanya_spk() {
        // Urutan jumlah: Cover, SPK, Nego, SPSE, Penawaran, Gambar,
        // NPHD, Suket Desa, Uji Kualitas.
        let belum_spk = KelengkapanKontrak {
            jumlah: [1, 0, 1, 0, 0, 0, 0, 0, 0],
            tanggal_sumber: Vec::new(),
            buku_kontrak: None,
        };
        let ada_spk = KelengkapanKontrak {
            jumlah: [0, 2, 0, 0, 0, 0, 0, 0, 0],
            tanggal_sumber: Vec::new(),
            buku_kontrak: Some((5, None, Some(10))),
        };
        // Belum SPK lolos hanya_belum_spk, tidak lolos hanya_spk;
        // ada SPK sebaliknya.
        assert!(lolos_filter_kelengkapan(
            Some(&belum_spk),
            false,
            true,
            false,
            false,
            false
        ));
        assert!(!lolos_filter_kelengkapan(
            Some(&belum_spk),
            true,
            false,
            false,
            false,
            false
        ));
        assert!(!lolos_filter_kelengkapan(
            Some(&ada_spk),
            false,
            true,
            false,
            false,
            false
        ));
        assert!(lolos_filter_kelengkapan(
            Some(&ada_spk),
            true,
            false,
            false,
            false,
            false
        ));
        // Kontrak tanpa berkas sama sekali terhitung belum SPK.
        assert!(lolos_filter_kelengkapan(
            None, false, true, false, false, false
        ));
        assert!(!lolos_filter_kelengkapan(
            None, true, false, false, false, false
        ));
        // Keduanya aktif sekaligus: tidak ada yang lolos.
        assert!(!lolos_filter_kelengkapan(
            Some(&belum_spk),
            true,
            true,
            false,
            false,
            false
        ));
        assert!(!lolos_filter_kelengkapan(
            Some(&ada_spk),
            true,
            true,
            false,
            false,
            false
        ));
        // Gabung filter lain: belum SPK + belum buku.
        assert!(lolos_filter_kelengkapan(
            Some(&belum_spk),
            false,
            true,
            false,
            true,
            false
        ));
        assert!(!lolos_filter_kelengkapan(
            Some(&ada_spk),
            false,
            true,
            false,
            true,
            false
        ));

        // Klausa: hanya_belum_spk=1 tanpa hanya_spk eksplisit
        // mematikan default hanya_spk dan pra-saring SQL-nya, supaya
        // kontrak belum SPK tidak terbuang sebelum penyaringan eksak.
        let query: HashMap<String, String> = [("hanya_belum_spk".into(), "1".into())]
            .into_iter()
            .collect();
        let (where_sql, _, hanya_spk, hanya_belum_spk, _) =
            kontrak_clauses(&query, ModeDaftarKontrak::Semua).unwrap();
        assert!(hanya_belum_spk);
        assert!(!hanya_spk);
        assert!(!where_sql.contains("tbl_berkas"), "{where_sql}");
        // Keduanya eksplisit aktif: keduanya berlaku (hasil kosong).
        let query: HashMap<String, String> = [
            ("hanya_spk".into(), "1".into()),
            ("hanya_belum_spk".into(), "1".into()),
        ]
        .into_iter()
        .collect();
        let (_, _, hanya_spk, hanya_belum_spk, _) =
            kontrak_clauses(&query, ModeDaftarKontrak::Semua).unwrap();
        assert!(hanya_spk);
        assert!(hanya_belum_spk);
        // Daftar konsolidasi lama tidak mengenal filter ini.
        let query: HashMap<String, String> = [("hanya_belum_spk".into(), "1".into())]
            .into_iter()
            .collect();
        let (_, _, hanya_spk, hanya_belum_spk, _) =
            kontrak_clauses(&query, ModeDaftarKontrak::Konsolidasi).unwrap();
        assert!(!hanya_belum_spk);
        assert!(hanya_spk);
    }

    fn berkas_bertanggal(
        id: i64,
        jenis_dokumen: &str,
        original_name: Option<&str>,
        kontrak_id: Option<i64>,
        detik: i64,
    ) -> BerkasKelengkapan {
        let mut berkas = berkas_contoh(id, jenis_dokumen, original_name, kontrak_id);
        berkas.tanggal = DateTime::from_timestamp(detik, 0);
        berkas
    }

    #[test]
    fn perlu_generate_ulang_dari_berkas_kategori_lebih_baru() {
        // Buku di detik 1000. Gambar (2000) dan Nego (3000) sesudahnya
        // memicu; SPK lama (500) dan berkas non-kategori baru (4000)
        // tidak. Gambar yang sama muncul dua kali (mirror) tetap
        // dihitung sekali.
        let baris = |buku_duluan: bool| {
            let buku = berkas_bertanggal(10, "Buku Kontrak", Some("buku.pdf"), Some(1), 1000);
            let sumber = [
                berkas_bertanggal(2, "SPK", None, None, 500),
                berkas_bertanggal(3, "Gambar", None, None, 2000),
                berkas_bertanggal(3, "Gambar", None, None, 2000),
                berkas_bertanggal(4, "Nego", None, None, 3000),
                berkas_bertanggal(5, "Lainnya", Some("catatan rapat.pdf"), None, 4000),
            ];
            let mut semua: Vec<(i64, BerkasKelengkapan)> =
                sumber.into_iter().map(|b| (1, b)).collect();
            if buku_duluan {
                semua.insert(0, (1, buku));
            } else {
                semua.push((1, buku));
            }
            semua
        };
        // Urutan baris buku pertama maupun terakhir hasilnya sama.
        for buku_duluan in [true, false] {
            let hasil = hitung_kelengkapan(baris(buku_duluan));
            let k = &hasil[&1];
            assert!(k.perlu_generate_ulang());
            let buku = k.buku_kontrak_json();
            assert_eq!(buku["perlu_generate_ulang"], true);
            assert_eq!(buku["jumlah_berkas_lebih_baru"], 2);
            let kategori: Vec<(&str, i64)> = buku["kategori_lebih_baru"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| (x["kunci"].as_str().unwrap(), x["jumlah"].as_i64().unwrap()))
                .collect();
            // Urutan kategori tetap: Nego sebelum Gambar.
            assert_eq!(kategori, [("nego", 1), ("gambar", 1)]);
            assert_eq!(buku["berkas_lebih_baru_terbaru"]["kunci"], "nego");
            assert_eq!(buku["berkas_lebih_baru_terbaru"]["label"], "Nego");
            assert!(buku["berkas_lebih_baru_terbaru"]["tanggal"].is_string());
            assert!(lolos_filter_kelengkapan(
                Some(k),
                false,
                false,
                false,
                false,
                true
            ));
        }

        // Semua berkas kategori sebelum buku: tidak perlu generate ulang.
        let hasil = hitung_kelengkapan([
            (1, berkas_bertanggal(2, "SPK", None, None, 500)),
            (1, berkas_bertanggal(3, "Gambar", None, None, 999)),
            (
                1,
                berkas_bertanggal(10, "Buku Kontrak", Some("buku.pdf"), Some(1), 1000),
            ),
        ]);
        let buku = hasil[&1].buku_kontrak_json();
        assert_eq!(buku["perlu_generate_ulang"], false);
        assert_eq!(buku["jumlah_berkas_lebih_baru"], 0);
        assert_eq!(buku["kategori_lebih_baru"].as_array().unwrap().len(), 0);
        assert_eq!(buku["berkas_lebih_baru_terbaru"], Value::Null);

        // Tanpa buku shared (buku lama menempel pekerjaan tidak
        // dihitung ada): tidak perlu generate ulang walau ada berkas baru.
        let hasil = hitung_kelengkapan([
            (1, berkas_bertanggal(3, "Gambar", None, None, 2000)),
            (
                1,
                berkas_bertanggal(11, "Buku Kontrak", Some("lama.pdf"), None, 1000),
            ),
        ]);
        let buku = hasil[&1].buku_kontrak_json();
        assert_eq!(buku["ada"], false);
        assert_eq!(buku["perlu_generate_ulang"], false);
        assert_eq!(buku["jumlah_berkas_lebih_baru"], 0);
        assert_eq!(buku["berkas_lebih_baru_terbaru"], Value::Null);
    }

    #[test]
    fn jenis_buku_kontrak_tetap_dari_server() {
        assert_eq!(JENIS_BUKU_KONTRAK, "Buku Kontrak");
    }
}
