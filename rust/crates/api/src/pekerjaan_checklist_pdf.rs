//! Ekspor PDF checklist pekerjaan (`PekerjaanChecklistController::exportPdf`, Dompdf).
//!
//! Tidak ada mesin HTML ke PDF di Rust, jadi tabel digambar langsung sebagai PDF 1.4 dengan font
//! standar Helvetica dan Helvetica-Bold (WinAnsi). Font standar tidak perlu disematkan, sehingga
//! tidak ada berkas font dan tidak ada dependensi baru. Tata letak mengikuti
//! `exports/pekerjaan-checklist-pdf.blade.php`: A4 landscape, judul, baris meta, tabel dengan
//! border, header berulang di tiap halaman, baris genap diberi warna latar, dan kolom dari indeks 3
//! (serta kolom No) rata tengah.
//!
//! Lebar teks dihitung dari tabel lebar AFM Helvetica, sehingga pemenggalan baris sesuai isi.
//! Helvetica-Bold tidak dihitung terpisah; lebarnya diperkirakan dengan faktor 1,1 (lebih lebar
//! dari yang sebenarnya, jadi tidak ada teks yang keluar dari sel).

use std::collections::HashMap;

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
};
use shared::ApiError;

use crate::{
    checklist::require_full_access,
    disclaimer::DISCLAIMER,
    pekerjaan_checklist_write::{
        checklist_table, tabel_gabungan, ChecklistTable, Konteks, CATATAN_UJI_KUALITAS_PDF,
        KETERANGAN_GABUNGAN_PDF,
    },
    require_auth, AppState,
};

const PAGE_W: f64 = 841.89;
const PAGE_H: f64 = 595.28;
const MARGIN: f64 = 28.0;
const TITLE_PT: f64 = 14.0;
/// Ukuran huruf judul seksi sub kegiatan pada PDF gabungan.
const SECTION_PT: f64 = 10.0;
const BODY_PT: f64 = 8.0;
const META_PT: f64 = 8.0;
/// Ukuran huruf footer disclaimer di tiap halaman.
const FOOTER_PT: f64 = 6.5;
/// Padding sel Blade: `4px 5px` (sekitar 3pt vertikal, 3,75pt horizontal).
const PAD_X: f64 = 3.75;
const PAD_Y: f64 = 3.0;
const COL_MAX: f64 = 180.0;
const COL_MIN: f64 = 36.0;
const BOLD_FACTOR: f64 = 1.1;
/// Warna dari Blade: header `#f3f4f6`, baris genap `#fafafa`, border `#ccc`, teks `#111`.
const HEAD_FILL: f64 = 0.953;
const ZEBRA_FILL: f64 = 0.980;
const BORDER_GRAY: f64 = 0.8;
const TEXT_GRAY: f64 = 0.067;

/// Lebar glyph Helvetica (per 1000 em) untuk ASCII 32..=126.
const HELVETICA_WIDTHS: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, // 32-47
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, // 48-57
    278, 278, 584, 584, 584, 556, 1015, // 58-64
    667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, // 65-77
    722, 778, 667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, // 78-90
    278, 278, 278, 469, 556, 333, // 91-96
    556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556, 556, 556, 333, 500,
    278, 556, 500, 722, 500, 500, 500, // 97-122
    334, 260, 334, 584, // 123-126
];

/// Baris layout satu sel: teks, posisi kiri, lebar, dan rata tengah atau kiri.
struct Span<'a> {
    text: &'a str,
    x: f64,
    w: f64,
    center: bool,
}

fn glyph_width(c: char) -> f64 {
    match c {
        ' '..='~' => f64::from(HELVETICA_WIDTHS[c as usize - 32]),
        '·' => 278.0,
        '™' | '‰' => 1000.0,
        _ => 556.0,
    }
}

/// Lebar teks dalam pt.
fn measure(s: &str, pt: f64, bold: bool) -> f64 {
    let units: f64 = s.chars().map(glyph_width).sum();
    units / 1000.0 * pt * if bold { BOLD_FACTOR } else { 1.0 }
}

