//! `GET /api/plus/ringkasan` — satu request untuk dashboard **arumanis+**.
//!
//! Mengelompokkan paket per **bidang dinas** (`bidang_id`, migrasi `0022_bidang`):
//! AMS, PKP, BANGTAH. Bidang tanpa paket tetap tampil dengan angka nol.
//!
//! Akses ter-scope per bidang (lihat `bidang::require_bidang_access`): admin
//! semua bidang, user lain hanya bidang penugasannya (semua widget gabungan
//! ikut tersaring), belum ditugaskan 403. `?bidang=KODE`/`?bidang_id=` yang
//! sah mempersempit ringkasan ke satu bidang; di luar izin 403.
//!
//! Aturan hitung:
//! - Paket aktif: status bukan `canceled`, tahun anggaran kegiatan.
//! - Progres fisik & realisasi keuangan: nilai **terbaru per paket**
//!   (`tanggal`, lalu `id`), sehingga satu paket tidak dihitung berkali-kali.

use axum::{
    extract::{RawQuery, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Datelike, NaiveDate, Utc};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};

use crate::{
    bidang::BidangAccess,
    capaian_bidang::persen,
    dashboard::{rows, Bind},
    php, storage_guard,
    AppState,
};

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Fragmen filter bidang + bind lengkap (bind dasar dulu, lalu id bidang),
/// untuk ditempel setelah klausa `WHERE … = ?` query ringkasan.
fn scoped_binds(base: Bind, access: &BidangAccess, expr: &str) -> (String, Vec<Bind>) {
    let (frag, mut bidang_binds) = access.sql_filter(expr);
    let mut binds = vec![base];
    binds.append(&mut bidang_binds);
    (frag, binds)
}

const EXPR_TBL: &str = "COALESCE(tbl_pekerjaan.bidang_id, tbl_kegiatan.bidang_id)";

/// Satu baris riwayat progres: paket, bidang, tanggal, id riwayat, nilai.
pub type Riwayat = (i64, i64, Option<NaiveDate>, i64, f64);

/// Nilai terbaru per paket (tanggal lalu id). `None` tanggal dianggap paling awal.
pub fn terbaru_per_paket(rows: &[Riwayat]) -> std::collections::HashMap<i64, &Riwayat> {
    let mut peta: std::collections::HashMap<i64, &Riwayat> = std::collections::HashMap::new();
    for r in rows {
        match peta.get(&r.0) {
            None => {
                peta.insert(r.0, r);
            }
            Some(lama) => {
                if (r.2, r.3) > (lama.2, lama.3) {
                    peta.insert(r.0, r);
                }
            }
        }
    }
    peta
}

/// Jumlah nilai terbaru per bidang (SP2D bila baris keuangan, persen bila fisik).
pub fn jumlah_terbaru_per_bidang(rows: &[Riwayat]) -> std::collections::HashMap<i64, f64> {
    let mut hasil: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
    for r in terbaru_per_paket(rows).values() {
        *hasil.entry(r.1).or_insert(0.0) += r.4;
    }
    hasil
}

/// Rata-rata persen terbaru per bidang (paket tanpa riwayat tidak dihitung).
pub fn rata_terbaru_per_bidang(rows: &[Riwayat]) -> std::collections::HashMap<i64, f64> {
    let mut jumlah: std::collections::HashMap<i64, (f64, i64)> = std::collections::HashMap::new();
    for r in terbaru_per_paket(rows).values() {
        let e = jumlah.entry(r.1).or_insert((0.0, 0));
        e.0 += r.4;
        e.1 += 1;
    }
    jumlah
        .into_iter()
        .map(|(b, (total, n))| (b, if n > 0 { total / n as f64 } else { 0.0 }))
        .collect()
}

/// `GET /api/plus/ringkasan?tahun=2026`
pub async fn ringkasan(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Response, ApiError> {
    let (_actor, access) = crate::bidang::require_bidang_access(&state, &headers).await?;
    let p = php::Params::parse(raw.as_deref());
    let tahun = p
        .get("tahun")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| Utc::now().year().to_string());

    // Filter bidang opsional (`?bidang=AMS` atau `?bidang_id=1`): di luar izin
    // 403, tidak dikenal 422. Bila sah, seluruh ringkasan (termasuk widget
    // gabungan) dipersempit ke bidang itu, juga untuk admin.
    let bidang_param = p
        .get("bidang")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let bidang_id_param = p
        .get("bidang_id")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let access = if bidang_param.is_none() && bidang_id_param.is_none() {
        access
    } else {
        let semua = crate::bidang::semua_bidang(&state.pool)
            .await
            .map_err(internal)?;
        let target = semua.iter().find(|b| {
            bidang_param
                .as_deref()
                .is_some_and(|kode| b.kode.eq_ignore_ascii_case(kode))
                || bidang_id_param
                    .as_deref()
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|id| b.id == id)
        });
        match target {
            None => {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Bidang tidak dikenal.",
                ))
            }
            Some(target) => {
                access.check_kode(&target.kode)?;
                access.narrowed_to(target)
            }
        }
    };

    let body = build(&state.pool, &tahun, &access).await.map_err(internal)?;
    Ok(Json(body).into_response())
}

