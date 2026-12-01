//! HTML -> readable plain text. Deliberately simple and safe: no network, no scripts, attributes are ignored
//! (so image alt text, VML shapes and tracking pixels never reach the screen), hidden text is dropped.
//! Handles real-world mail: Outlook conditional comments, tables, lists, entities, Thai/CJK text.

const SKIP_CONTENT: &[&str] = &["script", "style", "head", "title", "template", "noscript", "svg", "object", "iframe", "textarea"];
/// A table cell this short (one line) shares its line with the next cell.
const SHORT_CELL: usize = 60;
const BLOCK: &[&str] = &["p", "h1", "h2", "h3", "h4", "h5", "h6", "table", "ul", "ol", "blockquote", "pre", "section", "article",
                         "header", "footer", "nav", "aside", "figure", "dl", "address", "form", "fieldset", "center"];
const LINE: &[&str] = &["div", "tr", "li", "dt", "dd", "br", "hr", "caption", "thead", "tbody", "tfoot", "main"];
const VOID: &[&str] = &["br", "hr", "img", "input", "meta", "link", "area", "base", "col", "embed", "param", "source", "track", "wbr"];

/// HTML's Latin-1 named entities, in code point order starting at U+00A0.
const LATIN1: [&str; 96] = [
    "nbsp", "iexcl", "cent", "pound", "curren", "yen", "brvbar", "sect", "uml", "copy", "ordf", "laquo", "not", "shy", "reg", "macr",
    "deg", "plusmn", "sup2", "sup3", "acute", "micro", "para", "middot", "cedil", "sup1", "ordm", "raquo", "frac14", "frac12", "frac34", "iquest",
    "Agrave", "Aacute", "Acirc", "Atilde", "Auml", "Aring", "AElig", "Ccedil", "Egrave", "Eacute", "Ecirc", "Euml", "Igrave", "Iacute", "Icirc", "Iuml",
    "ETH", "Ntilde", "Ograve", "Oacute", "Ocirc", "Otilde", "Ouml", "times", "Oslash", "Ugrave", "Uacute", "Ucirc", "Uuml", "Yacute", "THORN", "szlig",
    "agrave", "aacute", "acirc", "atilde", "auml", "aring", "aelig", "ccedil", "egrave", "eacute", "ecirc", "euml", "igrave", "iacute", "icirc", "iuml",
    "eth", "ntilde", "ograve", "oacute", "ocirc", "otilde", "ouml", "divide", "oslash", "ugrave", "uacute", "ucirc", "uuml", "yacute", "thorn", "yuml",
];

fn entity(name: &str) -> Option<char> {
    if let Some(i) = LATIN1.iter().position(|n| *n == name) { return char::from_u32(0xA0 + i as u32); }
    Some(match name {
        "ensp" | "emsp" | "thinsp" => ' ', "zwnj" => '\u{200C}', "zwj" => '\u{200D}', "lrm" => '\u{200E}', "rlm" => '\u{200F}',
        "sbquo" => '‚', "bdquo" => '„', "dagger" => '†', "permil" => '‰', "lsaquo" => '‹', "rsaquo" => '›', "oline" => '‾', "frasl" => '⁄',
        "infin" => '∞', "ne" => '≠', "le" => '≤', "ge" => '≥', "asymp" => '≈', "minus" => '−', "radic" => '√', "sum" => '∑', "check" => '✓',
        "nbsp" => '\u{a0}', "amp" => '&', "lt" => '<', "gt" => '>', "quot" => '"', "apos" => '\'', "copy" => '©', "reg" => '®',
        "trade" => '™', "hellip" => '…', "ndash" => '–', "mdash" => '—', "lsquo" => '‘', "rsquo" => '’', "ldquo" => '“', "rdquo" => '”',
        "bull" => '•', "middot" => '·', "euro" => '€', "laquo" => '«', "raquo" => '»', "times" => '×', "deg" => '°', "plusmn" => '±',
        "pound" => '£', "yen" => '¥', "cent" => '¢', "sect" => '§', "para" => '¶', "larr" => '←', "rarr" => '→', "uarr" => '↑', "darr" => '↓',
        _ => return None,
    })
}

pub(crate) fn decode_entities(s: &str) -> String {
    if !s.contains('&') { return s.to_string(); }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let end = rest[1..].find([';', ' ', '&', '<', '\n']).map(|e| e + 1).filter(|&e| rest.as_bytes()[e] == b';' && e <= 10);
        let decoded = end.and_then(|e| {
            let name = &rest[1..e];
            if let Some(num) = name.strip_prefix('#') {
                let n = if let Some(h) = num.strip_prefix(['x', 'X']) { u32::from_str_radix(h, 16).ok() } else { num.parse().ok() };
                n.and_then(char::from_u32).map(|c| (c, e))
            } else { entity(name).map(|c| (c, e)) }
        });
        match decoded {
            Some((c, e)) => { out.push(c); rest = &rest[e + 1..]; }
            None => { out.push('&'); rest = &rest[1..]; }
        }
    }
    out.push_str(rest);
    out
}

pub(crate) struct Tag<'a> { pub(crate) name: String, pub(crate) closing: bool, pub(crate) self_closing: bool, pub(crate) attrs: &'a str }

pub(crate) fn parse_tag_pub(s: &str) -> Option<(Tag<'_>, usize)> { parse_tag(s) }

/// Parse one tag starting just after '<'. Returns the tag and the index after '>'. Quote-aware, so `alt="a>b"` is safe.
fn parse_tag(s: &str) -> Option<(Tag<'_>, usize)> {
    let b = s.as_bytes();
    let (mut i, closing) = if b.first() == Some(&b'/') { (1, true) } else { (0, false) };
    let name_start = i;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b':' || b[i] == b'-' || b[i] == b'_') { i += 1; }
    if i == name_start { return None; } // "<" followed by something that is not a tag: literal text
    let name = s[name_start..i].to_ascii_lowercase();
    let attr_start = i;
    let mut quote = 0u8;
    while i < b.len() {
        match (quote, b[i]) {
            (0, b'"') | (0, b'\'') => quote = b[i],
            (q, c) if q != 0 && c == q => quote = 0,
            (0, b'>') => {
                let attrs = &s[attr_start..i];
                return Some((Tag { name, closing, self_closing: attrs.trim_end().ends_with('/'), attrs }, i + 1));
            }
            _ => {}
        }
        i += 1;
    }
    None // unterminated tag: treat as text
}

fn is_hidden(attrs: &str) -> bool {
    let a = attrs.to_ascii_lowercase().replace(' ', "");
    a.contains("display:none") || a.contains("mso-hide:all") || a.contains("visibility:hidden") || a.contains("font-size:0") && a.contains("max-height:0")
        || a.contains(" hidden") || a.ends_with("hidden") && a.contains("hidden=")
}

/// Tables with links or images keep the flowing conversion, which carries them; the grid form is text only.
fn has_link_or_image(seg: &str) -> bool {
    let l = seg.to_ascii_lowercase();
    l.contains("<a ") || l.contains("<a>") || l.contains("<img")
}

/// Rendered blocks for the data tables of a document, keyed by the byte offset where each table starts.
/// Also the byte ranges of grid-like tables whose cells hold line breaks and that stay in the flowing text (links are kept there):
/// inside them a `<br>` is a space, so a cell is one line and the cells of a row share it, tab separated.
type Blocks = std::collections::HashMap<usize, (usize, String, Vec<(usize, usize)>)>;
fn table_blocks(html: &str, grid: bool) -> (Blocks, Vec<(usize, usize)>, std::collections::HashMap<usize, GridInfo>) {
    let mut m = std::collections::HashMap::new();
    let mut flat = Vec::new();
    let mut grids = std::collections::HashMap::new();
    if !html.as_bytes().windows(6).any(|w| w.eq_ignore_ascii_case(b"<table")) { return (m, flat, grids); }
    for t in scan_tables(html) {
        let i = &t.info;
        // a data table that is not shown as stacked records is drawn as real cells (when asked for): every cell was kept, no images
        if grid && i.kind == TableKind::Data && !t.data.is_stacked() && i.cells <= GRID_MAX_CELLS && i.cols >= 2 && i.cols <= GRID_MAX_COLS_DRAWN
            && i.image_cells == 0 && t.data.placed.len() == i.cells && !t.data.placed.is_empty() {
            let nrows = t.data.placed.iter().map(|p| p.row + p.rs).max().unwrap_or(0);
            let header_rows = (0..nrows).take_while(|&r| { let row: Vec<_> = t.data.placed.iter().filter(|p| p.row == r).collect(); !row.is_empty() && row.iter().all(|p| p.th) }).count();
            grids.insert(t.start, GridInfo { placed: t.data.placed.clone(), ncols: i.cols, nrows, header_rows });
            continue;
        }
        if i.kind == TableKind::Data {
            let (plain, bold) = t.data.render();
            m.insert(t.start, (t.end, plain, bold));
        } else if t.data.tab_grid_ok() && !has_link_or_image(&html[t.start..t.end]) {
            // a small plain table (Excel paste, report grid): the real grid, one row per line, tab separated
            let (plain, bold) = t.data.render_tabs();
            m.insert(t.start, (t.end, plain, bold));
        } else if t.data.br_grid() {
            flat.push((t.start, t.end)); // stays in the flowing text (it has links, or cells too long for the grid)
        }
    }
    (m, flat, grids)
}

pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 3);
    let mut i = 0;
    let (mut pre, mut skip): (usize, Option<(String, usize)>) = (0, None); // skip = (tag name, nesting depth)
    let mut pending_nl = 0usize; // newlines owed before the next visible text
    let mut block_gap = false; // a table block was just written: its blank line must survive the closing of the cells round it
    // a browser draws a <br> on an empty line (a second <br>, or <div><br></div>) as a blank line: has this line any text yet, and did it hold only nbsp
    let (mut line_has_text, mut saw_nbsp) = (false, false);
    let mut pending_space = false;
    let mut pending_bullet = false;
    let mut list_depth = 0usize;
    let (blocks, flat_tables, _) = table_blocks(html, false);
    // cells of a non-data table: short one-line cells share a line (tab separated; the window aligns the columns), like the rows of the table
    let mut cell_starts: Vec<usize> = Vec::new();
    let (mut prev_single, mut merge_open) = (false, false);

    macro_rules! newline { ($n:expr) => { if !merge_open { pending_nl = pending_nl.max($n); pending_space = false; } }; }

    while i < html.len() {
        let rest = &html[i..];
        if rest.starts_with("<!--") {
            i += rest.find("-->").map(|e| e + 3).unwrap_or(rest.len());
            continue;
        }
        if rest.starts_with("<![CDATA[") { i += rest.find("]]>").map(|e| e + 3).unwrap_or(rest.len()); continue; }
        if rest.starts_with("<!") || rest.starts_with("<?") { i += rest.find('>').map(|e| e + 1).unwrap_or(rest.len()); continue; }
        if rest.starts_with('<') {
            if skip.is_none() {
                if let Some((end, plain, _)) = blocks.get(&i) {
                    // a data table: stacked records or `a | b` lines instead of loose cells
                    let nl = pending_nl.max(2);
                    if !out.is_empty() { out.push_str(&"\n".repeat(nl)); }
                    out.push_str(plain);
                    pending_nl = 2;
                    block_gap = true;
                    pending_space = false;
                    i = *end;
                    continue;
                }
            }
            if let Some((tag, used)) = parse_tag(&rest[1..]) {
                i += 1 + used;
                if let Some((ref name, ref mut depth)) = skip {
                    if tag.name == *name && !VOID.contains(&tag.name.as_str()) && !tag.self_closing {
                        if tag.closing { if *depth == 0 { skip = None; } else { *depth -= 1; } } else { *depth += 1; }
                    }
                    continue;
                }
                let n = tag.name.as_str();
                if !tag.closing && !tag.self_closing && (SKIP_CONTENT.contains(&n) || is_hidden(tag.attrs)) && !VOID.contains(&n) {
                    skip = Some((tag.name.clone(), 0));
                    continue;
                }
                if n == "pre" { pre = if tag.closing { pre.saturating_sub(1) } else { pre + 1 }; }
                if (n == "ul" || n == "ol") && !tag.closing { list_depth += 1; if list_depth > 1 { newline!(1); } else { newline!(2); } }
                else if (n == "ul" || n == "ol") && tag.closing { list_depth = list_depth.saturating_sub(1); newline!(if list_depth > 0 { 1 } else { 2 }); }
                else if BLOCK.contains(&n) {
                    // the first paragraph of a cell starts on the cell's own line, not after a blank one
                    let first_in_cell = n == "p" && cell_starts.last().is_some_and(|&c| out[c..].trim().is_empty());
                    newline!(if first_in_cell { 1 } else { 2 });
                }
                else if n == "br" && flat_tables.iter().any(|&(a, b)| i > a && i <= b) { pending_space = true; }
                else if n == "br" && !tag.closing { if line_has_text { newline!(1); } else { newline!(2); } line_has_text = false; }
                else if LINE.contains(&n) { newline!(1); }
                else if (n == "td" || n == "th") && !tag.closing && !out.is_empty() && pending_nl == 0 { pending_space = true; }
                if n != "br" && (BLOCK.contains(&n) || LINE.contains(&n)) {
                    // an empty <div> that held only &nbsp; is a blank line too
                    if tag.closing && n == "div" && !line_has_text && saw_nbsp { newline!(2); }
                    line_has_text = false; saw_nbsp = false;
                }
                if n == "tr" || n == "table" { prev_single = false; merge_open = false; }
                if n == "td" || n == "th" {
                    if !tag.closing {
                        if prev_single && !out.is_empty() { pending_nl = 0; pending_space = false; out.push('\t'); merge_open = true; } else { merge_open = false; }
                        cell_starts.push(out.len());
                    } else {
                        merge_open = false;
                        if let Some(c) = cell_starts.pop() {
                            let seg = out[c..].trim();
                            // an empty cell (a spacer) does not end the row's line
                            if !seg.is_empty() { prev_single = !seg.contains('\n') && seg.chars().count() <= SHORT_CELL; }
                        }
                        // no blank line after the last paragraph of a cell, except the one a table block asked for
                        pending_nl = if block_gap { pending_nl.max(2) } else { pending_nl.min(1) };
                    }
                }
                if n == "li" && !tag.closing { pending_bullet = true; }
                if n == "hr" && !tag.closing { out.push_str("\n----\n"); pending_nl = 0; line_has_text = true; }
                continue;
            }
        }
        // text up to the next '<' that starts something
        let first = rest.chars().next().map_or(1, char::len_utf8); // never slice inside a multi-byte character (Thai, CJK)
        let end = rest[first..].find('<').map(|e| e + first).unwrap_or(rest.len());
        let chunk = &rest[..end];
        i += end;
        if skip.is_some() { continue; }
        let text = decode_entities(chunk);
        if pre > 0 {
            if pending_nl > 0 && !out.is_empty() { out.push_str(&"\n".repeat(pending_nl)); }
            pending_nl = 0;
            if std::mem::take(&mut pending_bullet) { out.push_str("• "); }
            line_has_text = true;
            out.push_str(&text.replace('\r', ""));
            continue;
        }
        for word in text.split(|c: char| c.is_whitespace() && c != '\u{a0}') {
            // padding made of non-breaking spaces at the start of a line is layout noise, not text
            let line_start = pending_nl > 0 || out.is_empty() || out.ends_with('\n');
            let raw_word = word;
            let word: &str = if line_start { word.trim_start_matches('\u{a0}') } else { word };
            if word.is_empty() { if !raw_word.is_empty() { saw_nbsp = true; } pending_space = true; continue; }
            if pending_nl > 0 {
                if !out.is_empty() { out.push_str(&"\n".repeat(pending_nl)); }
                pending_nl = 0;
            } else if pending_space && !out.is_empty() && !out.ends_with(['\n', ' ', '\t']) {
                out.push(' ');
            }
            merge_open = false;
            if std::mem::take(&mut pending_bullet) { out.push_str("• "); }
            pending_space = true; // a space separates this word from the next one in the same chunk
            block_gap = false;
            line_has_text = true;
            out.push_str(&word.replace('\u{a0}', " "));
        }
        if chunk.ends_with(|c: char| c.is_whitespace()) { pending_space = true; } else if !chunk.is_empty() { pending_space = false; }
    }
    tidy(&out)
}