/// Pecah teks menjadi baris yang muat di `max_w`. Kata yang lebih panjang dari satu baris dipenggal per karakter.
fn wrap(text: &str, max_w: f64, pt: f64, bold: bool) -> Vec<String> {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in clean.split_whitespace() {
        let candidate = if cur.is_empty() {
            word.to_string()
        } else {
            format!("{cur} {word}")
        };
        if measure(&candidate, pt, bold) <= max_w {
            cur = candidate;
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if measure(word, pt, bold) <= max_w {
            cur = word.to_string();
            continue;
        }
        for ch in word.chars() {
            let mut next = cur.clone();
            next.push(ch);
            if !cur.is_empty() && measure(&next, pt, bold) > max_w {
                lines.push(std::mem::take(&mut cur));
                cur.push(ch);
            } else {
                cur = next;
            }
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Karakter di luar ASCII dan Latin-1 yang punya kode di WinAnsi (rentang 0x80-0x9F).
const WINANSI_HIGH: [(char, u8); 27] = [
    ('€', 0x80),
    ('‚', 0x82),
    ('ƒ', 0x83),
    ('„', 0x84),
    ('…', 0x85),
    ('†', 0x86),
    ('‡', 0x87),
    ('ˆ', 0x88),
    ('‰', 0x89),
    ('Š', 0x8A),
    ('‹', 0x8B),
    ('Œ', 0x8C),
    ('Ž', 0x8E),
    ('‘', 0x91),
    ('’', 0x92),
    ('“', 0x93),
    ('”', 0x94),
    ('•', 0x95),
    ('–', 0x96),
    ('—', 0x97),
    ('˜', 0x98),
    ('™', 0x99),
    ('š', 0x9A),
    ('›', 0x9B),
    ('œ', 0x9C),
    ('ž', 0x9E),
    ('Ÿ', 0x9F),
];

/// Kode byte WinAnsi untuk satu karakter. Karakter yang tidak ada di WinAnsi menjadi `?`.
fn winansi(c: char) -> u8 {
    match c {
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as u8,
        _ => WINANSI_HIGH
            .iter()
            .find(|(k, _)| *k == c)
            .map_or(b'?', |(_, b)| *b),
    }
}

/// Teks sebagai isi string literal PDF `( … )`, dengan escape untuk `\`, `(`, dan `)`.
fn pdf_string(text: &str, out: &mut Vec<u8>) {
    out.push(b'(');
    for c in text.chars() {
        let b = winansi(if c.is_control() { ' ' } else { c });
        if matches!(b, b'(' | b')' | b'\\') {
            out.push(b'\\');
        }
        out.push(b);
    }
    out.push(b')');
}

fn line_h(pt: f64) -> f64 {
    pt * 1.25
}

fn row_height(spans: &[Span], pt: f64, bold: bool) -> f64 {
    let lines = spans
        .iter()
        .map(|s| wrap(s.text, s.w - 2.0 * PAD_X, pt, bold).len())
        .max()
        .unwrap_or(1);
    lines as f64 * line_h(pt) + 2.0 * PAD_Y
}

/// Satu halaman: isi content stream dalam bentuk byte.
#[derive(Default)]
struct Page {
    ops: Vec<u8>,
}

impl Page {
    /// Koordinat dari atas halaman (`top`) diubah ke koordinat PDF (dari bawah).
    fn fill_rect(&mut self, x: f64, top: f64, w: f64, h: f64, gray: f64) {
        let y = PAGE_H - top - h;
        self.ops
            .extend(format!("q {gray} g {x:.2} {y:.2} {w:.2} {h:.2} re f Q\n").into_bytes());
    }

    fn stroke_rect(&mut self, x: f64, top: f64, w: f64, h: f64) {
        let y = PAGE_H - top - h;
        self.ops.extend(
            format!("q {BORDER_GRAY} G 0.5 w {x:.2} {y:.2} {w:.2} {h:.2} re S Q\n").into_bytes(),
        );
    }

    /// Teks dengan baseline di `baseline` (dari atas halaman).
    fn text(&mut self, x: f64, baseline: f64, pt: f64, bold: bool, text: &str) {
        let y = PAGE_H - baseline;
        let font = if bold { "F2" } else { "F1" };
        self.ops.extend(
            format!("q {TEXT_GRAY} g BT /{font} {pt:.2} Tf {x:.2} {y:.2} Td ").into_bytes(),
        );
        pdf_string(text, &mut self.ops);
        self.ops.extend(b" Tj ET Q\n");
    }

    /// Gambar satu baris tabel pada `top`, mengembalikan tingginya.
    fn row(&mut self, top: f64, spans: &[Span], pt: f64, bold: bool, fill: Option<f64>) -> f64 {
        let h = row_height(spans, pt, bold);
        if let Some(gray) = fill {
            let first = spans.first().map_or(MARGIN, |s| s.x);
            let last = spans.last().map_or(first, |s| s.x + s.w);
            self.fill_rect(first, top, last - first, h, gray);
        }
        for s in spans {
            self.stroke_rect(s.x, top, s.w, h);
            let lines = wrap(s.text, s.w - 2.0 * PAD_X, pt, bold);
            for (i, line) in lines.iter().enumerate() {
                let x = if s.center {
                    s.x + (s.w - measure(line, pt, bold)) / 2.0
                } else {
                    s.x + PAD_X
                };
                let baseline = top + PAD_Y + i as f64 * line_h(pt) + pt;
                self.text(x, baseline, pt, bold, line);
            }
        }
        h
    }
}

/// Lebar kolom: lebar alami (teks terpanjang, dibatasi `COL_MAX`) lalu diskalakan agar pas dengan `avail`.
fn column_widths(headings: &[String], rows: &[Vec<String>], avail: f64, pt: f64) -> Vec<f64> {
    let natural: Vec<f64> = headings
        .iter()
        .enumerate()
        .map(|(i, h)| {
            let head = measure(h, pt, true);
            let body = rows
                .iter()
                .filter_map(|r| r.get(i))
                .map(|c| measure(c, pt, false))
                .fold(0.0_f64, f64::max);
            (head.max(body).min(COL_MAX) + 2.0 * PAD_X).max(COL_MIN * pt / BODY_PT)
        })
        .collect();
    let sum: f64 = natural.iter().sum();
    natural.iter().map(|w| w * avail / sum).collect()
}

/// Ukuran font isi menyesuaikan jumlah kolom: tabel gabungan yang lebar memakai font lebih kecil
/// agar tetap satu tabel landscape yang terbaca.
fn body_pt(columns: usize) -> f64 {
    match columns {
        0..=12 => BODY_PT,
        13..=18 => 7.0,
        _ => 6.5,
    }
}

/// Gambar header tabel (baris kelompok bila ada, lalu judul kolom) pada `top`, kembalikan tingginya.
fn draw_header(
    page: &mut Page,
    top: f64,
    table: &ChecklistTable,
    xs: &[f64],
    widths: &[f64],
    pt: f64,
) -> f64 {
    let mut y = top;
    if let Some(groups) = &table.groups {
        let spans: Vec<Span> = groups
            .iter()
            .map(|(label, start, span)| Span {
                text: label,
                x: xs[*start],
                w: widths[*start..*start + *span].iter().sum(),
                center: true,
            })
            .collect();
        y += page.row(y, &spans, pt, true, Some(HEAD_FILL));
    }
    let head_spans = spans(
        &table.headings,
        xs,
        widths,
        true,
        tengah_dari(&table.headings),
    );
    y += page.row(y, &head_spans, pt, true, Some(HEAD_FILL));
    y - top
}

/// Tinggi header tabel tanpa menggambar, untuk perhitungan pindah halaman.
fn header_height(table: &ChecklistTable, xs: &[f64], widths: &[f64], pt: f64) -> f64 {
    let mut h = 0.0;
    if let Some(groups) = &table.groups {
        let spans: Vec<Span> = groups
            .iter()
            .map(|(label, start, span)| Span {
                text: label,
                x: xs[*start],
                w: widths[*start..*start + *span].iter().sum(),
                center: true,
            })
            .collect();
        h += row_height(&spans, pt, true);
    }
    h + row_height(
        &spans(
            &table.headings,
            xs,
            widths,
            true,
            tengah_dari(&table.headings),
        ),
        pt,
        true,
    )
}

/// Gambar catatan di bawah tabel. Bila tidak muat di halaman terakhir
/// (di atas ruang footer disclaimer), catatan pindah ke halaman baru.
fn gambar_catatan(pages: &mut Vec<Page>, y: f64, bottom: f64, avail: f64, note: Option<&str>) {
    let Some(note) = note else { return };
    let lines = wrap(note, avail, META_PT, false);
    let h = 8.0 + lines.len() as f64 * line_h(META_PT);
    let mut y = y;
    if y + h > bottom {
        pages.push(Page::default());
        y = MARGIN;
    } else {
        y += 8.0;
    }
    let page = pages.last_mut().expect("halaman catatan");
    for line in &lines {
        page.text(MARGIN, y + META_PT, META_PT, false, line);
        y += line_h(META_PT);
    }
}

/// Singkatan resmi yang bentuk bakunya memang huruf besar semua; jangan
/// diturunkan menjadi Title Case saat menyamakan kapitalisasi PDF.
const SINGKATAN_BAKU: &[&str] = &[
    "AMS", "BA", "BAST", "BPK", "FHO", "KAK", "KK", "NPHD", "PHO", "PKP", "PPK", "RAB", "SK",
    "SPAM", "SPK", "SPMK", "SPPBJ", "SPSE", "SR", "SSKK", "SSUK", "TA", "UKL", "UPL",
];

/// Kata penghubung yang tetap huruf kecil di tengah judul/header.
const KATA_PENGHUBUNG: &[&str] = &["dan", "di", "ke", "dari", "untuk", "atau", "yang"];

/// Pisahkan tanda baca di tepi kata dari intinya: ("(", "SPK", ")").
fn pisah_tepi(kata: &str) -> (&str, &str, &str) {
    let awal = kata
        .char_indices()
        .find(|(_, c)| c.is_alphanumeric())
        .map_or(kata.len(), |(i, _)| i);
    let akhir = kata
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_alphanumeric())
        .map_or(awal, |(i, c)| i + c.len_utf8());
    (&kata[..awal], &kata[awal..akhir], &kata[akhir..])
}

fn title_kata(inti: &str) -> String {
    let mut chars = inti.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// Satu kata dalam Title Case, dengan singkatan baku dan brand arumanis
/// (selalu huruf kecil) dipertahankan.
fn samakan_kata_judul(kata: &str, pertama: bool) -> String {
    kata.split('-')
        .map(|bagian| {
            let (depan, inti, belakang) = pisah_tepi(bagian);
            if inti.is_empty() || inti.chars().any(|c| c.is_ascii_digit()) {
                return bagian.to_string();
            }
            let atas = inti.to_uppercase();
            let hasil = if SINGKATAN_BAKU.contains(&atas.as_str()) {
                atas
            } else if inti.eq_ignore_ascii_case("arumanis") {
                "arumanis".to_string()
            } else if !pertama && KATA_PENGHUBUNG.contains(&inti.to_lowercase().as_str()) {
                inti.to_lowercase()
            } else {
                title_kata(inti)
            };
            format!("{depan}{hasil}{belakang}")
        })
        .collect::<Vec<_>>()
        .join("-")
}

/// Judul, header grup, dan header kolom (termasuk nama item dari data)
/// ditampilkan Title Case di PDF, tanpa mengubah data existing maupun Excel.
fn title_case(teks: &str) -> String {
    teks.split_whitespace()
        .enumerate()
        .map(|(i, kata)| samakan_kata_judul(kata, i == 0))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Isi sel, meta, dan catatan: hanya kata yang huruf besar semua yang
/// diturunkan menjadi Title Case, selebihnya (nama, tanggal, kalimat biasa)
/// dibiarkan apa adanya. Singkatan baku dan brand arumanis dipertahankan.
fn samakan_kapital_semua(teks: &str) -> String {
    teks.split_whitespace()
        .map(|kata| {
            kata.split('-')
                .map(|bagian| {
                    let (depan, inti, belakang) = pisah_tepi(bagian);
                    let huruf: Vec<char> = inti.chars().filter(|c| c.is_alphabetic()).collect();
                    let kapital_semua = huruf.len() >= 2
                        && huruf.iter().all(|c| c.is_uppercase())
                        && !inti.chars().any(|c| c.is_ascii_digit());
                    if !kapital_semua || SINGKATAN_BAKU.contains(&inti) {
                        return bagian.to_string();
                    }
                    if inti.eq_ignore_ascii_case("arumanis") {
                        return format!("{depan}arumanis{belakang}");
                    }
                    format!("{depan}{}{belakang}", title_kata(inti))
                })
                .collect::<Vec<_>>()
                .join("-")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Tabel dengan kapitalisasi tampilan PDF yang sudah disamakan.
fn tabel_tampilan(table: &ChecklistTable) -> ChecklistTable {
    ChecklistTable {
        headings: table.headings.iter().map(|h| title_case(h)).collect(),
        rows: table
            .rows
            .iter()
            .map(|row| row.iter().map(|c| samakan_kapital_semua(c)).collect())
            .collect(),
        groups: table.groups.as_ref().map(|groups| {
            groups
                .iter()
                .map(|(label, start, span)| (title_case(label), *start, *span))
                .collect()
        }),
    }
}

/// Susun halaman-halaman PDF dari judul, baris meta, tabel, dan catatan
/// opsional di bawah tabel (sebelum footer disclaimer).
fn layout(title: &str, meta: &str, table: &ChecklistTable, note: Option<&str>) -> Vec<Page> {
    layout_seksi(title, meta, &[(None, table)], note)
}

/// Sama dengan `layout`, tetapi isi terbagi menjadi seksi-seksi berjudul
/// (sub kegiatan pada PDF gabungan), masing-masing dengan tabelnya sendiri.
/// Lebar kolom dihitung dari semua seksi supaya sejajar, header berulang di
/// tiap halaman, dan seksi tanpa baris tidak digambar. Judul seksi `None`
/// berarti tabel tanpa judul seksi (jalur tabel tunggal yang lama).
fn layout_seksi(
    title: &str,
    meta: &str,
    seksi: &[(Option<String>, &ChecklistTable)],
    note: Option<&str>,
) -> Vec<Page> {
    // Kapitalisasi tampilan disamakan saat render saja: judul dan header
    // Title Case, isi sel/meta/catatan tanpa kata huruf besar semua.
    let title = title_case(title);
    let meta = samakan_kapital_semua(meta);
    let note = note.map(samakan_kapital_semua);
    let seksi_tampil: Vec<(Option<String>, ChecklistTable)> = seksi
        .iter()
        .map(|(judul, table)| {
            (
                judul
                    .as_ref()
                    .map(|j| samakan_kapital_semua(&format!("Sub Kegiatan: {j}"))),
                tabel_tampilan(table),
            )
        })
        .collect();
    let title = title.as_str();
    let meta = meta.as_str();
    let note = note.as_deref();
    let avail = PAGE_W - 2.0 * MARGIN;
    let pertama = &seksi_tampil.first().expect("minimal satu seksi").1;
    let pt = body_pt(pertama.headings.len());
    // Lebar kolom dari gabungan baris semua seksi, supaya tabel antar-seksi sejajar.
    let semua_baris: Vec<Vec<String>> = seksi_tampil
        .iter()
        .flat_map(|(_, t)| t.rows.iter().cloned())
        .collect();
    let widths = column_widths(&pertama.headings, &semua_baris, avail, pt);
    let mut xs = Vec::with_capacity(widths.len());
    let mut x = MARGIN;
    for w in &widths {
        xs.push(x);
        x += w;
    }
    // Ruang bawah dicadangkan untuk footer disclaimer agar tabel tidak menimpanya.
    let footer_lines = wrap(DISCLAIMER, avail, FOOTER_PT, false);
    let bottom = PAGE_H - MARGIN - footer_lines.len() as f64 * line_h(FOOTER_PT) - 8.0;

    let mut pages = vec![Page::default()];
    let mut y = MARGIN;
    let page = pages.last_mut().expect("halaman pertama");
    page.text(MARGIN, y + TITLE_PT, TITLE_PT, true, title);
    y += TITLE_PT + 6.0;
    for line in wrap(meta, avail, META_PT, false) {
        page.text(MARGIN, y + META_PT, META_PT, false, &line);
        y += META_PT + 2.0;
    }
    y += 6.0;

    let ada_baris = seksi_tampil.iter().any(|(_, t)| !t.rows.is_empty());
    if !ada_baris {
        let table = pertama;
        let head_h = header_height(table, &xs, &widths, pt);
        if y + head_h > bottom {
            pages.push(Page::default());
            y = MARGIN;
        }
        draw_header(
            pages.last_mut().expect("halaman"),
            y,
            table,
            &xs,
            &widths,
            pt,
        );
        y += head_h;
        let span = [Span {
            text: "Tidak ada data",
            x: MARGIN,
            w: avail,
            center: true,
        }];
        let h = row_height(&span, pt, false);
        if y + h > bottom {
            pages.push(Page::default());
            y = MARGIN;
            draw_header(
                pages.last_mut().expect("halaman"),
                y,
                table,
                &xs,
                &widths,
                pt,
            );
            y += head_h;
        }
        pages
            .last_mut()
            .expect("halaman")
            .row(y, &span, pt, false, None);
        y += h;
        gambar_catatan(&mut pages, y, bottom, avail, note);
        return pages;
    }

    for (judul, table) in &seksi_tampil {
        if table.rows.is_empty() {
            continue;
        }
        let head_h = header_height(table, &xs, &widths, pt);
        let judul_lines: Vec<String> = judul
            .as_ref()
            .map(|j| wrap(j, avail, SECTION_PT, true))
            .unwrap_or_default();
        let judul_h = if judul_lines.is_empty() {
            0.0
        } else {
            judul_lines.len() as f64 * line_h(SECTION_PT) + 4.0
        };
        // Judul seksi tidak ditinggal sendirian di bawah halaman: bila judul
        // + header + baris pertama tidak muat, seksi mulai di halaman baru.
        let baris_pertama_h = row_height(
            &spans(
                &table.rows[0],
                &xs,
                &widths,
                false,
                tengah_dari(&table.headings),
            ),
            pt,
            false,
        );
        if y + judul_h + head_h + baris_pertama_h > bottom {
            pages.push(Page::default());
            y = MARGIN;
        }
        for line in &judul_lines {
            pages
                .last_mut()
                .expect("halaman")
                .text(MARGIN, y + SECTION_PT, SECTION_PT, true, line);
            y += line_h(SECTION_PT);
        }
        if !judul_lines.is_empty() {
            y += 4.0;
        }
        draw_header(
            pages.last_mut().expect("halaman"),
            y,
            table,
            &xs,
            &widths,
            pt,
        );
        y += head_h;

        for (i, cells) in table.rows.iter().enumerate() {
            let spans = spans(cells, &xs, &widths, false, tengah_dari(&table.headings));
            let h = row_height(&spans, pt, false);
            if y + h > bottom {
                // Header berulang di tiap halaman, seperti `<thead>` pada Dompdf.
                pages.push(Page::default());
                y = MARGIN;
                draw_header(
                    pages.last_mut().expect("halaman"),
                    y,
                    table,
                    &xs,
                    &widths,
                    pt,
                );
                y += head_h;
            }
            // `tr:nth-child(even)`: baris ke-2, 4, ... pada tbody tiap seksi.
            let fill = (i % 2 == 1).then_some(ZEBRA_FILL);
            pages
                .last_mut()
                .expect("halaman")
                .row(y, &spans, pt, false, fill);
            y += h;
        }
        y += 12.0;
    }
    gambar_catatan(&mut pages, y - 12.0, bottom, avail, note);
    pages
}

/// Kolom isi pertama yang rata tengah. Tabel biasa: item mulai kolom 3
/// (`$i === 0 || $i > 2` pada Blade). Tabel gabungan punya kolom Nama
/// Pengawas dan Nama Pendamping, jadi itemnya mulai kolom 4.
fn tengah_dari(headings: &[String]) -> usize {
    if headings.get(2).is_some_and(|h| h == "Nama Pengawas") {
        4
    } else {
        3
    }
}

/// Sel satu baris. Rata tengah: header selalu; sel isi pada kolom 0 dan
/// kolom item (`tengah_dari`).
fn spans<'a>(
    cells: &'a [String],
    xs: &[f64],
    widths: &[f64],
    header: bool,
    tengah_dari: usize,
) -> Vec<Span<'a>> {
    cells
        .iter()
        .enumerate()
        .map(|(i, text)| Span {
            text,
            x: xs[i],
            w: widths[i],
            center: header || i == 0 || i >= tengah_dari,
        })
        .collect()
}

/// Bungkus halaman menjadi berkas PDF lengkap dengan tabel xref.
fn assemble(pages: &[Page], title: &str) -> Vec<u8> {
    let n = pages.len();
    let kids = (0..n)
        .map(|i| format!("{} 0 R", 6 + 2 * i))
        .collect::<Vec<_>>()
        .join(" ");
    let mut objects: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        format!("<< /Type /Pages /Kids [{kids}] /Count {n} >>").into_bytes(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>"
            .to_vec(),
    ];
    let mut info = b"<< /Title ".to_vec();
    pdf_string(title, &mut info);
    info.extend(b" /Producer (apiamis) >>");
    objects.push(info);
    for (i, page) in pages.iter().enumerate() {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {PAGE_W} {PAGE_H}] \
                 /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {} 0 R >>",
                7 + 2 * i
            )
            .into_bytes(),
        );
        let mut stream = format!("<< /Length {} >>\nstream\n", page.ops.len()).into_bytes();
        stream.extend_from_slice(&page.ops);
        stream.extend_from_slice(b"\nendstream");
        objects.push(stream);
    }

    let mut out = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n", i + 1).into_bytes());
        out.extend_from_slice(body);
        out.extend(b"\nendobj\n");
    }
    let xref_at = out.len();
    let size = objects.len() + 1;
    out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").into_bytes());
    for off in offsets {
        out.extend(format!("{off:010} 00000 n \n").into_bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {size} /Root 1 0 R /Info 5 0 R >>\nstartxref\n{xref_at}\n%%EOF\n"
        )
        .into_bytes(),
    );
    out
}

/// Susun berkas PDF checklist dari tabel yang sudah dibaca.
pub(crate) fn render(title: &str, meta: &str, table: &ChecklistTable) -> Vec<u8> {
    render_dengan_catatan(title, meta, table, None)
}

/// Sama dengan `render`, dengan catatan tercetak di bawah tabel.
pub(crate) fn render_dengan_catatan(
    title: &str,
    meta: &str,
    table: &ChecklistTable,
    note: Option<&str>,
) -> Vec<u8> {
    let pages = layout(title, meta, table, note);
    selesaikan(pages, title)
}

/// PDF gabungan per sub kegiatan: satu seksi berjudul per sub kegiatan,
/// catatan tercetak sesudah seksi terakhir.
pub(crate) fn render_seksi_dengan_catatan(
    title: &str,
    meta: &str,
    seksi: &[(String, ChecklistTable)],
    note: Option<&str>,
) -> Vec<u8> {
    let refs: Vec<(Option<String>, &ChecklistTable)> = seksi
        .iter()
        .map(|(judul, table)| (Some(judul.clone()), table))
        .collect();
    let pages = layout_seksi(title, meta, &refs, note);
    selesaikan(pages, title)
}

/// Pasang footer disclaimer di tiap halaman lalu bungkus menjadi berkas PDF.
fn selesaikan(mut pages: Vec<Page>, title: &str) -> Vec<u8> {
    // Footer disclaimer di tiap halaman, di bawah batas isi yang dicadangkan
    // pada `layout`. Baris meta (tanggal ekspor dan total baris) tetap terpisah
    // di bagian atas halaman pertama.
    let avail = PAGE_W - 2.0 * MARGIN;
    let lines = wrap(DISCLAIMER, avail, FOOTER_PT, false);
    let first_baseline = PAGE_H - MARGIN - (lines.len() - 1) as f64 * line_h(FOOTER_PT);
    for page in &mut pages {
        for (i, line) in lines.iter().enumerate() {
            let x = MARGIN + (avail - measure(line, FOOTER_PT, false)) / 2.0;
            page.text(
                x,
                first_baseline + i as f64 * line_h(FOOTER_PT),
                FOOTER_PT,
                false,
                line,
            );
        }
    }
    assemble(&pages, &title_case(title))
}

/// `GET /api/pekerjaan-checklist/export/pdf`: filter dan gate sama dengan ekspor Excel.
pub async fn export_pdf(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    unduh_pdf(
        &state,
        &headers,
        &query,
        Konteks::Pekerjaan,
        "Checklist Pekerjaan",
        "checklist_pekerjaan",
    )
    .await
}

/// `GET /api/post-pekerjaan-checklist/export/pdf`: sama seperti ekspor pekerjaan, untuk post pekerjaan.
pub async fn export_post_pdf(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    unduh_pdf(
        &state,
        &headers,
        &query,
        Konteks::PostPekerjaan,
        "Post Pekerjaan",
        "post_pekerjaan",
    )
    .await
}

/// `GET /api/pekerjaan-checklist/export/gabungan/pdf`: checklist dan post pekerjaan per sub kegiatan,
/// header kelompok dua baris, filter dan gate sama dengan ekspor checklist. Hanya paket
/// berkontrak yang tidak batal yang tampil, ditutup kolom Keterangan Lengkap; Excel gabungan
/// tetap memuat semua paket dengan ringkasan persen dan pembaruan terakhir.
pub async fn export_gabungan_pdf(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    require_auth(&state, &headers).await?;
    require_full_access(&state, &headers).await?;
    let gabungan = tabel_gabungan(&state.pool, &query).await?;
    let total_baris = gabungan.pdf_total_baris();
    let seksi: Vec<(String, ChecklistTable)> = gabungan
        .pdf_seksi()
        .into_iter()
        .map(|(label, rows)| {
            (
                label,
                ChecklistTable {
                    headings: gabungan.pdf_headings(),
                    rows,
                    groups: Some(gabungan.pdf_groups()),
                },
            )
        })
        .collect();
    // Semua paket tersaring keluar: tetap satu tabel kosong "Tidak ada data".
    let seksi = if seksi.is_empty() {
        vec![(
            String::new(),
            ChecklistTable {
                headings: gabungan.pdf_headings(),
                rows: Vec::new(),
                groups: Some(gabungan.pdf_groups()),
            },
        )]
    } else {
        seksi
    };

    let now = chrono::Utc::now();
    let tahun = query
        .get("tahun")
        .map(|t| t.trim())
        .filter(|t| !t.is_empty() && *t != "0");
    let mut meta = String::new();
    if let Some(t) = tahun {
        meta.push_str(&format!("Tahun anggaran: {t} · "));
    }
    meta.push_str(&format!(
        "Diekspor: {} · Total baris: {} · {}",
        now.format("%d/%m/%Y %H:%M"),
        total_baris,
        KETERANGAN_GABUNGAN_PDF
    ));

    let bytes = render_seksi_dengan_catatan(
        "Checklist Pekerjaan",
        &meta,
        &seksi,
        Some(CATATAN_UJI_KUALITAS_PDF),
    );
    let filename = format!(
        "checklist_pekerjaan_gabungan_{}.pdf",
        now.format("%Y%m%d_%H%M%S")
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

/// Judul, baris meta, dan nama berkas mengikuti `exportPdf` di Laravel.
async fn unduh_pdf(
    state: &AppState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    konteks: Konteks,
    judul: &str,
    prefix: &str,
) -> Result<Response, ApiError> {
    require_auth(state, headers).await?;
    require_full_access(state, headers).await?;
    let table = checklist_table(&state.pool, query, konteks).await?;

    let now = chrono::Utc::now();
    let tahun = query
        .get("tahun")
        .map(|t| t.trim())
        .filter(|t| !t.is_empty() && *t != "0");
    let mut meta = String::new();
    if let Some(t) = tahun {
        meta.push_str(&format!("Tahun anggaran: {t} · "));
    }
    meta.push_str(&format!(
        "Diekspor: {} · Total baris: {}",
        now.format("%d/%m/%Y %H:%M"),
        table.rows.len()
    ));

    let bytes = render(judul, &meta, &table);
    let filename = format!("{prefix}_{}.pdf", now.format("%Y%m%d_%H%M%S"));
    Ok((
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            ),
        ],
        bytes,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ChecklistTable {
        ChecklistTable {
            headings: vec![
                "No".into(),
                "Nama Paket".into(),
                "Kegiatan".into(),
                "Item A".into(),
                "Tanggal".into(),
                "Diubah Oleh".into(),
            ],
            groups: None,
            rows: vec![
                vec![
                    "1".into(),
                    "Rehab (jalan) \\ desa".into(),
                    "Kegiatan X".into(),
                    "Ya (01/02/2026 10:00 · Budi)".into(),
                    "01/02/2026 10:00".into(),
                    "Budi".into(),
                ],
                vec![
                    "2".into(),
                    "Paket kedua".into(),
                    "-".into(),
                    "Tidak".into(),
                    "-".into(),
                    "-".into(),
                ],
            ],
        }
    }

    #[test]
    fn wrap_stays_within_width_and_keeps_all_text() {
        let text = "satu dua tiga empat lima enam tujuh delapan sembilan sepuluh";
        let max = 60.0;
        let lines = wrap(text, max, 8.0, false);
        assert!(lines.len() > 1);
        for l in &lines {
            assert!(
                measure(l, 8.0, false) <= max + 1e-9,
                "baris terlalu lebar: {l}"
            );
        }
        assert_eq!(lines.join(" "), text);
    }

    #[test]
    fn wrap_breaks_overlong_word_without_losing_chars() {
        let word = "abcdefghijklmnopqrstuvwxyz0123456789";
        let lines = wrap(word, 40.0, 8.0, false);
        assert!(lines.len() > 1);
        assert_eq!(lines.concat(), word);
    }

    #[test]
    fn pdf_string_escapes_delimiters() {
        let mut out = Vec::new();
        pdf_string("a(b)\\c·d", &mut out);
        assert_eq!(out, b"(a\\(b\\)\\\\c\xb7d)".to_vec());
    }

    #[test]
    fn xref_offsets_point_at_their_objects() {
        let pdf = render("Checklist Pekerjaan", "Total baris: 2", &sample());
        assert!(pdf.starts_with(b"%PDF-1.4"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        let key = b"startxref\n";
        let at = pdf.windows(key.len()).rposition(|w| w == key).unwrap() + key.len();
        let digits: String = pdf[at..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .map(|&b| b as char)
            .collect();
        let start: usize = digits.parse().unwrap();
        assert!(pdf[start..].starts_with(b"xref\n"));
        let entries: Vec<&[u8]> = pdf[start..]
            .split(|&b| b == b'\n')
            .skip(3)
            .take_while(|l| l.ends_with(b" n "))
            .collect();
        assert!(!entries.is_empty());
        for (i, entry) in entries.iter().enumerate() {
            let off: usize = std::str::from_utf8(&entry[..10]).unwrap().parse().unwrap();
            assert!(
                pdf[off..].starts_with(format!("{} 0 obj", i + 1).as_bytes()),
                "objek {} tidak di offset {off}",
                i + 1
            );
        }
    }

    #[test]
    fn table_text_is_in_content_in_row_order() {
        let pdf = render("Checklist Pekerjaan", "Total baris: 2", &sample());
        let text = String::from_utf8_lossy(&pdf).to_string();
        // Tanpa spasi dan tanpa escape `\`: pemenggalan baris dan escape tidak mengubah isi.
        let compact: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '\\')
            .collect();
        for needle in [
            "Rehab(jalan)desa",
            "KegiatanX",
            "Paketkedua",
            "Ya(01/02/2026",
        ] {
            assert!(compact.contains(needle), "hilang: {needle}");
        }
        let first = compact.find("Rehab").unwrap();
        let second = compact.find("Paketkedua").unwrap();
        assert!(first < second, "urutan baris salah");
    }

    #[test]
    fn footer_disclaimer_ada_di_tiap_halaman() {
        let rows: Vec<Vec<String>> = (1..=120)
            .map(|i| vec![i.to_string(), format!("Paket {i}"), "K".into()])
            .collect();
        let table = ChecklistTable {
            headings: vec!["No".into(), "Nama Paket".into(), "Kegiatan".into()],
            rows,
            groups: None,
        };
        let pdf = render("Checklist Pekerjaan", "Total baris: 120", &table);
        let text = String::from_utf8_lossy(&pdf).to_string();
        // Ambil semua string literal PDF berurutan. Disclaimer terpenggal
        // menjadi beberapa baris footer yang berurutan di akhir tiap halaman,
        // jadi gabungan tanpa spasi harus memuat redaksi utuh per halaman.
        let mut strings = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '(' {
                continue;
            }
            let mut isi = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => {
                        if let Some(escaped) = chars.next() {
                            isi.push(escaped);
                        }
                    }
                    ')' => break,
                    _ => isi.push(c),
                }
            }
            strings.push(isi);
        }
        let compact: String = strings
            .join(" ")
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        let disclaimer_compact: String =
            DISCLAIMER.chars().filter(|c| !c.is_whitespace()).collect();
        let halaman = text.matches("/Type /Page ").count();
        assert!(halaman > 1, "contoh harus lebih dari satu halaman");
        assert_eq!(
            compact.matches(&disclaimer_compact).count(),
            halaman,
            "footer disclaimer harus utuh di tiap halaman"
        );
    }

    #[test]
    fn empty_table_shows_placeholder_row() {
        let table = ChecklistTable {
            headings: vec!["No".into(), "Nama Paket".into(), "Kegiatan".into()],
            rows: vec![],
            groups: None,
        };
        let pdf = render("Checklist Pekerjaan", "Total baris: 0", &table);
        assert!(String::from_utf8_lossy(&pdf).contains("Tidak ada data"));
    }

    #[test]
    fn long_table_repeats_header_on_new_page() {
        let rows: Vec<Vec<String>> = (1..=120)
            .map(|i| vec![i.to_string(), format!("Paket {i}"), "K".into()])
            .collect();
        let table = ChecklistTable {
            headings: vec!["No".into(), "Nama Paket".into(), "Kegiatan".into()],
            rows,
            groups: None,
        };
        let pages = layout("Checklist Pekerjaan", "Total baris: 120", &table, None);
        assert!(pages.len() > 1);
        for page in &pages {
            assert!(String::from_utf8_lossy(&page.ops).contains("(Nama Paket)"));
        }
    }

    #[test]
    fn group_header_and_keterangan_lengkap_are_rendered() {
        let table = ChecklistTable {
            headings: vec![
                "No".into(),
                "Nama Paket".into(),
                "Nama Pengawas".into(),
                "Nama Pendamping".into(),
                "SPK".into(),
                "Serah Terima".into(),
                "Keterangan Lengkap".into(),
            ],
            rows: vec![vec![
                "1".into(),
                "Paket A".into(),
                "Sari Pengawas".into(),
                "-".into(),
                "Ya".into(),
                "Tidak".into(),
                "Tidak".into(),
            ]],
            groups: Some(vec![
                (String::new(), 0, 4),
                ("Checklist Pekerjaan".into(), 4, 1),
                ("Post Pekerjaan".into(), 5, 1),
                (String::new(), 6, 1),
            ]),
        };
        let pdf = render("Checklist Pekerjaan", "Total baris: 1", &table);
        let text = String::from_utf8_lossy(&pdf);
        for needle in [
            "(Checklist Pekerjaan)",
            "(Post Pekerjaan)",
            "(Nama Pengawas)",
            "(Nama Pendamping)",
            "(Sari Pengawas)",
            "(Keterangan Lengkap)",
        ] {
            assert!(text.contains(needle), "hilang: {needle}");
        }
        for absent in ["(Ringkasan)", "(Pembaruan Terakhir)", "(% Total)"] {
            assert!(!text.contains(absent), "seharusnya hilang: {absent}");
        }
    }

    #[test]
    fn kapitalisasi_disamakan_singkatan_dan_brand_dipertahankan() {
        assert_eq!(title_case("UJI KUALITAS AIR"), "Uji Kualitas Air");
        assert_eq!(title_case("SPK DAN RAB"), "SPK dan RAB");
        assert_eq!(
            title_case("CHECKLIST PEKERJAAN ARUMANIS"),
            "Checklist Pekerjaan arumanis"
        );
        assert_eq!(title_case("nama paket"), "Nama Paket");
        assert_eq!(
            samakan_kapital_semua("REHAB JALAN (SPK) oleh BUDI"),
            "Rehab Jalan (SPK) oleh Budi"
        );
        assert_eq!(
            samakan_kapital_semua("Paket Budi periksa RAB arumanis"),
            "Paket Budi periksa RAB arumanis"
        );
    }

    #[test]
    fn header_kapital_semua_tampil_title_case_dan_catatan_tampil() {
        let table = ChecklistTable {
            headings: vec![
                "NO".into(),
                "NAMA PAKET".into(),
                "NAMA PENGAWAS".into(),
                "NAMA PENDAMPING".into(),
                "UJI KUALITAS AIR".into(),
                "KETERANGAN LENGKAP".into(),
            ],
            rows: vec![vec![
                "1".into(),
                "PAKET CONTOH SANITASI".into(),
                "SARI PENGAWAS".into(),
                "-".into(),
                "Tidak perlu".into(),
                "Ya".into(),
            ]],
            groups: Some(vec![
                (String::new(), 0, 4),
                ("POST PEKERJAAN".into(), 4, 1),
                (String::new(), 5, 1),
            ]),
        };
        let pdf = render_dengan_catatan(
            "CHECKLIST PEKERJAAN",
            "Total baris: 1",
            &table,
            Some(crate::pekerjaan_checklist_write::CATATAN_UJI_KUALITAS_PDF),
        );
        let text = String::from_utf8_lossy(&pdf);
        for needle in [
            "(Checklist Pekerjaan)",
            "(Nama Paket)",
            "(Uji Kualitas Air)",
            "(Keterangan Lengkap)",
            "(Post Pekerjaan)",
            "Paket Contoh Sanitasi",
            "uji kualitas air tidak diperlukan",
            "periksa kembali RAB",
        ] {
            assert!(text.contains(needle), "hilang: {needle}");
        }
        for absent in [
            "UJI KUALITAS AIR",
            "NAMA PAKET",
            "PAKET CONTOH",
            "POST PEKERJAAN",
        ] {
            assert!(!text.contains(absent), "kapital semua tersisa: {absent}");
        }
    }

    #[test]
    fn seksi_sub_kegiatan_berjudul_dan_tabel_sendiri() {
        let tabel = |rows: Vec<Vec<String>>| ChecklistTable {
            headings: vec![
                "No".into(),
                "Nama Paket".into(),
                "Nama Pengawas".into(),
                "Nama Pendamping".into(),
                "Keterangan Lengkap".into(),
            ],
            rows,
            groups: Some(vec![(String::new(), 0, 4), (String::new(), 4, 1)]),
        };
        let seksi = vec![
            (
                "PENYEDIAAN AIR MINUM".to_string(),
                tabel(vec![vec![
                    "1".into(),
                    "Paket A".into(),
                    "Sari".into(),
                    "-".into(),
                    "Ya".into(),
                ]]),
            ),
            (
                "Pengembangan Sanitasi".to_string(),
                tabel(vec![vec![
                    "1".into(),
                    "Paket B".into(),
                    "Dedi".into(),
                    "Rina".into(),
                    "Tidak".into(),
                ]]),
            ),
        ];
        let pdf = render_seksi_dengan_catatan(
            "Checklist Pekerjaan",
            "Total baris: 2",
            &seksi,
            Some(crate::pekerjaan_checklist_write::CATATAN_UJI_KUALITAS_PDF),
        );
        let text = String::from_utf8_lossy(&pdf);
        for needle in [
            "(Sub Kegiatan: Penyediaan Air Minum)",
            "(Sub Kegiatan: Pengembangan Sanitasi)",
            "(Paket A)",
            "(Paket B)",
            "(Sari)",
            "(Rina)",
        ] {
            assert!(text.contains(needle), "hilang: {needle}");
        }
        assert!(
            text.find("Sub Kegiatan: Penyediaan").unwrap()
                < text.find("Sub Kegiatan: Pengembangan").unwrap(),
            "urutan seksi salah"
        );
        // Header tabel tampil di tiap seksi.
        assert_eq!(text.matches("(Nama Pengawas)").count(), 2);
    }
}