async fn build(
    pool: &MySqlPool,
    tahun: &str,
    access: &BidangAccess,
) -> Result<Value, sqlx::Error> {
    // Non-admin hanya melihat baris bidangnya; admin semua bidang aktif.
    let (frag_bidang, binds_bidang) = if access.is_admin {
        (String::new(), Vec::new())
    } else {
        let placeholders = vec!["?"; access.bidangs.len()].join(",");
        (
            format!(" AND id IN ({placeholders})"),
            access.ids().into_iter().map(Bind::Int).collect::<Vec<_>>(),
        )
    };
    let bidang_rows = rows(
        pool,
        &format!(
            "SELECT id, kode, nama, warna, urutan FROM bidang WHERE is_active = 1{frag_bidang} ORDER BY urutan, id"
        ),
        &binds_bidang,
    )
    .await?;

    let (frag, binds) = scoped_binds(Bind::Text(tahun.to_string()), access, EXPR_TBL);
    let paket_rows = rows(
        pool,
        &format!("SELECT COALESCE(tbl_pekerjaan.bidang_id, tbl_kegiatan.bidang_id, 0) AS bidang_id, \
         COUNT(*) AS paket, \
         CAST(SUM(CASE WHEN (EXISTS (SELECT 1 FROM tbl_kontrak WHERE tbl_kontrak.id_pekerjaan = tbl_pekerjaan.id) \
            OR EXISTS (SELECT 1 FROM kontrak_pekerjaan WHERE kontrak_pekerjaan.pekerjaan_id = tbl_pekerjaan.id)) \
            THEN 1 ELSE 0 END) AS SIGNED) AS berkontrak, \
         CAST(SUM(tbl_pekerjaan.pagu) AS DOUBLE) AS pagu \
         FROM tbl_pekerjaan INNER JOIN tbl_kegiatan ON tbl_kegiatan.id = tbl_pekerjaan.kegiatan_id \
         WHERE (tbl_pekerjaan.status IS NULL OR tbl_pekerjaan.status <> 'canceled') \
           AND tbl_kegiatan.tahun_anggaran = ?{frag} \
         GROUP BY COALESCE(tbl_pekerjaan.bidang_id, tbl_kegiatan.bidang_id, 0)"),
        &binds,
    )
    .await?;

    let (frag, binds) = scoped_binds(Bind::Text(tahun.to_string()), access, "bidang_id");
    let kegiatan_rows = rows(
        pool,
        &format!("SELECT COALESCE(bidang_id, 0) AS bidang_id, COUNT(*) AS kegiatan, \
         CAST(SUM(pagu) AS DOUBLE) AS pagu_kegiatan \
         FROM tbl_kegiatan WHERE tahun_anggaran = ?{frag} GROUP BY COALESCE(bidang_id, 0)"),
        &binds,
    )
    .await?;

    let (frag, binds) = scoped_binds(Bind::Text(tahun.to_string()), access, EXPR_TBL);
    let fisik_rows = rows(
        pool,
        &format!("SELECT CAST(tbl_pekerjaan.id AS SIGNED) AS pid, \
         CAST(COALESCE(tbl_pekerjaan.bidang_id, tbl_kegiatan.bidang_id, 0) AS SIGNED) AS bidang_id, \
         h.tanggal AS tgl, CAST(h.id AS SIGNED) AS hid, CAST(h.persen AS DOUBLE) AS nilai \
         FROM pekerjaan_progress_estimasi_history h \
         INNER JOIN tbl_pekerjaan ON tbl_pekerjaan.id = h.pekerjaan_id \
         INNER JOIN tbl_kegiatan ON tbl_kegiatan.id = tbl_pekerjaan.kegiatan_id \
         WHERE h.tipe = 'realisasi' AND h.jenis = 'fisik' \
           AND (tbl_pekerjaan.status IS NULL OR tbl_pekerjaan.status <> 'canceled') \
           AND tbl_kegiatan.tahun_anggaran = ?{frag}"),
        &binds,
    )
    .await?;

    let (frag, binds) = scoped_binds(Bind::Text(tahun.to_string()), access, EXPR_TBL);
    let keuangan_rows = rows(
        pool,
        &format!("SELECT CAST(tbl_pekerjaan.id AS SIGNED) AS pid, \
         CAST(COALESCE(tbl_pekerjaan.bidang_id, tbl_kegiatan.bidang_id, 0) AS SIGNED) AS bidang_id, \
         h.tanggal AS tgl, CAST(h.id AS SIGNED) AS hid, CAST(h.nilai AS DOUBLE) AS nilai \
         FROM pekerjaan_progress_estimasi_history h \
         INNER JOIN tbl_pekerjaan ON tbl_pekerjaan.id = h.pekerjaan_id \
         INNER JOIN tbl_kegiatan ON tbl_kegiatan.id = tbl_pekerjaan.kegiatan_id \
         WHERE h.tipe = 'realisasi' AND h.jenis = 'keuangan' \
           AND (tbl_pekerjaan.status IS NULL OR tbl_pekerjaan.status <> 'canceled') \
           AND tbl_kegiatan.tahun_anggaran = ?{frag}"),
        &binds,
    )
    .await?;

    let mut paket: std::collections::HashMap<i64, (i64, i64, f64)> =
        std::collections::HashMap::new();
    for r in &paket_rows {
        paket.insert(
            r.try_get("bidang_id")?,
            (
                r.try_get("paket")?,
                r.try_get("berkontrak")?,
                r.try_get::<Option<f64>, _>("pagu")?.unwrap_or(0.0),
            ),
        );
    }
    let mut kegiatan: std::collections::HashMap<i64, (i64, f64)> =
        std::collections::HashMap::new();
    for r in &kegiatan_rows {
        kegiatan.insert(
            r.try_get("bidang_id")?,
            (
                r.try_get("kegiatan")?,
                r.try_get::<Option<f64>, _>("pagu_kegiatan")?.unwrap_or(0.0),
            ),
        );
    }

    let mut baris_fisik: Vec<Riwayat> = Vec::with_capacity(fisik_rows.len());
    for r in &fisik_rows {
        baris_fisik.push((
            r.try_get("pid")?,
            r.try_get("bidang_id")?,
            r.try_get("tgl")?,
            r.try_get("hid")?,
            r.try_get::<Option<f64>, _>("nilai")?.unwrap_or(0.0),
        ));
    }
    let mut baris_keuangan: Vec<Riwayat> = Vec::with_capacity(keuangan_rows.len());
    for r in &keuangan_rows {
        baris_keuangan.push((
            r.try_get("pid")?,
            r.try_get("bidang_id")?,
            r.try_get("tgl")?,
            r.try_get("hid")?,
            r.try_get::<Option<f64>, _>("nilai")?.unwrap_or(0.0),
        ));
    }

    let sp2d = jumlah_terbaru_per_bidang(&baris_keuangan);
    let progres = rata_terbaru_per_bidang(&baris_fisik);

    let mut data: Vec<Value> = Vec::with_capacity(bidang_rows.len());
    let (mut t_paket, mut t_berkontrak, mut t_pagu, mut t_sp2d, mut t_kegiatan) =
        (0i64, 0i64, 0.0f64, 0.0f64, 0i64);

    for r in &bidang_rows {
        let id: u64 = r.try_get::<u8, _>("id").map(u64::from)?;
        let key = id as i64;
        let (jml, kontrak, pagu) = paket.get(&key).copied().unwrap_or((0, 0, 0.0));
        let (jml_kegiatan, pagu_kegiatan) = kegiatan.get(&key).copied().unwrap_or((0, 0.0));
        let nilai = sp2d.get(&key).copied().unwrap_or(0.0);
        let fisik = progres.get(&key).copied().unwrap_or(0.0);

        t_paket += jml;
        t_berkontrak += kontrak;
        t_pagu += pagu;
        t_sp2d += nilai;
        t_kegiatan += jml_kegiatan;

        data.push(json!({
            "kode": r.try_get::<String, _>("kode")?,
            "nama": r.try_get::<String, _>("nama")?,
            "warna": r.try_get::<String, _>("warna")?,
            "urutan": r.try_get::<i8, _>("urutan").unwrap_or(0),
            "kegiatan": jml_kegiatan,
            "pagu_kegiatan": pagu_kegiatan,
            "paket": jml,
            "berkontrak": kontrak,
            "belum_berkontrak": (jml - kontrak).max(0),
            "pagu": pagu,
            "sp2d": nilai,
            "persen_keuangan": persen(nilai, pagu),
            "progres_fisik": php::round(fisik, 1),
        }));
    }


    // --- tambahan seksi desain arumanis+ ---
    let tahun_num: i64 = tahun.parse().unwrap_or(0);

    // Kurva S: rata-rata persen rencana & realisasi per bulan.
    let (frag, binds) = scoped_binds(Bind::Int(tahun_num), access, EXPR_TBL);
    let kurva_rows = rows(
        pool,
        &format!("SELECT MONTH(h.tanggal) AS bulan, h.tipe AS tipe, \
         CAST(AVG(h.persen) AS DOUBLE) AS rata \
         FROM pekerjaan_progress_estimasi_history h \
         INNER JOIN tbl_pekerjaan ON tbl_pekerjaan.id = h.pekerjaan_id \
         INNER JOIN tbl_kegiatan ON tbl_kegiatan.id = tbl_pekerjaan.kegiatan_id \
         WHERE h.jenis = 'fisik' AND h.tipe IN ('rencana', 'realisasi') \
           AND h.tanggal IS NOT NULL AND YEAR(h.tanggal) = ?{frag} \
           AND (tbl_pekerjaan.status IS NULL OR tbl_pekerjaan.status <> 'canceled') \
         GROUP BY MONTH(h.tanggal), h.tipe"),
        &binds,
    )
    .await?;

    let mut kurva = [[0.0f64; 2]; 12];
    for r in &kurva_rows {
        let bulan: i64 = r.try_get("bulan")?;
        let tipe: String = r.try_get("tipe")?;
        let rata: f64 = r.try_get::<Option<f64>, _>("rata")?.unwrap_or(0.0);
        if (1..=12).contains(&bulan) {
            let idx = (bulan - 1) as usize;
            if tipe == "rencana" {
                kurva[idx][0] = php::round(rata, 1);
            } else {
                kurva[idx][1] = php::round(rata, 1);
            }
        }
    }
    let kurva_json: Vec<Value> = kurva
        .iter()
        .enumerate()
        .map(|(i, v)| json!({ "bulan": i + 1, "rencana": v[0], "realisasi": v[1] }))
        .collect();

    // Rencana fisik terbaru per paket, untuk deviasi jadwal.
    let (frag, binds) = scoped_binds(Bind::Text(tahun.to_string()), access, EXPR_TBL);
    let rencana_rows = rows(
        pool,
        &format!("SELECT CAST(tbl_pekerjaan.id AS SIGNED) AS pid, \
         CAST(COALESCE(tbl_pekerjaan.bidang_id, tbl_kegiatan.bidang_id, 0) AS SIGNED) AS bidang_id, \
         h.tanggal AS tgl, CAST(h.id AS SIGNED) AS hid, CAST(h.persen AS DOUBLE) AS nilai \
         FROM pekerjaan_progress_estimasi_history h \
         INNER JOIN tbl_pekerjaan ON tbl_pekerjaan.id = h.pekerjaan_id \
         INNER JOIN tbl_kegiatan ON tbl_kegiatan.id = tbl_pekerjaan.kegiatan_id \
         WHERE h.tipe = 'rencana' AND h.jenis = 'fisik' \
           AND (tbl_pekerjaan.status IS NULL OR tbl_pekerjaan.status <> 'canceled') \
           AND tbl_kegiatan.tahun_anggaran = ?{frag}"),
        &binds,
    )
    .await?;
    let mut baris_rencana: Vec<Riwayat> = Vec::with_capacity(rencana_rows.len());
    for r in &rencana_rows {
        baris_rencana.push((
            r.try_get("pid")?,
            r.try_get("bidang_id")?,
            r.try_get("tgl")?,
            r.try_get("hid")?,
            r.try_get::<Option<f64>, _>("nilai")?.unwrap_or(0.0),
        ));
    }
    let rencana_paket = terbaru_per_paket(&baris_rencana);
    let realisasi_paket = terbaru_per_paket(&baris_fisik);

    // Info paket (nama, bidang, pagu) untuk daftar "perlu perhatian".
    let (frag, binds) = scoped_binds(Bind::Text(tahun.to_string()), access, EXPR_TBL);
    let info_rows = rows(
        pool,
        &format!("SELECT CAST(tbl_pekerjaan.id AS SIGNED) AS pid, tbl_pekerjaan.nama_paket AS nama, \
         CAST(tbl_pekerjaan.pagu AS DOUBLE) AS pagu, COALESCE(b.kode, '-') AS kode, \
         CAST(CASE WHEN (EXISTS (SELECT 1 FROM tbl_kontrak WHERE tbl_kontrak.id_pekerjaan = tbl_pekerjaan.id) \
            OR EXISTS (SELECT 1 FROM kontrak_pekerjaan WHERE kontrak_pekerjaan.pekerjaan_id = tbl_pekerjaan.id)) \
            THEN 1 ELSE 0 END AS SIGNED) AS berkontrak \
         FROM tbl_pekerjaan INNER JOIN tbl_kegiatan ON tbl_kegiatan.id = tbl_pekerjaan.kegiatan_id \
         LEFT JOIN bidang b ON b.id = COALESCE(tbl_pekerjaan.bidang_id, tbl_kegiatan.bidang_id) \
         WHERE (tbl_pekerjaan.status IS NULL OR tbl_pekerjaan.status <> 'canceled') \
           AND tbl_kegiatan.tahun_anggaran = ?{frag}"),
        &binds,
    )
    .await?;

    let mut tahapan = [0i64; 5];
    let mut jadwal = [0i64; 4]; // terlambat, tepat, lebih cepat, belum progres
    let mut perhatian: Vec<(f64, i64)> = Vec::new();

    for r in &info_rows {
        let pid: i64 = r.try_get("pid")?;
        let berkontrak: i64 = r.try_get("berkontrak")?;
        let realisasi = realisasi_paket.get(&pid).map(|x| x.4);
        let rencana = rencana_paket.get(&pid).map(|x| x.4);

        let tahap = match (berkontrak, realisasi) {
            (0, _) => 0,
            (_, None) => 1,
            (_, Some(v)) if v >= 100.0 => 4,
            (_, Some(v)) if v >= 80.0 => 3,
            _ => 2,
        };
        tahapan[tahap] += 1;

        match (rencana, realisasi) {
            (Some(ren), Some(real)) => {
                let dev = real - ren;
                if dev < -5.0 {
                    jadwal[0] += 1;
                    perhatian.push((dev, pid));
                } else if dev > 5.0 {
                    jadwal[2] += 1;
                } else {
                    jadwal[1] += 1;
                }
            }
            (_, Some(_)) => jadwal[1] += 1,
            _ => jadwal[3] += 1,
        }
    }

    perhatian.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let mut perhatian_json: Vec<Value> = Vec::new();
    for (dev, pid) in perhatian.iter().take(5) {
        if let Some(r) = info_rows.iter().find(|r| r.try_get::<i64, _>("pid").ok() == Some(*pid)) {
            let real = realisasi_paket.get(pid).map(|x| x.4).unwrap_or(0.0);
            let ren = rencana_paket.get(pid).map(|x| x.4).unwrap_or(0.0);
            perhatian_json.push(json!({
                "paket_id": pid,
                "nama": r.try_get::<String, _>("nama").unwrap_or_default(),
                "kode": r.try_get::<String, _>("kode").unwrap_or_else(|_| "-".into()),
                "pagu": r.try_get::<Option<f64>, _>("pagu")?.unwrap_or(0.0),
                "rencana": php::round(ren, 1),
                "realisasi": php::round(real, 1),
                "deviasi": php::round(*dev, 1),
            }));
        }
    }

    // Sebaran per kecamatan (pengganti pin peta: belum ada koordinat di DB).
    let (frag, binds) = scoped_binds(Bind::Text(tahun.to_string()), access, EXPR_TBL);
    let kec_rows = rows(
        pool,
        &format!("SELECT kc.n_kec AS nama, COUNT(*) AS paket, CAST(SUM(tbl_pekerjaan.pagu) AS DOUBLE) AS pagu \
         FROM tbl_pekerjaan \
         INNER JOIN tbl_kegiatan ON tbl_kegiatan.id = tbl_pekerjaan.kegiatan_id \
         INNER JOIN tbl_kecamatan kc ON kc.id = tbl_pekerjaan.kecamatan_id \
         WHERE (tbl_pekerjaan.status IS NULL OR tbl_pekerjaan.status <> 'canceled') \
           AND tbl_kegiatan.tahun_anggaran = ?{frag} \
         GROUP BY kc.id, kc.n_kec ORDER BY paket DESC"),
        &binds,
    )
    .await?;
    let sebaran: Vec<Value> = kec_rows
        .iter()
        .map(|r| {
            json!({
                "nama": r.try_get::<String, _>("nama").unwrap_or_default(),
                "paket": r.try_get::<i64, _>("paket").unwrap_or(0),
                "pagu": r.try_get::<Option<f64>, _>("pagu").ok().flatten().unwrap_or(0.0),
            })
        })
        .collect();

    // Dokumentasi foto terbaru.
    let (frag, binds) = scoped_binds(
        Bind::Text(tahun.to_string()),
        access,
        "COALESCE(p.bidang_id, k.bidang_id)",
    );
    let foto_rows = rows(
        pool,
        &format!("SELECT CAST(m.id AS SIGNED) AS media_id, m.file_name AS file, \
         f.keterangan AS keterangan, p.nama_paket AS nama, DATE(f.created_at) AS tgl \
         FROM tbl_foto f \
         INNER JOIN media m ON m.model_type = CONCAT('App', CHAR(92), 'Models', CHAR(92), 'Foto') AND m.model_id = f.id \
         INNER JOIN tbl_pekerjaan p ON p.id = f.pekerjaan_id \
         INNER JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
         WHERE k.tahun_anggaran = ?{frag} ORDER BY f.id DESC LIMIT 6"),
        &binds,
    )
    .await?;
    let dokumentasi: Vec<Value> = foto_rows
        .iter()
        .map(|r| {
            let media_id: i64 = r.try_get("media_id").unwrap_or(0);
            let file: String = r.try_get("file").unwrap_or_default();
            json!({
                "media_id": media_id,
                "url": storage_guard::sign_storage_url(&format!("/storage/{media_id}/{file}")),
                "keterangan": r.try_get::<Option<String>, _>("keterangan").ok().flatten(),
                "nama": r.try_get::<String, _>("nama").unwrap_or_default(),
                "tanggal": r.try_get::<Option<NaiveDate>, _>("tgl").ok().flatten().map(|d| d.to_string()),
            })
        })
        .collect();

    Ok(json!({
        "tahun": tahun,
        "bidang": data,
        "total": {
            "paket": t_paket,
            "berkontrak": t_berkontrak,
            "kegiatan": t_kegiatan,
            "pagu": t_pagu,
            "sp2d": t_sp2d,
            "persen_keuangan": persen(t_sp2d, t_pagu),
        },
        "kurva": kurva_json,
        "tahapan": {
            "perencanaan": tahapan[0],
            "pengadaan": tahapan[1],
            "pelaksanaan": tahapan[2],
            "pengawasan": tahapan[3],
            "serah_terima": tahapan[4],
        },
        "jadwal": {
            "terlambat": jadwal[0],
            "tepat": jadwal[1],
            "lebih_cepat": jadwal[2],
            "belum_progres": jadwal[3],
        },
        "perhatian": perhatian_json,
        "sebaran_kecamatan": sebaran,
        "dokumentasi": dokumentasi,
    }))
}

/// `GET /api/plus/pekerjaan/{id}` — data halaman detail paket untuk arumanis+.
pub async fn pekerjaan_detail(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<u64>,
) -> Result<Response, ApiError> {
    let (_actor, access) = crate::bidang::require_bidang_access(&state, &headers).await?;
    // Detail paket bidang lain (termasuk belum terpetakan) ditolak 403 untuk
    // non-admin; paket tidak ada tetap 404.
    let bidang_row = sqlx::query(
        "SELECT CAST(COALESCE(p.bidang_id, k.bidang_id) AS SIGNED) AS bidang_id \
         FROM tbl_pekerjaan p LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
         WHERE p.id = ?",
    )
    .bind(id)
    .fetch_optional(&state.pool)
    .await
    .map_err(internal)?;
    let Some(bidang_row) = bidang_row else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "Pekerjaan tidak ditemukan",
        ));
    };
    let bidang_id: Option<i64> = bidang_row.try_get("bidang_id").map_err(internal)?;
    if !access.allows_id(bidang_id) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Anda tidak memiliki akses ke bidang paket pekerjaan ini.",
        ));
    }
    let body = build_detail(&state.pool, id, &access)
        .await
        .map_err(internal)?;
    match body {
        Some(v) => Ok(Json(v).into_response()),
        None => Err(ApiError::new(StatusCode::NOT_FOUND, "Pekerjaan tidak ditemukan")),
    }
}

