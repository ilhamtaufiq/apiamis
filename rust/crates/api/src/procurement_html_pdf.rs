//! Konversi halaman HTML SPSE (rincian Administrasi dan Teknis / Harga)
//! menjadi PDF, murni Rust tanpa renderer browser dan tanpa dependensi baru.
//!
//! Halaman SPSE diurai menjadi blok teks (judul, paragraf, daftar, tabel),
//! lalu disusun sebagai PDF A4 dengan font standar Helvetica (WinAnsi).
//! Script, style, navigasi, dan tombol dibuang; isi tabel dipertahankan
//! sebagai baris/kolom dengan garis, kepala tabel diulang di halaman
//! berikutnya, dan teksnya bisa diekstrak/dicari.
//!
//! Batasan yang disengaja: ini konversi isi, bukan tangkapan layar halaman.
//! Tata letak visual SPSE (warna, logo, posisi persis) tidak ditiru, dan
//! karakter di luar WinAnsi (mis. panah) dialihkan ke padanan ASCII-nya.

use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Model blok hasil urai HTML
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Cell {
    text: String,
    header: bool,
    colspan: usize,
}

#[derive(Debug, Clone)]
enum Block {
    Heading(u8, String),
    Para(String),
    Item(String),
    Table(Vec<Vec<Cell>>),
    Rule,
}

impl Block {
    fn is_empty(&self) -> bool {
        match self {
            Block::Heading(_, t) | Block::Para(t) | Block::Item(t) => t.trim().is_empty(),
            Block::Table(rows) => rows.iter().flatten().all(|c| c.text.trim().is_empty()),
            Block::Rule => true,
        }
    }
}

// ---------------------------------------------------------------------------
// Dekode byte HTML (charset) dan entitas
// ---------------------------------------------------------------------------

/// Byte windows-1252 0x80..=0x9F ke Unicode; sisanya sama dengan Latin-1.
fn cp1252_char(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        _ => b as char,
    }
}