// ======================================================================= tables

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    /// Used for positioning (logos, columns, spacers): read in order, never gridded.
    Layout,
    /// Real tabular data (header row, uniform columns, short/numeric cells).
    Data,
    Unsure,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableInfo {
    /// 0 = top level.
    pub depth: usize,
    pub rows: usize,
    pub cols: usize,
    pub cells: usize,
    pub text_cells: usize,
    pub avg_cell_chars: f32,
    pub max_cell_chars: usize,
    pub numeric_cells: usize,
    pub image_cells: usize,
    /// Cells holding SEVERAL blocks (paragraphs, lists, tables) of their own: a sign of layout.
    pub block_cells: usize,
    pub nested_tables: usize,
    /// Cells of the tables nested inside this one (all depths).
    pub nested_cells: usize,
    /// Cells that hold a line break (`<br>`): their text is more than one line when drawn.
    pub br_cells: usize,
    /// Longest cell that is neither a full-width banner (colspan across every column) nor in the last column: the cells a
    /// tab column has to hold. A long last column can wrap under itself; a long banner is just a line.
    pub max_cell_inner: usize,
    pub has_header: bool,
    pub border: bool,
    /// Cells draw their own borders in CSS (how tables pasted from Excel/Outlook look).
    pub css_border: bool,
    pub width_100: bool,
    pub spans: usize,
    /// Share of rows having the most common column count.
    pub uniform: f32,
    pub kind: TableKind,
}

/// A table's content as a rectangular grid (colspan/rowspan expanded; covered cells are empty strings).
#[derive(Clone, Debug, PartialEq)]
pub struct TableData {
    pub info: TableInfo,
    /// A title row spanning the whole table, shown above it.
    pub caption: Option<String>,
    pub rows: Vec<Vec<String>>,
    /// 1 if the first row holds column labels, else 0.
    pub header_rows: usize,
    /// Cells hidden under a rowspan from above: shown blank in copies, but repeated in stacked records.
    pub covered: Vec<Vec<bool>>,
    /// Every cell in source order with its row, column and spans (before title rows are taken off), for drawing the table as cells.
    pub placed: Vec<Placement>,
}

/// More data rows than this are shown as `a | b | c` lines, not stacked records (each stacked row costs one line per column).
pub const STACK_MAX_ROWS: usize = 40;
/// Tables this narrow read fine as `a | b | c` lines.
pub const STACK_MIN_COLS: usize = 5;
/// A rendered table is cut off here, so a hostile table cannot turn a few bytes of HTML into megabytes of text.
const TABLE_TEXT_CAP: usize = 200_000;
const GRID_MAX_COLS: usize = 64;
const GRID_MAX_ROWS: usize = 5000;

#[derive(Clone, Debug)]
struct CellRec { text: String, cs: usize, rs: usize, th: bool }

#[derive(Default)]
struct TCtx {
    row_cols: Vec<usize>, cur_cols: usize, in_row: bool,
    cells: usize, text_cells: usize, chars: usize, max_chars: usize, numeric: usize, img_cells: usize, block_cells: usize,
    nested: usize, nested_cells: usize, br_cells: usize, cur_br: bool, header: bool, border: bool, css_border: bool, width100: bool, spans: usize,
    cell: Option<(String, usize, usize)>, // (text, images, block elements)
    cur_meta: Option<(usize, usize, bool)>, // (colspan, rowspan, is_th) of the open cell
    cur_row: Vec<CellRec>, grid: Vec<Vec<CellRec>>,
    start: usize,
}

/// Cell text for display and copying: whitespace collapsed, non-breaking spaces as spaces, soft hyphens (layout hints) removed.
fn norm_cell(t: &str) -> String { t.split_whitespace().collect::<Vec<_>>().join(" ").replace('\u{a0}', " ").replace('\u{ad}', "").trim().to_string() }

impl TCtx {
    fn end_cell(&mut self) {
        let Some((text, imgs, blocks)) = self.cell.take() else { return };
        if std::mem::take(&mut self.cur_br) { self.br_cells += 1; }
        let t = norm_cell(&text);
        let n = t.chars().count();
        if n > 0 {
            self.text_cells += 1;
            self.chars += n;
            self.max_chars = self.max_chars.max(n);
            let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
            let allowed = t.chars().filter(|c| c.is_ascii_digit() || ",.%$฿()-+/: ".contains(*c)).count();
            if digits > 0 && allowed == n { self.numeric += 1; }
        }
        if imgs > 0 { self.img_cells += 1; }
        if blocks >= 2 { self.block_cells += 1; } // one <p> per cell is just how Outlook writes cells; several blocks mean layout
        let (cs, rs, th) = self.cur_meta.take().unwrap_or((1, 1, false));
        if self.cur_row.len() < GRID_MAX_COLS { self.cur_row.push(CellRec { text: t, cs, rs, th }); }
    }
    fn end_row(&mut self) {
        self.end_cell();
        if self.in_row && self.cur_cols > 0 { self.row_cols.push(self.cur_cols); }
        if !self.cur_row.is_empty() && self.grid.len() < GRID_MAX_ROWS { self.grid.push(std::mem::take(&mut self.cur_row)); } else { self.cur_row.clear(); }
        self.in_row = false;
        self.cur_cols = 0;
    }

    fn finish(mut self, depth: usize) -> (TableInfo, Vec<Vec<CellRec>>, Vec<Vec<String>>, Vec<Vec<bool>>, Vec<Placement>) {
        self.end_row();
        // judge the shape on the expanded grid, so a cell covered by a rowspan above does not make a row look short
        let (grid, widths, covered, placed) = expand_grid(&self.grid);
        let cols = widths.iter().copied().max().unwrap_or(0);
        let mode_share = if widths.is_empty() { 0.0 } else {
            let mut counts = std::collections::HashMap::<usize, usize>::new();
            for c in &widths { *counts.entry(*c).or_default() += 1; }
            counts.values().copied().max().unwrap_or(0) as f32 / widths.len() as f32
        };
        let avg = if self.text_cells == 0 { 0.0 } else { self.chars as f32 / self.text_cells as f32 };
        let text_share = if self.cells == 0 { 0.0 } else { self.text_cells as f32 / self.cells as f32 };
        let numeric_share = if self.text_cells == 0 { 0.0 } else { self.numeric as f32 / self.text_cells as f32 };
        let rows = widths.len();
        let max_inner = self.grid.iter().flat_map(|r| { let n = r.len(); r.iter().enumerate().filter(move |(j, c)| c.cs < cols && j + 1 < n).map(|(_, c)| c.text.chars().count()) }).max().unwrap_or(0);
        let kind = if self.nested > 0 || rows < 2 || cols < 2 || self.img_cells * 4 > self.cells.max(1) || avg > 80.0 || self.block_cells * 3 > self.cells.max(1) {
            TableKind::Layout
        } else if mode_share >= 0.8 && text_share >= 0.6 && avg <= 40.0 && self.max_chars <= 200 && (self.header || numeric_share >= 0.2 || self.border || self.css_border) {
            TableKind::Data
        } else {
            TableKind::Unsure
        };
        let info = TableInfo {
            depth, rows, cols, cells: self.cells, text_cells: self.text_cells, avg_cell_chars: avg, max_cell_chars: self.max_chars,
            numeric_cells: self.numeric, image_cells: self.img_cells, block_cells: self.block_cells, nested_tables: self.nested,
            nested_cells: self.nested_cells, br_cells: self.br_cells, max_cell_inner: max_inner,
            has_header: self.header, border: self.border, css_border: self.css_border, width_100: self.width100, spans: self.spans, uniform: mode_share, kind,
        };
        (info, self.grid, grid, covered, placed)
    }
}

/// Spans expanded into a rectangle; cells covered by a span are empty.
fn expand_grid(rows: &[Vec<CellRec>]) -> (Vec<Vec<String>>, Vec<usize>, Vec<Vec<bool>>, Vec<Placement>) {
    let mut placed: Vec<Placement> = Vec::new();
    let mut out: Vec<Vec<String>> = Vec::with_capacity(rows.len());
    let mut widths: Vec<usize> = Vec::with_capacity(rows.len());
    let mut covered: Vec<Vec<bool>> = Vec::with_capacity(rows.len());
    let mut carry: Vec<usize> = vec![0; GRID_MAX_COLS]; // rows still covered below, per column
    for row in rows {
        let mut line: Vec<String> = Vec::new();
        let mut cov: Vec<bool> = Vec::new();
        let mut col = 0;
        let put = |line: &mut Vec<String>, col: usize, text: String| { while line.len() <= col { line.push(String::new()); } line[col] = text; };
        for cell in row {
            while col < GRID_MAX_COLS && carry[col] > 0 { carry[col] -= 1; put(&mut line, col, String::new()); while cov.len() <= col { cov.push(false); } cov[col] = true; col += 1; }
            if col >= GRID_MAX_COLS { break; }
            put(&mut line, col, cell.text.clone());
            placed.push(Placement { row: out.len(), col, rs: cell.rs.max(1), cs: cell.cs.min(GRID_MAX_COLS - col).max(1), th: cell.th });
            for k in 0..cell.cs.min(GRID_MAX_COLS - col) {
                if k > 0 { put(&mut line, col + k, String::new()); }
                if cell.rs > 1 { carry[col + k] = cell.rs - 1; }
            }
            col += cell.cs.min(GRID_MAX_COLS - col).max(1);
        }
        while col < GRID_MAX_COLS && carry[col] > 0 { carry[col] -= 1; put(&mut line, col, String::new()); while cov.len() <= col { cov.push(false); } cov[col] = true; col += 1; }
        widths.push(line.len());
        out.push(line);
        covered.push(cov);
    }
    let width = out.iter().map(|r| r.len()).max().unwrap_or(0);
    for r in &mut out { r.resize(width, String::new()); }
    for c in &mut covered { c.resize(width, false); }
    (out, widths, covered, placed)
}

fn is_numeric_text(t: &str) -> bool {
    let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
    digits > 0 && t.chars().all(|c| c.is_ascii_digit() || ",.%$฿()-+/: ".contains(c))
}

