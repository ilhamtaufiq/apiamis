//! Pengisian template Excel (.xlsx) untuk Ringkasan Kontrak, setara `ExcelDocumentExportService::exportRingkasan`.
//!
//! Laravel memuat template dengan PhpSpreadsheet lalu mengganti `{{key}}` dan `{key}` pada setiap sel teks.
//! Di sini arsip .xlsx dibuka sebagai zip dan teks di dalam elemen `<t>` diganti langsung, sehingga gaya,
//! lebar kolom, sel gabungan, dan format sel lain tetap utuh. Bagian yang diproses:
//! - `xl/worksheets/*.xml`: teks sel `inlineStr` (`<is><t>`),
//! - `xl/sharedStrings.xml`: teks `sharedStrings` (`<si><t>`).
//!
//! Aturan penggantian sama dengan `replacePlaceholders`: berurutan per kunci, `{{ key }}` lalu `{ key }`
//! (spasi di dalam kurung diabaikan), nilai kosong menjadi `-`. Perbedaan dari PHP: nilai di-escape sebagai
//! teks XML (`&`, `<`, `>`) dan diganti secara literal tanpa interpretasi `$1`. Placeholder yang tidak
//! ada di data dibiarkan. Placeholder yang terpecah di beberapa run teks (rich text) tidak digabung.
//!
//! Sesudah placeholder terisi, [`cetak_satu_halaman_lebar`] memasang pengaturan cetak
//! fit-to-page selebar satu halaman pada semua lembar hasil generate. Template ringkasan
//! (default maupun custom yang diunggah pengguna) dapat berisi lembar tabel lebar seperti
//! lampiran berita acara klarifikasi teknis dan negosiasi; tanpa fit-to-page, kolom paling
//! kanan tabel itu terpotong jatuh ke halaman berikutnya saat dicetak.

use std::io::{Cursor, Read, Write};

use regex::{NoExpand, Regex};
use zip::{write::SimpleFileOptions, CompressionMethod, ZipArchive, ZipWriter};

/// `<t>` atau `<t atribut...>` (bukan `<tableParts>` dsb.), isi tanpa markup.
const TEXT_NODE: &str = r"<t((?:\s[^>]*[^>/])?)>([^<]*)</t>";

fn options() -> SimpleFileOptions {
    SimpleFileOptions::default().compression_method(CompressionMethod::Deflated)
}

