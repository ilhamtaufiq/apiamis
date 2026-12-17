//! Nomor urut berita acara per tahun (`BeritaAcaraController`). Baris di `tbl_document_sequences`
//! dengan `type = 'berita-acara'`, deret bersama Penomoran Surat, Register Dokumen, dan
//! `kontrak_addendum`. Deret itu hanya boleh naik: menyetelnya ke bawah nomor yang sudah terpakai
//! ditolak, supaya nomor urut tidak terbit ulang. Sejak tahap 3 deret mengikuti tahun anggaran
//! aktif: endpoint set-sequence hanya untuk admin dan hanya boleh menyentuh tahun anggaran
//! aktif, jadi deret tahun lama yang sudah terkunci tidak bisa digeser lagi.

use std::collections::{BTreeMap, HashMap};

use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use shared::ApiError;
use sqlx::MySqlPool;

use crate::{
    notifications::require_admin,
    penomoran::tahun_anggaran_aktif,
    require_auth,
    validation::{int_rule, json_text, Errors},
    AppState,
};

const SEQUENCE_TYPE: &str = "berita-acara";
const MIN_YEAR: i64 = 2020;

/// Lantai deret tahun itu: nilai terkecil yang boleh disetel. Counter saat ini dan nomor urut
/// terbesar yang sudah terbit di surat/register sama-sama tidak boleh dilewati ke bawah, termasuk
/// bila counter terlanjur berada di belakang nomor terbit.
fn lantai_deret(counter: i64, maks_surat: i64, maks_register: i64, maks_ledger: i64) -> i64 {
    counter.max(maks_surat).max(maks_register).max(maks_ledger)
}

/// Lantai deret tahun itu dari database: `lantai_deret` atas counter yang sudah dibaca pemanggil
/// (di bawah `FOR UPDATE` pada jalur tulis) dan nomor urut terbesar yang sudah terbit di surat,
/// register, dan ledger aktif/batal (reservasi satu pintu yang belum jadi baris modul). Tahun
/// baru yang kosong lantainya 0, jadi urutan pertama 1. Dipakai endpoint set-sequence dan semua
/// jalur generate/pratinjau, supaya counter yang terlanjur di belakang nomor terbit tidak
/// menerbitkan ulang urutan yang sama: urutan berikutnya selalu lantai + 1. Menurunkan tahun
/// anggaran kembali ke tahun lama tidak memundurkan counter karena lantai tahun itu tetap
/// nomor terbesar yang sudah terpakai.
pub(crate) async fn lantai_deret_tahun(
    conn: &mut sqlx::MySqlConnection,
    year: i64,
    counter: i64,
) -> Result<i64, sqlx::Error> {
    let maks_surat: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(MAX(sequence_number) AS SIGNED) FROM surat WHERE tahun = ?",
    )
    .bind(year)
    .fetch_one(&mut *conn)
    .await?;
    let maks_register: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(MAX(sequence_number) AS SIGNED) FROM tbl_document_registers WHERE year = ?",
    )
    .bind(year)
    .fetch_one(&mut *conn)
    .await?;
    let maks_ledger: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(MAX(sequence_number) AS SIGNED) FROM tbl_penomoran_ledger \
         WHERE tahun_anggaran = ? AND status IN ('aktif', 'batal')",
    )
    .bind(year)
    .fetch_one(&mut *conn)
    .await?;
    Ok(lantai_deret(
        counter,
        maks_surat.unwrap_or(0),
        maks_register.unwrap_or(0),
        maks_ledger.unwrap_or(0),
    ))
}