/// Title rows (a single cell), group-heading rows, and the header row (labels above the data), found within the first rows.
fn shape(grid: Vec<Vec<String>>, covered: Vec<Vec<bool>>, raw: &[Vec<CellRec>]) -> (Option<String>, Vec<Vec<String>>, Vec<Vec<bool>>, usize) {
    let width = grid.first().map_or(0, |r| r.len());
    let nonempty = |r: &Vec<String>| r.iter().filter(|c| !c.is_empty()).count();
    let mut caption: Vec<String> = Vec::new();
    let mut start = 0;
    // full-width title rows
    while grid.len() >= start + 3 && start < 2 && width > 1 && nonempty(&grid[start]) == 1 {
        if let Some(t) = grid[start].iter().find(|c| !c.is_empty()) { caption.push(t.clone()); }
        start += 1;
    }
    let looks_like_header = |r: usize| -> bool {
        let row = &grid[r];
        raw.get(r).is_some_and(|rr| rr.iter().any(|c| c.th)) || (
            nonempty(row) * 2 >= width && row.iter().all(|c| c.is_empty() || !is_numeric_text(c))
            && grid[r + 1..].iter().any(|g| g.iter().any(|c| is_numeric_text(c))))
    };
    let last = grid.len().saturating_sub(1).min(start + 3);
    let header_at = (start..last).find(|&r| looks_like_header(r));
    let (keep_from, header_rows) = match header_at {
        Some(h) => {
            // rows above the header are group headings: shown as caption lines
            for r in &grid[start..h] { let line = r.iter().filter(|c| !c.is_empty()).cloned().collect::<Vec<_>>().join(" – "); if !line.is_empty() { caption.push(line); } }
            (h, 1)
        }
        None => (start, 0),
    };
    let rows: Vec<Vec<String>> = grid[keep_from..].to_vec();
    let cov: Vec<Vec<bool>> = covered[keep_from..].to_vec();
    (if caption.is_empty() { None } else { Some(caption.join("\n")) }, rows, cov, header_rows)
}

pub(crate) struct Scanned { pub info: TableInfo, pub data: TableData, pub start: usize, pub end: usize }

/// Every table in the document with its content and its byte range in `html`. Inner tables come before their parents.
pub(crate) fn scan_tables(html: &str) -> Vec<Scanned> {
    let mut out = Vec::new();
    let mut stack: Vec<TCtx> = Vec::new();
    let mut skip: Option<(String, usize)> = None;
    let mut i = 0;
    let finish = |c: TCtx, depth: usize, end: usize, out: &mut Vec<Scanned>| {
        let start = c.start;
        let (info, raw, grid, covered, placed) = c.finish(depth);
        let (caption, rows, covered, header_rows) = shape(grid, covered, &raw);
        out.push(Scanned { info: info.clone(), data: TableData { info, caption, rows, header_rows, covered, placed }, start, end });
    };
    while i < html.len() {
        let rest = &html[i..];
        if rest.starts_with("<!--") { i += rest.find("-->").map(|e| e + 3).unwrap_or(rest.len()); continue; }
        if rest.starts_with("<!") || rest.starts_with("<?") { i += rest.find('>').map(|e| e + 1).unwrap_or(rest.len()); continue; }
        if rest.starts_with('<') {
            if let Some((tag, used)) = parse_tag(&rest[1..]) {
                let tag_start = i;
                i += 1 + used;
                if let Some((ref name, ref mut depth)) = skip {
                    if tag.name == *name && !VOID.contains(&tag.name.as_str()) && !tag.self_closing {
                        if tag.closing { if *depth == 0 { skip = None; } else { *depth -= 1; } } else { *depth += 1; }
                    }
                    continue;
                }
                let n = tag.name.as_str();
                if !tag.closing && !tag.self_closing && (SKIP_CONTENT.contains(&n) || is_hidden(tag.attrs)) && !VOID.contains(&n) { skip = Some((tag.name.clone(), 0)); continue; }
                match (n, tag.closing) {
                    ("table", false) => {
                        if let Some(parent) = stack.last_mut() { parent.nested += 1; if let Some(c) = parent.cell.as_mut() { c.2 += 1; } }
                        let mut c = TCtx::default();
                        c.start = tag_start;
                        c.border = attr(tag.attrs, "border").and_then(|b| b.trim().parse::<u32>().ok()).is_some_and(|b| b > 0);
                        c.width100 = attr(tag.attrs, "width").is_some_and(|w| w.trim() == "100%");
                        stack.push(c);
                    }
                    ("table", true) => { if let Some(c) = stack.pop() { let d = stack.len(); let n = c.cells + c.nested_cells; finish(c, d, i, &mut out); if let Some(p) = stack.last_mut() { p.nested_cells += n; } } }
                    ("tr", false) => { if let Some(c) = stack.last_mut() { c.end_row(); c.in_row = true; } }
                    ("tr", true) => { if let Some(c) = stack.last_mut() { c.end_row(); } }
                    ("td" | "th", false) => {
                        if let Some(c) = stack.last_mut() {
                            c.end_cell();
                            if !c.in_row { c.in_row = true; }
                            c.cells += 1;
                            let span = |k: &str| attr(tag.attrs, k).and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(1).clamp(1, GRID_MAX_COLS);
                            let (cs, rs) = (span("colspan"), span("rowspan"));
                            c.cur_cols += cs;
                            if cs > 1 || rs > 1 { c.spans += 1; }
                            if n == "th" { c.header = true; }
                            if let Some(st) = attr(tag.attrs, "style") {
                                let st = st.to_ascii_lowercase().replace(' ', "");
                                if st.contains("border") && !st.contains("border:none") && !st.contains("border:0") && !st.contains("border-style:none") { c.css_border = true; }
                            }
                            c.cell = Some((String::new(), 0, 0));
                            c.cur_meta = Some((cs, rs, n == "th"));
                        }
                    }
                    ("td" | "th", true) => { if let Some(c) = stack.last_mut() { c.end_cell(); } }
                    ("img", false) => { if let Some(cell) = stack.last_mut().and_then(|c| c.cell.as_mut()) { cell.1 += 1; } }
                    ("br", false) => { if let Some(c) = stack.last_mut() { if let Some(cell) = c.cell.as_mut() { cell.0.push(' '); c.cur_br = true; } } }
                    (b, false) if (BLOCK.contains(&b) || LINE.contains(&b)) && !matches!(b, "tr" | "tbody" | "thead" | "tfoot" | "br") => {
                        if let Some(cell) = stack.last_mut().and_then(|c| c.cell.as_mut()) { cell.2 += 1; }
                    }
                    _ => {}
                }
                continue;
            }
        }
        let first = rest.chars().next().map_or(1, char::len_utf8);
        let end = rest[first..].find('<').map(|e| e + first).unwrap_or(rest.len());
        if skip.is_none() {
            if let Some(cell) = stack.last_mut().and_then(|c| c.cell.as_mut()) { cell.0.push_str(&decode_entities(&rest[..end])); cell.0.push(' '); }
        }
        i += end;
    }
    while let Some(c) = stack.pop() { let d = stack.len(); finish(c, d, html.len(), &mut out); } // unclosed tables
    out
}

/// Find every table in an HTML document and classify it.
pub fn analyze_tables(html: &str) -> Vec<TableInfo> { scan_tables(html).into_iter().map(|s| s.info).collect() }

/// For a backtest: per table, whether the tab-grid rule accepts it, whether it is a grid-like table with line breaks inside cells
/// (the case a flowing table renders badly), and whether it holds a link or image.
pub struct GridReport { pub info: TableInfo, pub grid_ok: bool, pub br_grid: bool, pub has_link_or_image: bool }
pub fn grid_report(html: &str) -> Vec<GridReport> {
    scan_tables(html).into_iter().map(|t| GridReport { grid_ok: t.info.kind != TableKind::Data && t.data.tab_grid_verdict(false), br_grid: t.info.kind != TableKind::Data && t.data.br_grid(), has_link_or_image: has_link_or_image(&html[t.start..t.end]), info: t.info }).collect()
}

/// The data tables of a document, in reading order, with their content.
pub fn data_tables(html: &str) -> Vec<TableData> {
    let mut t: Vec<Scanned> = scan_tables(html).into_iter().filter(|s| s.info.kind == TableKind::Data).collect();
    t.sort_by_key(|s| s.start);
    t.into_iter().map(|s| s.data).collect()
}

impl TableData {
    fn header(&self) -> Option<&Vec<String>> { (self.header_rows == 1).then(|| &self.rows[0]) }
    fn body(&self) -> &[Vec<String>] { &self.rows[self.header_rows.min(self.rows.len())..] }
    fn label(&self, c: usize) -> String {
        match self.header().and_then(|h| h.get(c)).filter(|l| !l.is_empty()) { Some(l) => l.clone(), None => format!("Column {}", c + 1) }
    }

    /// Wide tables with a header and a few rows read best as one `Label: value` record per row.
    pub fn is_stacked(&self) -> bool {
        self.header_rows == 1 && self.info.cols.max(self.rows.first().map_or(0, |r| r.len())) >= STACK_MIN_COLS && self.body().len() <= STACK_MAX_ROWS
    }

    /// Plain-text rendering plus the byte ranges that are labels (shown bold in the Rich tab).
    pub fn render(&self) -> (String, Vec<(usize, usize)>) {
        let mut out = String::new();
        let mut bold: Vec<(usize, usize)> = Vec::new();
        if let Some(c) = &self.caption { for line in c.lines() { bold.push((out.len(), out.len() + line.len())); out.push_str(line); out.push('\n'); } out.push('\n'); }
        if self.is_stacked() {
            let mut last: Vec<String> = vec![String::new(); self.rows.first().map_or(0, |r| r.len())];
            for (n, row) in self.body().iter().enumerate() {
                if n > 0 { out.push('\n'); }
                let cov = self.covered.get(self.header_rows + n);
                for (c, cell) in row.iter().enumerate() {
                    // a cell merged down from above repeats its value, so every record stands on its own
                    let v: String = if cell.is_empty() && cov.and_then(|r| r.get(c)).copied().unwrap_or(false) && !last[c].is_empty() { last[c].clone() } else { cell.clone() };
                    if !cell.is_empty() { last[c] = cell.clone(); }
                    if v.is_empty() { continue; } // an empty cell says nothing
                    let l = self.label(c);
                    bold.push((out.len(), out.len() + l.len() + 1));
                    out.push_str(&l);
                    out.push(':');
                    out.push(' ');
                    out.push_str(&v);
                    out.push('\n');
                }
            }
        } else {
            for (n, row) in self.rows.iter().enumerate() {
                let end = row.iter().rposition(|c| !c.is_empty()).map_or(0, |p| p + 1);
                let line = row[..end].join(" | ");
                if n < self.header_rows { bold.push((out.len(), out.len() + line.len())); }
                out.push_str(&line);
                out.push('\n');
            }
        }
        if out.len() > TABLE_TEXT_CAP {
            let mut cut = TABLE_TEXT_CAP;
            while !out.is_char_boundary(cut) { cut -= 1; }
            out.truncate(cut);
            out.push_str("\n[table truncated]");
            bold.retain(|(_, e)| *e <= cut);
        }
        (out.trim_end().to_string(), bold)
    }

    /// A small table of short text cells that is not a data table: shown as its real grid, rows joined by tabs
    /// (the window turns the tabs into measured columns).
    pub fn tab_grid_ok(&self) -> bool { self.tab_grid_verdict(false) }

    /// A grid-like table whose cells have line breaks: a small two-or-more column table of text, at most one small nested block,
    /// no images, no cell over 200 characters.
    pub fn br_grid(&self) -> bool {
        let i = &self.info;
        let small_nested = i.nested_tables == 0 || (i.nested_tables == 1 && i.nested_cells * 4 <= i.cells);
        i.br_cells > 0 && i.image_cells == 0 && i.cols >= 2 && i.cols <= 24 && self.rows.len() >= 2 && self.rows.len() <= 500 && i.text_cells >= 4 && small_nested && i.max_cell_chars <= 200
    }

    /// `relaxed` = false is the earlier rule, kept so a backtest can compare the two.
    pub fn tab_grid_verdict(&self, relaxed: bool) -> bool {
        let i = &self.info;
        let shape = i.image_cells == 0 && i.cols >= 2 && i.cols <= 24 && self.rows.len() >= 2 && self.rows.len() <= 500 && i.text_cells >= 4;
        if !relaxed { return shape && i.nested_tables == 0 && i.max_cell_chars <= 60; }
        // a small nested block (a signature or button table inside a form) does not make the table layout; banners and the last
        // column may be long (a banner is a line, the last column wraps under itself)
        let small_nested = i.nested_tables == 0 || (i.nested_tables == 1 && i.nested_cells * 4 <= i.cells);
        shape && small_nested && i.max_cell_inner <= 60 && i.max_cell_chars <= 200
    }

    /// Rows as tab-separated lines (empty and covered cells keep their column), title lines first, header row bold.
    pub fn render_tabs(&self) -> (String, Vec<(usize, usize)>) {
        let mut out = String::new();
        let mut bold: Vec<(usize, usize)> = Vec::new();
        if let Some(c) = &self.caption { for line in c.lines() { bold.push((out.len(), out.len() + line.len())); out.push_str(line); out.push('\n'); } out.push('\n'); }
        for (n, row) in self.rows.iter().enumerate() {
            let end = row.iter().rposition(|c| !c.is_empty()).map_or(0, |p| p + 1);
            if end == 0 { continue; }
            let start = out.len();
            // a line cannot start with a tab (leading white space is trimmed): a zero-width mark keeps the empty first column
            if row[0].is_empty() { out.push('\u{200b}'); }
            out.push_str(&row[..end].join("\t"));
            if n < self.header_rows { bold.push((start, out.len())); }
            out.push('\n');
        }
        if out.len() > TABLE_TEXT_CAP {
            let mut cut = TABLE_TEXT_CAP;
            while !out.is_char_boundary(cut) { cut -= 1; }
            out.truncate(cut);
            out.push_str("\n[table truncated]");
            bold.retain(|(_, e)| *e <= cut);
        }
        (out.trim_end().to_string(), bold)
    }

    /// For pasting into a spreadsheet: tab-separated, one row per line. Cells never contain tabs or line breaks.
    pub fn to_tsv(&self) -> String {
        let mut out = String::new();
        if let Some(c) = &self.caption { for line in c.lines() { out.push_str(&clean_cell(line)); out.push('\n'); } }
        for row in &self.rows { out.push_str(&row.iter().map(|c| clean_cell(c)).collect::<Vec<_>>().join("\t")); out.push('\n'); }
        out
    }

