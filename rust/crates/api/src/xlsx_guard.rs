//! Batas keamanan parser spreadsheet (kontrak, SPM sanitasi, RAB).
//!
//! Berkas `.xlsx` adalah ZIP: ukuran unggahan yang kecil bisa mengembang
//! menjadi XML raksasa saat calamine membukanya (zip bomb). Pemeriksaan di
//! sini membaca direktori pusat ZIP sebelum parser menyentuh isinya, lalu
//! dimensi sheet dibatasi sebelum baris disalin ke struktur aplikasi.
//! Batasnya longgar terhadap skala sah: unggahan dibatasi 20 MB, impor
//! kontrak/SPM/RAB yang nyata ribuan baris dan puluhan kolom.

use std::io::Cursor;

/// Total ukuran hasil dekompresi semua entri ZIP yang diizinkan.
pub const MAX_DECOMPRESSED_BYTES: u64 = 64 * 1024 * 1024;
/// Jumlah entri ZIP maksimum; workbook sah berisi puluhan bagian.
pub const MAX_ZIP_ENTRIES: usize = 512;
/// Baris maksimum satu sheet yang diproses.
pub const MAX_SHEET_ROWS: usize = 20_000;
/// Kolom maksimum satu sheet yang diproses (termasuk offset kolom awal).
pub const MAX_SHEET_COLS: usize = 256;

/// Tolak ZIP yang hasil dekompresinya melewati batas, sebelum parser membuka.
///
/// Berkas bukan ZIP (`.xls` lama, CSV) dilewatkan: ukurannya sudah dibatasi
/// batas unggahan, dan parser yang menilai validitasnya. ZIP yang rusak juga
/// dilewatkan supaya pesan error parser tidak berubah.
pub fn cek_zip_bomb(bytes: &[u8]) -> Result<(), String> {
    if !bytes.starts_with(b"PK\x03\x04") {
        return Ok(());
    }
    let Ok(mut archive) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return Ok(());
    };
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(format!(
            "Berkas spreadsheet memiliki terlalu banyak bagian ({}), melebihi batas {MAX_ZIP_ENTRIES}.",
            archive.len()
        ));
    }
    let mut total: u64 = 0;
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index_raw(i) else {
            continue;
        };
        total = total.saturating_add(entry.size());
        if total > MAX_DECOMPRESSED_BYTES {
            return Err(format!(
                "Berkas spreadsheet terlalu besar setelah dibuka, melebihi batas {} MB.",
                MAX_DECOMPRESSED_BYTES / 1024 / 1024
            ));
        }
    }
    Ok(())
}

/// Tolak sheet yang dimensinya melewati batas baris/kolom yang diproses.
pub fn cek_dimensi_sheet(rows: usize, cols: usize) -> Result<(), String> {
    if rows > MAX_SHEET_ROWS {
        return Err(format!(
            "Sheet memiliki {rows} baris, melebihi batas {MAX_SHEET_ROWS} baris."
        ));
    }
    if cols > MAX_SHEET_COLS {
        return Err(format!(
            "Sheet memiliki {cols} kolom, melebihi batas {MAX_SHEET_COLS} kolom."
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_dengan(entri: &[(&str, usize)]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let mut zw = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            for (name, size) in entri {
                zw.start_file(*name, opts).unwrap();
                // Nol sangat mudah dikompresi: berkas kecil, hasil buka besar.
                zw.write_all(&vec![0u8; *size]).unwrap();
            }
            zw.finish().unwrap();
        }
        buf
    }

    #[test]
    fn zip_kecil_lolos_dan_bukan_zip_dilewatkan() {
        assert!(cek_zip_bomb(&zip_dengan(&[("xl/worksheets/sheet1.xml", 1024)])).is_ok());
        assert!(cek_zip_bomb(b"bukan zip sama sekali").is_ok());
        assert!(cek_zip_bomb(b"PK\x03\x04rusak").is_ok());
    }

    #[test]
    fn zip_bomb_ditolak_dari_ukuran_dekompresi() {
        let bomb = zip_dengan(&[(
            "xl/worksheets/sheet1.xml",
            (MAX_DECOMPRESSED_BYTES + 1) as usize,
        )]);
        assert!(bomb.len() < 1024 * 1024, "bomb harus kecil terkompresi");
        let err = cek_zip_bomb(&bomb).unwrap_err();
        assert!(err.contains("terlalu besar"), "{err}");
    }

    #[test]
    fn dimensi_sheet_dibatasi() {
        assert!(cek_dimensi_sheet(MAX_SHEET_ROWS, MAX_SHEET_COLS).is_ok());
        assert!(cek_dimensi_sheet(MAX_SHEET_ROWS + 1, 10).is_err());
        assert!(cek_dimensi_sheet(10, MAX_SHEET_COLS + 1).is_err());
    }
}