async fn build_detail(
    pool: &MySqlPool,
    id: u64,
    access: &BidangAccess,
) -> Result<Option<Value>, sqlx::Error> {
    use sqlx::Row as _;

    let paket = sqlx::query(
        "SELECT p.id, p.nama_paket, CAST(p.pagu AS DOUBLE) AS pagu, p.status, p.is_konsultan, \
         COALESCE(k.tahun_anggaran, '-') AS tahun, COALESCE(k.nama_sub_kegiatan, '-') AS sub_kegiatan, \
         COALESCE(k.sub_bidang, '-') AS sub_bidang, COALESCE(b.kode, '-') AS kode_bidang, \
         COALESCE(b.nama, '-') AS nama_bidang, COALESCE(kc.n_kec, '-') AS kecamatan, \
         COALESCE(d.n_desa, '-') AS desa, COALESCE(pg.nama, '-') AS pengawas, \
         p.catatan, p.kecamatan_id, p.kegiatan_id \
         FROM tbl_pekerjaan p \
         LEFT JOIN tbl_kegiatan k ON k.id = p.kegiatan_id \
         LEFT JOIN bidang b ON b.id = COALESCE(p.bidang_id, k.bidang_id) \
         LEFT JOIN tbl_kecamatan kc ON kc.id = p.kecamatan_id \
         LEFT JOIN tbl_desa d ON d.id = p.desa_id \
         LEFT JOIN pengawas pg ON pg.id = p.pengawas_id \
         WHERE p.id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;

    let Some(row) = paket else { return Ok(None) };

    let kontrak = sqlx::query(
        "SELECT CAST(k.id AS SIGNED) AS id, CAST(k.nilai_kontrak AS DOUBLE) AS nilai, \
         k.tgl_spk, k.tgl_spmk, k.tgl_selesai, COALESCE(py.nama, '-') AS penyedia \
         FROM tbl_kontrak k \
         LEFT JOIN tbl_penyedia py ON py.id = k.id_penyedia \
         WHERE k.id_pekerjaan = ? \
            OR k.id IN (SELECT kp.kontrak_id FROM kontrak_pekerjaan kp WHERE kp.pekerjaan_id = ?) \
         ORDER BY k.tgl_spk IS NULL, k.tgl_spk DESC, k.id DESC LIMIT 1",
    )
    .bind(id)
    .bind(id)
    .fetch_optional(pool)
    .await?;

    let fisik_rows = rows(
        pool,
        "SELECT h.tipe AS tipe, h.tanggal AS tgl, CAST(h.persen AS DOUBLE) AS nilai \
         FROM pekerjaan_progress_estimasi_history h \
         WHERE h.pekerjaan_id = ? AND h.jenis = 'fisik' AND h.tipe IN ('rencana','realisasi') \
         ORDER BY h.tanggal, h.id",
        &[Bind::Int(id as i64)],
    )
    .await?;
    let mut rencana_pct = 0.0;
    let mut realisasi_pct = 0.0;
    let mut kurva_paket: Vec<Value> = Vec::new();
    for r in &fisik_rows {
        let tipe: String = r.try_get("tipe")?;
        let nilai: f64 = r.try_get::<Option<f64>, _>("nilai")?.unwrap_or(0.0);
        let bulan: Option<NaiveDate> = r.try_get("tgl").ok();
        if tipe == "rencana" { rencana_pct = nilai } else { realisasi_pct = nilai }
        if let Some(t) = bulan {
            kurva_paket.push(json!({
                "bulan": t.month(),
                "tipe": tipe,
                "nilai": php::round(nilai, 1),
            }));
        }
    }

    let keuangan_rows = rows(
        pool,
        "SELECT h.nomor_sp2d AS nomor, h.tanggal AS tgl, CAST(h.nilai AS DOUBLE) AS nilai, h.persen AS persen \
         FROM pekerjaan_progress_estimasi_history h \
         WHERE h.pekerjaan_id = ? AND h.jenis = 'keuangan' AND h.tipe = 'realisasi' \
         ORDER BY h.tanggal, h.id",
        &[Bind::Int(id as i64)],
    )
    .await?;
    let mut terbayar = 0.0;
    let mut termin: Vec<Value> = Vec::new();
    for r in &keuangan_rows {
        let nilai: f64 = r.try_get::<Option<f64>, _>("nilai")?.unwrap_or(0.0);
        terbayar += nilai;
        termin.push(json!({
            "nomor": r.try_get::<Option<String>, _>("nomor")?.unwrap_or_default(),
            "tanggal": r.try_get::<Option<NaiveDate>, _>("tgl")?.map(|d| d.to_string()),
            "nilai": nilai,
        }));
    }

    let foto_rows = rows(
        pool,
        "SELECT CAST(m.id AS SIGNED) AS media_id, m.file_name AS file, f.keterangan AS keterangan, \
         f.created_at AS dibuat \
         FROM tbl_foto f \
         INNER JOIN media m ON m.model_type = CONCAT('App', CHAR(92), 'Models', CHAR(92), 'Foto') AND m.model_id = f.id \
         WHERE f.pekerjaan_id = ? ORDER BY f.id DESC LIMIT 12",
        &[Bind::Int(id as i64)],
    )
    .await?;
    let foto: Vec<Value> = foto_rows
        .iter()
        .map(|r| {
            let media_id: i64 = r.try_get("media_id").unwrap_or(0);
            let file: String = r.try_get("file").unwrap_or_default();
            json!({
                "media_id": media_id,
                "url": storage_guard::sign_storage_url(&format!("/storage/{media_id}/{file}")),
                "keterangan": r.try_get::<Option<String>, _>("keterangan").ok().flatten(),
            })
        })
        .collect();

    let berkas_rows = rows(
        pool,
        "SELECT COALESCE(jenis_dokumen, 'Lainnya') AS jenis, COUNT(*) AS jumlah \
         FROM tbl_berkas WHERE pekerjaan_id = ? GROUP BY jenis_dokumen ORDER BY jumlah DESC",
        &[Bind::Int(id as i64)],
    )
    .await?;
    let berkas: Vec<Value> = berkas_rows
        .iter()
        .map(|r| json!({
            "jenis": r.try_get::<String, _>("jenis").unwrap_or_default(),
            "jumlah": r.try_get::<i64, _>("jumlah").unwrap_or(0),
        }))
        .collect();

    let (frag_terkait, binds_terkait) =
        access.sql_filter("COALESCE(p2.bidang_id, k2.bidang_id)");
    let mut terkait_binds = vec![
        Bind::Int(id as i64),
        Bind::Int(row.try_get::<Option<i64>, _>("kecamatan_id")?.unwrap_or(0)),
        Bind::Int(row.try_get::<Option<i64>, _>("kegiatan_id")?.unwrap_or(0)),
    ];
    terkait_binds.extend(binds_terkait);
    let terkait_rows = rows(
        pool,
        &format!("SELECT p2.id, p2.nama_paket, \
         CAST(COALESCE(d2.n_desa, '-') AS CHAR) AS desa, \
         CAST(COALESCE(kc2.n_kec, '-') AS CHAR) AS kecamatan, \
         CAST(COALESCE((SELECT h2.persen FROM pekerjaan_progress_estimasi_history h2 \
            WHERE h2.pekerjaan_id = p2.id AND h2.jenis='fisik' AND h2.tipe='realisasi' \
            ORDER BY h2.tanggal DESC, h2.id DESC LIMIT 1), 0) AS DOUBLE) AS fisik \
         FROM tbl_pekerjaan p2 \
         LEFT JOIN tbl_desa d2 ON d2.id = p2.desa_id \
         LEFT JOIN tbl_kecamatan kc2 ON kc2.id = p2.kecamatan_id \
         LEFT JOIN tbl_kegiatan k2 ON k2.id = p2.kegiatan_id \
         WHERE p2.id <> ? AND (p2.kecamatan_id = ? OR p2.kegiatan_id = ?) \
           AND (p2.status IS NULL OR p2.status <> 'canceled'){frag_terkait} \
         ORDER BY p2.id DESC LIMIT 3"),
        &terkait_binds,
    )
    .await?;
    let terkait: Vec<Value> = terkait_rows
        .iter()
        .map(|r| json!({
            "id": r.try_get::<i64, _>("id").unwrap_or(0),
            "nama": r.try_get::<String, _>("nama_paket").unwrap_or_default(),
            "desa": r.try_get::<String, _>("desa").unwrap_or_default(),
            "kecamatan": r.try_get::<String, _>("kecamatan").unwrap_or_default(),
            "fisik": r.try_get::<Option<f64>, _>("fisik").ok().flatten().unwrap_or(0.0),
        }))
        .collect();

    let pagu: f64 = row.try_get::<Option<f64>, _>("pagu")?.unwrap_or(0.0);
    let (nilai_kontrak, penyedia, tgl_spk, tgl_selesai) = match &kontrak {
        Some(k) => (
            k.try_get::<Option<f64>, _>("nilai")?.unwrap_or(0.0),
            k.try_get::<String, _>("penyedia")?,
            k.try_get::<Option<NaiveDate>, _>("tgl_spk")?.map(|d| d.to_string()),
            k.try_get::<Option<NaiveDate>, _>("tgl_selesai")?.map(|d| d.to_string()),
        ),
        None => (0.0, "-".to_string(), None, None),
    };

    Ok(Some(json!({
        "id": id,
        "nama": row.try_get::<String, _>("nama_paket")?,
        "pagu": pagu,
        "status": row.try_get::<Option<String>, _>("status")?.unwrap_or_default(),
        "is_konsultan": row.try_get::<Option<i8>, _>("is_konsultan")?.unwrap_or(0) != 0,
        "tahun": row.try_get::<String, _>("tahun")?,
        "sub_kegiatan": row.try_get::<String, _>("sub_kegiatan")?,
        "sub_bidang": row.try_get::<String, _>("sub_bidang")?,
        "kode_bidang": row.try_get::<String, _>("kode_bidang")?,
        "nama_bidang": row.try_get::<String, _>("nama_bidang")?,
        "kecamatan": row.try_get::<String, _>("kecamatan")?,
        "desa": row.try_get::<String, _>("desa")?,
        "pengawas": row.try_get::<String, _>("pengawas")?,
        "catatan": row.try_get::<Option<String>, _>("catatan")?.unwrap_or_default(),
        "kontrak": {
            "nilai": nilai_kontrak,
            "penyedia": penyedia,
            "tgl_spk": tgl_spk,
            "tgl_selesai": tgl_selesai,
        },
        "fisik": php::round(realisasi_pct, 1),
        "rencana": php::round(rencana_pct, 1),
        "keuangan": persen(terbayar, if nilai_kontrak > 0.0 { nilai_kontrak } else { pagu }),
        "terbayar": terbayar,
        "termin": termin,
        "kurva": kurva_paket,
        "foto": foto,
        "berkas": berkas,
        "terkait": terkait,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(y: i32, m: u32, d: u32) -> Option<NaiveDate> {
        NaiveDate::from_ymd_opt(y, m, d)
    }

    #[test]
    fn terbaru_per_paket_memakai_tanggal_lalu_id() {
        let rows = vec![
            (1, 1, t(2026, 1, 1), 9, 10.0),
            (1, 1, t(2026, 1, 1), 12, 25.0), // tanggal sama, id lebih besar
            (1, 1, t(2026, 2, 1), 3, 80.0),
        ];
        assert_eq!(terbaru_per_paket(&rows)[&1].4, 80.0);
    }

    #[test]
    fn jumlah_keuangan_dipecah_per_bidang() {
        let rows = vec![
            (1, 1, t(2026, 1, 1), 1, 100.0),
            (2, 2, t(2026, 1, 1), 2, 40.0),
            (3, 2, t(2026, 1, 1), 3, 60.0),
        ];
        let hasil = jumlah_terbaru_per_bidang(&rows);
        assert_eq!(hasil[&1], 100.0);
        assert_eq!(hasil[&2], 100.0);
    }

    #[test]
    fn rata_fisik_mengabaikan_paket_tanpa_riwayat() {
        let rows = vec![
            (1, 1, t(2026, 1, 1), 1, 40.0),
            (2, 1, t(2026, 1, 1), 2, 60.0),
            (3, 2, t(2026, 1, 1), 3, 10.0),
        ];
        let hasil = rata_terbaru_per_bidang(&rows);
        assert_eq!(hasil[&1], 50.0);
        assert_eq!(hasil[&2], 10.0);
    }

    #[test]
    fn bidang_kosong_tidak_panik() {
        assert!(jumlah_terbaru_per_bidang(&[]).is_empty());
        assert!(rata_terbaru_per_bidang(&[]).is_empty());
        assert_eq!(persen(0.0, 0.0), 0.0);
    }
}