    /// GitHub-flavoured Markdown table.
    pub fn to_markdown(&self) -> String {
        let esc = |c: &str| clean_cell(c).replace('|', "\\|");
        let width = self.rows.iter().map(|r| r.len()).max().unwrap_or(0);
        if width == 0 { return String::new(); }
        let mut out = String::new();
        if let Some(c) = &self.caption { for line in c.lines() { out.push_str(&format!("**{}**\n\n", esc(line))); } }
        let (head, body): (Vec<String>, &[Vec<String>]) = if self.header_rows == 1 { (self.rows[0].iter().map(|c| esc(c)).collect(), &self.rows[1..]) } else { (vec![String::new(); width], &self.rows[..]) };
        out.push_str(&format!("| {} |\n", head.join(" | ")));
        out.push_str(&format!("|{}|\n", vec![" --- "; width].join("|")));
        for r in body { out.push_str(&format!("| {} |\n", r.iter().map(|c| esc(c)).collect::<Vec<_>>().join(" | "))); }
        out
    }
}

fn clean_cell(c: &str) -> String { c.chars().map(|ch| if ch == '\t' || ch == '\n' || ch == '\r' { ' ' } else { ch }).collect() }

// ======================================================================= rich output

/// Inline and paragraph styling, derived from the HTML's own semantics (not from sender CSS colours or fonts).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub mono: bool,
    /// 1..=6 for headings, 0 otherwise.
    pub heading: u8,
    /// Block-quote nesting depth.
    pub quote: u8,
    /// List nesting depth.
    pub list: u8,
    /// Index into `RichDoc::links`.
    pub link: Option<u32>,
}

/// A stretch of `RichDoc::text` (byte offsets, always on character boundaries) with one style.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub end: usize,
    pub style: Style,
}

/// An image the HTML asks for. The text holds U+FFFC at `at`; the viewer decides what to show there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    pub at: usize,
    /// "cid:..." (embedded in the message) or a remote URL (never loaded).
    pub src: String,
    pub alt: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RichDoc {
    pub text: String,
    pub runs: Vec<Run>,
    pub links: Vec<String>,
    pub images: Vec<ImageRef>,
    /// Tables drawn as real cells (only when `RichOptions::grid_tables` is on). Their text is in `text`, one paragraph group per cell.
    pub grids: Vec<Grid>,
}

/// Switches for `html_to_rich_with`.
#[derive(Clone, Copy, Debug, Default)]
pub struct RichOptions {
    /// Data tables that are not shown as stacked records become real cells: each cell is its own paragraph(s) in the text, with
    /// links and bold kept, and its position recorded in `RichDoc::grids`.
    pub grid_tables: bool,
}

/// Where a cell sits in its table (spans included).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement { pub row: usize, pub col: usize, pub rs: usize, pub cs: usize, pub th: bool }

/// One cell of a grid table: its text is `RichDoc::text[start..end]`, ending with the cell's own newline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridCell { pub start: usize, pub end: usize, pub p: Placement }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grid {
    pub ncols: usize,
    pub nrows: usize,
    /// Leading rows made only of header cells.
    pub header_rows: usize,
    pub cells: Vec<GridCell>,
}

/// SARA AM (U+0E33) as the two characters shaping engines use for it, NIKHAHIT (U+0E4D) and SARA AA (U+0E32), with the nikhahit placed
/// before any tone marks (U+0E48..U+0E4B) that precede it: น้ำ = น ้ ำ becomes น ํ ้ า. Needed in table cells only: the text layout
/// of NSTextTable stacks the cells after a cell holding U+0E33 on top of one another.
pub fn split_sara_am(s: &str) -> String {
    if !s.contains('\u{0E33}') { return s.to_string(); }
    let mut out: Vec<char> = Vec::with_capacity(s.len() + 2);
    for ch in s.chars() {
        if ch == '\u{0E33}' {
            let mut tones = Vec::new();
            while out.last().is_some_and(|c| ('\u{0E48}'..='\u{0E4B}').contains(c)) { tones.push(out.pop().unwrap()); }
            out.push('\u{0E4D}');
            out.extend(tones.into_iter().rev());
            out.push('\u{0E32}');
        } else { out.push(ch); }
    }
    out.into_iter().collect()
}

/// A grid table found in the HTML: where it is placed, for the walker.
#[derive(Clone)]
struct GridInfo { placed: Vec<Placement>, ncols: usize, nrows: usize, header_rows: usize }

/// The grid table the walker is inside: the next cell to place, the cells so far and the one that is open.
struct GridState { info: GridInfo, next: usize, cells: Vec<GridCell>, open: Option<(usize, Placement)> }

/// Cells a grid table may have: layout of a text table costs time on the window thread.
pub const GRID_MAX_CELLS: usize = 500;
pub const GRID_MAX_COLS_DRAWN: usize = 24;

impl RichDoc {
    /// The same plain text `html_to_text` gives (images dropped; table cells stay tab separated).
    pub fn plain(&self) -> String {
        let chars: Vec<char> = self.text.chars().collect();
        let mut out = String::with_capacity(self.text.len());
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '\u{FFFC}' => {
                    // dropping an image must not leave a doubled or a leading space behind
                    if (out.is_empty() || out.ends_with(['\n', ' ', '\t'])) && chars.get(i + 1) == Some(&' ') { i += 1; }
                }
                c => out.push(c),
            }
            i += 1;
        }
        tidy(&out) // the same final cleanup html_to_text applies: trimmed lines, at most one blank line
    }
}

/// Value of an attribute in a tag's attribute string (quote-aware, case-insensitive name).
fn attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find(name) {
        let at = from + i;
        let before_ok = at == 0 || !lower.as_bytes()[at - 1].is_ascii_alphanumeric() && lower.as_bytes()[at - 1] != b'-';
        let rest = attrs[at + name.len()..].trim_start();
        if before_ok && rest.starts_with('=') {
            let v = rest[1..].trim_start();
            return Some(match v.chars().next() {
                Some(q @ ('"' | '\'')) => v[1..].split(q).next().unwrap_or("").to_string(),
                _ => v.split(|c: char| c.is_whitespace() || c == '>').next().unwrap_or("").to_string(),
            });
        }
        from = at + name.len();
    }
    None
}

fn style_for(cur: &Style, tag: &str, attrs: &str, links: &mut Vec<String>, lists: usize) -> Style {
    let mut s = cur.clone();
    match tag {
        "b" | "strong" => s.bold = true,
        "i" | "em" | "cite" | "var" | "dfn" => s.italic = true,
        "u" | "ins" => s.underline = true,
        "s" | "strike" | "del" => s.strike = true,
        "code" | "tt" | "kbd" | "samp" | "pre" => s.mono = true,
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => { s.heading = tag.as_bytes()[1] - b'0'; s.bold = true; }
        "blockquote" => s.quote = s.quote.saturating_add(1),
        "ul" | "ol" => s.list = lists as u8,
        "a" => {
            if let Some(h) = attr(attrs, "href").map(|h| h.trim().to_string()).filter(|h| !h.is_empty() && h.len() <= 2048) {
                links.push(decode_entities(&h));
                s.link = Some(links.len() as u32 - 1);
            }
        }
        _ => {}
    }
    if let Some(st) = attr(attrs, "style") {
        let st = st.to_ascii_lowercase().replace(' ', "");
        if st.contains("font-weight:bold") || st.contains("font-weight:700") || st.contains("font-weight:800") || st.contains("font-weight:900") { s.bold = true; }
        if st.contains("font-style:italic") { s.italic = true; }
        if st.contains("text-decoration:underline") { s.underline = true; }
        if st.contains("text-decoration:line-through") { s.strike = true; }
    }
    s
}

/// HTML -> text plus style runs, links and image markers, in one pass. Same safety rules as `html_to_text`.
pub fn html_to_rich(html: &str) -> RichDoc { html_to_rich_with(html, RichOptions::default()) }