fn is_template_part(name: &str) -> bool {
    name == "xl/sharedStrings.xml"
        || name
            .strip_prefix("xl/worksheets/")
            .is_some_and(|rest| rest.ends_with(".xml") && !rest.contains('/'))
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

struct Placeholder {
    double: Regex,
    single: Regex,
    value: String,
}

fn placeholders(data: &[(String, String)]) -> Result<Vec<Placeholder>, String> {
    data.iter()
        .map(|(key, value)| {
            let k = regex::escape(key);
            let double =
                Regex::new(&format!(r"\{{\{{\s*{k}\s*\}}\}}")).map_err(|e| e.to_string())?;
            let single = Regex::new(&format!(r"\{{\s*{k}\s*\}}")).map_err(|e| e.to_string())?;
            let shown = if value.is_empty() { "-" } else { value.as_str() };
            Ok(Placeholder {
                double,
                single,
                value: xml_escape(shown),
            })
        })
        .collect()
}

/// Ganti placeholder pada satu teks sel yang sudah berupa teks XML (entitas masih ter-escape).
fn replace_text(text: &str, places: &[Placeholder]) -> String {
    let mut out = text.to_string();
    for p in places {
        out = p.double.replace_all(&out, NoExpand(&p.value)).into_owned();
        out = p.single.replace_all(&out, NoExpand(&p.value)).into_owned();
    }
    out
}

fn fill_part(xml: &str, text_node: &Regex, places: &[Placeholder]) -> String {
    text_node
        .replace_all(xml, |caps: &regex::Captures| {
            let body = &caps[2];
            if !body.contains('{') {
                return caps[0].to_string();
            }
            format!("<t{}>{}</t>", &caps[1], replace_text(body, places))
        })
        .into_owned()
}

/// Mengisi placeholder di template `.xlsx` dan mengembalikan berkas `.xlsx` baru.
/// Entri lain di dalam arsip disalin apa adanya.
pub fn fill(template: &[u8], data: &[(String, String)]) -> Result<Vec<u8>, String> {
    let text_node = Regex::new(TEXT_NODE).map_err(|e| e.to_string())?;
    let places = placeholders(data)?;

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
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        drop(entry);

        if is_template_part(&name) {
            let xml = String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?;
            bytes = fill_part(&xml, &text_node, &places).into_bytes();
        }
        writer
            .start_file(name, options())
            .map_err(|e| e.to_string())?;
        writer.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    let out = writer.finish().map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// Pasang/ganti satu atribut pada tag pembuka XML (`<pageSetup .../>`).
/// Atribut lain pada tag itu dipertahankan apa adanya.
fn set_atribut(tag: &str, nama: &str, nilai: &str) -> String {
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

/// Hapus satu atribut dari tag pembuka XML bila ada.
fn hapus_atribut(tag: &str, nama: &str) -> String {
    let pola = Regex::new(&format!(r#"\s{}="[^"]*""#, regex::escape(nama))).unwrap();
    pola.replace(tag, "").into_owned()
}

/// Tag pembuka pertama `<nama ...>` atau `<nama .../>` di `xml`, beserta
/// rentang byte-nya. `None` bila elemen itu tidak ada.
fn tag_pembuka(xml: &str, nama: &str) -> Option<(usize, usize, String)> {
    let pola = Regex::new(&format!(r"<{}(?:\s[^>]*)?/?>", regex::escape(nama))).unwrap();
    let m = pola.find(xml)?;
    Some((m.start(), m.end(), m.as_str().to_string()))
}

/// Nyalakan `fitToPage` pada `sheetPr/pageSetUpPr` satu lembar, membuat
/// elemennya bila template belum punya.
fn nyalakan_fit_to_page(xml: &str) -> String {
    if let Some((awal, akhir, tag)) = tag_pembuka(xml, "pageSetUpPr") {
        let baru = set_atribut(&tag, "fitToPage", "1");
        return format!("{}{}{}", &xml[..awal], baru, &xml[akhir..]);
    }
    if let Some((awal, akhir, tag)) = tag_pembuka(xml, "sheetPr") {
        if tag.ends_with("/>") {
            let baru = format!(
                "{}><pageSetUpPr fitToPage=\"1\"/></sheetPr>",
                tag.strip_suffix("/>").unwrap()
            );
            return format!("{}{}{}", &xml[..awal], baru, &xml[akhir..]);
        }
        // Urutan CT_SheetPr: tabColor, outlinePr, pageSetUpPr; sisipkan
        // tepat sebelum penutup sheetPr.
        if let Some(tutup) = xml[akhir..].find("</sheetPr>") {
            let pos = akhir + tutup;
            return format!(
                "{}<pageSetUpPr fitToPage=\"1\"/>{}",
                &xml[..pos],
                &xml[pos..]
            );
        }
    }
    // Belum ada sheetPr sama sekali: sheetPr adalah anak pertama worksheet.
    if let Some((_, akhir, _)) = tag_pembuka(xml, "worksheet") {
        return format!(
            "{}<sheetPr><pageSetUpPr fitToPage=\"1\"/></sheetPr>{}",
            &xml[..akhir],
            &xml[akhir..]
        );
    }
    xml.to_string()
}

/// Atur `pageSetup` satu lembar menjadi muat selebar satu halaman:
/// `fitToWidth=1`, `fitToHeight=0` (baris boleh lanjut ke halaman
/// berikutnya), tanpa `scale` tetap yang mengalahkan fit. Orientasi,
/// ukuran kertas, dan margin dari template dipertahankan; lembar yang
/// belum punya `pageSetup` diberi A4 landscape.
fn atur_page_setup(xml: &str) -> String {
    if let Some((awal, akhir, tag)) = tag_pembuka(xml, "pageSetup") {
        let baru = set_atribut(
            &set_atribut(&hapus_atribut(&tag, "scale"), "fitToWidth", "1"),
            "fitToHeight",
            "0",
        );
        return format!("{}{}{}", &xml[..awal], baru, &xml[akhir..]);
    }
    let elemen = "<pageSetup paperSize=\"9\" orientation=\"landscape\" \
                  fitToWidth=\"1\" fitToHeight=\"0\"/>";
    // Urutan CT_Worksheet: pageSetup sesudah pageMargins dan sebelum
    // headerFooter/rowBreaks/colBreaks/extLst.
    let pos = [
        "<headerFooter",
        "<rowBreaks",
        "<colBreaks",
        "<extLst",
        "</worksheet>",
    ]
    .iter()
    .filter_map(|tag| xml.find(tag))
    .min()
    .unwrap_or(xml.len());
    format!("{}{}{}", &xml[..pos], elemen, &xml[pos..])
}

/// Pengaturan cetak satu lembar: fit selebar satu halaman dan tanpa
/// pemutus kolom manual, yang memaksa kolom kanan jatuh ke halaman lain
/// walau fit-to-page menyala.
fn lembar_satu_halaman_lebar(xml: &str) -> String {
    let tanpa_col_breaks = Regex::new(r"(?s)<colBreaks(?:\s[^>]*)?(?:/>|>.*?</colBreaks>)")
        .unwrap()
        .replace_all(xml, "")
        .into_owned();
    atur_page_setup(&nyalakan_fit_to_page(&tanpa_col_breaks))
}

/// Kembalikan berkas `.xlsx` yang sama dengan semua lembarnya diatur
/// tercetak muat selebar satu halaman (`fitToPage`, `fitToWidth=1`,
/// `fitToHeight=0`, tanpa `scale` dan tanpa pemutus kolom manual).
/// Isi sel, rumus, lebar kolom, orientasi, dan ukuran kertas template
/// tidak diubah.
pub fn cetak_satu_halaman_lebar(xlsx: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut archive = ZipArchive::new(Cursor::new(xlsx)).map_err(|e| e.to_string())?;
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
        let mut bytes = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        drop(entry);

        if is_template_part(&name) && name != "xl/sharedStrings.xml" {
            let xml = String::from_utf8(bytes).map_err(|e| format!("{name}: {e}"))?;
            bytes = lembar_satu_halaman_lebar(&xml).into_bytes();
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

    fn data(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn fill_xml(xml: &str, pairs: &[(&str, &str)]) -> String {
        let re = Regex::new(TEXT_NODE).unwrap();
        fill_part(xml, &re, &placeholders(&data(pairs)).unwrap())
    }

    #[test]
    fn replaces_single_and_double_braces_with_spaces() {
        let xml = r#"<is><t xml:space="preserve">A {nama} B {{ nama }} C {  nama}</t></is>"#;
        let out = fill_xml(xml, &[("nama", "Budi")]);
        assert_eq!(
            out,
            r#"<is><t xml:space="preserve">A Budi B Budi C Budi</t></is>"#
        );
    }

    #[test]
    fn escapes_xml_and_keeps_dollar_literal() {
        let out = fill_xml("<t>{x}</t>", &[("x", "CV A&B <1> $1")]);
        assert_eq!(out, "<t>CV A&amp;B &lt;1&gt; $1</t>");
    }

    #[test]
    fn empty_value_becomes_dash_and_unknown_is_kept() {
        let out = fill_xml("<t>{a}|{tidak_dikenal}</t>", &[("a", "")]);
        assert_eq!(out, "<t>-|{tidak_dikenal}</t>");
    }

    #[test]
    fn prefix_keys_do_not_clash() {
        let out = fill_xml(
            "<t>{nilai_kontrak} {nilai_kontrak_addendum}</t>",
            &[("nilai_kontrak", "1"), ("nilai_kontrak_addendum", "2")],
        );
        assert_eq!(out, "<t>1 2</t>");
    }

    #[test]
    fn text_without_placeholder_and_empty_tags_are_untouched() {
        let xml = "<t/><t>Halo</t><tableParts count=\"0\"/>";
        assert_eq!(fill_xml(xml, &[("a", "b")]), xml);
    }

    #[test]
    fn lembar_template_ringkasan_jadi_fit_satu_halaman_lebar() {
        // Bentuk template ringkasan default: portrait A4, scale tetap,
        // pemutus kolom manual, pageSetUpPr tanpa fitToPage.
        let xml = concat!(
            "<worksheet><sheetPr><outlinePr summaryBelow=\"1\"/><pageSetUpPr/></sheetPr>",
            "<sheetData/><pageMargins left=\"0.7\" right=\"0.7\"/>",
            "<pageSetup orientation=\"portrait\" paperSize=\"9\" scale=\"61\"/>",
            "<colBreaks count=\"1\" manualBreakCount=\"1\">",
            "<brk id=\"14\" min=\"0\" max=\"1048575\" man=\"1\"/></colBreaks></worksheet>"
        );
        let out = lembar_satu_halaman_lebar(xml);
        assert!(out.contains("<pageSetUpPr fitToPage=\"1\"/>"), "{out}");
        assert!(
            out.contains(
                "<pageSetup orientation=\"portrait\" paperSize=\"9\" \
                 fitToWidth=\"1\" fitToHeight=\"0\"/>"
            ),
            "{out}"
        );
        assert!(!out.contains("scale="), "{out}");
        assert!(!out.contains("colBreaks"), "{out}");
        assert!(out.contains("<pageMargins left=\"0.7\""), "{out}");
    }

    #[test]
    fn lembar_lampiran_landscape_tanpa_fit_jadi_fit() {
        // Bentuk lembar lampiran negosiasi: landscape A4 tanpa fit dan
        // tanpa scale, pemutus kolom manual di kolom terakhir tabel.
        let xml = concat!(
            "<worksheet><sheetPr><pageSetUpPr/></sheetPr><sheetData/>",
            "<pageSetup orientation=\"landscape\" paperSize=\"9\"/>",
            "<colBreaks count=\"1\" manualBreakCount=\"1\">",
            "<brk id=\"16\" min=\"0\" max=\"16383\" man=\"1\"/></colBreaks></worksheet>"
        );
        let out = lembar_satu_halaman_lebar(xml);
        assert!(out.contains("fitToPage=\"1\""), "{out}");
        assert!(
            out.contains(
                "<pageSetup orientation=\"landscape\" paperSize=\"9\" \
                 fitToWidth=\"1\" fitToHeight=\"0\"/>"
            ),
            "{out}"
        );
        assert!(!out.contains("colBreaks"), "{out}");
    }

    #[test]
    fn lembar_tanpa_page_setup_diberi_a4_landscape_fit() {
        let xml = "<worksheet><sheetData/><headerFooter><oddFooter>x</oddFooter></headerFooter></worksheet>";
        let out = lembar_satu_halaman_lebar(xml);
        assert!(
            out.contains("<sheetPr><pageSetUpPr fitToPage=\"1\"/></sheetPr><sheetData/>"),
            "{out}"
        );
        let setup = out.find("<pageSetup").unwrap();
        let footer = out.find("<headerFooter").unwrap();
        assert!(setup < footer, "{out}");
        assert!(out.contains("orientation=\"landscape\""), "{out}");
        assert!(out.contains("fitToWidth=\"1\" fitToHeight=\"0\""), "{out}");
    }

    #[test]
    fn fit_lama_yang_salah_dibetulkan() {
        let xml = concat!(
            "<worksheet><sheetPr><pageSetUpPr fitToPage=\"0\"/></sheetPr><sheetData/>",
            "<pageSetup fitToWidth=\"2\" fitToHeight=\"1\" scale=\"80\"/></worksheet>"
        );
        let out = lembar_satu_halaman_lebar(xml);
        assert!(out.contains("fitToPage=\"1\""), "{out}");
        assert!(out.contains("fitToWidth=\"1\""), "{out}");
        assert!(out.contains("fitToHeight=\"0\""), "{out}");
        assert!(!out.contains("scale="), "{out}");
    }

    #[test]
    fn cetak_satu_halaman_lebar_menyentuh_semua_lembar_saja() {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        for nama in ["xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"] {
            w.start_file(nama, options()).unwrap();
            w.write_all(
                b"<worksheet><sheetData/><pageSetup orientation=\"landscape\"/></worksheet>",
            )
            .unwrap();
        }
        w.start_file("xl/sharedStrings.xml", options()).unwrap();
        w.write_all(b"<sst><si><t>pageSetup</t></si></sst>")
            .unwrap();
        let bytes = w.finish().unwrap().into_inner();

        let out = cetak_satu_halaman_lebar(bytes).unwrap();
        let mut ar = ZipArchive::new(Cursor::new(out)).unwrap();
        for nama in ["xl/worksheets/sheet1.xml", "xl/worksheets/sheet2.xml"] {
            let mut s = String::new();
            ar.by_name(nama).unwrap().read_to_string(&mut s).unwrap();
            assert!(s.contains("fitToWidth=\"1\""), "{nama}: {s}");
            assert!(s.contains("fitToPage=\"1\""), "{nama}: {s}");
        }
        let mut s = String::new();
        ar.by_name("xl/sharedStrings.xml")
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        assert_eq!(s, "<sst><si><t>pageSetup</t></si></sst>");
    }

    #[test]
    fn fill_rewrites_archive_parts_only() {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        w.start_file("xl/worksheets/sheet1.xml", options()).unwrap();
        w.write_all(b"<c t=\"inlineStr\"><is><t>{a}</t></is></c>")
            .unwrap();
        w.start_file("xl/styles.xml", options()).unwrap();
        w.write_all(b"<t>{a}</t>").unwrap();
        let bytes = w.finish().unwrap().into_inner();

        let out = fill(&bytes, &data(&[("a", "Z&Y")])).unwrap();
        let mut ar = ZipArchive::new(Cursor::new(out)).unwrap();
        let mut s = String::new();
        ar.by_name("xl/worksheets/sheet1.xml")
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        assert!(s.contains("<t>Z&amp;Y</t>"));
        s.clear();
        ar.by_name("xl/styles.xml")
            .unwrap()
            .read_to_string(&mut s)
            .unwrap();
        assert_eq!(s, "<t>{a}</t>");
    }
}