/// Kunci baris deret tahun itu di dalam transaksi pemanggil dan kembalikan counter-nya. Baris
/// dibuat lebih dulu bila belum ada (tahun baru), supaya `FOR UPDATE` selalu punya baris untuk
/// dikunci dan dua generate pertama tahun itu tidak menghitung urutan yang sama.
pub(crate) async fn kunci_deret_tahun(
    conn: &mut sqlx::MySqlConnection,
    year: i64,
) -> Result<i64, sqlx::Error> {
    sqlx::query(
        "INSERT IGNORE INTO tbl_document_sequences (year, type, last_number) VALUES (?, ?, 0)",
    )
    .bind(year)
    .bind(SEQUENCE_TYPE)
    .execute(&mut *conn)
    .await?;
    let counter: Option<i64> = sqlx::query_scalar(
        "SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = ? FOR UPDATE",
    )
    .bind(year)
    .bind(SEQUENCE_TYPE)
    .fetch_one(&mut *conn)
    .await?;
    Ok(counter.unwrap_or(0))
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

async fn last_number(pool: &MySqlPool, year: i64) -> Result<i64, ApiError> {
    let value: Option<Option<i64>> = sqlx::query_scalar(
        "SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = ?",
    )
    .bind(year)
    .bind(SEQUENCE_TYPE)
    .fetch_optional(pool)
    .await
    .map_err(internal)?;
    Ok(value.flatten().unwrap_or(0))
}

/// `GET /api/berita-acara/sequence?year=`: nomor terakhir tahun itu (0 bila belum ada).
pub async fn get_sequence(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    let mut errors = Errors::default();
    let year = errors.check(
        "year",
        int_rule(query.get("year").cloned(), "year", MIN_YEAR),
        0,
    );
    errors.finish()?;
    let last = last_number(&state.pool, year).await?;
    Ok(Json(json!({ "year": year, "last_number": last })).into_response())
}

/// `POST /api/berita-acara/sequence` dengan `{year, last_number}`: menyimpan nomor terakhir (upsert).
/// Hanya admin, dan `year` harus tahun anggaran aktif: deret tahun lama terkunci dan tidak
/// bisa digeser lewat endpoint ini. Nilai di bawah lantai deret (lihat `lantai_deret`) ditolak
/// 422; sama atau naik boleh. Bentuk respons tidak berubah.
pub async fn update_sequence(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let user = require_auth(&state, &headers).await?;
    require_admin(&state.pool, user.user_id).await?;
    let input: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut errors = Errors::default();
    let year = errors.check(
        "year",
        int_rule(json_text(input.get("year")), "year", MIN_YEAR),
        0,
    );
    let last = errors.check(
        "last_number",
        int_rule(json_text(input.get("last_number")), "last number", 0),
        0,
    );
    errors.finish()?;

    let mut tx = state.pool.begin().await.map_err(internal)?;
    let tahun_aktif = tahun_anggaran_aktif(&mut tx).await.map_err(internal)?;
    if year != tahun_aktif {
        tx.rollback().await.map_err(internal)?;
        let pesan = format!(
            "Deret tahun {year} terkunci. Nomor urut hanya dapat disetel untuk tahun anggaran aktif {tahun_aktif}."
        );
        let mut errors = BTreeMap::new();
        errors.insert("year".to_string(), vec![pesan.clone()]);
        return Err(ApiError::validation(pesan, errors));
    }
    // Kunci baris deret tahun ini sampai commit, sama seperti jalur generate surat/register.
    let counter = kunci_deret_tahun(&mut *tx, year).await.map_err(internal)?;
    let lantai = lantai_deret_tahun(&mut *tx, year, counter)
        .await
        .map_err(internal)?;
    if last < lantai {
        tx.rollback().await.map_err(internal)?;
        let pesan = format!(
            "Nomor urut terakhir tidak boleh turun. Nilai minimum untuk tahun {year} adalah {lantai} karena nomor sampai urutan itu sudah terpakai."
        );
        let mut errors = BTreeMap::new();
        errors.insert("last_number".to_string(), vec![pesan.clone()]);
        return Err(ApiError::validation(pesan, errors));
    }

    sqlx::query(
        "INSERT INTO tbl_document_sequences (year, type, last_number) VALUES (?, ?, ?) \
         ON DUPLICATE KEY UPDATE last_number = GREATEST(last_number, VALUES(last_number))",
    )
    .bind(year)
    .bind(SEQUENCE_TYPE)
    .bind(last)
    .execute(&mut *tx)
    .await
    .map_err(internal)?;
    // Baca ulang di transaksi yang sama: nilai akhir bisa lebih tinggi dari yang diminta bila
    // transaksi lain menaikkan deret lebih dulu.
    let tersimpan: i64 = sqlx::query_scalar(
        "SELECT CAST(last_number AS SIGNED) FROM tbl_document_sequences WHERE year = ? AND type = ?",
    )
    .bind(year)
    .bind(SEQUENCE_TYPE)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    tx.commit().await.map_err(internal)?;

    Ok((
        StatusCode::OK,
        Json(json!({ "year": year, "last_number": tersimpan })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::lantai_deret;

    #[test]
    fn lantai_mengikuti_counter_bila_paling_besar() {
        assert_eq!(lantai_deret(9, 7, 5, 4), 9);
    }

    #[test]
    fn lantai_menutup_counter_yang_tertinggal_dari_nomor_terbit() {
        // Counter terlanjur di belakang surat/register yang sudah terbit: lantai dari nomor terbit.
        assert_eq!(lantai_deret(3, 12, 11, 10), 12);
        assert_eq!(lantai_deret(3, 11, 12, 10), 12);
        // Reservasi ledger yang belum jadi baris modul ikut jadi lantai.
        assert_eq!(lantai_deret(3, 11, 10, 12), 12);
    }

    #[test]
    fn lantai_tahun_baru_nol() {
        assert_eq!(lantai_deret(0, 0, 0, 0), 0);
    }
}
