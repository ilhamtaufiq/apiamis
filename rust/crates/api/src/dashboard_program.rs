//! `GET /api/dashboard/program`: ringkasan program per kegiatan untuk halaman Program.
//!
//! Endpoint read-only dan additive; tidak mengubah data existing dan tidak butuh migrasi.
//! Auth sama seperti `dashboard::stats` (`require_auth`). Satu-satunya filter adalah `tahun`
//! (tanpa filter kecamatan/tag); `tahun` kosong atau `"0"` berarti tanpa filter, sama seperti
//! `stats`. Semua angka dikirim sebagai JSON number, bukan string.
//!
//! Definisi hitungan:
//! - Baris kegiatan adalah `tbl_kegiatan` terfilter `tahun` (lewat `dashboard::Scope`), termasuk
//!   kegiatan tanpa pekerjaan. Pekerjaan yang `kegiatan_id`-nya tidak menunjuk kegiatan dalam
//!   cakupan itu (termasuk NULL) tidak dihitung di mana pun, supaya ringkasan konsisten dengan
//!   jumlah baris kegiatan.
//! - Pekerjaan aktif adalah `status IS NULL OR status <> 'canceled'`; batal adalah
//!   `status = 'canceled'`. Paket batal dikeluarkan dari progres, SP2D, nilai kontrak, output,
//!   penerima/jiwa, pagu pekerjaan aktif, dan per kecamatan; paket batal hanya dihitung pada
//!   `pekerjaan_batal`/`status.batal`.
//! - Partisi status: batal lebih dulu; selain itu `belum_berkontrak` bila paket aktif tanpa
//!   kontrak (tautan legacy `tbl_kontrak.id_pekerjaan` maupun pivot `kontrak_pekerjaan`, lihat
//!   `dashboard::WITH_KONTRAK`); selain itu `selesai` bila realisasi fisik terbaru >= 100; selain
//!   itu `berjalan`. Jadi `belum_berkontrak + berjalan + selesai = pekerjaan aktif`.
//! - Progres fisik adalah realisasi fisik estimasi TERBARU per paket
//!   (`pekerjaan_progress_estimasi_history` dengan `tipe = 'realisasi'`, `jenis = 'fisik'`,
//!   urutan `tanggal DESC, id DESC`, sama seperti `dashboard_progres`). Rata-rata hanya dari paket
//!   aktif yang punya riwayat; `progres_paket_tercatat` adalah jumlah paket itu dan rata-rata
//!   `null` bila tidak ada. Rata-rata dibatasi 0-100 dan dibulatkan 1 desimal.
//! - `nilai_kontrak` adalah jumlah nilai kontrak distinct yang tertaut paket aktif kegiatan itu.
//!   Kontrak yang tertaut paket aktif di beberapa kegiatan terhitung di tiap kegiatan, sedangkan
//!   `ringkasan.total_nilai_kontrak` distinct global sehingga bisa lebih kecil dari jumlah per
//!   kegiatan. `sp2d_total` memakai `dashboard::realisasi_keuangan_unik` (SP2D ganda pada kontrak
//!   bersama dihitung sekali) dan diatribusikan ke kegiatan paket pemilik entri yang dipakai,
//!   tanpa membatasi tanggal SP2D pada tahun anggaran kegiatan.
//! - `output` adalah jumlah baris `tbl_output` paket aktif (sama seperti `totalOutput` pada
//!   `stats`, bukan jumlah volume). `output_teratas` maksimal 5 komponen per kegiatan dan
//!   `output_per_komponen` global, keduanya urut `value` menurun lalu nama menaik; komponen NULL
//!   menjadi `"N/A"`. Penerima dan jiwa hanya dari paket aktif; `is_komunal` bukan nol berarti
//!   komunal, selain itu individu.
//! - `per_kecamatan` hanya dari paket aktif, nama dari `dashboard::kecamatan_map`; kecamatan
//!   NULL/tidak dikenal menjadi `"N/A"`. Urutan per kecamatan adalah jumlah pekerjaan menurun,
//!   lalu output menurun, lalu nama menaik. Baris kegiatan mengikuti urutan `id` kegiatan.
//! - Nilai uang (pagu, nilai kontrak, SP2D) dibulatkan 2 desimal untuk membuang derau float.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use axum::{
    extract::{RawQuery, State},
    http::HeaderMap,
    Json,
};
use chrono::Utc;
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::{MySqlPool, Row};

use crate::{
    dashboard::{self, Bind, Cond, Scope, WITH_KONTRAK},
    desa::internal,
    php, require_auth, AppState,
};

/// Satu baris `tbl_kegiatan` dalam cakupan.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramKegiatan {
    pub id: i64,
    pub nama_program: Option<String>,
    pub nama_kegiatan: Option<String>,
    pub nama_sub_kegiatan: Option<String>,
    pub sumber_dana: Option<String>,
    pub tahun_anggaran: Option<String>,
    pub pagu_kegiatan: f64,
}

