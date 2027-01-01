//! Penulis sel `.xlsx` berbasis *named ranges* (defined names) workbook.
//!
//! Berbeda dari [`crate::xlsx_template`] yang mengganti placeholder teks
//! `{{key}}`, modul ini menulis nilai bertipe ke sel tujuan named range:
//! teks sebagai `inlineStr`, angka sebagai nilai numerik, dan tanggal
//! sebagai serial date Excel (format tampil mengikuti style sel template).
//! Style (`s="..."`) sel existing dipertahankan, rumus dan bagian arsip
//! lain disalin apa adanya, dan `fullCalcOnLoad` dinyalakan supaya aplikasi
//! spreadsheet menghitung ulang rumus saat berkas dibuka (nilai cache rumus
//! di template tidak diperbarui di sini). `xl/calcChain.xml` dibuang bila
//! ada karena isinya tidak lagi cocok sesudah sel diubah.
//!
//! Named range yang wajib ada divalidasi lebih dulu: template custom yang
//! tidak punya named range wajib menghasilkan error yang menyebut nama yang
//! hilang, bukan berkas rusak atau setengah terisi.

use std::{
    collections::{BTreeMap, HashMap},
    io::{Cursor, Read, Write},
};

use chrono::NaiveDate;
use regex::Regex;
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

/// Nilai satu sel yang ditulis.
#[derive(Debug, Clone, PartialEq)]
pub enum CellValue {
    /// Teks bebas; ditulis sebagai `inlineStr` dengan escape XML.
    Text(String),
    /// Angka; tetap angka di Excel (bukan teks).
    Number(f64),
    /// Tanggal; ditulis sebagai serial date Excel.
    Date(NaiveDate),
    /// Kosongkan sel (style dipertahankan).
    Empty,
}

/// Satu area persegi named range, mis. `CCO!$C$6:$F$25`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeArea {
    pub sheet: String,
    /// Kolom awal, 1-based (A = 1).
    pub col_start: u32,
    pub row_start: u32,
    pub col_end: u32,
    pub row_end: u32,
}

impl RangeArea {
    pub fn rows(&self) -> u32 {
        self.row_end + 1 - self.row_start
    }

    pub fn cols(&self) -> u32 {
        self.col_end + 1 - self.col_start
    }
}

/// Penulisan eksplisit ke satu sel pada sheet bernama `sheet`
/// (mis. hasil pengembangan area `cco_items`).
#[derive(Debug, Clone)]
pub struct CellWrite {
    pub sheet: String,
    /// Referensi sel tanpa `$`, mis. `H6`.
    pub cell: String,
    pub value: CellValue,
}

fn options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
}