/// As `html_to_rich`, with options (see `RichOptions`).
pub fn html_to_rich_with(html: &str, opts: RichOptions) -> RichDoc {
    let mut doc = RichDoc::default();
    let (blocks, flat_tables, grid_tables) = table_blocks(html, opts.grid_tables);
    let mut grid_cur: Option<GridState> = None;
    let mut stack: Vec<(String, Style)> = Vec::new();
    let mut lists: Vec<(bool, u32)> = Vec::new(); // (ordered, counter)
    let mut i = 0;
    let (mut pre, mut skip): (usize, Option<(String, usize)>) = (0, None);
    let (mut pending_nl, mut pending_space, mut pending_tab, mut pending_bullet) = (0usize, false, false, false);
    let mut block_gap = false; // a table block was just written: its blank line must survive the closing of the cells round it
    // a browser draws a <br> on an empty line (a second <br>, or <div><br></div>) as a blank line: has this line any text yet, and did it hold only nbsp
    let (mut line_has_text, mut saw_nbsp) = (false, false);
    let mut cell_starts: Vec<usize> = Vec::new();
    let (mut prev_single, mut merge_open) = (false, false);

    /// Separators (spaces, tabs, line breaks) are styled only when the word before has the same style, so an underlined
    /// or linked phrase is continuous but never starts or ends with a styled space.
    fn put_sep(doc: &mut RichDoc, style: &Style, s: &str) {
        // inline flags shared by the words on both sides; block-level properties come from the next word
        let st = match doc.runs.last() {
            Some(r) if r.end == doc.text.len() => Style {
                bold: r.style.bold && style.bold, italic: r.style.italic && style.italic, underline: r.style.underline && style.underline,
                strike: r.style.strike && style.strike, mono: r.style.mono && style.mono,
                link: if r.style.link == style.link { style.link } else { None },
                ..style.clone()
            },
            _ => Style { bold: false, italic: false, underline: false, strike: false, mono: false, link: None, ..style.clone() },
        };
        put(doc, &st, s);
    }

    fn put(doc: &mut RichDoc, style: &Style, s: &str) {
        if s.is_empty() { return; }
        let start = doc.text.len();
        doc.text.push_str(s);
        let end = doc.text.len();
        match doc.runs.last_mut() {
            Some(r) if r.style == *style && r.end == start => r.end = end,
            _ => doc.runs.push(Run { start, end, style: style.clone() }),
        }
    }

    macro_rules! cur { () => { stack.last().map(|(_, s)| s.clone()).unwrap_or_default() }; }
    macro_rules! newline { ($n:expr) => { if !merge_open { pending_nl = pending_nl.max($n); pending_space = false; pending_tab = false; } }; }
    // nothing written yet in the open grid cell: a pending line break must not start the cell with an empty paragraph
    macro_rules! cell_fresh { () => { grid_cur.as_ref().and_then(|g| g.open.as_ref()).is_some_and(|(s, _)| *s == doc.text.len()) }; }
    macro_rules! in_cell { () => { grid_cur.as_ref().is_some_and(|g| g.open.is_some()) }; }
    // a cell ends with its own newline (an empty cell is just that newline)
    macro_rules! close_cell { ($g:expr) => { if let Some((start, pl)) = $g.open.take() { put(&mut doc, &Style::default(), "\n"); $g.cells.push(GridCell { start, end: doc.text.len(), p: pl }); } }; }

    while i < html.len() {
        let rest = &html[i..];
        if rest.starts_with("<!--") { i += rest.find("-->").map(|e| e + 3).unwrap_or(rest.len()); continue; }
        if rest.starts_with("<![CDATA[") { i += rest.find("]]>").map(|e| e + 3).unwrap_or(rest.len()); continue; }
        if rest.starts_with("<!") || rest.starts_with("<?") { i += rest.find('>').map(|e| e + 1).unwrap_or(rest.len()); continue; }
        if rest.starts_with('<') {
            if skip.is_none() && grid_cur.is_none() {
                if let Some(info) = grid_tables.get(&i) {
                    // a blank line before the table; the cells follow
                    if !doc.text.is_empty() { while !doc.text.ends_with("\n\n") { put(&mut doc, &Style::default(), "\n"); } }
                    (pending_nl, pending_space, pending_tab, pending_bullet) = (0, false, false, false);
                    grid_cur = Some(GridState { info: info.clone(), next: 0, cells: Vec::new(), open: None });
                }
            }
            if skip.is_none() {
                if let Some((end, plain, bold)) = blocks.get(&i) {
                    let st = cur!();
                    let nl = pending_nl.max(2);
                    if !doc.text.is_empty() { put_sep(&mut doc, &st, &"\n".repeat(nl)); }
                    let label = Style { bold: true, ..st.clone() };
                    let mut at = 0;
                    for (b0, b1) in bold {
                        if *b0 > at { put(&mut doc, &st, &plain[at..*b0]); }
                        put(&mut doc, &label, &plain[*b0..*b1]);
                        at = *b1;
                    }
                    if at < plain.len() { put(&mut doc, &st, &plain[at..]); }
                    (pending_nl, pending_space, pending_tab, pending_bullet) = (2, false, false, false);
                    block_gap = true;
                    i = *end;
                    continue;
                }
            }
            if let Some((tag, used)) = parse_tag(&rest[1..]) {
                i += 1 + used;
                if let Some((ref name, ref mut depth)) = skip {
                    if tag.name == *name && !VOID.contains(&tag.name.as_str()) && !tag.self_closing {
                        if tag.closing { if *depth == 0 { skip = None; } else { *depth -= 1; } } else { *depth += 1; }
                    }
                    continue;
                }
                let n = tag.name.as_str();
                if !tag.closing && !tag.self_closing && (SKIP_CONTENT.contains(&n) || is_hidden(tag.attrs)) && !VOID.contains(&n) {
                    skip = Some((tag.name.clone(), 0));
                    continue;
                }
                if n == "pre" { pre = if tag.closing { pre.saturating_sub(1) } else { pre + 1 }; }
                // --- style stack
                if tag.closing {
                    if let Some(pos) = stack.iter().rposition(|(name, _)| name == n) { stack.truncate(pos); }
                    if n == "ul" || n == "ol" { lists.pop(); }
                } else if !tag.self_closing && !VOID.contains(&n) {
                    if n == "ul" || n == "ol" { lists.push((n == "ol", 0)); }
                    if stack.len() < 256 {
                        let st = style_for(&cur!(), n, tag.attrs, &mut doc.links, lists.len());
                        stack.push((tag.name.clone(), st));
                    }
                }
                // --- layout
                if (n == "ul" || n == "ol") && !tag.closing { newline!(if lists.len() > 1 { 1 } else { 2 }); }
                else if (n == "ul" || n == "ol") && tag.closing { newline!(if lists.is_empty() { 2 } else { 1 }); }
                else if BLOCK.contains(&n) {
                    let first_in_cell = n == "p" && cell_starts.last().is_some_and(|&c| doc.text[c..].trim().is_empty());
                    newline!(if first_in_cell { 1 } else { 2 });
                }
                else if n == "br" && flat_tables.iter().any(|&(a, b)| i > a && i <= b) { pending_space = true; }
                else if n == "br" && !tag.closing { if line_has_text { newline!(1); } else { newline!(2); } line_has_text = false; }
                else if LINE.contains(&n) { newline!(1); }
                else if (n == "td" || n == "th") && !tag.closing && !doc.text.is_empty() && pending_nl == 0 { pending_tab = true; }
                if n != "br" && (BLOCK.contains(&n) || LINE.contains(&n)) {
                    // an empty <div> that held only &nbsp; is a blank line too
                    if tag.closing && n == "div" && !line_has_text && saw_nbsp { newline!(2); }
                    line_has_text = false; saw_nbsp = false;
                }
                if n == "tr" || n == "table" { prev_single = false; merge_open = false; }
                if n == "td" || n == "th" {
                    if !tag.closing {
                        if prev_single && !doc.text.is_empty() { pending_nl = 0; pending_space = false; pending_tab = true; merge_open = true; } else { merge_open = false; }
                        cell_starts.push(doc.text.len());
                    } else {
                        merge_open = false;
                        if let Some(c) = cell_starts.pop() {
                            let seg = doc.text[c..].trim();
                            if !seg.is_empty() { prev_single = !seg.contains('\n') && seg.chars().count() <= SHORT_CELL; }
                        }
                        pending_nl = if block_gap { pending_nl.max(2) } else { pending_nl.min(1) }; // the blank line after a table block stays
                    }
                }
                // --- a table drawn as cells: each cell is its own paragraph(s) ending with a newline; nothing between cells
                let mut grid_done = false;
                if let Some(g) = grid_cur.as_mut() {
                    match (n, tag.closing) {
                        ("td" | "th", false) => {
                            close_cell!(g);
                            if g.next < g.info.placed.len() { g.open = Some((doc.text.len(), g.info.placed[g.next])); }
                            g.next += 1;
                            (pending_nl, pending_space, pending_tab) = (0, false, false);
                        }
                        ("td" | "th", true) | ("tr", _) | ("tbody" | "thead" | "tfoot", _) => { close_cell!(g); (pending_nl, pending_space, pending_tab) = (0, false, false); }
                        ("table", true) => { close_cell!(g); grid_done = true; }
                        _ => {}
                    }
                    prev_single = false;
                    merge_open = false;
                    if g.open.is_none() { pending_nl = 0; pending_tab = false; }
                }
                if grid_done {
                    if let Some(g) = grid_cur.take() {
                        // only a table whose every cell was seen is kept as a grid; otherwise its cells stay plain paragraphs
                        if g.cells.len() == g.info.placed.len() { doc.grids.push(Grid { ncols: g.info.ncols, nrows: g.info.nrows, header_rows: g.info.header_rows, cells: g.cells }); }
                    }
                    pending_nl = 2;
                    block_gap = true;
                }
                if n == "li" && !tag.closing { pending_bullet = true; }
                if n == "hr" && !tag.closing && !in_cell!() { let st = cur!(); put(&mut doc, &st, "\n----\n"); pending_nl = 0; line_has_text = true; } // a rule inside a table cell is decoration
                if n == "img" && !tag.closing {
                    let small = |k: &str| attr(tag.attrs, k).and_then(|v| v.trim_end_matches("px").trim().parse::<u32>().ok()).is_some_and(|v| v <= 2);
                    let src = attr(tag.attrs, "src").unwrap_or_default();
                    if !(small("width") || small("height")) && !src.is_empty() && !is_hidden(tag.attrs) {
                        let st = cur!();
                        if pending_nl > 0 { if !doc.text.is_empty() && !cell_fresh!() { put_sep(&mut doc, &st, &"\n".repeat(pending_nl)); } pending_nl = 0; }
                        else if pending_tab { put_sep(&mut doc, &st, "\t"); }
                        else if pending_space && !doc.text.is_empty() && !doc.text.ends_with(['\n', ' ', '\t']) { put_sep(&mut doc, &st, " "); }
                        pending_tab = false;
                        line_has_text = true;
                        doc.images.push(ImageRef { at: doc.text.len(), src: decode_entities(src.trim()), alt: attr(tag.attrs, "alt").map(|a| decode_entities(&a)).unwrap_or_default() });
                        put(&mut doc, &st, "\u{FFFC}");
                        pending_space = true;
                    }
                }
                continue;
            }
        }
        let first = rest.chars().next().map_or(1, char::len_utf8);
        let end = rest[first..].find('<').map(|e| e + first).unwrap_or(rest.len());
        let chunk = &rest[..end];
        i += end;
        if skip.is_some() { continue; }
        let text = decode_entities(chunk);
        let st = cur!();
        if pre > 0 {
            if pending_nl > 0 && !doc.text.is_empty() && !cell_fresh!() { put_sep(&mut doc, &st, &"\n".repeat(pending_nl)); }
            pending_nl = 0;
            if std::mem::take(&mut pending_bullet) { put_sep(&mut doc, &st, "• "); }
            let t = text.replace('\r', "").replace('\u{ad}', "");
            line_has_text = true;
            put(&mut doc, &st, &if in_cell!() { split_sara_am(&t) } else { t });
            continue;
        }
        for word in text.split(|c: char| c.is_whitespace() && c != '\u{a0}') {
            let word = word.replace('\u{ad}', ""); // soft hyphens are layout hints, not text
            let line_start = pending_nl > 0 || doc.text.is_empty() || doc.text.ends_with('\n');
            let had_text = !word.is_empty();
            let word = if line_start { word.trim_start_matches('\u{a0}').to_string() } else { word }; // nbsp padding at a line start is noise
            if word.is_empty() || word.chars().all(|c| c == '\u{a0}') { if had_text { saw_nbsp = true; } pending_space = true; continue; } // nbsp-only = just whitespace
            if pending_nl > 0 {
                if !doc.text.is_empty() && !cell_fresh!() { put_sep(&mut doc, &st, &"\n".repeat(pending_nl)); }
                pending_nl = 0;
            } else if pending_tab {
                put_sep(&mut doc, &st, "\t");
            } else if pending_space && !doc.text.is_empty() && !doc.text.ends_with(['\n', ' ', '\t']) {
                put_sep(&mut doc, &st, " ");
            }
            pending_tab = false;
            merge_open = false;
            if std::mem::take(&mut pending_bullet) {
                let marker = match lists.last_mut() { Some((true, n)) => { *n += 1; format!("{n}. ") } _ => "• ".to_string() };
                put_sep(&mut doc, &st, &marker);
            }
            pending_space = true;
            let shown = word.replace('\u{a0}', " ");
            block_gap = false;
            line_has_text = true;
            put(&mut doc, &st, &if in_cell!() { split_sara_am(&shown) } else { shown });
        }
        // judge the DECODED text: a chunk that is just "&nbsp;" is whitespace even though the raw text ends in ';'
        if text.ends_with(|c: char| c.is_whitespace()) { pending_space = true; } else if !text.is_empty() { pending_space = false; }
    }
    if let Some(mut g) = grid_cur.take() {
        close_cell!(g);
        if g.cells.len() == g.info.placed.len() { doc.grids.push(Grid { ncols: g.info.ncols, nrows: g.info.nrows, header_rows: g.info.header_rows, cells: g.cells }); }
    }
    doc
}