/// Satu pekerjaan (aktif maupun batal) yang menunjuk kegiatan dalam cakupan.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgramPekerjaan {
    pub id: i64,
    pub kegiatan_id: Option<i64>,
    pub kecamatan_id: Option<i64>,
    pub pagu: f64,
    pub batal: bool,
    pub berkontrak: bool,
    /// Realisasi fisik terbaru; `None` bila paket belum punya riwayat.
    pub progres: Option<f64>,
}

/// Satu tautan kontrak ke pekerjaan beserta nilai kontraknya.
#[derive(Debug, Clone, PartialEq)]
pub struct KontrakTautan {
    pub pekerjaan_id: i64,
    pub kontrak_id: i64,
    pub nilai: f64,
}

/// Satu entri SP2D yang sudah dideduplikasi `dashboard::realisasi_keuangan_unik`.
#[derive(Debug, Clone, PartialEq)]
pub struct Sp2dPaket {
    pub pekerjaan_id: i64,
    pub nilai: f64,
}

/// Agregat baris `tbl_output` per pekerjaan dan komponen.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputPaket {
    pub pekerjaan_id: i64,
    pub komponen: Option<String>,
    pub value: i64,
}

/// Agregat `tbl_penerima` per pekerjaan dan jenis penerima.
#[derive(Debug, Clone, PartialEq)]
pub struct PenerimaPaket {
    pub pekerjaan_id: i64,
    pub komunal: bool,
    pub jumlah: i64,
    pub jiwa: i64,
}

/// `GET /api/dashboard/program?tahun=2026`.
pub async fn program(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
) -> Result<Json<Value>, ApiError> {
    require_auth(&state, &headers).await?;
    let p = php::Params::parse(raw.as_deref());
    // Hanya `tahun` yang dipakai; kecamatan/tag pada query sengaja diabaikan.
    let tahun = p
        .get("tahun")
        .filter(|t| php::truthy(Some(t)))
        .map(str::to_string);
    let scope = Scope {
        tahun: tahun.clone().map(Bind::Text),
        kecamatan: None,
        tag: None,
    };
    let data = build_program(&state.pool, tahun.as_deref(), &scope)
        .await
        .map_err(internal)?;
    Ok(Json(json!({ "data": data })))
}

