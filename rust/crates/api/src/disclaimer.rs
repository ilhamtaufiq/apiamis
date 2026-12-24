//! Disclaimer bersama untuk laporan PDF dan Excel yang dihasilkan Arumanis.
//!
//! Satu konstanta dipakai semua jalur ekspor laporan supaya redaksinya tidak
//! berbeda antarfitur. Dokumen resmi (surat, kontrak/SPK, berita acara, NPHD,
//! dan sejenisnya) serta konversi dokumen pihak lain (misalnya rincian HTML
//! SPSE menjadi PDF) tidak memakai modul ini: footer disclaimer pada dokumen
//! tersebut akan mengubah format resmi atau isi dokumen pihak lain.

use std::io::{Cursor, Read, Write};

use rust_xlsxwriter::{Color, Format, FormatAlign, Worksheet, XlsxError};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

/// Redaksi disclaimer laporan Arumanis. Jangan diubah per fitur; ubah di sini
/// bila redaksinya memang harus berubah untuk semua laporan.
pub(crate) const DISCLAIMER: &str = "Dokumen ini dihasilkan oleh Arumanis hanya untuk kepentingan kedinasan dan tidak diperkenankan digunakan untuk tujuan lain. Arumanis bukan kanal resmi Pemerintah Kabupaten Cianjur; data yang ditampilkan mengacu pada instansi terkait dan hanya dapat digunakan sesuai kewenangan, izin, serta tujuan instansi tersebut.";

/// Format catatan disclaimer yang terbaca di dalam lembar Excel.
fn catatan_format() -> Format {
    Format::new()
        .set_font_size(8)
        .set_italic()
        .set_font_color(Color::RGB(0x666666))
        .set_text_wrap()
        .set_align(FormatAlign::Top)
}

/// Tulis catatan disclaimer sebagai sel gabungan selebar tabel pada `row`.
///
/// Dipakai ekspor manusiawi yang punya ruang di bawah tabel atau area judul.
/// Ekspor yang strukturnya dapat diimpor ulang tidak memakai catatan sel ini
/// kecuali pada baris yang memang dilewati impor (lihat ekspor SPM sanitasi);
/// untuk ekspor seperti itu cukup footer cetak dari [`dengan_footer_cetak`].
pub(crate) fn tulis_catatan(ws: &mut Worksheet, row: u32, last_col: u16) -> Result<(), XlsxError> {
    tulis_catatan_rentang(ws, row, row, last_col, 30.0)
}

/// Sama dengan [`tulis_catatan`], tetapi catatan menempati rentang baris
/// `first_row..=last_row` (misalnya dua baris kosong di bawah judul).
pub(crate) fn tulis_catatan_rentang(
    ws: &mut Worksheet,
    first_row: u32,
    last_row: u32,
    last_col: u16,
    height: f64,
) -> Result<(), XlsxError> {
    let format = catatan_format();
    if last_col == 0 && first_row == last_row {
        ws.write_string_with_format(first_row, 0, DISCLAIMER, &format)?;
    } else {
        ws.merge_range(first_row, 0, last_row, last_col, DISCLAIMER, &format)?;
    }
    ws.set_row_height(first_row, height)?;
    Ok(())
}