fn charset_hint(body: &[u8], content_type: Option<&str>) -> Option<String> {
    let from_ct = content_type.and_then(|ct| {
        ct.to_lowercase()
            .split(';')
            .find_map(|part| part.trim().strip_prefix("charset=").map(str::to_string))
    });
    if from_ct.is_some() {
        return from_ct;
    }
    let head = String::from_utf8_lossy(&body[..body.len().min(2048)]).to_lowercase();
    let pos = head.find("charset")?;
    let rest = head[pos + "charset".len()..].trim_start_matches([' ', '=']);
    let name: String = rest
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// Dekode isi HTML sesuai charset; UTF-8 tidak valid jatuh ke windows-1252
/// supaya teks Indonesia lama tidak menjadi mojibake.
fn decode_html_bytes(body: &[u8], content_type: Option<&str>) -> String {
    let charset = charset_hint(body, content_type).unwrap_or_default();
    if charset.contains("8859") || charset.contains("1252") || charset.contains("latin") {
        return body.iter().map(|&b| cp1252_char(b)).collect();
    }
    match std::str::from_utf8(body) {
        Ok(s) => s.trim_start_matches('\u{FEFF}').to_string(),
        Err(_) => body.iter().map(|&b| cp1252_char(b)).collect(),
    }
}

/// Entitas HTML umum + numerik. Entitas tak dikenal dibiarkan apa adanya.
fn decode_entities_full(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos..];
        let Some(end) = tail.find(';').filter(|e| *e <= 12) else {
            out.push('&');
            rest = &tail[1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "nbsp" => Some(' '),
            "copy" => Some('©'),
            "reg" => Some('®'),
            "trade" => Some('™'),
            "deg" => Some('°'),
            "middot" => Some('·'),
            "bull" => Some('•'),
            "hellip" => Some('…'),
            "mdash" => Some('—'),
            "ndash" => Some('–'),
            "laquo" => Some('«'),
            "raquo" => Some('»'),
            "times" => Some('×'),
            "divide" => Some('÷'),
            "plusmn" => Some('±'),
            "le" => Some('≤'),
            "ge" => Some('≥'),
            "ne" => Some('≠'),
            "rarr" => Some('→'),
            "larr" => Some('←'),
            "check" => Some('✓'),
            "euro" => Some('€'),
            "pound" => Some('£'),
            "yen" => Some('¥'),
            "sect" => Some('§'),
            "para" => Some('¶'),
            "sup2" => Some('²'),
            "sup3" => Some('³'),
            "frac12" => Some('½'),
            "frac14" => Some('¼'),
            "frac34" => Some('¾'),
            "eacute" => Some('é'),
            "egrave" => Some('è'),
            "agrave" => Some('à'),
            "ccedil" => Some('ç'),
            "ntilde" => Some('ñ'),
            "uuml" => Some('ü'),
            "ouml" => Some('ö'),
            "auml" => Some('ä'),
            e if e.starts_with("#x") || e.starts_with("#X") => u32::from_str_radix(&e[2..], 16)
                .ok()
                .and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match decoded {
            Some(c) => {
                out.push(c);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Rapikan spasi per baris; baris dari `<br>` dipertahankan.
fn normalize_text(s: &str) -> String {
    s.split('\n')
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Pengurai HTML sederhana -> blok
// ---------------------------------------------------------------------------

#[derive(Default)]
struct TableBuilder {
    rows: Vec<Vec<Cell>>,
    cur_row: Option<Vec<Cell>>,
    cur_cell: Option<Cell>,
    cell_buf: String,
}

impl TableBuilder {
    fn finish_cell(&mut self) {
        if let Some(mut cell) = self.cur_cell.take() {
            cell.text = normalize_text(&self.cell_buf);
            self.cell_buf.clear();
            self.cur_row.get_or_insert_with(Vec::new).push(cell);
        }
    }
    fn finish_row(&mut self) {
        self.finish_cell();
        if let Some(row) = self.cur_row.take() {
            if row.iter().any(|c| !c.text.trim().is_empty()) {
                self.rows.push(row);
            }
        }
    }
}

#[derive(Default)]
struct Parser {
    blocks: Vec<Block>,
    para: String,
    heading: Option<(u8, String)>,
    item: Option<String>,
    tables: Vec<TableBuilder>,
    skip_stack: Vec<String>,
    lists: Vec<Option<usize>>,
    title: String,
    in_title: bool,
    select_options: Option<Vec<(String, bool)>>,
    cur_option: Option<(String, bool)>,
}

const SKIP_TAGS: &[&str] = &[
    "script", "style", "nav", "header", "footer", "aside", "button", "svg", "iframe", "noscript",
    "object", "embed", "canvas", "video", "audio", "map",
];
const VOID_TAGS: &[&str] = &[
    "br", "hr", "img", "input", "meta", "link", "col", "area", "base", "wbr", "source",
];

impl Parser {
    fn push_text(&mut self, raw: &str) {
        if self.in_title {
            self.title.push_str(&decode_entities_full(raw));
            return;
        }
        if !self.skip_stack.is_empty() {
            return;
        }
        let text = decode_entities_full(raw);
        if let Some((buf, _)) = &mut self.cur_option {
            buf.push_str(&text);
        } else if let Some(table) = self.tables.last_mut().filter(|t| t.cur_cell.is_some()) {
            table.cell_buf.push_str(&text);
        } else if let Some((_, buf)) = &mut self.heading {
            buf.push_str(&text);
        } else if let Some(buf) = &mut self.item {
            buf.push_str(&text);
        } else {
            self.para.push_str(&text);
        }
    }

    fn push_break(&mut self) {
        if !self.skip_stack.is_empty() {
            return;
        }
        if let Some(table) = self.tables.last_mut().filter(|t| t.cur_cell.is_some()) {
            table.cell_buf.push('\n');
        } else if let Some((_, buf)) = &mut self.heading {
            buf.push(' ');
        } else if let Some(buf) = &mut self.item {
            buf.push('\n');
        } else {
            self.para.push('\n');
        }
    }

    fn flush_para(&mut self) {
        let text = normalize_text(&self.para);
        self.para.clear();
        if !text.is_empty() && self.tables.is_empty() {
            self.blocks.push(Block::Para(text));
        } else if !text.is_empty() {
            // Teks lepas di dalam tabel tapi di luar sel: jadikan paragraf
            // sebelum tabel agar tidak hilang.
            self.blocks.push(Block::Para(text));
        }
    }

    fn flush_heading(&mut self) {
        if let Some((level, buf)) = self.heading.take() {
            let text = normalize_text(&buf);
            if !text.is_empty() {
                self.blocks.push(Block::Heading(level, text));
            }
        }
    }

    fn flush_item(&mut self) {
        if let Some(buf) = self.item.take() {
            let text = normalize_text(&buf);
            if !text.is_empty() {
                self.blocks.push(Block::Item(text));
            }
        }
    }

    fn in_cell(&self) -> bool {
        self.tables.last().is_some_and(|t| t.cur_cell.is_some())
    }
}

fn parse_attrs(s: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        if start == i {
            break;
        }
        let name = s[start..i].to_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = s[vstart..i].to_string();
                i = (i + 1).min(bytes.len());
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                value = s[vstart..i].to_string();
            }
        }
        attrs.insert(name, decode_entities_full(&value));
    }
    attrs
}

/// Elemen yang jelas bukan isi dokumen: navigasi, menu, modal, dsb.
fn is_chrome(attrs: &HashMap<String, String>) -> bool {
    if attrs.contains_key("hidden") {
        return true;
    }
    let style = attrs
        .get("style")
        .map(|s| s.to_lowercase().replace(' ', ""))
        .unwrap_or_default();
    if style.contains("display:none") || style.contains("visibility:hidden") {
        return true;
    }
    if attrs.get("aria-hidden").is_some_and(|v| v == "true") {
        return true;
    }
    let ident = format!(
        "{} {}",
        attrs.get("class").cloned().unwrap_or_default(),
        attrs.get("id").cloned().unwrap_or_default()
    )
    .to_lowercase();
    [
        "navbar",
        "sidebar",
        "breadcrumb",
        "pagination",
        "dropdown-menu",
        "modal",
        "main-menu",
        "site-header",
        "site-footer",
        "topbar",
        "toolbar",
    ]
    .iter()
    .any(|k| ident.contains(k))
}

fn handle_tag(p: &mut Parser, inner: &str) {
    let inner = inner.trim();
    if inner.is_empty() || inner.starts_with('!') || inner.starts_with('?') {
        return;
    }
    let (closing, rest) = match inner.strip_prefix('/') {
        Some(r) => (true, r.trim_start()),
        None => (false, inner),
    };
    let self_closing = rest.ends_with('/');
    let name_end = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(rest.len());
    let name = rest[..name_end].to_lowercase();
    let attrs = if closing {
        HashMap::new()
    } else {
        parse_attrs(&rest[name_end..])
    };

    if name == "title" {
        p.in_title = !closing;
        return;
    }
    if name == "head" {
        if closing {
            p.skip_stack.retain(|t| t != "head");
        } else {
            p.skip_stack.push("head".to_string());
        }
        return;
    }

    // Di dalam wilayah yang dibuang: hanya lacak tag pembuang bersarang.
    if !p.skip_stack.is_empty() {
        if closing {
            if let Some(pos) = p.skip_stack.iter().rposition(|t| t == &name) {
                p.skip_stack.truncate(pos);
            }
        } else if !self_closing
            && !VOID_TAGS.contains(&name.as_str())
            && (SKIP_TAGS.contains(&name.as_str()) || is_chrome(&attrs))
        {
            p.skip_stack.push(name);
        }
        return;
    }

    if !closing
        && !VOID_TAGS.contains(&name.as_str())
        && !self_closing
        && (SKIP_TAGS.contains(&name.as_str()) || is_chrome(&attrs))
    {
        p.skip_stack.push(name);
        return;
    }

    match (name.as_str(), closing) {
        ("br", false) => p.push_break(),
        ("hr", false) => {
            p.flush_para();
            p.blocks.push(Block::Rule);
        }
        ("img", false) => {
            if let Some(alt) = attrs.get("alt").filter(|a| !a.trim().is_empty()) {
                p.push_text(&format!(" [Gambar: {}] ", alt.trim()));
            }
        }
        ("input", false) => {
            let ty = attrs
                .get("type")
                .map(|t| t.to_lowercase())
                .unwrap_or_else(|| "text".to_string());
            match ty.as_str() {
                "hidden" | "submit" | "button" | "reset" | "image" | "file" => {}
                "checkbox" | "radio" => {
                    p.push_text(if attrs.contains_key("checked") {
                        " [x] "
                    } else {
                        " [ ] "
                    });
                }
                _ => {
                    if let Some(v) = attrs.get("value").filter(|v| !v.trim().is_empty()) {
                        p.push_text(&format!(" {} ", v.trim()));
                    }
                }
            }
        }
        ("select", false) => p.select_options = Some(Vec::new()),
        ("select", true) => {
            if let Some(options) = p.select_options.take() {
                let chosen = options
                    .iter()
                    .find(|(_, sel)| *sel)
                    .or_else(|| options.first());
                if let Some((text, _)) = chosen {
                    let text = normalize_text(text);
                    if !text.is_empty() {
                        p.push_text(&format!(" {text} "));
                    }
                }
            }
        }
        ("option", false) => {
            p.cur_option = Some((String::new(), attrs.contains_key("selected")));
        }
        ("option", true) => {
            if let (Some(opt), Some(options)) = (p.cur_option.take(), &mut p.select_options) {
                options.push(opt);
            }
        }
        ("table", false) => {
            p.flush_para();
            p.flush_heading();
            p.flush_item();
            p.tables.push(TableBuilder::default());
        }
        ("table", true) => {
            if let Some(mut table) = p.tables.pop() {
                table.finish_row();
                if p.in_cell() {
                    // Tabel bersarang di dalam sel: ratakan jadi teks sel.
                    let flat = table
                        .rows
                        .iter()
                        .map(|row| {
                            row.iter()
                                .map(|c| c.text.replace('\n', " "))
                                .collect::<Vec<_>>()
                                .join(" | ")
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if let Some(parent) = p.tables.last_mut() {
                        parent.cell_buf.push_str(&flat);
                    }
                } else if !table.rows.is_empty() {
                    p.blocks.push(Block::Table(table.rows));
                }
            }
        }
        ("tr", false) => {
            if let Some(table) = p.tables.last_mut() {
                table.finish_row();
                table.cur_row = Some(Vec::new());
            }
        }
        ("tr", true) => {
            if let Some(table) = p.tables.last_mut() {
                table.finish_row();
            }
        }
        ("td" | "th", false) => {
            if let Some(table) = p.tables.last_mut() {
                table.finish_cell();
                if table.cur_row.is_none() {
                    table.cur_row = Some(Vec::new());
                }
                let colspan = attrs
                    .get("colspan")
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(1)
                    .clamp(1, 12);
                table.cur_cell = Some(Cell {
                    text: String::new(),
                    header: name == "th",
                    colspan,
                });
                table.cell_buf.clear();
            }
        }
        ("td" | "th", true) => {
            if let Some(table) = p.tables.last_mut() {
                table.finish_cell();
            }
        }
        ("caption", false) => {
            p.heading = Some((3, String::new()));
        }
        ("caption", true) => p.flush_heading(),
        ("ul", false) => {
            p.flush_para();
            p.lists.push(None);
        }
        ("ol", false) => {
            p.flush_para();
            p.lists.push(Some(0));
        }
        ("ul" | "ol", true) => {
            p.flush_item();
            p.lists.pop();
        }
        ("li", false) => {
            p.flush_para();
            p.flush_item();
            let prefix = match p.lists.last_mut() {
                Some(Some(n)) => {
                    *n += 1;
                    format!("{n}. ")
                }
                _ => "• ".to_string(),
            };
            p.item = Some(prefix);
        }
        ("li", true) => p.flush_item(),
        (h, false) if h.len() == 2 && h.starts_with('h') && h[1..].parse::<u8>().is_ok() => {
            if p.in_cell() {
                p.push_break();
            } else {
                p.flush_para();
                p.flush_item();
                p.flush_heading();
                p.heading = Some((h[1..].parse().unwrap_or(2), String::new()));
            }
        }
        (h, true) if h.len() == 2 && h.starts_with('h') => {
            if p.in_cell() {
                p.push_break();
            } else {
                p.flush_heading();
            }
        }
        (
            "p" | "div" | "section" | "article" | "main" | "blockquote" | "pre" | "address"
            | "fieldset" | "legend" | "figure" | "figcaption" | "details" | "summary",
            _,
        ) => {
            if p.in_cell() || p.item.is_some() || p.heading.is_some() {
                p.push_break();
            } else {
                p.flush_para();
            }
        }
        _ => {}
    }
}

fn parse_html(html: &str) -> (String, Vec<Block>) {
    let mut p = Parser::default();
    let mut rest = html;
    while !rest.is_empty() {
        match rest.find('<') {
            None => {
                p.push_text(rest);
                break;
            }
            Some(pos) => {
                if pos > 0 {
                    p.push_text(&rest[..pos]);
                }
                let tail = &rest[pos..];
                if let Some(comment) = tail.strip_prefix("<!--") {
                    match comment.find("-->") {
                        Some(end) => rest = &comment[end + 3..],
                        None => break,
                    }
                    continue;
                }
                // Cari '>' penutup tag, abaikan yang di dalam tanda kutip.
                let mut quote: Option<char> = None;
                let mut end = None;
                for (i, c) in tail.char_indices().skip(1) {
                    match quote {
                        Some(q) if c == q => quote = None,
                        Some(_) => {}
                        None if c == '"' || c == '\'' => quote = Some(c),
                        None if c == '>' => {
                            end = Some(i);
                            break;
                        }
                        None => {}
                    }
                }
                match end {
                    Some(i) => {
                        handle_tag(&mut p, &tail[1..i]);
                        rest = &tail[i + 1..];
                    }
                    None => break,
                }
            }
        }
    }
    p.flush_para();
    p.flush_heading();
    p.flush_item();
    while let Some(mut table) = p.tables.pop() {
        table.finish_row();
        if !table.rows.is_empty() {
            p.blocks.push(Block::Table(table.rows));
        }
    }
    p.blocks
        .retain(|b| !b.is_empty() || matches!(b, Block::Rule));
    (normalize_text(&p.title), p.blocks)
}

// ---------------------------------------------------------------------------
// Tata letak A4
// ---------------------------------------------------------------------------

const MARGIN: f64 = 36.0;
const FOOTER_H: f64 = 18.0;

#[derive(Debug, Clone)]
enum Draw {
    Text {
        x: f64,
        y_top: f64,
        size: f64,
        bold: bool,
        gray: f64,
        text: String,
    },
    Line {
        x1: f64,
        x2: f64,
        y_top: f64,
        width: f64,
        gray: f64,
    },
    VLine {
        x: f64,
        y1_top: f64,
        y2_top: f64,
        gray: f64,
    },
    Rect {
        x: f64,
        y_top: f64,
        w: f64,
        h: f64,
        gray: f64,
    },
}

/// Lebar glyph Helvetica (satuan 1/1000 em) untuk ASCII tercetak.
fn glyph_width(c: char) -> f64 {
    const ASCII: [f64; 95] = [
        278.0, 278.0, 355.0, 556.0, 556.0, 889.0, 667.0, 222.0, 333.0, 333.0, 389.0, 584.0, 278.0,
        333.0, 278.0, 278.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0, 556.0,
        278.0, 278.0, 584.0, 584.0, 584.0, 556.0, 1015.0, 667.0, 667.0, 722.0, 722.0, 667.0, 611.0,
        778.0, 722.0, 278.0, 500.0, 667.0, 556.0, 833.0, 722.0, 778.0, 667.0, 778.0, 722.0, 667.0,
        611.0, 722.0, 667.0, 944.0, 667.0, 667.0, 611.0, 278.0, 278.0, 278.0, 469.0, 556.0, 222.0,
        556.0, 556.0, 500.0, 556.0, 556.0, 278.0, 556.0, 556.0, 222.0, 222.0, 500.0, 222.0, 833.0,
        556.0, 556.0, 556.0, 556.0, 333.0, 500.0, 278.0, 556.0, 500.0, 722.0, 500.0, 500.0, 500.0,
        334.0, 260.0, 334.0, 584.0,
    ];
    match c {
        ' '..='~' => ASCII[c as usize - 32],
        '•' => 350.0,
        '–' => 556.0,
        '—' => 1000.0,
        '‘' | '’' => 222.0,
        '“' | '”' => 333.0,
        '…' => 1000.0,
        _ => 556.0,
    }
}

fn text_width(s: &str, size: f64) -> f64 {
    s.chars().map(glyph_width).sum::<f64>() / 1000.0 * size
}

/// Bungkus teks ke lebar maksimum; baris `<br>` dipertahankan, kata
/// yang lebih panjang dari kolom dipecah per karakter.
fn wrap_text(s: &str, max_width: f64, size: f64) -> Vec<String> {
    let mut lines = Vec::new();
    for segment in s.split('\n') {
        let mut line = String::new();
        for word in segment.split_whitespace() {
            let candidate = if line.is_empty() {
                word.to_string()
            } else {
                format!("{line} {word}")
            };
            if text_width(&candidate, size) <= max_width {
                line = candidate;
                continue;
            }
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            if text_width(word, size) <= max_width {
                line = word.to_string();
            } else {
                let mut chunk = String::new();
                for c in word.chars() {
                    if !chunk.is_empty() && text_width(&format!("{chunk}{c}"), size) > max_width {
                        lines.push(std::mem::take(&mut chunk));
                    }
                    chunk.push(c);
                }
                line = chunk;
            }
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

struct Layout {
    pages: Vec<Vec<Draw>>,
    page_w: f64,
    page_h: f64,
    y: f64,
}

impl Layout {
    fn new(landscape: bool) -> Self {
        let (page_w, page_h) = if landscape {
            (841.89, 595.28)
        } else {
            (595.28, 841.89)
        };
        Self {
            pages: vec![Vec::new()],
            page_w,
            page_h,
            y: MARGIN,
        }
    }

    fn avail_w(&self) -> f64 {
        self.page_w - 2.0 * MARGIN
    }

    fn bottom(&self) -> f64 {
        self.page_h - MARGIN - FOOTER_H
    }

    fn new_page(&mut self) {
        self.pages.push(Vec::new());
        self.y = MARGIN;
    }

    fn ensure(&mut self, height: f64) {
        if self.y + height > self.bottom() && self.y > MARGIN {
            self.new_page();
        }
    }

    fn text_block(&mut self, text: &str, size: f64, bold: bool, indent: f64, space_after: f64) {
        let leading = size * 1.35;
        for line in wrap_text(text, self.avail_w() - indent, size) {
            self.ensure(leading);
            self.pages.last_mut().unwrap().push(Draw::Text {
                x: MARGIN + indent,
                y_top: self.y + size,
                size,
                bold,
                gray: 0.0,
                text: line,
            });
            self.y += leading;
        }
        self.y += space_after;
    }
}

fn is_numeric_cell(text: &str) -> bool {
    let t = text.trim().trim_start_matches("Rp").trim();
    !t.is_empty()
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars()
            .all(|c| c.is_ascii_digit() || ".,-%() ".contains(c))
}

fn column_widths(rows: &[Vec<Cell>], cols: usize, avail: f64) -> Vec<f64> {
    let mut weights = vec![6.0f64; cols];
    for row in rows {
        let mut col = 0;
        for cell in row {
            let span = cell.colspan.min(cols.saturating_sub(col).max(1));
            let longest = cell
                .text
                .split('\n')
                .map(|l| l.chars().count())
                .max()
                .unwrap_or(0) as f64;
            let per_col = (longest / span as f64).min(48.0);
            for w in weights.iter_mut().skip(col).take(span) {
                *w = w.max(6.0 + per_col.sqrt() * 4.0);
            }
            col += span;
            if col >= cols {
                break;
            }
        }
    }
    let min_w = if cols >= 8 { 26.0 } else { 34.0 };
    let mut widths: Vec<f64> = {
        let total: f64 = weights.iter().sum();
        weights.iter().map(|w| avail * w / total).collect()
    };
    // Tegakkan lebar minimum, ambil kekurangannya dari kolom terlebar.
    for _ in 0..cols {
        let deficit: f64 = widths.iter().map(|w| (min_w - w).max(0.0)).sum();
        if deficit <= 0.01 {
            break;
        }
        let widest = widths
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .map(|(i, _)| i)
            .unwrap_or(0);
        if widths[widest] - deficit < min_w {
            break;
        }
        widths[widest] -= deficit;
        for w in widths.iter_mut() {
            if *w < min_w {
                *w = min_w;
            }
        }
    }
    widths
}

/// Jumlah baris teks terbungkus tertinggi dalam satu baris tabel.
fn row_line_count(row: &[Cell], widths: &[f64], cols: usize, pad: f64, size: f64) -> usize {
    let mut col = 0;
    let mut max_lines = 1;
    for cell in row {
        let span = cell.colspan.min(cols.saturating_sub(col).max(1));
        let w: f64 = widths.iter().skip(col).take(span).sum();
        max_lines = max_lines.max(wrap_text(&cell.text, (w - 2.0 * pad).max(10.0), size).len());
        col += span;
        if col >= cols {
            break;
        }
    }
    max_lines
}

fn layout_table(l: &mut Layout, rows: &[Vec<Cell>]) {
    let cols = rows
        .iter()
        .map(|r| r.iter().map(|c| c.colspan).sum::<usize>())
        .max()
        .unwrap_or(1)
        .max(1);
    let avail = l.avail_w();
    let widths = column_widths(rows, cols, avail);
    let size = if cols >= 8 {
        7.0
    } else if cols >= 6 {
        7.5
    } else {
        8.5
    };
    let leading = size * 1.3;
    let pad = 3.0;
    let header_row = rows.first().filter(|r| r.iter().any(|c| c.header));

    let render_row = |l: &mut Layout, row: &[Cell], is_header: bool| {
        // Bungkus tiap sel; baris yang lebih tinggi dari satu halaman
        // dipecah menjadi beberapa potong baris.
        let mut cell_lines: Vec<Vec<String>> = Vec::new();
        let mut cell_spans: Vec<(usize, usize, bool)> = Vec::new(); // (col, span, header)
        let mut col = 0;
        for cell in row {
            let span = cell.colspan.min(cols.saturating_sub(col).max(1));
            let w: f64 = widths.iter().skip(col).take(span).sum();
            cell_lines.push(wrap_text(&cell.text, (w - 2.0 * pad).max(10.0), size));
            cell_spans.push((col, span, cell.header));
            col += span;
            if col >= cols {
                break;
            }
        }
        let total_lines = cell_lines.iter().map(|v| v.len()).max().unwrap_or(1);
        let mut offset = 0;
        while offset < total_lines {
            let max_fit = (((l.bottom() - l.y - 2.0 * pad) / leading).floor() as usize).max(1);
            let take = (total_lines - offset).min(max_fit);
            let row_h = take as f64 * leading + 2.0 * pad;
            if l.y + row_h > l.bottom() && l.y > MARGIN {
                l.new_page();
                continue;
            }
            let y0 = l.y;
            if is_header {
                l.pages.last_mut().unwrap().push(Draw::Rect {
                    x: MARGIN,
                    y_top: y0,
                    w: avail,
                    h: row_h,
                    gray: 0.92,
                });
            }
            for (idx, lines) in cell_lines.iter().enumerate() {
                let (col, span, header) = cell_spans[idx];
                let x: f64 = MARGIN + widths.iter().take(col).sum::<f64>();
                let w: f64 = widths.iter().skip(col).take(span).sum();
                let numeric = is_numeric_cell(&row[idx].text);
                for (i, line) in lines.iter().skip(offset).take(take).enumerate() {
                    let tx = if numeric {
                        x + w - pad - text_width(line, size)
                    } else {
                        x + pad
                    };
                    l.pages.last_mut().unwrap().push(Draw::Text {
                        x: tx,
                        y_top: y0 + pad + size + i as f64 * leading,
                        size,
                        bold: header,
                        gray: 0.0,
                        text: line.clone(),
                    });
                }
            }
            // Garis kisi.
            let page = l.pages.last_mut().unwrap();
            page.push(Draw::Line {
                x1: MARGIN,
                x2: MARGIN + avail,
                y_top: y0,
                width: 0.4,
                gray: 0.6,
            });
            page.push(Draw::Line {
                x1: MARGIN,
                x2: MARGIN + avail,
                y_top: y0 + row_h,
                width: 0.4,
                gray: 0.6,
            });
            let mut x = MARGIN;
            page.push(Draw::VLine {
                x,
                y1_top: y0,
                y2_top: y0 + row_h,
                gray: 0.6,
            });
            for w in &widths {
                x += w;
                page.push(Draw::VLine {
                    x,
                    y1_top: y0,
                    y2_top: y0 + row_h,
                    gray: 0.6,
                });
            }
            l.y += row_h;
            offset += take;
            if offset < total_lines {
                l.new_page();
            }
        }
    };

    for (i, row) in rows.iter().enumerate() {
        let is_header = i == 0 && header_row.is_some();
        // Baris yang tidak muat utuh pindah ke halaman berikut (kepala
        // tabel diulang), bukan terpotong di kaki halaman. Baris yang
        // lebih tinggi dari satu halaman tetap dipecah oleh render_row.
        let est_h = row_line_count(row, &widths, cols, pad, size) as f64 * leading + 2.0 * pad;
        let header_h = header_row
            .map(|h| row_line_count(h, &widths, cols, pad, size) as f64 * leading + 2.0 * pad)
            .unwrap_or(0.0);
        if !is_header
            && l.y + est_h > l.bottom()
            && est_h + header_h <= l.bottom() - MARGIN
            && l.y > MARGIN
        {
            l.new_page();
            if let Some(header) = header_row {
                render_row(l, header, true);
            }
        }
        render_row(l, row, is_header);
    }
    l.y += 8.0;
}

fn layout_document(title: &str, blocks: &[Block]) -> Layout {
    let landscape = blocks.iter().any(|b| match b {
        Block::Table(rows) => {
            rows.iter()
                .map(|r| r.iter().map(|c| c.colspan).sum::<usize>())
                .max()
                .unwrap_or(0)
                >= 6
        }
        _ => false,
    });
    let mut l = Layout::new(landscape);
    l.text_block(title, 15.0, true, 0.0, 2.0);
    let subtitle = "Dokumen SPSE — hasil konversi halaman HTML";
    l.pages.last_mut().unwrap().push(Draw::Text {
        x: MARGIN,
        y_top: l.y + 8.5,
        size: 8.5,
        bold: false,
        gray: 0.4,
        text: subtitle.to_string(),
    });
    l.y += 8.5 * 1.35 + 4.0;
    let avail = l.avail_w();
    l.pages.last_mut().unwrap().push(Draw::Line {
        x1: MARGIN,
        x2: MARGIN + avail,
        y_top: l.y,
        width: 0.8,
        gray: 0.3,
    });
    l.y += 10.0;

    for block in blocks {
        match block {
            Block::Heading(level, text) => {
                let size = match level {
                    1 => 13.0,
                    2 => 11.5,
                    _ => 10.5,
                };
                l.ensure(size * 1.35 + 6.0);
                l.y += 4.0;
                l.text_block(text, size, true, 0.0, 4.0);
            }
            Block::Para(text) => l.text_block(text, 9.5, false, 0.0, 6.0),
            Block::Item(text) => l.text_block(text, 9.5, false, 14.0, 3.0),
            Block::Table(rows) => layout_table(&mut l, rows),
            Block::Rule => {
                l.ensure(10.0);
                let avail = l.avail_w();
                l.pages.last_mut().unwrap().push(Draw::Line {
                    x1: MARGIN,
                    x2: MARGIN + avail,
                    y_top: l.y + 4.0,
                    width: 0.4,
                    gray: 0.7,
                });
                l.y += 10.0;
            }
        }
    }
    l
}

// ---------------------------------------------------------------------------
// Penulis PDF (font standar Helvetica, WinAnsiEncoding)
// ---------------------------------------------------------------------------

/// Petakan satu karakter ke byte WinAnsi. Karakter di luar WinAnsi
/// dialihkan ke padanan ASCII yang maknanya sama, bukan dibuang diam-diam.
fn winansi_bytes(c: char, out: &mut Vec<u8>) {
    match c {
        '\u{20}'..='\u{7E}' => out.push(c as u8),
        '\u{A0}'..='\u{FF}' => out.push(c as u8),
        '€' => out.push(0x80),
        '‚' => out.push(0x82),
        'ƒ' => out.push(0x83),
        '„' => out.push(0x84),
        '…' => out.push(0x85),
        '†' => out.push(0x86),
        '‡' => out.push(0x87),
        'ˆ' => out.push(0x88),
        '‰' => out.push(0x89),
        'Š' => out.push(0x8A),
        '‹' => out.push(0x8B),
        'Œ' => out.push(0x8C),
        'Ž' => out.push(0x8E),
        '‘' => out.push(0x91),
        '’' => out.push(0x92),
        '“' => out.push(0x93),
        '”' => out.push(0x94),
        '•' => out.push(0x95),
        '–' => out.push(0x96),
        '—' => out.push(0x97),
        '˜' => out.push(0x98),
        '™' => out.push(0x99),
        'š' => out.push(0x9A),
        '›' => out.push(0x9B),
        'œ' => out.push(0x9C),
        'ž' => out.push(0x9E),
        'Ÿ' => out.push(0x9F),
        '→' => out.extend_from_slice(b"->"),
        '←' => out.extend_from_slice(b"<-"),
        '≤' => out.extend_from_slice(b"<="),
        '≥' => out.extend_from_slice(b">="),
        '≠' => out.extend_from_slice(b"!="),
        '✓' | '✔' => out.extend_from_slice(b"[x]"),
        '✗' | '✘' => out.extend_from_slice(b"[ ]"),
        '\u{300}'..='\u{36F}' => {} // tanda gabung: huruf dasarnya sudah ditulis
        _ => out.push(b'?'),
    }
}

/// String literal PDF: byte WinAnsi, karakter khusus di-escape,
/// non-ASCII ditulis oktal agar berkas tetap ASCII bersih.
fn pdf_string(s: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for c in s.chars() {
        winansi_bytes(c, &mut bytes);
    }
    let mut out = vec![b'('];
    for b in bytes {
        match b {
            b'(' | b')' | b'\\' => {
                out.push(b'\\');
                out.push(b);
            }
            0x20..=0x7E => out.push(b),
            _ => out.extend_from_slice(format!("\\{b:03o}").as_bytes()),
        }
    }
    out.push(b')');
    out
}

fn fmt_num(v: f64) -> String {
    format!("{v:.2}")
}

fn write_pdf(title: &str, layout: &Layout) -> Vec<u8> {
    let page_count = layout.pages.len();
    // Objek: 1 katalog, 2 pages, 3 font, 4 font bold,
    // lalu pasangan halaman+isi, terakhir info.
    let page_obj = |i: usize| 5 + i * 2;
    let info_obj = 5 + page_count * 2;
    let mut objects: Vec<Vec<u8>> = Vec::new();

    objects.push(b"<< /Type /Catalog /Pages 2 0 R >>".to_vec());
    let kids = (0..page_count)
        .map(|i| format!("{} 0 R", page_obj(i)))
        .collect::<Vec<_>>()
        .join(" ");
    objects.push(format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").into_bytes());
    objects.push(
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_vec(),
    );
    objects.push(
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>"
            .to_vec(),
    );

    for (i, draws) in layout.pages.iter().enumerate() {
        objects.push(
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] \
                 /Resources << /Font << /F1 3 0 R /F2 4 0 R >> >> /Contents {} 0 R >>",
                fmt_num(layout.page_w),
                fmt_num(layout.page_h),
                page_obj(i) + 1
            )
            .into_bytes(),
        );
        let mut content: Vec<u8> = Vec::new();
        for draw in draws {
            match draw {
                Draw::Text {
                    x,
                    y_top,
                    size,
                    bold,
                    gray,
                    text,
                } => {
                    content.extend_from_slice(
                        format!(
                            "BT /{} {} Tf {} g {} {} Td ",
                            if *bold { "F2" } else { "F1" },
                            fmt_num(*size),
                            fmt_num(*gray),
                            fmt_num(*x),
                            fmt_num(layout.page_h - y_top)
                        )
                        .as_bytes(),
                    );
                    content.extend_from_slice(&pdf_string(text));
                    content.extend_from_slice(b" Tj ET\n");
                }
                Draw::Line {
                    x1,
                    x2,
                    y_top,
                    width,
                    gray,
                } => {
                    content.extend_from_slice(
                        format!(
                            "{} G {} w {} {} m {} {} l S\n",
                            fmt_num(*gray),
                            fmt_num(*width),
                            fmt_num(*x1),
                            fmt_num(layout.page_h - y_top),
                            fmt_num(*x2),
                            fmt_num(layout.page_h - y_top)
                        )
                        .as_bytes(),
                    );
                }
                Draw::VLine {
                    x,
                    y1_top,
                    y2_top,
                    gray,
                } => {
                    content.extend_from_slice(
                        format!(
                            "{} G 0.4 w {} {} m {} {} l S\n",
                            fmt_num(*gray),
                            fmt_num(*x),
                            fmt_num(layout.page_h - y1_top),
                            fmt_num(*x),
                            fmt_num(layout.page_h - y2_top)
                        )
                        .as_bytes(),
                    );
                }
                Draw::Rect {
                    x,
                    y_top,
                    w,
                    h,
                    gray,
                } => {
                    content.extend_from_slice(
                        format!(
                            "{} g {} {} {} {} re f\n",
                            fmt_num(*gray),
                            fmt_num(*x),
                            fmt_num(layout.page_h - y_top - h),
                            fmt_num(*w),
                            fmt_num(*h)
                        )
                        .as_bytes(),
                    );
                }
            }
        }
        // Kaki halaman: judul singkat + nomor halaman.
        let footer = format!("Halaman {} dari {}", i + 1, page_count);
        let footer_x = layout.page_w - MARGIN - text_width(&footer, 8.0);
        content.extend_from_slice(
            format!(
                "BT /F1 8 Tf 0.4 g {} {} Td ",
                fmt_num(footer_x),
                fmt_num(MARGIN - 6.0)
            )
            .as_bytes(),
        );
        content.extend_from_slice(&pdf_string(&footer));
        content.extend_from_slice(b" Tj ET\n");
        content.extend_from_slice(
            format!(
                "BT /F1 8 Tf 0.4 g {} {} Td ",
                fmt_num(MARGIN),
                fmt_num(MARGIN - 6.0)
            )
            .as_bytes(),
        );
        content.extend_from_slice(&pdf_string(title));
        content.extend_from_slice(b" Tj ET\n");

        let mut stream = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        stream.extend_from_slice(&content);
        stream.extend_from_slice(b"endstream");
        objects.push(stream);
    }

    let mut info = b"<< /Title ".to_vec();
    info.extend_from_slice(&pdf_string(title));
    info.extend_from_slice(b" /Producer (arumanis) >>");
    objects.push(info);

    let mut pdf = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = Vec::new();
    for (i, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        pdf.extend_from_slice(object);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref_pos = pdf.len();
    pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R /Info {} 0 R >>\nstartxref\n{}\n%%EOF\n",
            objects.len() + 1,
            info_obj,
            xref_pos
        )
        .as_bytes(),
    );
    pdf
}

/// Konversi isi halaman HTML SPSE menjadi PDF. Judul memakai `title`
/// (label dokumen); bila kosong memakai `<title>` halaman.
/// Galat bila halaman tidak berisi teks/tabel yang bisa dikonversi,
/// supaya pemanggil tidak diam-diam menyimpan berkas `.html`.
pub(crate) fn convert_html_to_pdf(
    body: &[u8],
    content_type: Option<&str>,
    title: &str,
) -> Result<Vec<u8>, String> {
    let html = decode_html_bytes(body, content_type);
    let (html_title, blocks) = parse_html(&html);
    if blocks.iter().all(|b| b.is_empty()) {
        return Err(
            "Halaman HTML SPSE tidak berisi teks atau tabel yang bisa dikonversi ke PDF."
                .to_string(),
        );
    }
    let title = {
        let t = title.trim();
        if !t.is_empty() {
            t.to_string()
        } else if !html_title.is_empty() {
            html_title
        } else {
            "Dokumen SPSE".to_string()
        }
    };
    let layout = layout_document(&title, &blocks);
    Ok(write_pdf(&title, &layout))
}

#[cfg(test)]
mod tests {
    use super::convert_html_to_pdf;

    fn pdf_text(pdf: &[u8]) -> String {
        String::from_utf8_lossy(pdf).into_owned()
    }

    #[test]
    fn tabel_admin_teknis_jadi_pdf_dengan_isi() {
        let html = r#"<!DOCTYPE html><html><head><title>Rincian</title>
        <style>.x{color:red}</style><script>alert(1)</script></head><body>
        <nav class="navbar"><a href="/">Menu Rahasia Navigasi</a></nav>
        <h2>Administrasi dan Teknis</h2>
        <table><thead><tr><th>No</th><th>Persyaratan</th><th>Keterangan</th></tr></thead>
        <tbody>
        <tr><td>1</td><td>Surat penawaran &amp; bermaterai</td><td>Ada</td></tr>
        <tr><td>2</td><td>Daftar peralatan utama</td><td>Ada</td></tr>
        </tbody></table>
        <button type="button">Kirim Tombol</button>
        </body></html>"#;
        let pdf = convert_html_to_pdf(
            html.as_bytes(),
            Some("text/html"),
            "Administrasi dan Teknis",
        )
        .expect("konversi");
        assert!(pdf.starts_with(b"%PDF"));
        let text = pdf_text(&pdf);
        assert!(text.contains("Administrasi dan Teknis"));
        assert!(text.contains("Surat penawaran & bermaterai"));
        assert!(text.contains("Daftar peralatan utama"));
        assert!(!text.contains("Menu Rahasia Navigasi"));
        assert!(!text.contains("Kirim Tombol"));
        assert!(!text.contains("alert"));
    }

    #[test]
    fn tabel_harga_lebar_landscape_dan_angka() {
        let mut rows = String::new();
        for i in 1..=40 {
            rows.push_str(&format!(
                "<tr><td>{i}</td><td>Pekerjaan contoh nomor {i} untuk pengujian</td>\
                 <td>10</td><td>m3</td><td>Rp 150.000,00</td><td>Rp 1.500.000,00</td>\
                 <td>PPN 11%</td></tr>"
            ));
        }
        let html = format!(
            "<html><body><h2>Rincian Harga</h2><table><tr><th>No</th><th>Uraian</th>\
             <th>Volume</th><th>Satuan</th><th>Harga Satuan</th><th>Jumlah</th>\
             <th>Keterangan</th></tr>{rows}</table></body></html>"
        );
        let pdf = convert_html_to_pdf(html.as_bytes(), Some("text/html; charset=utf-8"), "Harga")
            .expect("konversi");
        assert!(pdf.starts_with(b"%PDF"));
        let text = pdf_text(&pdf);
        // A4 landscape untuk tabel 7 kolom.
        assert!(text.contains("/MediaBox [0 0 841.89 595.28]"));
        assert!(text.contains("Harga Satuan"));
        assert!(text.contains("Rp 1.500.000,00"));
        assert!(text.contains("Pekerjaan contoh nomor 40"));
        // Kepala tabel diulang dan kaki halaman ada di halaman lanjutan.
        assert!(text.matches("Harga Satuan").count() >= 2);
        assert!(text.contains("Halaman 2 dari"));
    }

    #[test]
    fn entitas_dan_karakter_indonesia() {
        let html = "<html><body><p>Biaya &amp; ongkos&nbsp;kirim &lt; Rp&nbsp;5.000 \
                    — caf&eacute; “contoh” • selesai &hellip;</p></body></html>";
        let pdf =
            convert_html_to_pdf(html.as_bytes(), Some("text/html"), "Harga").expect("konversi");
        let text = pdf_text(&pdf);
        assert!(text.contains("Biaya & ongkos kirim < Rp 5.000"));
        // é, —, “, ”, •, … tertulis sebagai byte WinAnsi oktal, bukan mojibake.
        assert!(text.contains("caf\\351"));
        assert!(text.contains("\\227")); // em dash
        assert!(text.contains("\\223")); // tanda kutip buka
        assert!(!text.contains("cafÃ"));
    }

    #[test]
    fn charset_latin1_tidak_mojibake() {
        // "café" dalam ISO-8859-1: é = 0xE9.
        let mut body = b"<html><head><meta charset=\"iso-8859-1\"></head><body><p>caf".to_vec();
        body.push(0xE9);
        body.extend_from_slice(b" contoh</p></body></html>");
        let pdf = convert_html_to_pdf(&body, Some("text/html"), "Harga").expect("konversi");
        let text = pdf_text(&pdf);
        assert!(text.contains("caf\\351 contoh"));
    }

    #[test]
    fn html_kosong_gagal() {
        let html = "<html><head><script>var x=1;</script></head><body>\
                    <nav>Menu</nav></body></html>";
        let err = convert_html_to_pdf(html.as_bytes(), Some("text/html"), "Harga")
            .expect_err("harus gagal");
        assert!(err.contains("tidak berisi"));
    }
}