async fn build_program(
    pool: &MySqlPool,
    tahun: Option<&str>,
    scope: &Scope,
) -> Result<Value, sqlx::Error> {
    let kc = scope.kegiatan();
    let kegiatan_rows = dashboard::rows(
        pool,
        &format!(
            "SELECT CAST(tbl_kegiatan.id AS SIGNED) AS id, tbl_kegiatan.nama_program, \
             tbl_kegiatan.nama_kegiatan, tbl_kegiatan.nama_sub_kegiatan, tbl_kegiatan.sumber_dana, \
             tbl_kegiatan.tahun_anggaran, CAST(COALESCE(tbl_kegiatan.pagu, 0) AS DOUBLE) AS pagu_kegiatan \
             FROM tbl_kegiatan WHERE {} ORDER BY tbl_kegiatan.id",
            kc.clause()
        ),
        &kc.binds,
    )
    .await?;
    let mut kegiatan = Vec::with_capacity(kegiatan_rows.len());
    for r in &kegiatan_rows {
        kegiatan.push(ProgramKegiatan {
            id: r.try_get("id")?,
            nama_program: r.try_get("nama_program")?,
            nama_kegiatan: r.try_get("nama_kegiatan")?,
            nama_sub_kegiatan: r.try_get("nama_sub_kegiatan")?,
            sumber_dana: r.try_get("sumber_dana")?,
            tahun_anggaran: r.try_get("tahun_anggaran")?,
            pagu_kegiatan: r.try_get::<Option<f64>, _>("pagu_kegiatan")?.unwrap_or(0.0),
        });
    }

    // Semua pekerjaan (aktif dan batal) yang kegiatannya masuk cakupan tahun.
    let dalam_kegiatan = Cond {
        sql: vec![format!(
            "tbl_pekerjaan.kegiatan_id IN (SELECT tbl_kegiatan.id FROM tbl_kegiatan WHERE {})",
            kc.clause()
        )],
        binds: kc.binds.clone(),
    };
    let semua = scope.pekerjaan(false).and(&dalam_kegiatan);
    let aktif = scope.pekerjaan(true).and(&dalam_kegiatan);

    let pekerjaan_rows = dashboard::rows(
        pool,
        &format!(
            "SELECT CAST(tbl_pekerjaan.id AS SIGNED) AS id, \
             CAST(tbl_pekerjaan.kegiatan_id AS SIGNED) AS kegiatan_id, \
             CAST(tbl_pekerjaan.kecamatan_id AS SIGNED) AS kecamatan_id, \
             CAST(COALESCE(tbl_pekerjaan.pagu, 0) AS DOUBLE) AS pagu, \
             tbl_pekerjaan.status AS status, \
             CAST(CASE WHEN {WITH_KONTRAK} THEN 1 ELSE 0 END AS SIGNED) AS berkontrak, \
             lp.persen AS progres \
             FROM tbl_pekerjaan \
             LEFT JOIN ( \
                SELECT x.pekerjaan_id, x.persen FROM ( \
                    SELECT h.pekerjaan_id, CAST(h.persen AS DOUBLE) AS persen, \
                           ROW_NUMBER() OVER (PARTITION BY h.pekerjaan_id ORDER BY h.tanggal DESC, h.id DESC) AS rn \
                    FROM pekerjaan_progress_estimasi_history h \
                    WHERE h.tipe = 'realisasi' AND h.jenis = 'fisik' \
                ) x WHERE x.rn = 1 \
             ) lp ON lp.pekerjaan_id = tbl_pekerjaan.id \
             WHERE {}",
            semua.clause()
        ),
        &semua.binds,
    )
    .await?;
    let mut pekerjaan = Vec::with_capacity(pekerjaan_rows.len());
    for r in &pekerjaan_rows {
        pekerjaan.push(ProgramPekerjaan {
            id: r.try_get("id")?,
            kegiatan_id: r.try_get("kegiatan_id")?,
            kecamatan_id: r.try_get("kecamatan_id")?,
            pagu: r.try_get::<Option<f64>, _>("pagu")?.unwrap_or(0.0),
            batal: r.try_get::<Option<String>, _>("status")?.as_deref() == Some("canceled"),
            berkontrak: r.try_get::<i64, _>("berkontrak")? != 0,
            progres: r.try_get("progres")?,
        });
    }

    // Tautan kontrak paket aktif, legacy dan pivot; UNION membuang baris yang persis sama.
    let aktif_clause = aktif.clause();
    let mut kontrak_binds = aktif.binds.clone();
    kontrak_binds.extend(aktif.binds.iter().cloned());
    let kontrak_rows = dashboard::rows(
        pool,
        &format!(
            "SELECT CAST(tbl_kontrak.id_pekerjaan AS SIGNED) AS pid, CAST(tbl_kontrak.id AS SIGNED) AS kid, \
             CAST(COALESCE(tbl_kontrak.nilai_kontrak, 0) AS DOUBLE) AS nilai \
             FROM tbl_kontrak \
             WHERE tbl_kontrak.id_pekerjaan IN (SELECT tbl_pekerjaan.id FROM tbl_pekerjaan WHERE {aktif_clause}) \
             UNION \
             SELECT CAST(kontrak_pekerjaan.pekerjaan_id AS SIGNED) AS pid, \
             CAST(kontrak_pekerjaan.kontrak_id AS SIGNED) AS kid, \
             CAST(COALESCE(tbl_kontrak.nilai_kontrak, 0) AS DOUBLE) AS nilai \
             FROM kontrak_pekerjaan \
             INNER JOIN tbl_kontrak ON tbl_kontrak.id = kontrak_pekerjaan.kontrak_id \
             WHERE kontrak_pekerjaan.pekerjaan_id IN (SELECT tbl_pekerjaan.id FROM tbl_pekerjaan WHERE {aktif_clause})"
        ),
        &kontrak_binds,
    )
    .await?;
    let mut kontrak = Vec::with_capacity(kontrak_rows.len());
    for r in &kontrak_rows {
        let (Some(pid), Some(kid)) = (
            r.try_get::<Option<i64>, _>("pid")?,
            r.try_get::<Option<i64>, _>("kid")?,
        ) else {
            continue;
        };
        kontrak.push(KontrakTautan {
            pekerjaan_id: pid,
            kontrak_id: kid,
            nilai: r.try_get::<Option<f64>, _>("nilai")?.unwrap_or(0.0),
        });
    }

    let output_rows = dashboard::rows(
        pool,
        &format!(
            "SELECT CAST(tbl_output.pekerjaan_id AS SIGNED) AS pid, tbl_output.komponen AS komponen, \
             COUNT(*) AS value FROM tbl_output \
             WHERE tbl_output.pekerjaan_id IN (SELECT tbl_pekerjaan.id FROM tbl_pekerjaan WHERE {aktif_clause}) \
             GROUP BY tbl_output.pekerjaan_id, tbl_output.komponen"
        ),
        &aktif.binds,
    )
    .await?;
    let mut output = Vec::with_capacity(output_rows.len());
    for r in &output_rows {
        output.push(OutputPaket {
            pekerjaan_id: r.try_get("pid")?,
            komponen: r.try_get("komponen")?,
            value: r.try_get("value")?,
        });
    }

    let penerima_rows = dashboard::rows(
        pool,
        &format!(
            "SELECT CAST(tbl_penerima.pekerjaan_id AS SIGNED) AS pid, \
             CAST(COALESCE(tbl_penerima.is_komunal, 0) AS SIGNED) AS komunal, \
             COUNT(*) AS jumlah, CAST(COALESCE(SUM(tbl_penerima.jumlah_jiwa), 0) AS SIGNED) AS jiwa \
             FROM tbl_penerima \
             WHERE tbl_penerima.pekerjaan_id IN (SELECT tbl_pekerjaan.id FROM tbl_pekerjaan WHERE {aktif_clause}) \
             GROUP BY tbl_penerima.pekerjaan_id, tbl_penerima.is_komunal"
        ),
        &aktif.binds,
    )
    .await?;
    let mut penerima = Vec::with_capacity(penerima_rows.len());
    for r in &penerima_rows {
        penerima.push(PenerimaPaket {
            pekerjaan_id: r.try_get("pid")?,
            komunal: r.try_get::<i64, _>("komunal")? != 0,
            jumlah: r.try_get("jumlah")?,
            jiwa: r.try_get::<Option<i64>, _>("jiwa")?.unwrap_or(0),
        });
    }

    // SP2D unik hanya dari paket aktif; tanggal SP2D tidak dibatasi tahun anggaran.
    let aktif_ids: Vec<i64> = pekerjaan
        .iter()
        .filter(|p| !p.batal)
        .map(|p| p.id)
        .collect();
    let sp2d: Vec<Sp2dPaket> = dashboard::realisasi_keuangan_unik(pool, &aktif_ids, None)
        .await?
        .into_iter()
        .map(|e| Sp2dPaket {
            pekerjaan_id: e.pid,
            nilai: e.nilai,
        })
        .collect();

    let kecamatan = dashboard::kecamatan_map(pool).await?;
    Ok(summarize(
        tahun,
        &Utc::now().to_rfc3339(),
        &kegiatan,
        &pekerjaan,
        &kontrak,
        &sp2d,
        &output,
        &penerima,
        &kecamatan,
    ))
}