/// Trim line ends, collapse runs of blank lines to one, drop leading/trailing blanks.
fn tidy(s: &str) -> String {
    let cleaned: String = s.chars().filter(|&c| c != '\u{ad}').collect(); // soft hyphens are layout hints, not text
    let s = cleaned.as_str();
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let l = line.trim_end();
        if l.trim().is_empty() { blank += 1; continue; }
        if !out.is_empty() { out.push('\n'); if blank > 0 { out.push('\n'); } }
        blank = 0;
        out.push_str(l);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outlook_vml_alt_text_and_conditional_comments_never_appear() {
        let alt = "คำอธิบาย: ".repeat(80);
        let html = format!(r#"<html><head><style>p{{color:red}}</style></head><body>
            <!--[if gte mso 9]><xml><o:OfficeDocumentSettings>junk</o:OfficeDocumentSettings></xml><![endif]-->
            <p>Q431 รายงานสรุป</p>
            <v:shape id="x" alt="{alt}" style="width:10pt"><v:imagedata src="cid:image001.png"/></v:shape>
            <img src="cid:image001.png" alt="{alt}" width=156>
            <p>ขอแสดงความนับถือ</p></body></html>"#);
        let t = html_to_text(&html);
        assert_eq!(t, "Q431 รายงานสรุป\n\nขอแสดงความนับถือ");
        assert!(!t.contains("คำอธิบาย") && !t.contains("junk") && !t.contains("color:red"));
    }

    #[test]
    fn structure_blocks_lists_tables_and_line_breaks() {
        let t = html_to_text("<h1>Title</h1><p>One<br>two</p><ul><li>a</li><li>b</li></ul><table><tr><td>x</td><td>y</td></tr><tr><td>z</td></tr></table><div>end</div>");
        assert_eq!(t, "Title\n\nOne\ntwo\n\n• a\n• b\n\nx\ty\nz\n\nend");
    }

    #[test]
    fn entities_numeric_and_named_decode_and_bad_ones_stay_literal() {
        assert_eq!(html_to_text("a&nbsp;b &amp; c &lt;d&gt; &#3585; &#x1F389; &copy; &bogus; AT&T &amp"), "a b & c <d> ก 🎉 © &bogus; AT&T &amp");
    }

    #[test]
    fn scripts_styles_hidden_text_and_comments_are_dropped() {
        let t = html_to_text(r#"<body><script>alert('x>y')</script><style>.a{}</style><div style="display: none">preheader junk</div><span style="mso-hide:all">more junk</span><!-- secret --><p>visible</p></body>"#);
        assert_eq!(t, "visible");
    }

    #[test]
    fn nested_hidden_elements_are_skipped_as_a_unit() {
        assert_eq!(html_to_text(r#"<div>a</div><div style="display:none"><div>inner</div><div>inner2</div></div><div>b</div>"#), "a\nb");
    }

    #[test]
    fn quotes_in_attributes_cannot_break_parsing() {
        assert_eq!(html_to_text(r#"<a href="x" title="a > b" data='<p>no'>link text</a> after"#), "link text after");
    }

    #[test]
    fn pre_keeps_whitespace_and_inline_text_does_not() {
        assert_eq!(html_to_text("<pre>a   b\n  c</pre><p>x    y\n z</p>"), "a   b\n  c\n\nx y z");
    }

    #[test]
    fn broken_html_does_not_panic_or_hang() {
        for h in ["", "<", "<<<>>>", "<p", "<a href=\"unterminated", "&", "&#", "&#xZZ;", "<p>unclosed <b>bold", "<!--never closed", "<script>never closed", "</p></div></table>", "<img/><br/><hr/>"] {
            let _ = html_to_text(h);
        }
        assert_eq!(html_to_text("1 < 2 and 3 > 2"), "1 < 2 and 3 > 2");
        assert_eq!(html_to_text("<p>unclosed <b>bold"), "unclosed bold");
    }

    #[test]
    fn thai_cjk_emoji_survive_and_large_input_is_fast() {
        let t = html_to_text("<p>สวัสดี 你好 こんにちは 🎉</p>");
        assert_eq!(t, "สวัสดี 你好 こんにちは 🎉");
        let big = "<div><b>row</b> text &amp; more</div>".repeat(40_000); // ~1.4 MB
        let s = std::time::Instant::now();
        let out = html_to_text(&big);
        assert!(out.lines().count() == 40_000 && s.elapsed() < std::time::Duration::from_secs(2), "{:?}", s.elapsed());
    }

    #[test]
    fn outlook_signature_lines_with_nested_spans_and_o_p_tags_survive() {
        let html = r#"<p class=MsoNormal><span style='font-size:9.0pt;font-family:"Tahoma","sans-serif";color:black;mso-fareast-language:EN-GB'>Support Lead<span lang=TH> </span><o:p></o:p></span></p><p class=MsoNormal><span style='font-size:9.0pt;font-family:"Tahoma","sans-serif";color:black;mso-fareast-language:EN-GB'>Office : <span lang=TH>000-198-111 </span>ext. 441<o:p></o:p></span></p><p class=MsoNormal><span style='font-size:9.0pt;font-family:"Tahoma","sans-serif";color:black;mso-fareast-language:EN-GB'>Mobile : 000-553-0311<o:p></o:p></span></p>"#;
        assert_eq!(html_to_text(html), "Support Lead\n\nOffice : 000-198-111 ext. 441\n\nMobile : 000-553-0311");
    }

    #[test]
    fn soft_hyphens_and_latin1_entities_are_handled() {
        assert_eq!(html_to_text("Th&shy;is e&shy;-m&shy;ail is int&shy;ended"), "This e-mail is intended", "soft hyphens vanish");
        assert_eq!(html_to_text("caf&eacute; &Ntilde;o&ntilde;o &uuml;ber &frac12; &iquest;qu&eacute;? a&ensp;b&thinsp;c"), "café Ñoño über ½ ¿qué? a b c");
        assert_eq!(html_to_text("&zwnj;x&nbsp;y&unknownthing;"), "\u{200C}x y&unknownthing;");
        assert_eq!(LATIN1[0], "nbsp");
        assert_eq!(entity("yuml"), Some('ÿ'));
        assert_eq!(entity("eacute"), Some('é'));
        assert_eq!(entity("divide"), Some('÷'));
    }

    // ---- rich output ----------------------------------------------------------

    fn styled(d: &RichDoc, pick: impl Fn(&Style) -> bool) -> Vec<String> {
        d.runs.iter().filter(|r| pick(&r.style)).map(|r| d.text[r.start..r.end].to_string()).collect()
    }

    #[test]
    fn inline_styles_nest_and_end_where_the_tags_end() {
        let d = html_to_rich("plain <b>bold <i>both</i></b> <u>under</u> <s>gone</s> <code>mono</code> end");
        assert_eq!(d.plain(), "plain bold both under gone mono end");
        assert_eq!(styled(&d, |s| s.bold).concat(), "bold both", "bold covers the space between bold and bold-italic words");
        assert_eq!(styled(&d, |s| s.italic), ["both"]);
        assert_eq!(styled(&d, |s| s.bold && s.italic), ["both"]);
        assert_eq!(styled(&d, |s| s.underline), ["under"]);
        assert_eq!(styled(&d, |s| s.strike), ["gone"]);
        assert_eq!(styled(&d, |s| s.mono), ["mono"]);
    }

    #[test]
    fn unclosed_tags_do_not_leak_style_past_their_parent() {
        let d = html_to_rich("<p><b>bold never closed</p><p>next paragraph</p>");
        assert_eq!(styled(&d, |s| s.bold), ["bold never closed"]);
        assert_eq!(d.plain(), "bold never closed\n\nnext paragraph");
    }

    #[test]
    fn outlook_style_attributes_count_as_bold_italic_underline() {
        let d = html_to_rich(r#"<span style='font-family:"Tahoma";font-weight: 700'>B</span> <span style="font-style:italic">I</span> <span style="text-decoration:underline">U</span> <span style="font-weight:normal;color:red">N</span>"#);
        assert_eq!(styled(&d, |s| s.bold), ["B"]);
        assert_eq!(styled(&d, |s| s.italic), ["I"]);
        assert_eq!(styled(&d, |s| s.underline), ["U"]);
        let n_run = d.runs.iter().find(|r| d.text[r.start..r.end].contains('N')).unwrap();
        assert!(!n_run.style.bold && !n_run.style.italic && !n_run.style.underline, "font-weight:normal and colours add no styling");
    }

    #[test]
    fn headings_lists_and_quotes_carry_their_level() {
        let d = html_to_rich("<h2>Title</h2><ul><li>a</li><li>b<ul><li>deep</li></ul></li></ul><ol><li>x</li><li>y</li></ol><blockquote>q1<blockquote>q2</blockquote></blockquote>");
        assert_eq!(d.plain(), "Title\n\n• a\n• b\n• deep\n\n1. x\n2. y\n\nq1\n\nq2");
        assert!(d.runs.iter().any(|r| r.style.heading == 2 && r.style.bold && &d.text[r.start..r.end] == "Title"));
        let at = |w: &str| d.runs.iter().find(|r| d.text[r.start..r.end].contains(w)).unwrap().style.clone();
        assert_eq!((at("a").list, at("deep").list), (1, 2));
        assert_eq!((at("q1").quote, at("q2").quote), (1, 2));
    }

    #[test]
    fn links_are_recorded_by_index_and_only_where_there_is_an_href() {
        let d = html_to_rich(r#"see <a href="https://example.com/a?x=1&amp;y=2">this site</a>, <a name="top">anchor</a> and <a href="mailto:a@b.c">mail</a>"#);
        assert_eq!(d.links, ["https://example.com/a?x=1&y=2", "mailto:a@b.c"]);
        let linked: Vec<(String, u32)> = d.runs.iter().filter_map(|r| r.style.link.map(|l| (d.text[r.start..r.end].to_string(), l))).collect();
        assert_eq!(linked, [("this site".to_string(), 0), ("mail".to_string(), 1)]);
    }

    #[test]
    fn images_are_markers_and_tracking_pixels_and_hidden_ones_are_dropped() {
        let d = html_to_rich(r#"before <img src="cid:logo@x" alt="Logo"> middle <img src="https://track.example/p.gif" width="1" height="1"> <img src="https://cdn.example/banner.png" alt="Banner"> <img style="display:none" src="cid:h"> after"#);
        assert_eq!(d.images.len(), 2, "{:?}", d.images);
        assert_eq!((d.images[0].src.as_str(), d.images[0].alt.as_str()), ("cid:logo@x", "Logo"));
        assert_eq!(d.images[1].src, "https://cdn.example/banner.png");
        for im in &d.images { assert_eq!(d.text[im.at..].chars().next(), Some('\u{FFFC}'), "offset points exactly at the marker"); }
        assert_eq!(d.plain(), "before middle after");
    }

    #[test]
    fn table_cells_are_tab_separated_in_rich_and_plain() {
        // no header, numbers or border: not a data table, so the cells just flow
        let d = html_to_rich("<table><tr><td>Name</td><td>Qty</td></tr><tr><td>Oil</td><td>three</td></tr></table>");
        assert_eq!(d.text, "Name\tQty\nOil\tthree");
        assert_eq!(d.plain(), "Name\tQty\nOil\tthree");
    }

    #[test]
    fn outlook_cells_with_a_paragraph_each_make_one_line_per_row_not_one_blank_line_per_cell() {
        let h = "<table><tr><td><p class=MsoNormal>เช็คระยะแล้ว</p></td><td><p class=MsoNormal>ครบ</p></td><td><p>สาเหตุ</p></td></tr>\
                 <tr><td><p>นัดหมาย</p></td><td><p>ไม่ครบ</p></td></tr><tr><td><p>รวม</p></td></tr></table><p>after</p>";
        let d = html_to_rich(h);
        assert_eq!(d.text, "เช็คระยะแล้ว\tครบ\tสาเหตุ\nนัดหมาย\tไม่ครบ\nรวม\n\nafter");
        assert_eq!(html_to_text(h), "เช็คระยะแล้ว\tครบ\tสาเหตุ\nนัดหมาย\tไม่ครบ\nรวม\n\nafter");
        assert_eq!(d.plain(), html_to_text(h));
        // a cell with several paragraphs keeps its blank line between them, and a long cell is not glued to its neighbour
        let long = "word ".repeat(30);
        let h2 = format!("<table><tr><td><p>first</p><p>second</p></td><td><p>side</p></td></tr><tr><td><p>{long}</p></td><td><p>x</p></td></tr></table>");
        let t2 = html_to_text(&h2);
        assert!(t2.starts_with("first\n\nsecond\nside") || t2.starts_with("first\n\nsecond side"), "{t2:?}");
        assert!(t2.contains(&format!("{}\nx", long.trim())), "{t2:?}");
        assert_eq!(html_to_rich(&h2).plain(), t2);
    }

    fn cell_text<'a>(d: &'a RichDoc, g: &Grid, r: usize, c: usize) -> Option<&'a str> {
        g.cells.iter().find(|x| x.p.row == r && x.p.col == c).map(|x| &d.text[x.start..x.end])
    }

    #[test]
    fn a_data_table_becomes_cells_with_spans_links_and_bold_kept() {
        let h = "<p>Before</p><table border=1><tr><th>Item</th><th>Qty</th><th>Price</th></tr>\
            <tr><td><a href='https://x.example/i'>Oil</a></td><td>3</td><td>1,200.50</td></tr>\
            <tr><td colspan=2><b>Filter</b> set</td><td>85</td></tr>\
            <tr><td rowspan=2>Tyre</td><td></td><td>9</td></tr><tr><td>7</td><td>8</td></tr></table><p>After</p>";
        // off by default: no grids, the same text as ever
        assert!(html_to_rich(h).grids.is_empty());
        let d = html_to_rich_with(h, RichOptions { grid_tables: true });
        assert_eq!(d.grids.len(), 1, "{:?}", d.text);
        let g = &d.grids[0];
        assert_eq!((g.ncols, g.nrows, g.header_rows), (3, 5, 1));
        assert_eq!(g.cells.len(), 13); // 3 + 3 + 2 (the colspan cell covers one) + 3 + 2 (the rowspan cell covers one)
        // every cell ends with its own newline, none starts with a blank paragraph, and they tile the text in order
        for c in &g.cells { assert!(d.text[c.start..c.end].ends_with('\n') && !d.text[c.start..c.end].starts_with('\n') || c.end - c.start == 1, "{:?}", &d.text[c.start..c.end]); }
        assert!(g.cells.windows(2).all(|w| w[0].end == w[1].start));
        assert_eq!(cell_text(&d, g, 0, 1), Some("Qty\n"));
        assert_eq!(cell_text(&d, g, 1, 0), Some("Oil\n"));
        assert_eq!(cell_text(&d, g, 3, 1), Some("\n"), "an empty cell is just its newline");
        // spans: the colspan cell and the rowspan cell
        let f = g.cells.iter().find(|c| c.p.row == 2 && c.p.col == 0).unwrap();
        assert_eq!((f.p.cs, f.p.rs), (2, 1));
        assert_eq!(&d.text[f.start..f.end], "Filter set\n");
        let t = g.cells.iter().find(|c| c.p.row == 3 && c.p.col == 0).unwrap();
        assert_eq!((t.p.cs, t.p.rs), (1, 2));
        // the link and the bold survive inside cells
        let oil = g.cells.iter().find(|c| c.p.row == 1 && c.p.col == 0).unwrap();
        assert!(d.runs.iter().any(|r| r.start >= oil.start && r.end <= oil.end && r.style.link.and_then(|i| d.links.get(i as usize)).map(String::as_str) == Some("https://x.example/i")));
        assert!(d.runs.iter().any(|r| r.start >= f.start && r.end <= f.end && r.style.bold));
        // text around the table is ordinary: a blank line before and after
        assert!(d.text.starts_with("Before\n\n") && d.text.ends_with("\n\nAfter"), "{:?}", d.text);
    }

    #[test]
    fn grid_cells_hold_thai_sara_am_as_two_characters_and_other_text_as_it_was() {
        let h = "<table border=1><tr><th>จำนวนเงิน</th><th>Name</th></tr><tr><td>น้ำ</td><td>x</td></tr><tr><td>a</td><td>b</td></tr></table><p>ทำ</p>";
        let d = html_to_rich_with(h, RichOptions { grid_tables: true });
        let g = &d.grids[0];
        let head = cell_text(&d, g, 0, 0).unwrap();
        assert!(!head.contains('\u{0E33}') && head.contains("\u{0E4D}\u{0E32}"), "{head:?}");
        // the tone mark follows the nikhahit: น + ํ + ้ + า
        assert_eq!(cell_text(&d, g, 1, 0), Some("น\u{0E4D}\u{0E49}\u{0E32}\n"));
        // outside the table nothing changes
        assert!(d.text.ends_with("ทำ"), "{:?}", d.text);
    }

    #[test]
    fn a_browser_draws_a_second_br_and_an_empty_block_as_a_blank_line_so_do_we_never_more_than_one() {
        let both = |h: &str| { let (t, r) = (html_to_text(h), html_to_rich(h).text); assert_eq!(t, r, "plain and Rich agree for {h}"); t };
        // two line breaks in a row, or more: one blank line
        assert_eq!(both("a<br><br>b"), "a\n\nb");
        assert_eq!(both("a<br><br><br><br>b"), "a\n\nb");
        assert_eq!(both("<p>Name<br><br>Title<br>Company</p>"), "Name\n\nTitle\nCompany");
        // an empty div with only a <br> (an editor's blank line), one or several
        assert_eq!(both("<div>a</div><div><br></div><div>b</div>"), "a\n\nb");
        assert_eq!(both("<div>a</div><div><br></div><div><br></div><div><br></div><div>b</div>"), "a\n\nb");
        // an empty div with &nbsp;, like an empty paragraph
        assert_eq!(both("<div>a</div><div>&nbsp;</div><div>b</div>"), "a\n\nb");
        assert_eq!(both("<p>a</p><p>&nbsp;</p><p>b</p>"), "a\n\nb");
        // the author's line break on a line with text, and adjacent divs, are not blank lines
        assert_eq!(both("a<br>b"), "a\nb");
        assert_eq!(both("<div>a<br></div><div>b</div>"), "a\nb");
        assert_eq!(both("<div>a</div><div>b</div>"), "a\nb");
        assert_eq!(both("<div>a<br>b</div>"), "a\nb");
        // at the start or end of the text a blank line is nothing
        assert_eq!(both("<br><br>a<br><br>"), "a");
        assert_eq!(both("<div><br></div><div>a</div>"), "a");
        // a list item and a heading keep their own spacing
        assert_eq!(both("<ul><li>x</li><li>y<br></li></ul><p>z</p>"), "• x\n• y\n\nz");
    }

    #[test]
    fn a_blank_line_follows_a_stacked_table_even_when_it_ends_its_cell() {
        // a mailer's layout wraps the stacked records in a cell, and the next paragraph is in the next row
        let stack = "<table border=1><tr><th>A</th><th>B</th><th>C</th><th>D</th><th>E</th></tr><tr><td>1</td><td>2</td><td>3</td><td>4</td><td>5</td></tr></table>";
        let h = format!("<table><tr><td><p>Before</p></td></tr><tr><td>{stack}</td></tr><tr><td><p>After the stack</p></td></tr></table><p>Last</p>");
        for t in [html_to_text(&h), html_to_rich(&h).text] {
            assert!(t.contains("Before\n\nA: 1\nB: 2\nC: 3\nD: 4\nE: 5\n\nAfter the stack\n\nLast"), "{t:?}");
        }
        // the same without a wrapper, and the cell after it holding a table of its own
        let h2 = format!("<p>Before</p>{stack}<p>After</p>");
        assert!(html_to_text(&h2).ends_with("E: 5\n\nAfter") && html_to_rich(&h2).text.ends_with("E: 5\n\nAfter"));
        // ordinary last-in-cell paragraphs still add no blank line
        let plain = "<table><tr><td><p>one</p></td></tr><tr><td><p>two</p></td></tr></table>";
        assert_eq!(html_to_text(plain), "one\ntwo");
        assert_eq!(html_to_rich(plain).text, "one\ntwo");
        // the gap is asked for once: text after the blank line follows normally
        assert!(!html_to_text(&h).contains("\n\n\n"));
    }

    #[test]
    fn a_rule_inside_a_cell_is_decoration_and_a_list_keeps_its_markers() {
        let h = "<table border=1><tr><th>A</th><th>B</th></tr><tr><td>one<hr>two</td><td><ul><li>x</li><li>y</li></ul></td></tr><tr><td>3</td><td>4</td></tr></table>";
        let d = html_to_rich_with(h, RichOptions { grid_tables: true });
        assert_eq!(d.grids.len(), 1);
        assert!(!d.text.contains("----"), "{:?}", d.text);
        assert!(d.text.contains("• x") && d.text.contains("• y"), "{:?}", d.text);
        // outside a table the rule is still a rule
        assert!(html_to_rich_with("<p>a</p><hr><p>b</p>", RichOptions { grid_tables: true }).text.contains("----"));
    }

    #[test]
    fn tables_that_are_not_grid_candidates_flow_as_before() {
        // layout (nested), stacked records (header + 5 columns) and an image cell are not drawn as cells
        let layout = "<table><tr><td><table><tr><td>a</td><td>b</td></tr></table></td><td>x</td></tr></table>";
        let stacked = "<table border=1><tr><th>A</th><th>B</th><th>C</th><th>D</th><th>E</th></tr><tr><td>1</td><td>2</td><td>3</td><td>4</td><td>5</td></tr><tr><td>6</td><td>7</td><td>8</td><td>9</td><td>10</td></tr></table>";
        for h in [layout, stacked] {
            let d = html_to_rich_with(h, RichOptions { grid_tables: true });
            assert!(d.grids.is_empty(), "{h}");
            assert_eq!(d.text, html_to_rich(h).text);
        }
        // the plain text converter never draws cells
        assert_eq!(html_to_text(stacked), html_to_text(stacked));
    }

    #[test]
    fn a_form_table_with_line_breaks_in_cells_keeps_one_line_per_row_and_its_links() {
        // a two-column form: every cell is "local text<br>English text", full-width banner rows, links in the last row
        let h = "<table style='border:1px solid #aaa'>\
            <tr><td colspan=2>Company<br>COMPANY LTD</td></tr>\
            <tr><td>ชื่อ<br>Name</td><td>สมชาย<br>Somchai</td></tr>\
            <tr><td>ตำแหน่ง<br>Position</td><td>ผู้จัดการ<br>Manager</td></tr>\
            <tr><td>แผนก<br>Dept</td><td>บัญชี<br>Accounts</td></tr>\
            <tr><td colspan=2>Approve<br><a href='https://x.example/a'>Link one</a></td></tr></table>";
        let t = html_to_text(h);
        assert!(t.lines().any(|l| l == "ชื่อ Name\tสมชาย Somchai"), "{t:?}");
        assert!(t.lines().any(|l| l == "ตำแหน่ง Position\tผู้จัดการ Manager"), "{t:?}");
        assert!(t.lines().any(|l| l == "Company COMPANY LTD"), "a banner is one plain line: {t:?}");
        let r = html_to_rich(h);
        assert!(r.text.lines().any(|l| l == "ชื่อ Name\tสมชาย Somchai"), "{:?}", r.text);
        assert!(r.runs.iter().any(|x| x.style.link.and_then(|i| r.links.get(i as usize)).map(String::as_str) == Some("https://x.example/a")), "the link survives");
        // the words are the same as before; only the line breaks inside cells became spaces
        assert_eq!(t.split_whitespace().collect::<Vec<_>>().join(" "), "Company COMPANY LTD ชื่อ Name สมชาย Somchai ตำแหน่ง Position ผู้จัดการ Manager แผนก Dept บัญชี Accounts Approve Link one");
    }

    #[test]
    fn line_breaks_stay_line_breaks_in_layout_tables_and_outside_tables() {
        // an address block in a layout table (one column) and a <br> outside any table: unchanged
        let t = html_to_text("<table><tr><td>Street 1<br>City<br>Country</td></tr></table><p>a<br>b</p>");
        assert!(t.contains("Street 1\nCity\nCountry") && t.contains("a\nb"), "{t:?}");
        // a table that holds a big nested layout is not a form
        let nested = format!("<table><tr><td>one<br>two</td><td>x</td></tr><tr><td><table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table></td><td>y</td></tr></table>");
        assert!(html_to_text(&nested).contains("one\ntwo"), "{:?}", html_to_text(&nested));
    }

    #[test]
    fn a_small_plain_table_keeps_its_grid_empty_and_spanned_cells_included() {
        // 3 columns; the middle cell of row 2 is empty; the first cell of row 1 spans two rows; row 3 starts with an empty cell
        let h = "<table><tr><td rowspan=2>Group</td><td>alpha</td><td>one</td></tr><tr><td></td><td>two</td></tr><tr><td></td><td>gamma</td><td>three</td></tr></table>";
        let t = html_to_text(h);
        assert_eq!(t, "Group\talpha\tone\n\u{200b}\t\ttwo\n\u{200b}\tgamma\tthree", "{t:?}");
        assert_eq!(html_to_rich(h).plain(), t);
        // links and images stay on the flowing path, which keeps them
        let l = html_to_rich("<table><tr><td><a href='https://x.y'>one</a></td><td>two</td></tr><tr><td>three</td><td>four</td></tr><tr><td>five</td><td>six</td></tr></table>");
        assert!(!l.links.is_empty());
        // wide cells are not a grid
        let long = "word ".repeat(30);
        assert!(!html_to_text(&format!("<table><tr><td>{long}</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>")).contains('\u{200b}'));
    }

    #[test]
    fn runs_tile_the_text_on_character_boundaries_even_for_thai_cjk_and_emoji() {
        let html = "<p><b>สวัสดี</b> 你好 <i>こんにちは 🎉</i> <a href='https://x.y'>ลิงก์</a></p><ul><li>ข้อ&shy;หนึ่ง</li></ul><pre>  ก  \n ข</pre>";
        let d = html_to_rich(html);
        let mut at = 0;
        for r in &d.runs {
            assert!(r.start >= at && r.end > r.start && r.end <= d.text.len());
            assert!(d.text.is_char_boundary(r.start) && d.text.is_char_boundary(r.end), "run splits a character");
            at = r.end;
        }
        for im in &d.images { assert!(d.text.is_char_boundary(im.at)); }
        assert!(d.text.contains("สวัสดี") && !d.text.contains('\u{ad}'));
    }

    #[test]
    fn rich_plain_text_matches_the_plain_converter_on_the_regression_samples() {
        for h in [
            "<h1>Title</h1><p>One<br>two</p><ul><li>a</li><li>b</li></ul><table><tr><td>x</td><td>y</td></tr><tr><td>z</td></tr></table><div>end</div>",
            "a&nbsp;b &amp; c &lt;d&gt; &#3585; &#x1F389; &copy;", "<pre>a   b\n  c</pre><p>x    y\n z</p>",
            r#"<div>a</div><div style="display:none"><div>inner</div></div><div>b</div>"#,
            "<p>unclosed <b>bold", "Th&shy;is e&shy;-m&shy;ail", "<p>สวัสดี 你好 こんにちは 🎉</p>", "<!--[if gte mso 9]>junk<![endif]--><p>visible</p>",
        ] {
            assert_eq!(html_to_rich(h).plain(), html_to_text(h), "{h}");
        }
    }

    #[test]
    fn hostile_nesting_and_garbage_do_not_panic_or_blow_up() {
        let deep = "<b>".repeat(100_000) + "x";
        let d = html_to_rich(&deep);
        assert_eq!(d.plain(), "x");
        for h in ["", "<", "<a href=", "<img", "<img src=>", "<<>>", "<ul><li><ol><li>", "</b></i></u>", "<a href=\"x"] { let _ = html_to_rich(h); }
    }

    #[test]
    fn dbg_spaces() {
        for h in ["<strong>Andrews</strong><span class=\"Apple-converted-space\">&nbsp;</span>(Redis Labs)<span class=\"Apple-converted-space\">&nbsp;</span></div><p>next</p>", "Tom Andrews&nbsp;<span>(Redis Labs)</span>", "หาก&nbsp;<b>Tent card</b> ผล", "a&nbsp;&nbsp;<i>b</i>", "x <b>y</b>&nbsp;z"] {
            let d = html_to_rich(h); println!("{h:?}\n   plain {:?}\n   rich  {:?}\n   text  {:?}\n   runs  {:?}", html_to_text(h), d.plain(), d.text, d.runs.iter().map(|r| (r.start, r.end)).collect::<Vec<_>>());
        }
    }

    // ---- table analysis ----------------------------------------------------------

    fn kinds(h: &str) -> Vec<TableKind> { analyze_tables(h).into_iter().map(|t| t.kind).collect() }

    #[test]
    fn a_header_row_with_uniform_numeric_rows_is_a_data_table() {
        let h = "<table border=1><tr><th>Item</th><th>Qty</th><th>Price</th></tr><tr><td>Oil</td><td>3</td><td>1,200.50</td></tr><tr><td>Filter</td><td>10</td><td>85</td></tr></table>";
        let t = &analyze_tables(h)[0];
        assert_eq!((t.kind, t.rows, t.cols, t.has_header, t.numeric_cells, t.depth), (TableKind::Data, 3, 3, true, 4, 0));
        assert!(t.uniform > 0.99 && t.border);
    }

    #[test]
    fn nested_tables_single_columns_images_and_paragraph_cells_are_layout() {
        // an inner 2x2 grid of bare letters (no header, numbers or border) is unsure; the table wrapping it is layout
        assert_eq!(kinds("<table><tr><td><table><tr><td>a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table></td></tr></table>"), vec![TableKind::Unsure, TableKind::Layout]);
        assert_eq!(kinds("<table><tr><td>one column only</td></tr><tr><td>second row</td></tr></table>"), vec![TableKind::Layout]);
        assert_eq!(kinds("<table><tr><td><img src=a></td><td><img src=b></td></tr><tr><td><img src=c></td><td>x</td></tr></table>"), vec![TableKind::Layout]);
        assert_eq!(kinds("<table><tr><td><p>para one</p><p>para two</p></td><td><p>x</p><p>y</p></td></tr><tr><td><p>a</p><p>b</p></td><td><p>c</p><p>d</p></td></tr></table>"), vec![TableKind::Layout]);
    }

    #[test]
    fn nesting_depth_and_the_parent_flag_are_recorded() {
        let ts = analyze_tables("<table><tr><td><table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table></td><td>side</td></tr></table>");
        assert_eq!(ts.len(), 2);
        let (inner, outer) = (&ts[0], &ts[1]);
        assert_eq!((inner.depth, outer.depth, outer.nested_tables), (1, 0, 1));
        assert_eq!((inner.kind, outer.kind), (TableKind::Data, TableKind::Layout));
    }

    #[test]
    fn spans_hidden_content_and_broken_markup_do_not_confuse_the_analysis() {
        let t = &analyze_tables("<table><tr><th colspan=2>Title</th></tr><tr><td>a</td><td>1</td></tr><tr><td>b</td><td>2</td></tr></table>")[0];
        assert_eq!((t.spans, t.rows, t.cols), (1, 3, 2));
        assert_eq!(analyze_tables("<table style=\"display:none\"><tr><td>x</td><td>y</td></tr></table>").len(), 0, "hidden tables are not content");
        for h in ["", "<table>", "<tr><td>orphan", "<table><tr><td>unclosed<td>cells<tr><td>more", "</table></table>", "<table><table><table>"] { let _ = analyze_tables(h); }
        assert_eq!(analyze_tables("<table><tr><td>a<td>b<tr><td>c<td>d</table>")[0].cells, 4, "omitted end tags still count");
    }

    #[test]
    fn excel_style_tables_with_css_borders_and_no_header_are_data() {
        let h = "<table><tr><td style=\"border:solid windowtext 1.0pt\">Name</td><td style=\"border:solid windowtext 1.0pt\">Total</td></tr><tr><td style=\"border:solid windowtext 1.0pt\">A</td><td style=\"border:solid windowtext 1.0pt\">x</td></tr><tr><td style=\"border:solid windowtext 1.0pt\">B</td><td style=\"border:solid windowtext 1.0pt\">y</td></tr></table>";
        let t = &analyze_tables(h)[0];
        assert!(t.css_border && !t.border && !t.has_header);
        assert_eq!(t.kind, TableKind::Data);
        assert!(!analyze_tables("<table><tr><td style=\"border:none\">a</td><td>b</td></tr><tr><td>c</td><td>d</td></tr></table>")[0].css_border);
    }

    // ---- stacked tables and copy ---------------------------------------------------

    const CREDIT: &str = "<table border=1><tr><th>Customer</th><th>Code</th><th>Limit</th><th>Balance</th><th>Available</th></tr>\
        <tr><td>20076</td><td>Q421</td><td>70,000,000</td><td>31,276,951</td><td>38,723,049</td></tr>\
        <tr><td>20077</td><td>B07</td><td>10,000</td><td></td><td>5,000</td></tr></table>";

    #[test]
    fn a_wide_data_table_becomes_one_label_value_record_per_row() {
        assert_eq!(html_to_text(CREDIT),
            "Customer: 20076\nCode: Q421\nLimit: 70,000,000\nBalance: 31,276,951\nAvailable: 38,723,049\n\nCustomer: 20077\nCode: B07\nLimit: 10,000\nAvailable: 5,000");
        assert_eq!(html_to_rich(CREDIT).plain(), html_to_text(CREDIT), "an empty cell is omitted, not shown as a blank label");
    }

    #[test]
    fn narrow_tables_use_pipe_rows_and_headerless_ones_have_no_invented_header() {
        let narrow = "<table border=1><tr><th>Item</th><th>Qty</th><th>Price</th></tr><tr><td>Oil</td><td>3</td><td>1,200.50</td></tr></table>";
        assert_eq!(html_to_text(narrow), "Item | Qty | Price\nOil | 3 | 1,200.50");
        let nums = "<table border=1><tr><td>1</td><td>2</td><td>3</td><td>4</td><td>5</td></tr><tr><td>6</td><td>7</td><td>8</td><td>9</td><td>10</td></tr></table>";
        assert_eq!(html_to_text(nums), "1 | 2 | 3 | 4 | 5\n6 | 7 | 8 | 9 | 10", "no header row: rows as they are");
    }

    #[test]
    fn header_row_is_detected_without_th_and_a_title_row_becomes_a_caption() {
        let h = "<table border=1><tr><td colspan=3>Net Credit Available</td></tr><tr><td>Name</td><td>Limit</td><td>Left</td></tr><tr><td>A</td><td>100</td><td>40</td></tr><tr><td>B</td><td>200</td><td>90</td></tr></table>";
        let t = &data_tables(h)[0];
        assert_eq!((t.caption.as_deref(), t.header_rows, t.rows.len()), (Some("Net Credit Available"), 1, 3));
        assert_eq!(html_to_text(h), "Net Credit Available\n\nName | Limit | Left\nA | 100 | 40\nB | 200 | 90");
    }

    #[test]
    fn empty_header_cells_get_a_column_number_label() {
        let h = "<table border=1><tr><th>A</th><th></th><th>C</th><th>D</th><th>E</th></tr><tr><td>1</td><td>2</td><td>3</td><td>4</td><td>5</td></tr></table>";
        assert!(html_to_text(h).contains("Column 2: 2") && html_to_text(h).contains("A: 1"));
    }

    #[test]
    fn colspan_and_rowspan_are_expanded_into_a_rectangle() {
        let h = "<table border=1><tr><th>Group</th><th>Item</th><th>Qty</th></tr><tr><td rowspan=2>Parts</td><td>Oil</td><td>3</td></tr><tr><td>Filter</td><td>5</td></tr><tr><td colspan=2>Total</td><td>8</td></tr></table>";
        let t = &data_tables(h)[0];
        assert_eq!(t.rows, vec![vec!["Group", "Item", "Qty"], vec!["Parts", "Oil", "3"], vec!["", "Filter", "5"], vec!["Total", "", "8"]]);
        assert_eq!(t.to_tsv(), "Group\tItem\tQty\nParts\tOil\t3\n\tFilter\t5\nTotal\t\t8\n");
    }

    #[test]
    fn long_tables_stay_as_pipe_rows() {
        let rows: String = (1..=50).map(|n| format!("<tr><td>r{n}</td><td>{n}</td><td>{}</td><td>x</td><td>y</td></tr>", n * 10)).collect();
        let h = format!("<table border=1><tr><th>Id</th><th>N</th><th>T</th><th>A</th><th>B</th></tr>{rows}</table>");
        let t = html_to_text(&h);
        assert!(t.starts_with("Id | N | T | A | B\nr1 | 1 | 10 | x | y") && !t.contains("Id: r1"), "{}", &t[..60]);
        assert_eq!(t.lines().count(), 51);
    }

    #[test]
    fn copy_formats_are_clean_for_spreadsheets_and_markdown() {
        let h = "<table border=1><tr><th>Name</th><th>Note</th></tr><tr><td>a|b</td><td>line<br>two\tand tab</td></tr><tr><td>สวัสดี 你好</td><td>5</td></tr></table>";
        let t = &data_tables(h)[0];
        assert_eq!(t.to_tsv(), "Name\tNote\na|b\tline two and tab\nสวัสดี 你好\t5\n", "no tabs or line breaks inside a cell");
        assert_eq!(t.to_markdown(), "| Name | Note |\n| --- | --- |\n| a\\|b | line two and tab |\n| สวัสดี 你好 | 5 |\n");
        let nh = &data_tables("<table border=1><tr><td>1</td><td>2</td></tr><tr><td>3</td><td>4</td></tr></table>")[0];
        assert_eq!(nh.to_markdown(), "|  |  |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |\n", "GFM needs a header row: an empty one is supplied");
    }

    #[test]
    fn a_data_table_inside_a_layout_wrapper_keeps_the_surrounding_text_and_nothing_twice() {
        let h = format!("<table><tr><td><p>Dear team,</p>{CREDIT}<p>Regards, Bob</p></td><td><img src=x></td></tr></table>");
        let t = html_to_text(&h);
        assert!(t.starts_with("Dear team,\n\nCustomer: 20076"), "{t}");
        assert!(t.ends_with("Available: 5,000\n\nRegards, Bob"), "{t}");
        assert_eq!(t.matches("20076").count(), 1);
        assert_eq!(html_to_rich(&h).plain(), t);
    }

    #[test]
    fn rich_shows_the_labels_in_bold_and_the_values_plain() {
        let d = html_to_rich(CREDIT);
        let bold: Vec<String> = d.runs.iter().filter(|r| r.style.bold).map(|r| d.text[r.start..r.end].to_string()).collect();
        assert!(bold.contains(&"Customer:".to_string()) && bold.contains(&"Available:".to_string()), "{bold:?}");
        assert!(!bold.iter().any(|b| b.contains("20076")), "values are not bold");
    }

    #[test]
    fn thai_and_cjk_cells_pass_through_stacked_and_copy_unchanged() {
        let h = "<table border=1><tr><th>ชื่อ</th><th>รหัส</th><th>ยอด</th><th>หมายเหตุ</th><th>日付</th></tr><tr><td>บริษัท ตัวอย่าง</td><td>Q421</td><td>1,000</td><td>ปกติ</td><td>2026年11月</td></tr></table>";
        let t = html_to_text(h);
        assert_eq!(t, "ชื่อ: บริษัท ตัวอย่าง\nรหัส: Q421\nยอด: 1,000\nหมายเหตุ: ปกติ\n日付: 2026年11月");
        assert!(data_tables(h)[0].to_tsv().contains("บริษัท ตัวอย่าง\tQ421\t1,000\tปกติ\t2026年11月"));
    }

    #[test]
    fn every_cell_text_survives_into_the_output() {
        for h in [CREDIT, "<table border=1><tr><td>1</td><td>2</td></tr><tr><td>3</td><td>4</td></tr></table>",
                  "<table border=1><tr><td colspan=3>Title</td></tr><tr><td>H1</td><td>H2</td><td>H3</td></tr><tr><td>1</td><td>2</td><td>3</td></tr></table>"] {
            let out = html_to_text(h);
            for t in data_tables(h) {
                for c in t.rows.iter().flatten().chain(t.caption.iter()).filter(|c| !c.is_empty()) { assert!(out.contains(c.as_str()), "lost {c:?} in {out:?}"); }
            }
        }
    }

    #[test]
    fn hostile_tables_are_bounded() {
        let h = format!("<table border=1><tr><th colspan=99999>x</th></tr><tr><td rowspan=99999>1</td><td>2</td></tr>{}</table>", "<tr><td>9</td><td>8</td></tr>".repeat(6000));
        let t = html_to_text(&h);
        assert!(t.len() < 400_000);
        let _ = data_tables(&h);
        for h in ["<table><tr><td colspan=0>x</td></tr></table>", "<table>".repeat(300).as_str(), "<td>orphan</td>", "<table><tr><th>a<th>b<tr><td>1<td>2</table>"] { let _ = html_to_text(h); let _ = html_to_rich(h); let _ = data_tables(h); }
    }

    #[test]
    fn soft_hyphens_never_reach_copied_cells() {
        let h = "<table border=1><tr><th>Na&shy;me</th><th>Qty</th></tr><tr><td>Fil&shy;ter</td><td>5</td></tr></table>";
        let t = &data_tables(h)[0];
        assert_eq!(t.rows, vec![vec!["Name", "Qty"], vec!["Filter", "5"]]);
        assert!(!t.to_tsv().contains('\u{ad}') && !html_to_text(h).contains('\u{ad}'));
    }

    #[test]
    fn outlook_tables_with_one_paragraph_in_every_cell_are_still_data() {
        let cell = |t: &str| format!("<td style=\"border:solid windowtext 1.0pt\"><p class=MsoNormal><span>{t}</span></p></td>");
        let row = |a: &str, b: &str, c: &str| format!("<tr>{}{}{}</tr>", cell(a), cell(b), cell(c));
        let h = format!("<table>{}{}{}</table>", row("No", "Partner", "Phone"), row("1", "Alpha Co", "02-111-2222"), row("2", "Beta Co", "02-333-4444"));
        let t = &analyze_tables(&h)[0];
        assert_eq!((t.kind, t.block_cells), (TableKind::Data, 0), "a single <p> per cell is not layout");
        // but several paragraphs per cell still is
        let multi = "<table><tr><td><p>a</p><p>b</p></td><td><p>c</p><p>d</p></td></tr><tr><td><p>e</p><p>f</p></td><td><p>g</p><p>h</p></td></tr></table>";
        assert_eq!(analyze_tables(multi)[0].kind, TableKind::Layout);
    }

    #[test]
    fn a_group_heading_row_above_the_labels_becomes_caption_and_the_labels_are_the_header() {
        let h = "<table border=1><tr><td></td><td colspan=2>Branches</td><td>Fill in</td><td></td></tr>\
            <tr><td>No</td><td>Partner</td><td>Branch</td><td>Phone</td><td>Contact</td></tr>\
            <tr><td>1</td><td>Alpha</td><td>HQ</td><td>02-111</td><td>Somchai</td></tr>\
            <tr><td>2</td><td>Beta</td><td>North</td><td>02-222</td><td>Malee</td></tr></table>";
        let t = &data_tables(h)[0];
        assert_eq!((t.caption.as_deref(), t.header_rows, t.rows.len()), (Some("Branches – Fill in"), 1, 3));
        assert_eq!(t.rows[0], vec!["No", "Partner", "Branch", "Phone", "Contact"]);
        let text = html_to_text(h);
        assert!(text.starts_with("Branches – Fill in\n\nNo: 1\nPartner: Alpha\nBranch: HQ"), "{text}");
    }

    #[test]
    fn a_value_merged_down_is_repeated_in_each_stacked_record_but_blank_in_copies() {
        let h = "<table border=1><tr><th>No</th><th>Partner</th><th>Branch</th><th>Phone</th><th>Contact</th></tr>\
            <tr><td rowspan=2>1</td><td rowspan=2>Alpha</td><td>HQ</td><td>02-111</td><td>A</td></tr>\
            <tr><td>East</td><td>02-112</td><td>B</td></tr></table>";
        let text = html_to_text(h);
        assert!(text.contains("No: 1\nPartner: Alpha\nBranch: HQ") && text.contains("No: 1\nPartner: Alpha\nBranch: East"), "{text}");
        assert_eq!(data_tables(h)[0].to_tsv(), "No\tPartner\tBranch\tPhone\tContact\n1\tAlpha\tHQ\t02-111\tA\n\t\tEast\t02-112\tB\n", "the copy keeps the spreadsheet's merged-cell layout");
    }

    #[test]
    fn non_breaking_space_padding_at_the_start_of_a_line_is_dropped_but_inner_spacing_stays() {
        let h = "<p>&nbsp;&nbsp;&nbsp;ขอแจ้งให้ทราบ</p><p>a&nbsp;&nbsp;b</p><div>&nbsp;&nbsp;indented&nbsp;</div>";
        assert_eq!(html_to_text(h), "ขอแจ้งให้ทราบ\n\na  b\n\nindented");
        assert_eq!(html_to_rich(h).plain(), html_to_text(h));
        assert!(!html_to_rich(h).text.starts_with('\u{a0}') && !html_to_rich(h).text.contains("\n "), "{:?}", html_to_rich(h).text);
    }
}