/// Isi footer cetak Excel: rata tengah, ukuran huruf 8.
///
/// Catatan: Excel membatasi string header/footer pada 255 karakter, sedangkan
/// redaksi disclaimer lebih panjang dari itu, sehingga `set_footer` dari
/// rust_xlsxwriter menolaknya dan Excel dapat memotong tampilan footer cetak.
/// Karena itu footer ditulis langsung ke XML lembar dan redaksi utuh juga
/// ditulis sebagai catatan yang terbaca di lembar pada ekspor manusiawi.
/// Pembaca lain (misalnya LibreOffice) menampilkan footer utuh.
fn footer_cetak() -> String {
    // `&` adalah awal kode format footer Excel, jadi `&` harfiah ditulis `&&`.
    format!("&C&8{}", DISCLAIMER.replace('&', "&&"))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Elemen yang menurut skema CT_Worksheet harus muncul sesudah
/// `headerFooter`. Footer baru disisipkan sebelum elemen pertama dari daftar
/// ini yang ada, atau sebelum `</worksheet>` bila tidak ada.
const SESUDAH_HEADER_FOOTER: [&str; 16] = [
    "<rowBreaks",
    "<colBreaks",
    "<customSheetProperties",
    "<cellWatches",
    "<ignoredErrors",
    "<smartTags",
    "<drawing",
    "<legacyDrawing",
    "<legacyDrawingHF",
    "<picture",
    "<oleObjects",
    "<controls",
    "<webPublishItems",
    "<tableParts",
    "<extLst",
    "</worksheet>",
];

/// Ganti isi satu elemen footer (`oddFooter`, `evenFooter`, atau
/// `firstFooter`) di dalam `xml`. Mengembalikan `true` bila elemennya ada.
fn ganti_footer(xml: &mut String, tag: &str, isi: &str) -> bool {
    let buka = format!("<{tag}>");
    let tutup = format!("</{tag}>");
    if let Some(awal) = xml.find(&buka) {
        if let Some(akhir_rel) = xml[awal..].find(&tutup) {
            let isi_awal = awal + buka.len();
            let isi_akhir = awal + akhir_rel;
            xml.replace_range(isi_awal..isi_akhir, isi);
            return true;
        }
    }
    // Bentuk elemen kosong, misalnya `<oddFooter/>`.
    let kosong = format!("<{tag}/>");
    if let Some(awal) = xml.find(&kosong) {
        xml.replace_range(awal..awal + kosong.len(), &format!("{buka}{isi}{tutup}"));
        return true;
    }
    false
}

/// Pasang footer cetak disclaimer pada satu lembar (`xl/worksheets/*.xml`).
///
/// Footer lama diganti, bukan ditambah, supaya tidak dobel. `evenFooter` dan
/// `firstFooter` yang sudah ada ikut diganti agar halaman genap dan halaman
/// pertama tidak menampilkan footer lama.
fn footer_pada_lembar(xml: &str) -> String {
    let isi = xml_escape(&footer_cetak());
    let mut out = xml.to_string();
    if out.contains("<headerFooter") {
        let ada_odd = ganti_footer(&mut out, "oddFooter", &isi);
        ganti_footer(&mut out, "evenFooter", &isi);
        ganti_footer(&mut out, "firstFooter", &isi);
        if !ada_odd {
            // Sisipkan oddFooter tepat sesudah tag pembuka headerFooter.
            if let Some(awal) = out.find("<headerFooter") {
                if let Some(akhir_rel) = out[awal..].find('>') {
                    let pos = awal + akhir_rel + 1;
                    if out[..pos].ends_with("/>") {
                        // <headerFooter .../> menjadi pasangan tag berisi oddFooter.
                        out.replace_range(
                            pos - 2..pos,
                            &format!("><oddFooter>{isi}</oddFooter></headerFooter>"),
                        );
                    } else {
                        out.insert_str(pos, &format!("<oddFooter>{isi}</oddFooter>"));
                    }
                }
            }
        }
        return out;
    }
    let elemen = format!("<headerFooter><oddFooter>{isi}</oddFooter></headerFooter>");
    let pos = SESUDAH_HEADER_FOOTER
        .iter()
        .filter_map(|tag| out.find(tag))
        .min()
        .unwrap_or(out.len());
    out.insert_str(pos, &elemen);
    out
}

fn is_worksheet_part(name: &str) -> bool {
    name.strip_prefix("xl/worksheets/")
        .is_some_and(|rest| rest.ends_with(".xml") && !rest.contains('/'))
}

/// Kembalikan berkas `.xlsx` yang sama dengan footer cetak disclaimer pada
/// semua lembarnya. Isi sel dan struktur data tidak diubah.
pub(crate) fn dengan_footer_cetak(xlsx: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut archive = ZipArchive::new(Cursor::new(xlsx)).map_err(|e| e.to_string())?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        if entry.is_dir() {
            writer
                .add_directory(name, options)
                .map_err(|e| e.to_string())?;
            continue;
        }
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        drop(entry);

        if is_worksheet_part(&name) {
            let xml = String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?;
            bytes = footer_pada_lembar(&xml).into_bytes();
        }
        writer
            .start_file(name, options)
            .map_err(|e| e.to_string())?;
        writer.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    let out = writer.finish().map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_xlsxwriter::Workbook;

    fn lembar_xml(xlsx: &[u8], nama: &str) -> String {
        let mut ar = ZipArchive::new(Cursor::new(xlsx.to_vec())).unwrap();
        let mut s = String::new();
        ar.by_name(nama).unwrap().read_to_string(&mut s).unwrap();
        s
    }

    #[test]
    fn footer_cetak_ada_di_semua_lembar_dengan_redaksi_utuh() {
        let mut wb = Workbook::new();
        wb.add_worksheet().write_string(0, 0, "Satu").unwrap();
        wb.add_worksheet().write_string(0, 0, "Dua").unwrap();
        let bytes = dengan_footer_cetak(wb.save_to_buffer().unwrap()).unwrap();
        for nama in ["xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"] {
            let xml = lembar_xml(&bytes, nama);
            assert!(xml.contains("<oddFooter>"), "{nama}: {xml}");
            assert!(xml.contains(DISCLAIMER), "{nama}: redaksi tidak utuh");
            assert_eq!(
                xml.matches("<oddFooter>").count(),
                1,
                "{nama}: footer dobel"
            );
        }
    }

    #[test]
    fn footer_lama_diganti_bukan_ditambah() {
        let xml = concat!(
            "<worksheet><sheetData/><pageMargins bottom=\"0.75\"/>",
            "<headerFooter differentOddEven=\"1\">",
            "<oddFooter>&amp;CFooter lama</oddFooter>",
            "<evenFooter>&amp;CFooter genap lama</evenFooter>",
            "</headerFooter><colBreaks count=\"1\"/></worksheet>"
        );
        let out = footer_pada_lembar(xml);
        assert!(!out.contains("Footer lama"), "{out}");
        assert!(!out.contains("Footer genap lama"), "{out}");
        assert_eq!(out.matches(DISCLAIMER).count(), 2, "{out}");
        assert!(out.contains("differentOddEven=\"1\""), "{out}");
    }

    #[test]
    fn footer_baru_disisipkan_sebelum_col_breaks() {
        // Bentuk seperti template ringkasan kontrak: pageSetup lalu colBreaks.
        let xml = concat!(
            "<worksheet><sheetData/>",
            "<pageMargins left=\"0.7\" bottom=\"0.75\" footer=\"0.3\"/>",
            "<pageSetup orientation=\"portrait\"/>",
            "<colBreaks count=\"1\"><brk id=\"14\"/></colBreaks></worksheet>"
        );
        let out = footer_pada_lembar(xml);
        let footer = out.find("<headerFooter>").unwrap();
        let breaks = out.find("<colBreaks").unwrap();
        let setup = out.find("<pageSetup").unwrap();
        assert!(setup < footer && footer < breaks, "{out}");
        assert!(out.contains(DISCLAIMER), "{out}");
    }

    #[test]
    fn catatan_terbaca_di_lembar() {
        let mut wb = Workbook::new();
        let ws = wb.add_worksheet();
        ws.write_string(0, 0, "Judul").unwrap();
        tulis_catatan(ws, 2, 3).unwrap();
        let bytes = wb.save_to_buffer().unwrap();
        let mut ar = ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut s = String::new();
        ar.by_name("xl/sharedStrings.xml")
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        assert!(s.contains(DISCLAIMER), "{s}");
    }
}