/// Akumulator per kegiatan selama `summarize`.
#[derive(Default)]
struct AkumKegiatan {
    aktif: i64,
    batal: i64,
    belum_berkontrak: i64,
    berjalan: i64,
    selesai: i64,
    output: i64,
    penerima: i64,
    jiwa: i64,
    penerima_individu: i64,
    penerima_komunal: i64,
    progres_sum: f64,
    progres_tercatat: i64,
    kontrak_ids: BTreeSet<i64>,
    sp2d: f64,
    pagu_aktif: f64,
    komponen: BTreeMap<String, i64>,
    per_kecamatan: BTreeMap<String, (i64, i64)>,
}

fn uang(v: f64) -> f64 {
    let r = php::round(v, 2);
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn rata_progres(sum: f64, tercatat: i64) -> Value {
    if tercatat <= 0 {
        Value::Null
    } else {
        json!(php::round((sum / tercatat as f64).clamp(0.0, 100.0), 1))
    }
}

/// `[{name, value}]` urut value menurun lalu nama menaik; `maks` membatasi jumlah baris.
fn nama_nilai(map: &BTreeMap<String, i64>, maks: Option<usize>) -> Vec<Value> {
    let mut items: Vec<(&String, &i64)> = map.iter().collect();
    items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    if let Some(m) = maks {
        items.truncate(m);
    }
    items
        .into_iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect()
}

/// `[{name, pekerjaan, output}]` urut pekerjaan menurun, output menurun, nama menaik.
fn per_kecamatan_json(map: &BTreeMap<String, (i64, i64)>) -> Vec<Value> {
    let mut items: Vec<(&String, &(i64, i64))> = map.iter().collect();
    items.sort_by(|a, b| {
        b.1 .0
            .cmp(&a.1 .0)
            .then_with(|| b.1 .1.cmp(&a.1 .1))
            .then_with(|| a.0.cmp(b.0))
    });
    items
        .into_iter()
        .map(|(name, (pekerjaan, output))| {
            json!({ "name": name, "pekerjaan": pekerjaan, "output": output })
        })
        .collect()
}

/// Hitung respons `data` dari baris mentah. Fungsi murni supaya mudah diuji tanpa database;
/// definisi hitungannya ada di doc-comment modul. Pekerjaan di luar daftar kegiatan, serta
/// tautan/output/penerima/SP2D milik paket batal atau paket tak dikenal, diabaikan di sini juga
/// (bukan hanya di query) supaya aturan batal tidak bergantung pada pemanggil.
#[allow(clippy::too_many_arguments)]
pub fn summarize(
    tahun: Option<&str>,
    diperbarui_pada: &str,
    kegiatan: &[ProgramKegiatan],
    pekerjaan: &[ProgramPekerjaan],
    kontrak: &[KontrakTautan],
    sp2d: &[Sp2dPaket],
    output: &[OutputPaket],
    penerima: &[PenerimaPaket],
    kecamatan: &HashMap<i64, String>,
) -> Value {
    let kegiatan_idx: HashMap<i64, usize> = kegiatan
        .iter()
        .enumerate()
        .map(|(i, k)| (k.id, i))
        .collect();
    let mut akum: Vec<AkumKegiatan> = kegiatan.iter().map(|_| AkumKegiatan::default()).collect();

    // Paket yang dikenal: id -> (indeks kegiatan, batal, nama kecamatan).
    let mut paket: HashMap<i64, (usize, bool, String)> = HashMap::new();
    let mut status = (0i64, 0i64, 0i64, 0i64); // belum, berjalan, selesai, batal
    let mut progres_sum = 0.0f64;
    let mut progres_tercatat = 0i64;
    let mut pagu_aktif_total = 0.0f64;
    let mut per_kecamatan: BTreeMap<String, (i64, i64)> = BTreeMap::new();

    for p in pekerjaan {
        let Some(&idx) = p.kegiatan_id.and_then(|id| kegiatan_idx.get(&id)) else {
            continue;
        };
        let nama_kecamatan = p
            .kecamatan_id
            .and_then(|id| kecamatan.get(&id).cloned())
            .unwrap_or_else(|| "N/A".to_string());
        paket.insert(p.id, (idx, p.batal, nama_kecamatan.clone()));

        let a = &mut akum[idx];
        if p.batal {
            a.batal += 1;
            status.3 += 1;
            continue;
        }
        a.aktif += 1;
        a.pagu_aktif += p.pagu;
        pagu_aktif_total += p.pagu;
        if !p.berkontrak {
            a.belum_berkontrak += 1;
            status.0 += 1;
        } else if p.progres.is_some_and(|v| v >= 100.0) {
            a.selesai += 1;
            status.2 += 1;
        } else {
            a.berjalan += 1;
            status.1 += 1;
        }
        if let Some(v) = p.progres {
            a.progres_sum += v;
            a.progres_tercatat += 1;
            progres_sum += v;
            progres_tercatat += 1;
        }
        per_kecamatan.entry(nama_kecamatan.clone()).or_default().0 += 1;
        a.per_kecamatan.entry(nama_kecamatan).or_default().0 += 1;
    }

    // Nilai kontrak: distinct per kegiatan, distinct global untuk ringkasan.
    let mut nilai_kontrak: HashMap<i64, f64> = HashMap::new();
    let mut kontrak_global: BTreeSet<i64> = BTreeSet::new();
    for t in kontrak {
        let Some(&(idx, batal, _)) = paket.get(&t.pekerjaan_id) else {
            continue;
        };
        if batal {
            continue;
        }
        nilai_kontrak.entry(t.kontrak_id).or_insert(t.nilai);
        akum[idx].kontrak_ids.insert(t.kontrak_id);
        kontrak_global.insert(t.kontrak_id);
    }
    let nilai_dari = |ids: &BTreeSet<i64>| -> f64 {
        ids.iter()
            .map(|id| nilai_kontrak.get(id).copied().unwrap_or(0.0))
            .sum()
    };

    let mut sp2d_total = 0.0f64;
    for e in sp2d {
        let Some(&(idx, batal, _)) = paket.get(&e.pekerjaan_id) else {
            continue;
        };
        if batal {
            continue;
        }
        akum[idx].sp2d += e.nilai;
        sp2d_total += e.nilai;
    }

    let mut komponen_global: BTreeMap<String, i64> = BTreeMap::new();
    for o in output {
        let Some((idx, batal, nama_kecamatan)) = paket.get(&o.pekerjaan_id) else {
            continue;
        };
        if *batal {
            continue;
        }
        let (idx, nama_kecamatan) = (*idx, nama_kecamatan.clone());
        let nama = o.komponen.clone().unwrap_or_else(|| "N/A".to_string());
        akum[idx].output += o.value;
        *akum[idx].komponen.entry(nama.clone()).or_insert(0) += o.value;
        *komponen_global.entry(nama).or_insert(0) += o.value;
        per_kecamatan.entry(nama_kecamatan.clone()).or_default().1 += o.value;
        akum[idx].per_kecamatan.entry(nama_kecamatan).or_default().1 += o.value;
    }

    let (mut penerima_individu, mut penerima_komunal) = (0i64, 0i64);
    for r in penerima {
        let Some(&(idx, batal, _)) = paket.get(&r.pekerjaan_id) else {
            continue;
        };
        if batal {
            continue;
        }
        let a = &mut akum[idx];
        a.penerima += r.jumlah;
        a.jiwa += r.jiwa;
        if r.komunal {
            a.penerima_komunal += r.jumlah;
            penerima_komunal += r.jumlah;
        } else {
            a.penerima_individu += r.jumlah;
            penerima_individu += r.jumlah;
        }
    }

    let kegiatan_json: Vec<Value> = kegiatan
        .iter()
        .zip(akum.iter())
        .map(|(k, a)| {
            json!({
                "id": k.id,
                "nama_program": k.nama_program,
                "nama_kegiatan": k.nama_kegiatan,
                "nama_sub_kegiatan": k.nama_sub_kegiatan,
                "sumber_dana": k.sumber_dana,
                "tahun_anggaran": k.tahun_anggaran,
                "pagu_kegiatan": uang(k.pagu_kegiatan),
                "pekerjaan_aktif": a.aktif,
                "pekerjaan_batal": a.batal,
                "belum_berkontrak": a.belum_berkontrak,
                "berjalan": a.berjalan,
                "selesai": a.selesai,
                "output": a.output,
                "penerima": a.penerima,
                "jiwa": a.jiwa,
                "penerima_individu": a.penerima_individu,
                "penerima_komunal": a.penerima_komunal,
                "progres_fisik_rata": rata_progres(a.progres_sum, a.progres_tercatat),
                "progres_paket_tercatat": a.progres_tercatat,
                "nilai_kontrak": uang(nilai_dari(&a.kontrak_ids)),
                "sp2d_total": uang(a.sp2d),
                "pagu_pekerjaan_aktif": uang(a.pagu_aktif),
                "output_teratas": nama_nilai(&a.komponen, Some(5)),
                "per_kecamatan": per_kecamatan_json(&a.per_kecamatan),
            })
        })
        .collect();

    json!({
        "tahun": tahun,
        "diperbarui_pada": diperbarui_pada,
        "ringkasan": {
            "total_kegiatan": kegiatan.len() as i64,
            "total_pekerjaan_aktif": status.0 + status.1 + status.2,
            "total_pekerjaan_batal": status.3,
            "total_output": akum.iter().map(|a| a.output).sum::<i64>(),
            "total_penerima": penerima_individu + penerima_komunal,
            "total_jiwa": akum.iter().map(|a| a.jiwa).sum::<i64>(),
            "progres_fisik_rata": rata_progres(progres_sum, progres_tercatat),
            "progres_paket_tercatat": progres_tercatat,
            "total_nilai_kontrak": uang(nilai_dari(&kontrak_global)),
            "total_sp2d": uang(sp2d_total),
            "total_pagu_pekerjaan_aktif": uang(pagu_aktif_total),
        },
        "status": {
            "belum_berkontrak": status.0,
            "berjalan": status.1,
            "selesai": status.2,
            "batal": status.3,
        },
        "kegiatan": kegiatan_json,
        "per_kecamatan": per_kecamatan_json(&per_kecamatan),
        "output_per_komponen": nama_nilai(&komponen_global, None),
        "penerima": {
            "individu": penerima_individu,
            "komunal": penerima_komunal,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keg(id: i64) -> ProgramKegiatan {
        ProgramKegiatan {
            id,
            nama_program: Some(format!("Program {id}")),
            nama_kegiatan: Some(format!("Kegiatan {id}")),
            nama_sub_kegiatan: Some(format!("Sub {id}")),
            sumber_dana: Some("APBD".into()),
            tahun_anggaran: Some("2026".into()),
            pagu_kegiatan: 1_000_000_000.0,
        }
    }

    fn pek(
        id: i64,
        kegiatan_id: i64,
        batal: bool,
        berkontrak: bool,
        progres: Option<f64>,
    ) -> ProgramPekerjaan {
        ProgramPekerjaan {
            id,
            kegiatan_id: Some(kegiatan_id),
            kecamatan_id: Some(10),
            pagu: 100_000_000.0,
            batal,
            berkontrak,
            progres,
        }
    }

    fn ringkas(
        kegiatan: &[ProgramKegiatan],
        pekerjaan: &[ProgramPekerjaan],
        kontrak: &[KontrakTautan],
        sp2d: &[Sp2dPaket],
        output: &[OutputPaket],
        penerima: &[PenerimaPaket],
    ) -> Value {
        let kecamatan = HashMap::from([(10, "Cianjur".to_string()), (20, "Pacet".to_string())]);
        summarize(
            Some("2026"),
            "2026-12-27T07:52:45+00:00",
            kegiatan,
            pekerjaan,
            kontrak,
            sp2d,
            output,
            penerima,
            &kecamatan,
        )
    }

    #[test]
    fn partisi_status_dan_paket_batal_dikeluarkan() {
        let kegiatan = vec![keg(1), keg(2)];
        let pekerjaan = vec![
            pek(1, 1, false, false, Some(100.0)), // belum berkontrak walau progres 100
            pek(2, 1, false, true, Some(40.0)),   // berjalan
            pek(3, 1, false, true, Some(100.0)),  // selesai
            pek(4, 1, false, true, None),         // berjalan, tanpa riwayat progres
            pek(5, 1, true, true, Some(100.0)),   // batal: tidak masuk hitungan lain
        ];
        let kontrak = vec![KontrakTautan {
            pekerjaan_id: 5,
            kontrak_id: 50,
            nilai: 999.0,
        }];
        let sp2d = vec![Sp2dPaket {
            pekerjaan_id: 5,
            nilai: 888.0,
        }];
        let output = vec![OutputPaket {
            pekerjaan_id: 5,
            komponen: Some("SR".into()),
            value: 7,
        }];
        let penerima = vec![PenerimaPaket {
            pekerjaan_id: 5,
            komunal: false,
            jumlah: 3,
            jiwa: 12,
        }];
        let v = ringkas(&kegiatan, &pekerjaan, &kontrak, &sp2d, &output, &penerima);

        assert_eq!(v["tahun"], "2026");
        assert_eq!(
            v["status"],
            json!({ "belum_berkontrak": 1, "berjalan": 2, "selesai": 1, "batal": 1 })
        );
        let r = &v["ringkasan"];
        assert_eq!(r["total_kegiatan"], 2);
        assert_eq!(r["total_pekerjaan_aktif"], 4);
        assert_eq!(r["total_pekerjaan_batal"], 1);
        assert_eq!(r["total_output"], 0, "output paket batal dikeluarkan");
        assert_eq!(r["total_penerima"], 0);
        assert_eq!(r["total_jiwa"], 0);
        assert_eq!(r["total_nilai_kontrak"], 0.0);
        assert_eq!(r["total_sp2d"], 0.0);
        assert_eq!(r["total_pagu_pekerjaan_aktif"], 400_000_000.0);
        assert_eq!(
            r["progres_paket_tercatat"], 3,
            "paket batal dan tanpa riwayat tidak tercatat"
        );
        assert_eq!(r["progres_fisik_rata"], 80.0); // (100 + 40 + 100) / 3

        let k1 = &v["kegiatan"][0];
        assert_eq!(k1["pekerjaan_aktif"], 4);
        assert_eq!(k1["pekerjaan_batal"], 1);
        assert_eq!(
            k1["belum_berkontrak"].as_i64().unwrap()
                + k1["berjalan"].as_i64().unwrap()
                + k1["selesai"].as_i64().unwrap(),
            k1["pekerjaan_aktif"].as_i64().unwrap()
        );
        assert_eq!(
            v["per_kecamatan"][0]["pekerjaan"], 4,
            "paket batal tidak masuk per kecamatan"
        );

        // Kegiatan tanpa pekerjaan tetap muncul dengan nol dan progres null.
        let k2 = &v["kegiatan"][1];
        assert_eq!(k2["pekerjaan_aktif"], 0);
        assert!(k2["progres_fisik_rata"].is_null());
        assert_eq!(k2["progres_paket_tercatat"], 0);
        assert_eq!(k2["output_teratas"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn progres_rata_null_dan_pembulatan_satu_desimal() {
        let kegiatan = vec![keg(1)];
        let tanpa = vec![pek(1, 1, false, true, None)];
        let v = ringkas(&kegiatan, &tanpa, &[], &[], &[], &[]);
        assert!(v["ringkasan"]["progres_fisik_rata"].is_null());
        assert_eq!(v["ringkasan"]["progres_paket_tercatat"], 0);

        let ada = vec![
            pek(1, 1, false, true, Some(33.3)),
            pek(2, 1, false, true, Some(33.3)),
            pek(3, 1, false, true, Some(33.4)),
        ];
        let v = ringkas(&kegiatan, &ada, &[], &[], &[], &[]);
        assert_eq!(v["ringkasan"]["progres_fisik_rata"], 33.3);
        assert_eq!(v["kegiatan"][0]["progres_paket_tercatat"], 3);

        // Rata-rata di atas 100 dibatasi 100 dan paketnya selesai.
        let lewat = vec![pek(1, 1, false, true, Some(120.0))];
        let v = ringkas(&kegiatan, &lewat, &[], &[], &[], &[]);
        assert_eq!(v["ringkasan"]["progres_fisik_rata"], 100.0);
        assert_eq!(v["status"]["selesai"], 1);
    }

    #[test]
    fn kontrak_lintas_kegiatan_dan_sp2d_diatribusikan() {
        let kegiatan = vec![keg(1), keg(2)];
        let pekerjaan = vec![
            pek(1, 1, false, true, Some(10.0)),
            pek(2, 2, false, true, Some(20.0)),
        ];
        // Kontrak 9 tertaut kedua kegiatan (dan tautan ganda di kegiatan 1).
        let kontrak = vec![
            KontrakTautan {
                pekerjaan_id: 1,
                kontrak_id: 9,
                nilai: 500.0,
            },
            KontrakTautan {
                pekerjaan_id: 1,
                kontrak_id: 9,
                nilai: 500.0,
            },
            KontrakTautan {
                pekerjaan_id: 2,
                kontrak_id: 9,
                nilai: 500.0,
            },
            KontrakTautan {
                pekerjaan_id: 2,
                kontrak_id: 10,
                nilai: 250.0,
            },
        ];
        // SP2D sudah unik dari realisasi_keuangan_unik; atribusi mengikuti paket pemilik entri.
        let sp2d = vec![
            Sp2dPaket {
                pekerjaan_id: 1,
                nilai: 100.0,
            },
            Sp2dPaket {
                pekerjaan_id: 2,
                nilai: 50.0,
            },
        ];
        let v = ringkas(&kegiatan, &pekerjaan, &kontrak, &sp2d, &[], &[]);
        assert_eq!(v["kegiatan"][0]["nilai_kontrak"], 500.0);
        assert_eq!(v["kegiatan"][1]["nilai_kontrak"], 750.0);
        assert_eq!(
            v["ringkasan"]["total_nilai_kontrak"], 750.0,
            "distinct global"
        );
        assert_eq!(v["kegiatan"][0]["sp2d_total"], 100.0);
        assert_eq!(v["kegiatan"][1]["sp2d_total"], 50.0);
        assert_eq!(v["ringkasan"]["total_sp2d"], 150.0);
    }

    #[test]
    fn output_penerima_dan_per_kecamatan() {
        let kegiatan = vec![keg(1)];
        let mut p2 = pek(2, 1, false, true, Some(10.0));
        p2.kecamatan_id = None; // menjadi "N/A"
        let pekerjaan = vec![pek(1, 1, false, true, Some(10.0)), p2];
        let output: Vec<OutputPaket> = [
            ("Pipa", 3),
            ("SR", 5),
            ("Reservoir", 5),
            ("Pompa", 1),
            ("Valve", 2),
            ("Meter", 4),
            ("Box", 1),
        ]
        .iter()
        .map(|(nama, value)| OutputPaket {
            pekerjaan_id: 1,
            komponen: Some((*nama).to_string()),
            value: *value,
        })
        .chain([OutputPaket {
            pekerjaan_id: 2,
            komponen: None,
            value: 6,
        }])
        .collect();
        let penerima = vec![
            PenerimaPaket {
                pekerjaan_id: 1,
                komunal: false,
                jumlah: 4,
                jiwa: 16,
            },
            PenerimaPaket {
                pekerjaan_id: 2,
                komunal: true,
                jumlah: 2,
                jiwa: 30,
            },
        ];
        let v = ringkas(&kegiatan, &pekerjaan, &[], &[], &output, &penerima);

        assert_eq!(v["ringkasan"]["total_output"], 27);
        assert_eq!(v["penerima"], json!({ "individu": 4, "komunal": 2 }));
        assert_eq!(v["ringkasan"]["total_penerima"], 6);
        assert_eq!(v["ringkasan"]["total_jiwa"], 46);
        let k1 = &v["kegiatan"][0];
        assert_eq!(k1["penerima_individu"], 4);
        assert_eq!(k1["penerima_komunal"], 2);

        // Maksimal 5, value menurun lalu nama menaik (Reservoir sebelum SR pada value sama).
        let teratas = k1["output_teratas"].as_array().unwrap();
        assert_eq!(teratas.len(), 5);
        assert_eq!(teratas[0], json!({ "name": "N/A", "value": 6 }));
        assert_eq!(teratas[1], json!({ "name": "Reservoir", "value": 5 }));
        assert_eq!(teratas[2], json!({ "name": "SR", "value": 5 }));
        assert_eq!(v["output_per_komponen"].as_array().unwrap().len(), 8);

        // Per kecamatan: pekerjaan sama banyak, output lebih besar lebih dulu.
        let kec = v["per_kecamatan"].as_array().unwrap();
        assert_eq!(
            kec[0],
            json!({ "name": "Cianjur", "pekerjaan": 1, "output": 21 })
        );
        assert_eq!(
            kec[1],
            json!({ "name": "N/A", "pekerjaan": 1, "output": 6 })
        );
    }

    #[test]
    fn kosong_tanpa_tahun_tetap_berbentuk_sama() {
        let v = summarize(
            None,
            "2026-12-27T07:52:45+00:00",
            &[],
            &[],
            &[],
            &[],
            &[],
            &[],
            &HashMap::new(),
        );
        assert!(v["tahun"].is_null());
        assert_eq!(v["diperbarui_pada"], "2026-12-27T07:52:45+00:00");
        assert_eq!(v["ringkasan"]["total_kegiatan"], 0);
        assert!(v["ringkasan"]["progres_fisik_rata"].is_null());
        assert_eq!(v["kegiatan"].as_array().unwrap().len(), 0);
        assert_eq!(v["penerima"], json!({ "individu": 0, "komunal": 0 }));
    }
}