fn xml_escape(value: &str) -> String {
    // Karakter kontrol selain tab/newline tidak valid di XML 1.0; buang
    // supaya teks bebas dari form tidak merusak berkas.
    let bersih: String = value
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\t' | '\n'))
        .collect();
    bersih
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn xml_unescape(value: &str) -> String {
    value
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Atribut `nama="nilai"` pada satu tag pembuka XML.
fn attr(tag: &str, nama: &str) -> Option<String> {
    let pola = Regex::new(&format!(r#"\s{}="([^"]*)""#, regex::escape(nama))).ok()?;
    pola.captures(tag).map(|c| xml_unescape(&c[1]))
}

/// Pasang/ganti satu atribut pada tag pembuka XML; atribut lain dipertahankan.
fn set_attr(tag: &str, nama: &str, nilai: &str) -> String {
    let pola = Regex::new(&format!(r#"\s{}="[^"]*""#, regex::escape(nama))).unwrap();
    if pola.is_match(tag) {
        return pola
            .replace(tag, format!(r#" {nama}="{nilai}""#).as_str())
            .into_owned();
    }
    if let Some(awal) = tag.strip_suffix("/>") {
        return format!(r#"{awal} {nama}="{nilai}"/>"#);
    }
    if let Some(awal) = tag.strip_suffix('>') {
        return format!(r#"{awal} {nama}="{nilai}">"#);
    }
    tag.to_string()
}

/// Huruf kolom dari nomor 1-based: 1 -> `A`, 27 -> `AA`.
pub fn col_letters(mut col: u32) -> String {
    let mut out = Vec::new();
    while col > 0 {
        let sisa = (col - 1) % 26;
        out.push((b'A' + sisa as u8) as char);
        col = (col - 1) / 26;
    }
    out.iter().rev().collect()
}

/// Nomor kolom 1-based dari huruf kolom; `None` bila bukan huruf kolom.
fn col_number(letters: &str) -> Option<u32> {
    if letters.is_empty() || !letters.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut n: u32 = 0;
    for b in letters.bytes() {
        n = n
            .checked_mul(26)?
            .checked_add(u32::from(b.to_ascii_uppercase() - b'A') + 1)?;
    }
    Some(n)
}

/// Referensi sel `C6` dari kolom/baris 1-based.
pub fn cell_ref(col: u32, row: u32) -> String {
    format!("{}{}", col_letters(col), row)
}

/// Urai referensi sel `$C$6` / `C6` menjadi (kolom, baris) 1-based.
fn parse_cell_ref(raw: &str) -> Option<(u32, u32)> {
    let bersih: String = raw.chars().filter(|c| *c != '$').collect();
    let batas = bersih.find(|c: char| c.is_ascii_digit())?;
    let (huruf, angka) = bersih.split_at(batas);
    Some((col_number(huruf)?, angka.parse().ok()?))
}

/// Urai satu area defined name: `PARAMETER!$C$11`, `'Nama Sheet'!$C$6:$F$25`,
/// atau rentang tanpa sheet lanjutan pada area kedua tidak didukung (Excel
/// selalu menulis sheet pada tiap area).
fn parse_area(raw: &str) -> Option<RangeArea> {
    let raw = raw.trim();
    let (sheet, rentang) = if let Some(sisa) = raw.strip_prefix('\'') {
        // Nama sheet berkutip; kutip tunggal di dalam nama ditulis ganda.
        let mut nama = String::new();
        let mut chars = sisa.chars().peekable();
        loop {
            match chars.next()? {
                '\'' if chars.peek() == Some(&'\'') => {
                    nama.push('\'');
                    chars.next();
                }
                '\'' => break,
                c => nama.push(c),
            }
        }
        let rentang = chars.collect::<String>();
        (nama, rentang.strip_prefix('!')?.to_string())
    } else {
        let (sheet, rentang) = raw.split_once('!')?;
        (sheet.to_string(), rentang.to_string())
    };
    let (awal, akhir) = match rentang.split_once(':') {
        Some((a, b)) => (a, b),
        None => (rentang.as_str(), rentang.as_str()),
    };
    let (col_start, row_start) = parse_cell_ref(awal)?;
    let (col_end, row_end) = parse_cell_ref(akhir)?;
    Some(RangeArea {
        sheet,
        col_start: col_start.min(col_end),
        row_start: row_start.min(row_end),
        col_end: col_start.max(col_end),
        row_end: row_start.max(row_end),
    })
}

/// Pisah daftar area defined name pada koma di luar kutip nama sheet.
fn split_areas(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut kini = String::new();
    let mut dalam_kutip = false;
    for c in raw.chars() {
        match c {
            '\'' => {
                dalam_kutip = !dalam_kutip;
                kini.push(c);
            }
            ',' if !dalam_kutip => {
                out.push(std::mem::take(&mut kini));
            }
            _ => kini.push(c),
        }
    }
    if !kini.trim().is_empty() {
        out.push(kini);
    }
    out
}

struct Workbook {
    /// Nama sheet -> path bagian worksheet di arsip.
    sheets: HashMap<String, String>,
    /// Named range scope workbook -> area-areanya.
    names: HashMap<String, Vec<RangeArea>>,
}

fn read_part(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Result<String, String> {
    let mut entry = archive
        .by_name(name)
        .map_err(|e| format!("Template xlsx tidak valid: {name} tidak ditemukan ({e})"))?;
    let mut teks = String::new();
    entry
        .read_to_string(&mut teks)
        .map_err(|e| format!("Template xlsx tidak valid: {name} tidak terbaca ({e})"))?;
    Ok(teks)
}

fn parse_workbook(template: &[u8]) -> Result<Workbook, String> {
    let mut archive = ZipArchive::new(Cursor::new(template))
        .map_err(|e| format!("Template bukan berkas xlsx yang valid: {e}"))?;
    let workbook_xml = read_part(&mut archive, "xl/workbook.xml")?;
    let rels_xml = read_part(&mut archive, "xl/_rels/workbook.xml.rels")?;

    // rId -> path bagian worksheet.
    let mut rels: HashMap<String, String> = HashMap::new();
    let rel_re = Regex::new(r"<Relationship(?:\s[^>]*)?/>").unwrap();
    for m in rel_re.find_iter(&rels_xml) {
        let tag = m.as_str();
        let (Some(id), Some(target)) = (attr(tag, "Id"), attr(tag, "Target")) else {
            continue;
        };
        let path = if let Some(sisa) = target.strip_prefix('/') {
            sisa.to_string()
        } else if target.starts_with("xl/") {
            target.clone()
        } else {
            format!("xl/{target}")
        };
        rels.insert(id, path);
    }

    let mut sheets: HashMap<String, String> = HashMap::new();
    let sheet_re = Regex::new(r"<sheet(?:\s[^>]*)?/>").unwrap();
    for m in sheet_re.find_iter(&workbook_xml) {
        let tag = m.as_str();
        let (Some(nama), Some(rid)) = (attr(tag, "name"), attr(tag, "r:id")) else {
            continue;
        };
        if let Some(path) = rels.get(&rid) {
            sheets.insert(nama, path.clone());
        }
    }
    if sheets.is_empty() {
        return Err("Template xlsx tidak valid: tidak ada sheet yang terbaca".to_string());
    }

    let mut names: HashMap<String, Vec<RangeArea>> = HashMap::new();
    let name_re = Regex::new(r#"<definedName((?:\s[^>]*)?)>([^<]*)</definedName>"#).unwrap();
    for caps in name_re.captures_iter(&workbook_xml) {
        let attrs = &caps[1];
        // Scope sheet lokal (localSheetId) bukan named range workbook.
        if attrs.contains("localSheetId") {
            continue;
        }
        let Some(nama) = attr(attrs, "name") else {
            continue;
        };
        // Nama bawaan Excel (_xlnm.Print_Area dsb.) dilewati.
        if nama.starts_with("_xlnm.") {
            continue;
        }
        let areas: Vec<RangeArea> = split_areas(&xml_unescape(&caps[2]))
            .iter()
            .filter_map(|a| parse_area(a))
            .collect();
        if !areas.is_empty() {
            names.insert(nama, areas);
        }
    }

    Ok(Workbook { sheets, names })
}

/// Semua named range scope workbook pada template beserta area-areanya.
pub fn named_ranges(template: &[u8]) -> Result<HashMap<String, Vec<RangeArea>>, String> {
    Ok(parse_workbook(template)?.names)
}

/// Apakah baris `row` pada sheet `sheet` memuat `needle` (mis. penanda rumus
/// tabel turunan). Dipakai pemanggil untuk menyembunyikan baris tabel hanya
/// bila tata letak template custom masih sama dengan template default.
pub fn row_contains(template: &[u8], sheet: &str, row: u32, needle: &str) -> bool {
    let Ok(wb) = parse_workbook(template) else {
        return false;
    };
    let Some(path) = wb.sheets.get(sheet) else {
        return false;
    };
    let Ok(mut archive) = ZipArchive::new(Cursor::new(template)) else {
        return false;
    };
    let Ok(xml) = read_part(&mut archive, path) else {
        return false;
    };
    let pola = Regex::new(&format!(r#"(?s)<row[^>]*\sr="{row}"[^>]*>.*?</row>"#)).unwrap();
    pola.find(&xml).is_some_and(|m| m.as_str().contains(needle))
}

/// Serial date Excel untuk tanggal (sistem 1900, termasuk bug tahun kabisat
/// Lotus untuk tanggal sesudah 28 Februari 1900).
fn excel_serial(date: NaiveDate) -> Result<f64, String> {
    let epoch = NaiveDate::from_ymd_opt(1899, 12, 30).unwrap();
    let hari = date.signed_duration_since(epoch).num_days();
    if hari <= 0 {
        return Err(format!("Tanggal {date} di luar jangkauan Excel"));
    }
    Ok(hari as f64)
}

fn format_number(value: f64) -> Result<String, String> {
    if !value.is_finite() {
        return Err("Nilai angka tidak valid (bukan bilangan hingga)".to_string());
    }
    if value.fract() == 0.0 && value.abs() < 1.0e15 {
        Ok(format!("{}", value as i64))
    } else {
        // Display f64 Rust: representasi desimal terpendek tanpa eksponen.
        Ok(format!("{value}"))
    }
}

/// Elemen `<c>` baru untuk satu nilai, mempertahankan style sel lama.
fn cell_xml(cell: &str, style: Option<&str>, value: &CellValue) -> Result<String, String> {
    let s = style.map_or(String::new(), |s| format!(r#" s="{s}""#));
    Ok(match value {
        CellValue::Empty => format!(r#"<c r="{cell}"{s}/>"#),
        CellValue::Text(teks) => format!(
            r#"<c r="{cell}"{s} t="inlineStr"><is><t xml:space="preserve">{}</t></is></c>"#,
            xml_escape(teks)
        ),
        CellValue::Number(n) => {
            format!(
                r#"<c r="{cell}"{s} t="n"><v>{}</v></c>"#,
                format_number(*n)?
            )
        }
        CellValue::Date(d) => format!(
            r#"<c r="{cell}"{s} t="n"><v>{}</v></c>"#,
            format_number(excel_serial(*d)?)?
        ),
    })
}

/// Ganti/sisipkan satu sel pada XML worksheet. Sel existing diganti dengan
/// style-nya dipertahankan; sel yang belum ada disisipkan urut kolom pada
/// barisnya, dan baris yang belum ada disisipkan urut nomor pada sheetData.
fn write_cell(xml: &str, cell: &str, value: &CellValue) -> Result<String, String> {
    let (col, row) =
        parse_cell_ref(cell).ok_or_else(|| format!("Referensi sel tidak valid: {cell}"))?;
    let pola_sel = Regex::new(&format!(
        r#"(?s)<c\s[^>]*\br="{}"(?:\s[^>]*)?(?:/>|>.*?</c>)"#,
        regex::escape(cell)
    ))
    .unwrap();
    if let Some(m) = pola_sel.find(xml) {
        let lama = m.as_str();
        let tag_akhir = lama.find('>').unwrap_or(lama.len());
        let style = attr(&lama[..tag_akhir], "s");
        let baru = cell_xml(cell, style.as_deref(), value)?;
        return Ok(format!("{}{}{}", &xml[..m.start()], baru, &xml[m.end()..]));
    }

    let baru = cell_xml(cell, None, value)?;
    let pola_baris =
        Regex::new(&format!(r#"(?s)(<row[^>]*\sr="{row}"[^>]*>)(.*?)(</row>)"#)).unwrap();
    if let Some(caps) = pola_baris.captures(xml) {
        let isi = &caps[2];
        // Sisipkan sebelum sel pertama yang kolomnya lebih besar.
        let pola_ref = Regex::new(r#"<c\s[^>]*\br="([A-Z]+)\d+""#).unwrap();
        let mut posisi = isi.len();
        for c in pola_ref.captures_iter(isi) {
            if col_number(&c[1]).is_some_and(|n| n > col) {
                posisi = c.get(0).unwrap().start();
                break;
            }
        }
        let baris_baru = format!("{}{}{}{}", &caps[1], &isi[..posisi], baru, &isi[posisi..]);
        let m = caps.get(0).unwrap();
        return Ok(format!(
            "{}{}{}",
            &xml[..m.start()],
            baris_baru,
            &xml[m.end()..]
        ));
    }
    // Baris self-closing `<row r="N" .../>`: ubah menjadi baris berisi sel.
    let pola_baris_kosong = Regex::new(&format!(r#"<row[^>]*\sr="{row}"[^>]*/>"#)).unwrap();
    if let Some(m) = pola_baris_kosong.find(xml) {
        let tag = m.as_str().strip_suffix("/>").unwrap();
        let baris_baru = format!("{tag}>{baru}</row>");
        return Ok(format!(
            "{}{}{}",
            &xml[..m.start()],
            baris_baru,
            &xml[m.end()..]
        ));
    }
    // Baris belum ada: sisipkan urut nomor di dalam sheetData.
    let baris_baru = format!(r#"<row r="{row}">{baru}</row>"#);
    Ok(insert_row(xml, row, &baris_baru))
}

/// Sisipkan elemen baris urut nomor baris ke dalam `<sheetData>`.
fn insert_row(xml: &str, row: u32, baris_baru: &str) -> String {
    let pola = Regex::new(r#"<row[^>]*\sr="(\d+)"#).unwrap();
    for caps in pola.captures_iter(xml) {
        if caps[1].parse::<u32>().is_ok_and(|n| n > row) {
            let pos = caps.get(0).unwrap().start();
            return format!("{}{}{}", &xml[..pos], baris_baru, &xml[pos..]);
        }
    }
    if let Some(pos) = xml.find("</sheetData>") {
        return format!("{}{}{}", &xml[..pos], baris_baru, &xml[pos..]);
    }
    if let Some(m) = Regex::new(r"<sheetData\s*/>").unwrap().find(xml) {
        return format!(
            "{}<sheetData>{}</sheetData>{}",
            &xml[..m.start()],
            baris_baru,
            &xml[m.end()..]
        );
    }
    xml.to_string()
}

/// Sembunyikan satu baris (`hidden="1"`), membuat elemen barisnya bila belum ada.
fn hide_row(xml: &str, row: u32) -> String {
    let pola = Regex::new(&format!(r#"<row[^>]*\sr="{row}"[^>]*/?>"#)).unwrap();
    if let Some(m) = pola.find(xml) {
        let baru = set_attr(m.as_str(), "hidden", "1");
        return format!("{}{}{}", &xml[..m.start()], baru, &xml[m.end()..]);
    }
    insert_row(xml, row, &format!(r#"<row r="{row}" hidden="1"/>"#))
}

/// Nyalakan `fullCalcOnLoad` pada workbook supaya rumus dihitung ulang.
fn full_calc_on_load(workbook_xml: &str) -> String {
    let pola = Regex::new(r"<calcPr(?:\s[^>]*)?/>").unwrap();
    if let Some(m) = pola.find(workbook_xml) {
        let baru = set_attr(m.as_str(), "fullCalcOnLoad", "1");
        return format!(
            "{}{}{}",
            &workbook_xml[..m.start()],
            baru,
            &workbook_xml[m.end()..]
        );
    }
    // Urutan anak workbook: ... definedNames, calcPr, ... Sisipkan sesudah
    // definedNames (atau sheets bila tidak ada definedNames).
    for penanda in ["</definedNames>", "</sheets>"] {
        if let Some(pos) = workbook_xml.find(penanda) {
            let pos = pos + penanda.len();
            return format!(
                "{}<calcPr fullCalcOnLoad=\"1\"/>{}",
                &workbook_xml[..pos],
                &workbook_xml[pos..]
            );
        }
    }
    workbook_xml.to_string()
}

/// Buang rujukan calcChain dari rels workbook dan [Content_Types].xml.
fn drop_calc_chain_refs(name: &str, xml: &str) -> String {
    if name == "xl/_rels/workbook.xml.rels" {
        let pola = Regex::new(r#"<Relationship[^>]*Target="[^"]*calcChain\.xml"[^>]*/>"#).unwrap();
        return pola.replace_all(xml, "").into_owned();
    }
    if name == "[Content_Types].xml" {
        let pola = Regex::new(r#"<Override[^>]*PartName="/xl/calcChain\.xml"[^>]*/>"#).unwrap();
        return pola.replace_all(xml, "").into_owned();
    }
    xml.to_string()
}

/// Isi template `.xlsx` lewat named ranges.
///
/// - `wajib`: named range yang harus ada di template; yang hilang menjadi
///   error yang menyebut namanya (template custom tidak lengkap).
/// - `named`: nilai per named range satu sel.
/// - `cells`: penulisan sel eksplisit (mis. area item).
/// - `hide_rows`: (nama sheet, nomor baris) yang disembunyikan dari cetak.
///
/// Bagian arsip lain (style, gambar, rumus, print setup) disalin apa adanya.
pub fn fill_named(
    template: &[u8],
    wajib: &[&str],
    named: &[(String, CellValue)],
    cells: &[CellWrite],
    hide_rows: &[(String, u32)],
) -> Result<Vec<u8>, String> {
    let wb = parse_workbook(template)?;
    let hilang: Vec<&str> = wajib
        .iter()
        .copied()
        .filter(|nama| !wb.names.contains_key(*nama))
        .collect();
    if !hilang.is_empty() {
        return Err(format!(
            "Template paket addendum tidak memiliki named range wajib: {}. \
             Gunakan template default atau unggah template custom yang memuat semua named range tersebut.",
            hilang.join(", ")
        ));
    }

    // Kelompokkan penulisan per path worksheet.
    let mut per_sheet: BTreeMap<String, Vec<(String, CellValue)>> = BTreeMap::new();
    let mut sembunyi: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let path_of = |sheet: &str| -> Result<String, String> {
        wb.sheets
            .get(sheet)
            .cloned()
            .ok_or_else(|| format!("Sheet template tidak ditemukan: {sheet}"))
    };
    for (nama, value) in named {
        let areas = wb
            .names
            .get(nama)
            .ok_or_else(|| format!("Named range tidak ditemukan di template: {nama}"))?;
        if areas.len() != 1 || areas[0].rows() != 1 || areas[0].cols() != 1 {
            return Err(format!(
                "Named range {nama} harus tepat satu sel untuk diisi nilai tunggal"
            ));
        }
        let area = &areas[0];
        per_sheet
            .entry(path_of(&area.sheet)?)
            .or_default()
            .push((cell_ref(area.col_start, area.row_start), value.clone()));
    }
    for write in cells {
        per_sheet
            .entry(path_of(&write.sheet)?)
            .or_default()
            .push((write.cell.clone(), write.value.clone()));
    }
    for (sheet, row) in hide_rows {
        sembunyi.entry(path_of(sheet)?).or_default().push(*row);
    }

    let mut archive = ZipArchive::new(Cursor::new(template)).map_err(|e| e.to_string())?;
    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        if entry.is_dir() {
            writer
                .add_directory(name, options())
                .map_err(|e| e.to_string())?;
            continue;
        }
        // calcChain lama tidak cocok lagi sesudah sel diubah; Excel akan
        // membangunnya ulang. Membiarkannya dapat memicu repair prompt.
        if name == "xl/calcChain.xml" {
            continue;
        }
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        drop(entry);

        if name == "xl/workbook.xml" {
            let xml = String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?;
            bytes = full_calc_on_load(&xml).into_bytes();
        } else if name == "xl/_rels/workbook.xml.rels" || name == "[Content_Types].xml" {
            let xml = String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?;
            bytes = drop_calc_chain_refs(&name, &xml).into_bytes();
        } else if per_sheet.contains_key(&name) || sembunyi.contains_key(&name) {
            let mut xml = String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?;
            if let Some(writes) = per_sheet.get(&name) {
                for (cell, value) in writes {
                    xml = write_cell(&xml, cell, value)?;
                }
            }
            if let Some(rows) = sembunyi.get(&name) {
                for row in rows {
                    xml = hide_row(&xml, *row);
                }
            }
            bytes = xml.into_bytes();
        }
        writer
            .start_file(name, options())
            .map_err(|e| e.to_string())?;
        writer.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    let out = writer.finish().map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{open_workbook_auto_from_rs, Data, Reader};

    fn template_default() -> Vec<u8> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../storage/app/templates/addendum_paket_template.xlsx"
        );
        std::fs::read(path).unwrap_or_else(|e| {
            panic!("template default {path} harus ada di repo (berkas biner): {e}")
        })
    }

    fn sheet_xml(xlsx: &[u8], sheet: &str) -> String {
        let wb = parse_workbook(xlsx).unwrap();
        let path = wb.sheets.get(sheet).unwrap().clone();
        let mut archive = ZipArchive::new(Cursor::new(xlsx)).unwrap();
        read_part(&mut archive, &path).unwrap()
    }

    #[test]
    fn named_ranges_template_default_lengkap() {
        let names = named_ranges(&template_default()).unwrap();
        assert_eq!(
            names.len(),
            69,
            "nama: {:?}",
            names.keys().collect::<Vec<_>>()
        );
        let cco = &names["cco_items"];
        assert_eq!(cco.len(), 2, "cco_items dua area");
        assert_eq!(
            cco[0],
            RangeArea {
                sheet: "CCO".into(),
                col_start: 3,
                row_start: 6,
                col_end: 6,
                row_end: 25
            }
        );
        assert_eq!(
            cco[1],
            RangeArea {
                sheet: "CCO".into(),
                col_start: 8,
                row_start: 6,
                col_end: 8,
                row_end: 25
            }
        );
        assert_eq!(names["nego_items"][0].rows(), 12);
        assert_eq!(names["cco_nilai_awal"][0].sheet, "CCO");
    }

    #[test]
    fn isi_named_range_tipe_dan_rumus_utuh() {
        let template = template_default();
        let tanggal = NaiveDate::from_ymd_opt(2026, 8, 4).unwrap();
        let out = fill_named(
            &template,
            &["p_model", "p_pekerjaan", "p_tgl_adendum", "cco_nilai_awal"],
            &[
                ("p_model".into(), CellValue::Number(2.0)),
                (
                    "p_pekerjaan".into(),
                    CellValue::Text("SPAM & Sanitasi <Desa>".into()),
                ),
                ("p_tgl_adendum".into(), CellValue::Date(tanggal)),
                ("cco_nilai_awal".into(), CellValue::Number(100_000_000.0)),
            ],
            &[
                CellWrite {
                    sheet: "CCO".into(),
                    cell: "C6".into(),
                    value: CellValue::Text("Pipa PVC".into()),
                },
                CellWrite {
                    sheet: "CCO".into(),
                    cell: "E6".into(),
                    value: CellValue::Number(10.5),
                },
                CellWrite {
                    sheet: "CCO".into(),
                    cell: "F6".into(),
                    value: CellValue::Number(12.0),
                },
                CellWrite {
                    sheet: "CCO".into(),
                    cell: "H6".into(),
                    value: CellValue::Number(50_000.0),
                },
            ],
            &[("CCO".into(), 25), ("NEGOSIASI".into(), 17)],
        )
        .unwrap();

        // Baca balik dengan calamine: tipe nilai benar.
        let mut wb = open_workbook_auto_from_rs(Cursor::new(out.clone())).unwrap();
        let param = wb.worksheet_range("PARAMETER").unwrap();
        // C11 model = angka 2 (baris 11 -> indeks 10, kolom C -> 2).
        assert_eq!(param.get_value((10, 2)), Some(&Data::Float(2.0)));
        assert_eq!(
            param.get_value((28, 2)),
            Some(&Data::String("SPAM & Sanitasi <Desa>".into()))
        );
        // C73 tanggal adendum: serial date Excel 2026-08-04.
        match param.get_value((72, 2)) {
            Some(Data::DateTime(dt)) => {
                assert_eq!(dt.as_f64(), excel_serial(tanggal).unwrap())
            }
            Some(Data::Float(f)) => assert_eq!(*f, excel_serial(tanggal).unwrap()),
            lain => panic!("p_tgl_adendum bukan tanggal/angka: {lain:?}"),
        }
        let cco = wb.worksheet_range("CCO").unwrap();
        assert_eq!(cco.get_value((28, 3)), Some(&Data::Float(100_000_000.0)));
        assert_eq!(cco.get_value((5, 2)), Some(&Data::String("Pipa PVC".into())));
        assert_eq!(cco.get_value((5, 4)), Some(&Data::Float(10.5)));

        // Rumus total tetap ada dan baris kosong tersembunyi.
        let cco_xml = sheet_xml(&out, "CCO");
        assert!(cco_xml.contains("SUM(I6:I25)"), "rumus JUMLAH hilang");
        assert!(cco_xml.contains("D29+D30-D31"), "rumus nilai akhir hilang");
        assert!(
            cco_xml.contains(r#"<row r="25" ht="18" customHeight="1" s="118" hidden="1">"#),
            "baris 25 CCO tidak tersembunyi"
        );
        let nego_xml = sheet_xml(&out, "NEGOSIASI");
        assert!(
            nego_xml.contains("hidden=\"1\""),
            "baris NEGOSIASI tidak tersembunyi"
        );
        // Escape XML teks bebas.
        let param_xml = sheet_xml(&out, "PARAMETER");
        assert!(param_xml.contains("SPAM &amp; Sanitasi &lt;Desa&gt;"));
        // Style sel existing dipertahankan (C11 s=120 pada template default).
        assert!(param_xml.contains(r#"<c r="C11" s="120" t="n"><v>2</v></c>"#));
    }

    #[test]
    fn template_tanpa_named_range_wajib_error_jelas() {
        let template = template_default();
        let err = fill_named(
            &template,
            &["p_model", "nama_yang_tidak_ada"],
            &[],
            &[],
            &[],
        )
        .unwrap_err();
        assert!(err.contains("nama_yang_tidak_ada"), "{err}");
        assert!(err.contains("named range wajib"), "{err}");
    }

    #[test]
    fn parse_area_dan_sel() {
        assert_eq!(
            parse_area("CCO!$H$6:$H$25").unwrap(),
            RangeArea {
                sheet: "CCO".into(),
                col_start: 8,
                row_start: 6,
                col_end: 8,
                row_end: 25
            }
        );
        assert_eq!(
            parse_area("'Sheet Saya'!$C$11").unwrap().sheet,
            "Sheet Saya"
        );
        assert_eq!(cell_ref(27, 3), "AA3");
        assert_eq!(parse_cell_ref("$AA$3"), Some((27, 3)));
        assert_eq!(split_areas("CCO!$C$6:$F$25,CCO!$H$6:$H$25").len(), 2);
    }

    #[test]
    fn serial_date_excel() {
        // 2026-08-04 = 46238 pada sistem tanggal Excel 1900.
        assert_eq!(
            excel_serial(NaiveDate::from_ymd_opt(2026, 8, 4).unwrap()).unwrap(),
            46238.0
        );
    }

    #[test]
    fn tulis_sel_baru_dan_kosongkan() {
        let xml = concat!(
            "<worksheet><sheetData>",
            "<row r=\"2\"><c r=\"B2\" s=\"7\" t=\"inlineStr\"><is><t>lama</t></is></c></row>",
            "</sheetData></worksheet>"
        );
        // Sel belum ada pada baris existing: sisip urut kolom.
        let out = write_cell(xml, "A2", &CellValue::Text("baru".into())).unwrap();
        assert!(out.find("A2").unwrap() < out.find("B2").unwrap(), "{out}");
        // Baris belum ada.
        let out = write_cell(&out, "C5", &CellValue::Number(3.0)).unwrap();
        assert!(
            out.contains(r#"<row r="5"><c r="C5" t="n"><v>3</v></c></row>"#),
            "{out}"
        );
        // Kosongkan mempertahankan style.
        let out = write_cell(&out, "B2", &CellValue::Empty).unwrap();
        assert!(out.contains(r#"<c r="B2" s="7"/>"#), "{out}");
        assert!(!out.contains("lama"), "{out}");
    }
}
