//! Raw message -> what a reading pane shows. Plain text only: remote content is never loaded.
use crate::compose::Mailbox;
use mail_parser::{Address, MessageParser, MimeHeaders, PartType};

/// Display cap, so a multi-megabyte text body cannot stall the text view.
pub const BODY_CAP: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub name: String,
    pub content_type: String,
    pub size: usize,
}

/// A URL of the plain text that the Text tab can collapse to a placeholder such as `<shop.example/…>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextLink {
    /// Byte range in `Rendered::text_raw` that is replaced: the URL, with the `<` `>` the sender put round it when there are both.
    pub start: usize,
    pub end: usize,
    /// The URL itself (inside that range).
    pub url: (usize, usize),
    /// What the placeholder shows: the host (and port), after any `user@`.
    pub host: String,
    /// The address has a `user@` part before the host: the classic disguise (`https://paypal.com@evil.example/…`).
    pub userinfo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Rendered {
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    /// Unix seconds, 0 if the message has no usable Date.
    pub date: i64,
    pub body: String,
    pub truncated: bool,
    /// True when the body text came from the HTML part (the sender's plain text was missing, junk, or flattened a table).
    pub body_from_html: bool,
    /// The message's `text/plain` part(s), decoded (transfer encoding, charset) and only lightly tidied (`tidy_plain`: the ends of the text
    /// and of every line trimmed, runs of blank lines cut to one). No choosing the HTML instead, no changes inside a line, indentation
    /// kept. What the Text tab shows. Empty when `has_plain` is false.
    pub text_raw: String,
    /// False when the message has no `text/plain` part at all (HTML only).
    pub has_plain: bool,
    /// URLs in `text_raw` the Text tab shows as a short placeholder until clicked (see `find_text_links`).
    pub text_links: Vec<TextLink>,
    /// Real attachments only: images embedded in the HTML body (Content-ID) are not listed.
    pub attachments: Vec<Attachment>,
    /// How many embedded (inline) parts were left out of `attachments`.
    pub inline_parts: usize,
    /// For replies: structured addresses and threading ids.
    pub from_list: Vec<Mailbox>,
    pub to_list: Vec<Mailbox>,
    pub cc_list: Vec<Mailbox>,
    pub reply_to_list: Vec<Mailbox>,
    /// With angle brackets, e.g. "<abc@host>". Empty if the message has none.
    pub message_id: String,
    pub references: Vec<String>,
}

/// How much raw source the Source tab shows. The structure outline and headers are always complete.
pub const SOURCE_CAP: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceView {
    /// MIME tree, one part per line, indented by nesting depth.
    pub structure: String,
    /// Headers and body exactly as stored (lossy UTF-8 for display), capped at `SOURCE_CAP` bytes.
    pub raw: String,
    pub truncated: bool,
    pub total_bytes: usize,
}

impl SourceView {
    /// What the Source tab shows, as one string.
    pub fn text(&self) -> String {
        let note = if self.truncated { format!("\n\n[showing the first {} KB of {} KB]", SOURCE_CAP / 1024, self.total_bytes.div_ceil(1024)) } else { String::new() };
        format!("MIME structure\n{}\n\nSource ({} bytes)\n{}{}", self.structure, self.total_bytes, self.raw, note)
    }
}

fn describe(p: &mail_parser::MessagePart<'_>) -> String {
    let ct = p.content_type().map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or(""))).unwrap_or_else(|| "text/plain (default)".into());
    let mut out = ct;
    if let Some(cs) = p.content_type().and_then(|c| c.attribute("charset")) { out += &format!("; charset={cs}"); }
    if let Some(e) = p.content_transfer_encoding() { out += &format!("; {e}"); }
    if let Some(d) = p.content_disposition() { out += &format!("; {}", d.ctype()); }
    if let Some(n) = p.attachment_name() { out += &format!("; name=\"{n}\""); }
    if let Some(c) = p.content_id() { out += &format!("; cid=<{c}>"); }
    if !matches!(p.body, PartType::Multipart(_)) { out += &format!("; {} bytes", p.len()); }
    out
}

fn walk(m: &mail_parser::Message<'_>, id: usize, depth: usize, out: &mut String, seen: &mut usize) {
    *seen += 1;
    if *seen > 2000 { return; } // a hostile message cannot make this run forever
    let Some(p) = m.parts.get(id) else { return };
    out.push_str(&format!("{}{}\n", "  ".repeat(depth + 1), describe(p)));
    match &p.body {
        PartType::Multipart(children) => for &c in children { walk(m, c as usize, depth + 1, out, seen); },
        PartType::Message(_) => out.push_str(&format!("{}(embedded message)\n", "  ".repeat(depth + 2))),
        _ => {}
    }
}

pub fn source_view(raw: &[u8]) -> SourceView {
    let mut structure = String::new();
    match MessageParser::default().parse(raw) {
        Some(m) => { let mut seen = 0; walk(&m, 0, 0, &mut structure, &mut seen); if structure.is_empty() { structure.push_str("  (empty)\n"); } }
        None => structure.push_str("  (not a parseable message)\n"),
    }
    let structure = structure.trim_end().to_string();
    let truncated = raw.len() > SOURCE_CAP;
    let shown = &raw[..raw.len().min(SOURCE_CAP)];
    SourceView { structure, raw: String::from_utf8_lossy(shown).replace('\r', ""), truncated, total_bytes: raw.len() }
}

/// The data tables of a message (from its HTML), in reading order, for "copy table".
pub fn message_tables(raw: &[u8]) -> Vec<crate::html_text::TableData> {
    let Some(m) = MessageParser::default().parse(raw) else { return vec![] };
    let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(h) => Some(h.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
    if html.is_empty() { vec![] } else { crate::html_text::data_tables(&html) }
}

/// Largest embedded image we will hand to the system image decoder.
pub const IMAGE_CAP: usize = 8 * 1024 * 1024;

/// The document the Rich tab shows: the HTML if there is any (styled), otherwise the plain text as one style.
pub fn rich_body(raw: &[u8]) -> crate::html_text::RichDoc { rich_body_with(raw, crate::html_text::RichOptions::default()) }

/// As `rich_body`, with options (data tables as real cells).
pub fn rich_body_with(raw: &[u8], opts: crate::html_text::RichOptions) -> crate::html_text::RichDoc {
    use crate::html_text::{html_to_rich_with, RichDoc, Run, Style};
    let Some(m) = MessageParser::default().parse(raw) else { return RichDoc::default() };
    let join = |idx: &[u32], want_html: bool| -> String {
        idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, want_html) {
            (PartType::Text(t), false) => Some(t.to_string()),
            (PartType::Html(h), true) => Some(h.to_string()),
            _ => None,
        }).collect::<Vec<_>>().join("\n")
    };
    let html = join(&m.html_body, true);
    if !html.trim().is_empty() {
        let doc = html_to_rich_with(&html, opts);
        if !doc.text.trim().is_empty() { return doc; }
    }
    let plain = join(&m.text_body, false);
    let text: String = crate::textnorm::normalize_text(&plain.chars().take(BODY_CAP).collect::<String>());
    let len = text.len();
    RichDoc { runs: if len > 0 { vec![Run { start: 0, end: len, style: Style::default() }] } else { vec![] }, text, ..Default::default() }
}

/// An embedded image by Content-ID: only PNG, JPEG or GIF, only up to `IMAGE_CAP`, only when the message really
/// carries it. Returns (mime type, bytes).
pub fn inline_image(raw: &[u8], cid: &str) -> Option<(String, Vec<u8>)> {
    let m = MessageParser::default().parse(raw)?;
    let want = cid.trim().trim_start_matches("cid:").trim_matches(['<', '>']);
    let part = m.parts.iter().find(|p| p.content_id().map(|c| c.trim_matches(['<', '>'])) == Some(want))?;
    let ct = part.content_type()?;
    let mime = format!("{}/{}", ct.ctype().to_ascii_lowercase(), ct.subtype().unwrap_or("").to_ascii_lowercase());
    if !matches!(mime.as_str(), "image/png" | "image/jpeg" | "image/jpg" | "image/gif") { return None; }
    let data = part.contents();
    if data.is_empty() || data.len() > IMAGE_CAP { return None; }
    // trust the bytes, not the label: the header must match the claimed type
    let ok = match mime.as_str() { "image/png" => data.starts_with(b"\x89PNG\r\n\x1a\n"), "image/gif" => data.starts_with(b"GIF8"), _ => data.starts_with(&[0xFF, 0xD8, 0xFF]) };
    ok.then(|| (mime, data.to_vec()))
}

/// Plain-text alternatives generated by some clients (Outlook turns image alt text into endless repeats) are junk:
/// one word making up a large share of a long text is the tell.
fn looks_degenerate(t: &str) -> bool {
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.len() < 12 { return false; }
    let mut counts = std::collections::HashMap::<&str, usize>::new();
    for w in &words { *counts.entry(w).or_default() += 1; }
    let top = counts.values().copied().max().unwrap_or(0);
    top * 100 / words.len() >= 40
}

/// Prefer the sender's plain text, unless it is junk or only a stub ("view this email in your browser") next to a real HTML body.
pub fn choose_body(plain: &str, html_text: &str) -> String { choose_body_with_tables(plain, html_text, false) }

/// As `choose_body`. When the HTML holds a recognised data table, the sender's plain-text alternative has almost always
/// flattened it into loose lines (labels one per line, values run together), so the HTML-derived text, which lays the
/// table out as records, is used instead, unless it is far shorter than the plain text (then something else is going on).
pub fn choose_body_with_tables(plain: &str, html_text: &str, html_has_data_table: bool) -> String {
    choose_body_full(plain, html_text, html_has_data_table, false)
}

/// As above, and `html_has_table` (any table at all) lets the HTML win when the plain part is cell-per-paragraph
/// (Outlook writes every table cell as its own paragraph, with a blank line between).
pub fn choose_body_full(plain: &str, html_text: &str, html_has_data_table: bool, html_has_table: bool) -> String {
    let (p, h) = (plain.trim(), html_text.trim());
    if h.is_empty() { return if plain_is_markup(p) { crate::html_text::html_to_text(p).trim().to_string() } else { expand_inline_html(p) }; }
    if p.is_empty() { return h.to_string(); }
    // The sender put HTML source, or an unfilled template, in the plain-text slot: what it shows is not text. Use the HTML's text
    // (or, with no HTML part, the HTML source read as HTML).
    if plain_is_markup(p) || plain_is_broken_template(p) { return h.to_string(); }
    let stub = p.chars().count() < 120 && h.chars().count() > p.chars().count() * 4;
    let table_wins = html_has_data_table && h.chars().count() * 2 >= p.chars().count();
    let shredded = html_has_table && cell_per_paragraph(p) && h.chars().count() * 2 >= p.chars().count() && html_covers(p, h);
    if looks_degenerate(p) || stub || table_wins || shredded || rewrapped(p, h) { h.to_string() } else { expand_inline_html(plain) }
}

const HTML_TAGS: [&str; 40] = ["html", "head", "body", "div", "span", "p", "br", "hr", "table", "tbody", "thead", "tr", "td", "th", "a", "b", "i", "u", "em", "strong", "font",
    "img", "ul", "ol", "li", "h1", "h2", "h3", "h4", "h5", "h6", "center", "style", "script", "meta", "title", "link", "section", "blockquote", "pre"];

/// If an HTML tag (or comment) starts at byte `i`, the byte after it.
fn tag_end(s: &[u8], i: usize) -> Option<usize> {
    if s.get(i) != Some(&b'<') { return None; }
    if s[i..].starts_with(b"<!--") { return s[i..].windows(3).position(|w| w == b"-->").map(|e| i + e + 3); }
    if s[i..].len() > 9 && s[i..i + 9].eq_ignore_ascii_case(b"<!doctype") { return s[i..].iter().position(|c| *c == b'>').map(|e| i + e + 1); }
    let mut j = i + 1;
    if s.get(j) == Some(&b'/') { j += 1; }
    let start = j;
    while j < s.len() && s[j].is_ascii_alphanumeric() { j += 1; }
    let name = std::str::from_utf8(&s[start..j]).ok()?.to_ascii_lowercase();
    if name.is_empty() || !HTML_TAGS.contains(&name.as_str()) { return None; }
    // a tag name is followed by space, `/` or `>` (`<a@b.example>` is an address, `<p.` is not a tag)
    if !matches!(s.get(j), Some(b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>')) { return None; }
    s[j..].iter().take(4000).position(|c| *c == b'>').map(|e| j + e + 1)
}

/// (number of HTML tags, bytes they take) in the text.
fn count_tags(t: &str) -> (usize, usize) {
    let b = t.as_bytes();
    let (mut n, mut bytes, mut i) = (0, 0, 0);
    while i < b.len() {
        if b[i] == b'<' { if let Some(e) = tag_end(b, i) { n += 1; bytes += e - i; i = e; continue; } }
        i += 1;
    }
    (n, bytes)
}

/// The whole plain part is HTML source (a sender that put its HTML where the text belongs): it OPENS like an HTML document and holds a
/// good number of tags. Text with a snippet or a pasted block in it is not this (see `expand_inline_html`).
pub fn plain_is_markup(p: &str) -> bool {
    let head: String = p.trim_start().chars().take(12).collect::<String>().to_ascii_lowercase();
    let opens = ["<!--", "<!doctype", "<html", "<table", "<div", "<body", "<center", "<style", "<head", "<meta", "<p ", "<p>", "<span", "<font"].iter().any(|o| head.starts_with(o));
    opens && count_tags(p).0 >= 10
}

/// An unfilled template in the plain part: placeholders like `${name}` or `{{name}}`, literal entities (`&#8202;`, `&nbsp;`), and the
/// lines pushed far to the right by padding (a centred email layout written out as text). All of it together; any one alone is ordinary.
pub fn plain_is_broken_template(p: &str) -> bool {
    let lines: Vec<&str> = p.lines().filter(|l| !l.trim().is_empty()).collect();
    let indented = lines.iter().filter(|l| l.chars().take_while(|c| c.is_whitespace()).count() >= 40).count();
    let heavy_indent = indented >= 5 && indented * 2 >= lines.len();
    let placeholder = p.contains("${") || p.contains("{{");
    let entities = p.matches("&nbsp;").count() + p.matches("&#").count();
    heavy_indent && (placeholder || entities >= 3)
}

/// Long lines that are HTML source inside text that is otherwise fine (a survey table pasted into the plain part) are turned into text;
/// everything else is kept exactly. Short HTML lines (someone quoting a snippet) are left alone.
pub fn expand_inline_html(p: &str) -> String {
    if !p.contains('<') { return p.to_string(); }
    let mut out = String::with_capacity(p.len());
    let mut changed = false;
    for line in p.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        if body.len() >= 300 && !body.trim_start().starts_with('>') && count_tags(body).0 >= 8 {
            let text = crate::html_text::html_to_text(body);
            let text = text.trim();
            if !text.is_empty() { out.push_str(text); out.push_str(&line[body.len()..]); changed = true; continue; }
        }
        out.push_str(line);
    }
    if changed { out } else { p.to_string() }
}

/// The plain part says exactly what the HTML says (ignoring whitespace and ASCII punctuation) in the same paragraphs, but breaks
/// lines inside them: the sender's client wrapped it at a column limit (Thai has no spaces, so the break can fall mid-sentence
/// or even mid-word). The HTML keeps the paragraph whole, as the sender saw it. Plain parts with `>` quote markers stay,
/// because quote folding reads those.
pub fn rewrapped(p: &str, h: &str) -> bool {
    let key = |t: &str| -> String { t.chars().filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation() && *c != '\u{200b}' && *c != '\u{feff}').collect() };
    let shape = |t: &str| -> (usize, usize) {
        let (mut lines, mut paras, mut inside) = (0, 0, false);
        for l in t.lines() { if l.trim().is_empty() { inside = false } else { lines += 1; if !inside { paras += 1; inside = true } } }
        (lines, paras)
    };
    if p.lines().any(|l| l.trim_start().starts_with('>')) { return false; }
    let ((pl, pp), (hl, hp)) = (shape(p), shape(h));
    if pl > hl && pp == hp && key(p) == key(h) { return true; }
    // Looser: Outlook also adds `<mailto:..>` tokens and spacer lines. Every 6-character run of the plain text (links dropped,
    // whitespace and ASCII punctuation ignored) must occur in the HTML text, so nothing of the plain part is lost, and the plain
    // part must have at least two more lines (a difference in blank lines alone is not worth a switch).
    if pl < hl + 2 { return false; }
    let (kp, kh): (Vec<char>, Vec<char>) = (key(&strip_link_tokens(p)).chars().collect(), key(h).chars().collect());
    if kp.len() < 40 || kh.len() < 40 { return false; }
    let grams = |k: &[char]| -> std::collections::HashSet<Vec<char>> { k.windows(6).map(|w| w.to_vec()).collect() };
    let (gp, gh) = (grams(&kp), grams(&kh));
    gp.is_subset(&gh) && gh.iter().filter(|g| gp.contains(*g)).count() * 10 >= gh.len() * 9
}

/// Drop `<mailto:..>` and `<http..>` tokens, which some clients add after every address or link in the plain part.
fn strip_link_tokens(t: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(t.len()), t);
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let low: String = tail.chars().take(8).collect::<String>().to_ascii_lowercase();
        match tail.find('>') {
            Some(j) if (low.starts_with("<mailto:") || low.starts_with("<http")) && j < 600 => rest = &tail[j + 1..],
            _ => { out.push('<'); rest = &tail[1..]; }
        }
    }
    out.push_str(rest);
    out
}

/// The HTML text must hold (nearly) every word of the plain text, so switching to it never loses content.
fn html_covers(p: &str, h: &str) -> bool {
    let words = |t: &str| -> std::collections::HashSet<String> {
        t.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).filter(|w| w.chars().count() >= 3 && !w.chars().all(|c| c.is_ascii_digit())).collect()
    };
    let (pw, hw) = (words(p), words(h));
    pw.difference(&hw).count() * 100 <= pw.len() * 5
}

/// A plain text made mostly of one short line per paragraph: a table whose cells were written out one by one.
fn cell_per_paragraph(p: &str) -> bool {
    // paragraphs = runs of non-blank lines (line endings may be CRLF, blank lines may hold spaces)
    let (mut paras, mut short, mut lines_in, mut chars) = (0usize, 0usize, 0usize, 0usize);
    let mut close = |lines_in: &mut usize, chars: &mut usize, paras: &mut usize, short: &mut usize| {
        if *lines_in > 0 { *paras += 1; if *lines_in == 1 && *chars <= 40 { *short += 1; } }
        *lines_in = 0; *chars = 0;
    };
    for l in p.lines() {
        let t = l.trim();
        if t.is_empty() { close(&mut lines_in, &mut chars, &mut paras, &mut short); } else { lines_in += 1; chars += t.chars().count(); }
    }
    close(&mut lines_in, &mut chars, &mut paras, &mut short);
    paras >= 20 && short * 100 / paras >= 75
}

fn mailboxes(a: Option<&Address<'_>>) -> Vec<Mailbox> {
    let Some(a) = a else { return vec![] };
    a.iter().filter_map(|x| {
        let addr = x.address()?.to_string();
        Some(Mailbox { name: x.name().filter(|n| !n.is_empty()).map(String::from), addr })
    }).collect()
}

fn addrs(a: Option<&Address<'_>>) -> String {
    let Some(a) = a else { return String::new() };
    a.iter()
        .map(|x| match (x.name(), x.address()) {
            (Some(n), Some(e)) if !n.is_empty() => format!("{n} <{e}>"),
            (_, Some(e)) => e.to_string(),
            (Some(n), None) => n.to_string(),
            _ => String::new(),
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Space characters other than the ordinary one that the Text tab treats as one: no-break, Ogham, the en/em/thin family and the narrow
/// and medium ones. The ideographic space U+3000 is not among them: CJK text uses it as paragraph indentation.
fn space_like(c: char) -> bool { matches!(c, '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}') }

/// Characters that draw nothing and that senders use as padding (preheaders of newsletters): a line made only of them is a blank line.
fn invisible(c: char) -> bool { matches!(c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{034f}' | '\u{00ad}') }

fn blank_line(l: &str) -> bool { l.chars().all(|c| c.is_whitespace() || invisible(c)) }

/// The part of a line that is never touched: its indentation and quote markers (`> > ` and the gap after the last `>`).
fn line_prefix_len(l: &str) -> usize {
    let b = l.as_bytes();
    let skip_ws = |mut i: usize| { while i < b.len() && (b[i] == b' ' || b[i] == b'\t') { i += 1; } i };
    let mut i = skip_ws(0);
    while i < b.len() && b[i] == b'>' { i = skip_ws(i + 1); }
    i
}

/// Character columns where a field starts after a gap of 2+ spaces, in an unquoted line (the indentation does not count).
fn field_starts(l: &str) -> Vec<usize> {
    if l.trim_start().starts_with('>') { return vec![]; }
    let chars: Vec<char> = l.chars().collect();
    let lead = chars.iter().take_while(|c| **c == ' ' || **c == '\t').count();
    let (mut out, mut gap) = (vec![], 0usize);
    for (i, c) in chars.iter().enumerate().skip(lead) { if *c == ' ' { gap += 1; } else { if gap >= 2 { out.push(i); } gap = 0; } }
    out
}

/// A list marker at the start of a line: `1.`, `2)`, `-`, `*`, `•`.
fn starts_with_marker(l: &str) -> bool {
    let t = l.trim_start();
    let first: Vec<char> = t.split("  ").next().unwrap_or("").chars().collect(); // characters, never bytes: the line may be any script
    matches!(first.as_slice(), ['-'] | ['*'] | ['•'] | ['–']) || (first.len() >= 2 && first.len() <= 4 && first[..first.len() - 1].iter().all(|c| c.is_ascii_digit()) && matches!(first.last(), Some('.' | ')')))
}

/// Which lines are part of an aligned block (3+ consecutive lines whose fields start at one column: a table, not prose): their spacing is
/// left exactly as sent. Numbered and bulleted lists (hanging indent after the marker) are not tables.
fn aligned_lines(lines: &[&str]) -> Vec<bool> {
    let starts: Vec<Vec<usize>> = lines.iter().map(|l| field_starts(l)).collect();
    let mut keep = vec![false; lines.len()];
    let mut i = 0;
    while i + 2 < lines.len() {
        if let Some(&col) = starts[i].iter().find(|c| starts[i + 1].contains(c) && starts[i + 2].contains(c)) {
            let mut j = i + 3;
            while j < lines.len() && starts[j].contains(&col) { j += 1; }
            if !(i..j).all(|k| starts_with_marker(lines[k])) { for k in i..j { keep[k] = true; } }
            i = j;
        } else { i += 1; }
    }
    keep
}

/// Runs of spaces and no-break spaces after the line's prefix become one space (tabs and other spaces are left alone).
fn collapse_inline(l: &str) -> String {
    let cut = line_prefix_len(l);
    let (prefix, rest) = l.split_at(cut);
    let mut out = String::with_capacity(l.len());
    out.push_str(prefix);
    let mut run = false;
    for c in rest.chars() {
        if c == ' ' || c == '\u{a0}' { if !run { out.push(' '); run = true; } } else { out.push(c); run = false; }
    }
    out
}

/// Most links collapsed in one message (more are left as they are: the placeholders must stay cheap to build).
const MAX_TEXT_LINKS: usize = 5000;
/// A placeholder shows at most this much of a host.
const HOST_SHOWN: usize = 60;

/// The `http(s)://` URLs of `t` that have something to hide (a path longer than `/`, a query or a fragment), for the Text tab to collapse.
/// A URL ends at a space, a `<`, `>` or `"`, at the first character that is not ASCII (text glued to the link), and loses trailing
/// punctuation and an unbalanced closing bracket. When the sender wrapped it in `<...>` the brackets are part of the replaced range.
/// A bare `https://host` and everything that is not http(s) (`mailto:` too) is left alone.
pub fn find_text_links(t: &str) -> Vec<TextLink> {
    let b = t.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 8 <= b.len() && out.len() < MAX_TEXT_LINKS {
        let scheme = if b[i..].len() >= 8 && b[i..i + 8].eq_ignore_ascii_case(b"https://") { 8 } else if b[i..].len() >= 7 && b[i..i + 7].eq_ignore_ascii_case(b"http://") { 7 } else { 0 };
        // a scheme only counts at the start of a word (not inside `xhttp://`)
        if scheme == 0 || (i > 0 && b[i - 1].is_ascii_alphanumeric()) { i += 1; continue; }
        let mut j = i + scheme;
        while j < b.len() && b[j].is_ascii() && !b[j].is_ascii_whitespace() && !matches!(b[j], b'<' | b'>' | b'"') { j += 1; }
        // trailing punctuation is the sentence's, not the address's
        loop {
            let Some(&last) = b[i..j].last() else { break };
            let open = |c: u8| b[i..j].iter().filter(|x| **x == c).count();
            let unbalanced = (last == b')' && open(b')') > open(b'(')) || (last == b']' && open(b']') > open(b'['));
            if matches!(last, b'.' | b',' | b';' | b':' | b'!' | b'?' | b'\'' | b'*') || unbalanced { j -= 1; } else { break; }
        }
        let url = &t[i..j];
        let rest = &url[scheme..];
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (authority, tail) = (&rest[..auth_end], &rest[auth_end..]);
        let (userinfo, host) = match authority.rfind('@') { Some(at) => (true, &authority[at + 1..]), None => (false, authority) };
        if host.is_empty() || tail.len() <= 1 { i = j.max(i + scheme); continue; } // nothing to hide, or no host to show
        let wrapped = i > 0 && b[i - 1] == b'<' && b.get(j) == Some(&b'>');
        let (start, end) = if wrapped { (i - 1, j + 1) } else { (i, j) };
        let shown: String = if host.chars().count() > HOST_SHOWN { host.chars().take(HOST_SHOWN).chain(std::iter::once('…')).collect() } else { host.to_string() };
        out.push(TextLink { start, end, url: (i, j), host: shown, userinfo });
        i = end;
    }
    out
}

/// A line that is only a URL, with or without the `<...>` a converter puts round it (an empty link label leaves exactly this).
fn url_only(l: &str) -> bool {
    let t = l.trim().trim_start_matches('<').trim_end_matches('>');
    (t.starts_with("http://") || t.starts_with("https://")) && !t.contains(char::is_whitespace)
}

/// Remove the indentation a paragraph (lines between blank lines) has in common from every line of it, so a block keeps its shape but sits at
/// the left margin: a heading alone in its paragraph loses all of its indent, code at 4, 4, 6 and 8 spaces becomes 0, 0, 2 and 4. A paragraph
/// holding an aligned block or a quoted line is left exactly as it was.
fn dedent_paragraphs(lines: &mut [String], keep: &[bool]) {
    let n = lines.len();
    let mut i = 0;
    while i < n {
        if blank_line(&lines[i]) { i += 1; continue; }
        let mut j = i;
        while j < n && !blank_line(&lines[j]) { j += 1; }
        let eligible = (i..j).all(|k| !keep[k] && !lines[k].trim_start().starts_with('>'));
        if eligible {
            let lead = |l: &str| l.chars().take_while(|c| *c == ' ' || *c == '\t').count();
            let common = (i..j).map(|k| lead(&lines[k])).min().unwrap_or(0);
            if common > 0 {
                for k in i..j {
                    let cut = lines[k].char_indices().nth(common).map_or(lines[k].len(), |(b, _)| b);
                    lines[k].drain(..cut);
                }
            }
        }
        i = j;
    }
}

/// Width of a line's indentation (spaces and tabs), as it will be after the single leading space is removed.
fn indent_of(l: &str) -> usize { if single_space(l) { 0 } else { l.chars().take_while(|c| *c == ' ' || *c == '\t').count() } }

/// One space of indentation and then text: a converter's leftover (a space followed by a tab or another space is real indentation).
fn single_space(l: &str) -> bool { let mut c = l.chars(); c.next() == Some(' ') && c.next().is_some_and(|x| x != ' ' && x != '\t') }

/// Indented lines with no indented line next to them (the line before and the one after are flush left, blank or missing): a paragraph indent,
/// a caption under a link, a centred leftover, not layout. Indentation that comes in a run of adjacent lines (code, a nested list, a signature)
/// is structure and is not listed. Quoted lines are not listed. Called after the common indentation of every paragraph is gone. The first
/// line of the text is trimmed whatever its indent, so it counts as flush left for its neighbours.
fn isolated_indents(lines: &[&str]) -> Vec<bool> {
    let first = lines.iter().position(|l| !blank_line(l));
    let ind = |i: usize| -> bool { Some(i) != first && i < lines.len() && !blank_line(lines[i]) && indent_of(lines[i]) > 0 };
    let mut out = vec![false; lines.len()];
    for i in 0..lines.len() {
        let l = lines[i];
        if blank_line(l) || indent_of(l) == 0 || l.trim_start().starts_with('>') { continue; }
        let prev = i > 0 && ind(i - 1);
        let next = ind(i + 1);
        if !prev && !next { out[i] = true; }
    }
    out
}

/// The light tidy of the Text tab, on the decoded plain text: line endings as `\n`; spaces at the end of every line removed; a single
/// space of indentation (a leftover of converters) removed; runs of spaces inside a line cut to one; lines holding only invisible padding
/// characters count as blank; blank lines at the top and bottom removed and any run of them cut to one (never more than two line breaks
/// in a row), the indentation each paragraph has in common removed (a block keeps its shape and sits at the left margin), the indentation of an
/// indented line that has no indented line next to it removed (a paragraph indent, a caption), and no blank line between two lines that are only a URL (a converter's artifact: the list of links stays one block). Indentation of two or more spaces, quote markers, tabs and aligned blocks (tables) are the sender's layout and stay.
pub fn tidy_plain(s: &str) -> String {
    // the other space characters (no-break, en, em, thin ...) are spaces here: runs of them are indentation or gaps like any other, and a
    // monospace view has no use for the difference (Word writes memo headers with a run of en spaces)
    let s: String = s.replace("\r\n", "\n").replace('\r', "\n").chars().map(|c| if space_like(c) { ' ' } else { c }).collect();
    let lines: Vec<&str> = s.split('\n').map(|l| l.trim_end()).collect();
    let keep = aligned_lines(&lines);
    // one space of indentation goes first, then the indentation each paragraph has in common, then a line indented alone between unindented ones
    let mut work: Vec<String> = lines.iter().enumerate().map(|(n, l)| if !keep[n] && single_space(l) { l[1..].to_string() } else { (*l).to_string() }).collect();
    dedent_paragraphs(&mut work, &keep);
    // removing a paragraph's common indent can leave one space (3 and 4 become 0 and 1): that is the converter's leftover again
    for (n, l) in work.iter_mut().enumerate() { if !keep[n] && single_space(l) { l.remove(0); } }
    let lone = { let refs: Vec<&str> = work.iter().map(String::as_str).collect(); isolated_indents(&refs) };
    let mut out = String::with_capacity(s.len());
    let (mut blank, mut prev_url) = (0usize, false);
    for (n, l) in work.iter().enumerate() {
        if blank_line(l) { blank += 1; continue; }
        let line: String = if keep[n] { l.clone() } else {
            // an indented line alone among flush-left ones is a paragraph indent, a caption or a centred leftover, not layout
            collapse_inline(if lone[n] { l.trim_start() } else { l })
        };
        let is_url = url_only(&line);
        if out.is_empty() {
            out.push_str(line.trim_start());
        } else {
            out.push('\n');
            if blank > 0 && !(prev_url && is_url) { out.push('\n'); }
            out.push_str(&line);
        }
        blank = 0;
        prev_url = is_url;
    }
    out
}

pub fn render(raw: &[u8]) -> Option<Rendered> {
    let m = MessageParser::default().parse(raw)?;
    // The plain and HTML alternatives, read separately so we can pick the better one.
    let text_of = |idx: &[u32], want_html: bool| -> String {
        idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, want_html) {
            (PartType::Text(t), false) => Some(t.to_string()),
            (PartType::Html(h), true) => Some(h.to_string()),
            _ => None,
        }).collect::<Vec<_>>().join("\n")
    };
    let plain = text_of(&m.text_body, false);
    let html = text_of(&m.html_body, true);
    let html_text = if html.is_empty() { String::new() } else { crate::html_text::html_to_text(&html) };
    let has_table = !html.is_empty() && !crate::html_text::data_tables(&html).is_empty();
    let has_any_table = !html.is_empty() && html.to_ascii_lowercase().contains("<table");
    let mut body = crate::textnorm::normalize_text(&choose_body_full(&plain, &html_text, has_table, has_any_table));
    let body_from_html = !html_text.trim().is_empty() && body == html_text.trim();
    let has_plain = m.text_body.iter().any(|&i| matches!(m.parts[i as usize].body, PartType::Text(_)));
    let mut text_raw = tidy_plain(&plain);
    let mut truncated = false;
    if text_raw.len() > BODY_CAP {
        let mut n = BODY_CAP;
        while !text_raw.is_char_boundary(n) { n -= 1; }
        text_raw.truncate(n);
        truncated = true;
    }
    let text_links = find_text_links(&text_raw);
    if body.len() > BODY_CAP {
        let mut n = BODY_CAP;
        while !body.is_char_boundary(n) { n -= 1; }
        body.truncate(n);
        truncated = true;
    }
    let is_inline = |a: &mail_parser::MessagePart<'_>| {
        a.content_id().is_some() && !a.content_disposition().is_some_and(|d| d.ctype().eq_ignore_ascii_case("attachment"))
    };
    let inline_parts = m.attachments().filter(|a| is_inline(a)).count();
    let attachments = m
        .attachments()
        .filter(|a| !is_inline(a))
        .map(|a| Attachment {
            name: a.attachment_name().unwrap_or("(unnamed)").to_string(),
            content_type: a
                .content_type()
                .map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or("")))
                .unwrap_or_default(),
            size: a.len(),
        })
        .collect();
    Some(Rendered {
        subject: crate::headers::repair(raw, "subject", m.subject().unwrap_or("")),
        from: addrs(m.from()),
        to: addrs(m.to()),
        cc: addrs(m.cc()),
        date: m.date().map(|d| d.to_timestamp()).unwrap_or(0),
        body,
        truncated,
        body_from_html,
        text_raw,
        has_plain,
        text_links,
        attachments,
        inline_parts,
        from_list: mailboxes(m.from()),
        to_list: mailboxes(m.to()),
        cc_list: mailboxes(m.cc()),
        reply_to_list: mailboxes(m.reply_to()),
        message_id: m.message_id().map(|i| format!("<{i}>")).unwrap_or_default(),
        references: m.references().as_text_list().map(|l| l.iter().map(|r| format!("<{r}>")).collect()).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A multipart/alternative message with these two parts.
    fn alt(plain: &str, html: &str) -> Vec<u8> {
        format!("From: a@x.example\r\nTo: b@x.example\r\nSubject: t\r\nMIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{plain}\r\n--b\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n--b--\r\n").into_bytes()
    }

    #[test]
    fn text_raw_is_the_plain_part_as_sent_with_only_a_light_tidy() {
        // HTML source, a template, padding, a tab, a quote: none of it is judged or rewritten, and indentation stays
        let plain = "\n\n  <div>hi</div>  \n\n\n\n    ${name} &nbsp;\n\tindented\n> quoted   \n\n\nlast  \n\n";
        let html = "<html><body><p>The real text</p></body></html>";
        let r = render(&alt(plain, html)).unwrap();
        assert!(r.has_plain);
        assert_eq!(r.text_raw, "<div>hi</div>\n\n    ${name} &nbsp;\n\tindented\n> quoted\n\nlast");
        // no plain part: nothing to show, and it says so
        let only = "From: a@x.example\r\nSubject: t\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>only html</p>\r\n";
        let r = render(only.as_bytes()).unwrap();
        assert!(!r.has_plain && r.text_raw.is_empty());
        // transfer encoding and charset are decoded
        let qp = "From: a@x.example\r\nSubject: t\r\nContent-Type: text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\ncaf=E9 =\r\nok\r\n";
        assert_eq!(render(qp.as_bytes()).unwrap().text_raw, "café ok");
    }

    fn links(t: &str) -> Vec<(String, String, bool)> {
        find_text_links(t).iter().map(|l| (t[l.start..l.end].to_string(), l.host.clone(), l.userinfo)).collect()
    }

    #[test]
    fn long_urls_are_found_with_their_host_and_the_sender_s_brackets() {
        let t = "See <https://www.shop.example/th/transport/?utm=abc&x=1> or https://a.example/p/q?r=1#frag now.";
        assert_eq!(links(t), vec![
            ("<https://www.shop.example/th/transport/?utm=abc&x=1>".to_string(), "www.shop.example".to_string(), false),
            ("https://a.example/p/q?r=1#frag".to_string(), "a.example".to_string(), false)]);
        // the brackets belong to the range only when both are there
        let l = &find_text_links("x <https://a.example/p y")[0];
        assert_eq!(&"x <https://a.example/p y"[l.start..l.end], "https://a.example/p");
        // the url range is inside, without brackets
        let t2 = "<https://a.example/p>";
        let l = &find_text_links(t2)[0];
        assert_eq!((&t2[l.url.0..l.url.1], l.start, l.end), ("https://a.example/p", 0, t2.len()));
    }

    #[test]
    fn urls_with_nothing_to_hide_and_other_schemes_are_left_alone() {
        for t in ["https://a.example", "https://a.example/", "http://a.example/", "mailto:x@a.example?subject=hello", "ftp://a.example/file", "see example.com/path", "xhttps://a.example/p", "https:///path", "http://"] {
            assert!(find_text_links(t).is_empty(), "{t}");
        }
        // a query alone is something to hide
        assert_eq!(links("https://a.example?x=1").len(), 1);
    }

    #[test]
    fn trailing_punctuation_brackets_quotes_and_glued_text_do_not_belong_to_the_url() {
        let ends = |t: &str| find_text_links(t).first().map(|l| t[l.url.0..l.url.1].to_string());
        assert_eq!(ends("(see https://a.example/p/q)."), Some("https://a.example/p/q".into()));
        assert_eq!(ends("https://a.example/wiki/Foo_(bar)."), Some("https://a.example/wiki/Foo_(bar)".into()), "a balanced bracket stays");
        assert_eq!(ends("go to https://a.example/p/q, then"), Some("https://a.example/p/q".into()));
        assert_eq!(ends("\"https://a.example/p\""), Some("https://a.example/p".into()));
        assert_eq!(ends("https://a.example/p?x=1!!"), Some("https://a.example/p?x=1".into()));
        // Thai text glued to the link ends it
        assert_eq!(ends("https://a.example/p/qคลิกเลย"), Some("https://a.example/p/q".into()));
        // two links on a line, and one at the very end of the text
        assert_eq!(find_text_links("https://a.example/1 https://b.example/2").len(), 2);
        assert_eq!(find_text_links("https://a.example/1").len(), 1);
    }

    #[test]
    fn a_user_part_is_never_taken_for_the_host_and_is_flagged() {
        let l = links("https://paypal.com@evil.example/login?x=1");
        assert_eq!(l, vec![("https://paypal.com@evil.example/login?x=1".to_string(), "evil.example".to_string(), true)]);
        let l = links("http://user:pw@host.example:8080/p");
        assert_eq!((l[0].1.as_str(), l[0].2), ("host.example:8080", true));
        assert_eq!(links("HTTPS://A.EXAMPLE/P")[0].1, "A.EXAMPLE", "the scheme is case-insensitive and the host is shown as written");
    }

    #[test]
    fn links_are_found_in_order_without_overlap_in_any_script_and_never_panic() {
        let t = "ลิงก์ https://a.example/ก\nhttps://b.example/x\n😀 https://c.example/y?z=1 <https://d.example/w>";
        let found = find_text_links(t);
        assert!(found.windows(2).all(|w| w[0].end <= w[1].start));
        assert!(found.iter().all(|l| t.is_char_boundary(l.start) && t.is_char_boundary(l.end) && l.start < l.end && l.start <= l.url.0 && l.url.1 <= l.end));
        for s in ["", "http", "https:/", "<https://", "<<<https://a.example/x>>>", "https://a.example/x>", "https://\u{200b}/x"] { let _ = find_text_links(s); }
        // the host is cut at a sensible length
        let long = format!("https://{}.example/p", "h".repeat(200));
        assert!(find_text_links(&long)[0].host.chars().count() <= 61);
    }

    #[test]
    fn render_lists_the_links_of_the_tidied_text() {
        let raw = "From: a@x.example\r\nSubject: t\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHi\r\n\r\n  <https://a.example/p/q?x=1>\r\n\r\n<https://a.example/r/s>\r\n";
        let r = render(raw.as_bytes()).unwrap();
        assert_eq!(r.text_raw, "Hi\n\n<https://a.example/p/q?x=1>\n<https://a.example/r/s>");
        assert_eq!(r.text_links.len(), 2);
        assert!(r.text_links.iter().all(|l| &r.text_raw[l.start..l.start + 1] == "<"));
    }

    #[test]
    fn tidy_plain_never_leaves_more_than_two_line_breaks_in_a_row_and_keeps_indentation() {
        assert_eq!(tidy_plain("a\r\n\r\n\r\n\r\nb"), "a\n\nb");
        assert_eq!(tidy_plain("a\n   \n\t\n \nb"), "a\n\nb", "lines of only spaces count as blank");
        assert_eq!(tidy_plain("a\r\rb"), "a\n\nb", "a lone CR is a line break");
        assert_eq!(tidy_plain("   \n  top\n    kept\n    kept too\n"), "top\n  kept\n  kept too", "the common indent goes, the structure under the first line stays");
        assert_eq!(tidy_plain(" \n\n \t"), "");
        assert_eq!(tidy_plain("x \u{a0}\n  y"), "x\ny", "a no-break space at the end of a line goes too, and a lone indent with it");
        for s in ["", "a", "a\n\nb", "  \n\n"] { assert_eq!(tidy_plain(&tidy_plain(s)), tidy_plain(s), "idempotent: {s:?}"); }
    }

    #[test]
    fn tidy_plain_cuts_inline_runs_and_one_space_of_indent_but_not_layout() {
        // runs inside a line, spaces and no-break spaces; tabs and the wide space stay
        assert_eq!(tidy_plain("a    b \u{a0} c\td  e\t\tf\u{3000}\u{3000}g"), "a b c\td e\t\tf\u{3000}\u{3000}g");
        // one space of indentation is a converter's leftover, two or more are layout
        assert_eq!(tidy_plain("x\n <https://a.example/>\n  kept\n    kept too"), "x\n<https://a.example/>\n  kept\n    kept too");
        // the indentation and quote markers are never touched, the rest of a quoted line is
        assert_eq!(tidy_plain("> >      deep   quote   text\n>    indented"), "> >      deep quote text\n>    indented");
        // an aligned block (a table) keeps its spacing, also a two-column one
        let table = "Name        Value\nalpha       1\nbeta        22\ngamma       333";
        assert_eq!(tidy_plain(&format!("Intro  text\n{table}\nafter  it")), format!("Intro text\n{table}\nafter it"));
        // a numbered list with a hanging indent is not a table
        assert_eq!(tidy_plain("1.      one   x\n2.      two\n3.      three"), "1. one x\n2. two\n3. three");
        // padding made only of invisible characters is blank
        assert_eq!(tidy_plain("a\n\u{200c}\u{200b} \u{a0}\n\n\u{34f}\u{ad}\nb"), "a\n\nb");
        // a space then a tab is indentation, not a single space; the result is stable
        assert_eq!(tidy_plain("a\n \tb\n \tc"), "a\n \tb\n \tc");
        assert_eq!(tidy_plain(&tidy_plain("x\n\t \tmail@example.com\ny")), tidy_plain("x\n\t \tmail@example.com\ny"));
        // the first line is trimmed whatever its indent, so a line under it is judged against no indent (stable in one pass)
        assert_eq!(tidy_plain("    title\n  second\nthird"), "title\nsecond\nthird");
        assert_eq!(tidy_plain(&tidy_plain("    title\n  second\nthird")), "title\nsecond\nthird");
        // each paragraph loses the indentation it has in common (the newsletter case: indented headings, one per paragraph)
        assert_eq!(tidy_plain("A\n\n          Section Title\n\n    Caption\n\nB"), "A\n\nSection Title\n\nCaption\n\nB");
        // a block keeps its shape relative to itself
        assert_eq!(tidy_plain("intro\n\n    a\n      b\n      b2\n    c\n\nend"), "intro\n\na\n  b\n  b2\nc\n\nend");
        // a whole message that is indented goes flush left
        assert_eq!(tidy_plain("    one\n    two\n\n      three\n      four"), "one\ntwo\n\nthree\nfour");
        // a paragraph that starts at the margin keeps the structure under it
        assert_eq!(tidy_plain("Title:\n    one\n    two\n      three\nafter"), "Title:\n    one\n    two\n      three\nafter");
        // quoted lines and aligned blocks are never dedented
        assert_eq!(tidy_plain("a\n\n>      deep\n>    less\n\nb"), "a\n\n>      deep\n>    less\n\nb");
        let table = "    Name        Value\n    alpha       1\n    beta        22";
        assert_eq!(tidy_plain(&format!("x\n\n{table}\n\ny")), format!("x\n\n{table}\n\ny"));
        // a caption under a link (the last line of a paragraph) and a single line in the middle: both alone, both go; a run of two stays
        assert_eq!(tidy_plain("Title\n( https://a.example/x )\n   Caption\n\nNext\n  mid\nend\n\nlist\n  one\n  two\nafter"), "Title\n( https://a.example/x )\nCaption\n\nNext\nmid\nend\n\nlist\n  one\n  two\nafter");
        // a paragraph indented 3 and 4 leaves one space after the common indent goes: it goes too
        assert_eq!(tidy_plain("h\n\n   a\n    b\n\nz"), "h\n\na\nb\n\nz");
        // stable in one pass
        for t in ["A\n\n          Section Title\n\n    Caption\n\nB", "    t\n  u\n      v\n\n  w\n x", "h\n    a\n\n    b\n  c\n\n      d"] {
            let once = tidy_plain(t);
            assert_eq!(tidy_plain(&once), once, "stable for {t:?}");
        }
        // a neighbour's single leading space goes too, so it does not make the indented line part of a run (stable in one pass)
        assert_eq!(tidy_plain("a\n    b\n c"), "a\nb\nc", "the neighbour's single space goes, so b is alone");
        assert_eq!(tidy_plain(&tidy_plain("a\n    b\n c\n\n      d\n e")), tidy_plain("a\n    b\n c\n\n      d\n e"));
        // an indented line alone between unindented ones loses its indent; a run of indented lines keeps it
        assert_eq!(tidy_plain("Dear all\n\n         lone note\nnext line"), "Dear all\n\nlone note\nnext line");
        assert_eq!(tidy_plain("    first of a paragraph\nwrapped\n\n    second paragraph\nwrapped again"), "first of a paragraph\nwrapped\n\nsecond paragraph\nwrapped again");
        assert_eq!(tidy_plain("code:\n    one\n    two\n      three\nafter"), "code:\n    one\n    two\n      three\nafter");
        assert_eq!(tidy_plain("a\n    b\n\n    c\nd"), "a\nb\n\nc\nd", "an indented line alone among flush ones goes");
        assert_eq!(tidy_plain("a\n>      quoted indent\nb"), "a\n>      quoted indent\nb");
        // a blank line between two URL-only lines is an artifact; between a URL and text it separates paragraphs
        assert_eq!(tidy_plain("Hi\n\n<https://a.example/x>\n\n<https://a.example/y>\nhttps://a.example/z\n\n\n<https://a.example/w>\n\nbye\n\nhttps://a.example/v\n\nmore"),
            "Hi\n\n<https://a.example/x>\n<https://a.example/y>\nhttps://a.example/z\n<https://a.example/w>\n\nbye\n\nhttps://a.example/v\n\nmore");
        // a line with a URL and other words is text, not a link line
        assert_eq!(tidy_plain("<https://a.example/x>\n\nsee https://a.example/y\n\n<https://a.example/z>"), "<https://a.example/x>\n\nsee https://a.example/y\n\n<https://a.example/z>");
        // Word writes a memo header with a run of en spaces; every kind of space counts as one, except the wide ideographic one
        assert_eq!(tidy_plain("วันที่\u{2002}\u{2002}\u{2002}\u{2002}1 ธันวาคม\n\nเรื่อง\u{2003}\u{2009}\u{202f}x"), "วันที่ 1 ธันวาคม\n\nเรื่อง x");
        assert_eq!(tidy_plain("a\u{3000}\u{3000}b"), "a\u{3000}\u{3000}b");
        // any script, a multi-byte first character, no panic
        let thai = "ที่  ข้อความ\nที่  ข้อความ\n·  x  y\nที่  ข้อความ";
        assert_eq!(tidy_plain(thai), "ที่ ข้อความ\nที่ ข้อความ\n· x y\nที่ ข้อความ", "prose with double spaces, not a table");
        // indentation made of no-break spaces is indentation (and the result is stable)
        assert_eq!(tidy_plain("a\n\u{a0}\u{a0}\u{a0}\u{a0}b  c\n    d"), "a\n    b c\n    d");
        let _ = tidy_plain("·\n·\n·\n😀  😀\n😀  😀\n😀  😀\nจำ  จำ");
        // nothing is lost: only spaces change
        let t = "Dear  all,\n\n   Please  see   below.\n  Thanks";
        let words = |x: &str| x.split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(words(&tidy_plain(t)), words(t));
    }

    #[test]
    fn html_source_in_the_plain_slot_shows_the_text_of_the_html_part() {
        // the sender's plain part is its HTML, comments and padding included
        let html = "<html><body><div><p>Your order has shipped</p><p>Thank you</p></div></body></html>";
        let junk = format!("<!-- Hidden Preheader : BEGIN -->\n<div style=\"display:none\">{}</div>\n<!-- HEADER BANNER : BEGIN -->\n{}", "&nbsp;&zwnj;".repeat(40), (0..12).map(|i| format!("<table width=\"600\"><tr><td style=\"color:#333\">cell {i}</td></tr></table>")).collect::<Vec<_>>().join("\n"));
        let r = render(&alt(&junk, html)).unwrap();
        assert!(r.body_from_html && r.body.contains("Your order has shipped") && !r.body.contains("<div") && !r.body.contains("Preheader"), "{}", r.body);
        // with no HTML part at all, the source is read as HTML
        let only = format!("From: a@x.example\r\nSubject: t\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{junk}\r\n");
        let r = render(only.as_bytes()).unwrap();
        assert!(r.body.contains("cell 3") && !r.body.contains("<td"), "{}", r.body);
    }

    #[test]
    fn an_unfilled_template_with_padding_yields_to_the_html_part() {
        let pad = " ".repeat(160);
        let plain = format!("{pad}96\n{}(${{logoDestination}})\n{pad}&#8202;\n{pad}Reminder about verification\n{pad}&#8202;\n{pad}Hi Ann, we need to check\n{pad}&#8202;\n{pad}Please visit our help center\n", " ".repeat(480));
        let html = "<html><body><p>Reminder about verification</p><p>Hi Ann, we need to check</p><p>Please visit our help center</p></body></html>";
        let r = render(&alt(&plain, html)).unwrap();
        assert!(r.body_from_html && !r.body.contains("${") && !r.body.contains("&#8202;"), "{}", r.body);
        assert!(r.body.lines().all(|l| l.len() - l.trim_start().len() < 40), "no padding left: {:?}", r.body);
    }

    #[test]
    fn a_survey_table_pasted_into_good_plain_text_becomes_text_and_the_rest_is_kept_as_written() {
        let table = format!("<table class='q'>{}</table>", (0..14).map(|i| format!("<tr><td style='padding-bottom: {i}px'>Question {i} about topic{i} and service{i} quality{i}</td><td>rate{i} between 1 and 5</td></tr>")).collect::<String>());
        let plain = format!("Dear Ann,\n\nWe would love to hear from you.\n\n{table}\n\nYours sincerely,\nThe team\n");
        let html = "<html><body><p>Dear Ann,</p><p>We would love to hear from you.</p><table><tr><td>Question 0</td></tr></table><p>Yours sincerely,</p></body></html>";
        let r = render(&alt(&plain, html)).unwrap();
        assert!(r.body.starts_with("Dear Ann,\n\nWe would love to hear from you.") && r.body.contains("Question 13") && !r.body.contains("<td") && !r.body.contains("<table"), "{}", r.body);
        assert!(r.body.ends_with("Yours sincerely,\nThe team"), "{:?}", r.body);
    }

    #[test]
    fn ordinary_plain_text_is_never_touched() {
        let snippet = "Try this:\n<div class=\"a\"><p>hello</p></div>\n<table><tr><td>x</td></tr></table>\nand ask <ann@x.example> or <mailto:ann@x.example> or <http://x.example/p>.\n";
        let html = "<p>Try this: <div>hello</div> and ask ann or ann or http://x.example/p.</p><p>x</p>";
        for plain in [snippet.to_string(),
                      format!("{}Shell: echo ${{HOME}} and {{{{name}}}} appear in code\n    indented code line\n", "Intro line\n"),
                      format!("{}\n{}\n", " ".repeat(60) + "CENTRED BANNER", " ".repeat(60) + "second centred line"),
                      "A short note.\nSecond line.\n".to_string()] {
            let r = render(&alt(&plain, html)).unwrap();
            assert!(!r.body_from_html || plain.trim().chars().count() < 30, "kept the sender's text: {plain:?} -> {:?}", r.body);
            assert!(r.body.contains(plain.lines().next().unwrap().trim()), "{:?}", r.body);
        }
        assert_eq!(expand_inline_html("short <b>bold</b> line\n"), "short <b>bold</b> line\n");
        assert!(!plain_is_markup(snippet) && !plain_is_broken_template(snippet));
    }

    #[test]
    fn a_plain_part_wrapped_by_the_sender_client_yields_to_the_html_paragraphs() {
        // Outlook wrapped the plain part after the comma (no space to break on); the HTML keeps one paragraph.
        let plain = "เรียน\r\n\r\nทีมงาน ขอส่งสรุปรายการทีมงาน,\r\nหัวหน้า รวมถึงสรุปผลรายการ\r\n\r\nขอบคุณ";
        let html = "เรียน\n\nทีมงาน ขอส่งสรุปรายการทีมงาน,หัวหน้า รวมถึงสรุปผลรายการ\n\nขอบคุณ";
        assert!(rewrapped(plain.trim(), html));
        assert_eq!(choose_body(plain, html), html);
        // different words: the plain part stays
        assert_eq!(choose_body(plain, &html.replace("ขอบคุณ", "ขอบใจ")), plain);
        // different paragraphs (html split in two): the plain part stays
        assert!(!rewrapped(plain.trim(), &html.replace("หัวหน้า", "\n\nหัวหน้า")));
        // quote markers are kept: quote folding reads them
        let quoted = "> a b c d\n> e f g h\n";
        assert!(!rewrapped(quoted, "a b c d e f g h"));
        // an unwrapped plain part is never touched
        assert!(!rewrapped("one line", "one line"));
    }

    #[test]
    fn a_wrapped_plain_part_with_link_tokens_and_spacer_lines_yields_to_the_html() {
        let plain = "เรียน คุณ\r\n\r\n\r\nรายงานรายการค้างในระบบ ขอให้ หัวหน้าทุกท่าน\r\nดำเนินการตรวจสอบ ให้ครบถ้วน\r\n\r\n\r\nE-mail: <mailto:a@x.co>\r\n\r\nขอบคุณมากครับ ทีมงาน\r\nฝ่ายบริการ";
        let html = "เรียน คุณ\n\nรายงานรายการค้างในระบบ ขอให้ หัวหน้าทุกท่านดำเนินการตรวจสอบ ให้ครบถ้วน\n\nE-mail:\n\nขอบคุณมากครับ ทีมงานฝ่ายบริการ";
        assert!(rewrapped(plain, html));
        assert_eq!(choose_body(plain, html), html);
        // plain holds a line the HTML lacks: it stays
        assert!(!rewrapped(&format!("{plain}\r\nสาขาตัวอย่าง โทร 000-111-222 ต่อ 5"), html));
        // only blank lines differ: it stays
        assert!(!rewrapped("เรียน คุณ ทีมงาน ฝ่ายบริการ ขอบคุณมากครับ ผู้จัดการ\n\n\nรายงานรายการค้างในระบบ ขอให้ดำเนินการ", "เรียน คุณ ทีมงาน ฝ่ายบริการ ขอบคุณมากครับ ผู้จัดการ\n\nรายงานรายการค้างในระบบ ขอให้ดำเนินการ"));
    }

    #[test]
    fn a_cell_per_paragraph_plain_text_yields_to_the_html_table_but_never_loses_words() {
        let cells: String = (0..30).map(|i| format!("<td>ช่อง{i}</td>")).collect();
        let html = format!("<html><body><p>intro text here</p><table><tr>{cells}</tr></table></body></html>");
        let plain: String = std::iter::once("intro text here".to_string()).chain((0..30).map(|i| format!("ช่อง{i}"))).collect::<Vec<_>>().join("\n\n");
        let raw = format!("From: a@x.com\r\nSubject: s\r\nContent-Type: multipart/alternative; boundary=A\r\n\r\n--A\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{plain}\r\n--A\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n--A--\r\n");
        let r = render(raw.as_bytes()).unwrap();
        assert!(r.body_from_html, "{}", r.body);
        assert!(r.body.lines().any(|l| l.contains("ช่อง0") && l.contains("ช่อง29")), "cells share a line: {}", r.body);
        // the same shape, but the plain part has words the HTML does not: keep the sender's plain text
        let extra: String = (0..30).map(|i| format!("\n\nเพิ่มเติม{i}")).collect();
        let raw2 = raw.replace("\r\n--A\r\nContent-Type: text/html", &format!("{extra}\r\n--A\r\nContent-Type: text/html"));
        assert!(!render(raw2.as_bytes()).unwrap().body_from_html);
    }

    #[test]
    fn multilingual_headers_and_body() {
        // Subject and display names are RFC 2047 encoded (Thai, Japanese); body is Chinese + emoji.
        let raw = "From: =?UTF-8?B?4Liq4Lih4LiK4Liy4Lii?= <somchai@example.co.th>\r\n\
                   To: =?UTF-8?B?55Sw5Lit5aSq6YOO?= <tanaka@example.jp>, plain@example.com\r\n\
                   Subject: =?UTF-8?B?4Lib4Lij4Liw4LiK4Li44Lih?= =?UTF-8?B?4LiZ4Li44LmJ4LiZ?=\r\n\
                   Date: Mon, 02 Mar 2026 10:30:00 +0700\r\n\
                   Content-Type: text/plain; charset=utf-8\r\n\r\n你好，世界 🎉\r\n".as_bytes();
        let r = render(raw).unwrap();
        assert_eq!(r.from, "สมชาย <somchai@example.co.th>");
        assert_eq!(r.to, "田中太郎 <tanaka@example.jp>, plain@example.com");
        assert_eq!(r.subject, "ประชุมนุ้น");
        assert!(r.body.contains("你好，世界 🎉"));
        assert_eq!(r.date, 1772422200);
    }

    #[test]
    fn legacy_charsets_decode() {
        let mut raw = b"From: a@x.com\r\nSubject: sj\r\nContent-Type: text/plain; charset=Shift_JIS\r\nContent-Transfer-Encoding: 8bit\r\n\r\n".to_vec();
        raw.extend_from_slice(&[0x93, 0xfa, 0x96, 0x7b, 0x8c, 0xea]);
        assert!(render(&raw).unwrap().body.contains("日本語"));
        // Thai in the old Windows/ISO charset (TIS-620 / windows-874): "สวัสดี"
        let mut thai = b"From: a@x.com\r\nSubject: t\r\nContent-Type: text/plain; charset=windows-874\r\nContent-Transfer-Encoding: 8bit\r\n\r\n".to_vec();
        thai.extend_from_slice(&[0xCA, 0xC7, 0xD1, 0xCA, 0xB4, 0xD5]);
        assert!(render(&thai).unwrap().body.contains("สวัสดี"));
    }

    #[test]
    fn html_only_mail_becomes_text_and_never_leaks_markup_or_scripts() {
        let raw = b"From: a@x.com\r\nSubject: h\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><head><style>p{color:red}</style></head><body><p>Hello <b>world</b></p><script>alert(1)</script><img src=\"https://tracker.example/p.gif\"></body></html>\r\n";
        let r = render(raw).unwrap();
        assert!(r.body.contains("Hello") && r.body.contains("world"), "{:?}", r.body);
        assert!(!r.body.contains('<') && !r.body.contains("alert(1)") && !r.body.contains("tracker.example"), "{:?}", r.body);
    }

    #[test]
    fn attachments_are_listed_not_inlined() {
        let raw = "From: a@x.com\r\nSubject: s\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nsee file\r\n--B\r\nContent-Type: application/pdf; name=\"report สรุป.pdf\"\r\nContent-Disposition: attachment; filename=\"report สรุป.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nSGVsbG8=\r\n--B--\r\n".as_bytes();
        let r = render(raw).unwrap();
        assert_eq!(r.body.trim(), "see file");
        assert_eq!(r.attachments.len(), 1);
        assert_eq!((r.attachments[0].name.as_str(), r.attachments[0].content_type.as_str()), ("report สรุป.pdf", "application/pdf"));
        assert_eq!(r.attachments[0].size, 5);
    }

    #[test]
    fn huge_body_is_capped_on_a_char_boundary() {
        let body = "ก".repeat(BODY_CAP); // 3 bytes per char: well over the cap
        let raw = format!("From: a@x.com\r\nSubject: big\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n");
        let r = render(raw.as_bytes()).unwrap();
        assert!(r.truncated && r.body.len() <= BODY_CAP);
        assert!(r.body.chars().all(|c| c == 'ก' || c.is_whitespace()), "must not cut a character in half");
    }

    #[test]
    fn garbage_does_not_panic() {
        for raw in [&b""[..], b"\x00\x01\x02", b"From: \r\n\r\n", b"Subject: =?UTF-8?B?!!!?=\r\n\r\nx"] {
            let _ = render(raw);
        }
    }

    // ---- choosing the body, inline parts ------------------------------------

    fn outlook_like() -> Vec<u8> {
        let junk = "คำอธิบาย: ".repeat(88);
        let html = format!("<html><body><p>Q431 รายงานสรุป W</p><v:shape alt=\"{junk}\"></v:shape><img src=\"cid:image001.png@x\" alt=\"{junk}\"><p>ขอแสดงความนับถือ</p></body></html>");
        format!("From: a@x.com\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=M\r\n\r\n\
--M\r\nContent-Type: multipart/related; boundary=R\r\n\r\n\
--R\r\nContent-Type: multipart/alternative; boundary=A\r\n\r\n\
--A\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nQ431 รายงานสรุป W\r\n{junk}\r\nขอแสดงความนับถือ\r\n\
--A\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n\
--A--\r\n\
--R\r\nContent-Type: image/png; name=\"image001.png\"\r\nContent-ID: <image001.png@x>\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n\
--R\r\nContent-Type: image/jpeg; name=\"image002.jpg\"\r\nContent-ID: <image002.jpg@x>\r\nContent-Disposition: inline; filename=\"image002.jpg\"\r\nContent-Transfer-Encoding: base64\r\n\r\n/9j/4AAQ\r\n\
--R--\r\n\
--M\r\nContent-Type: application/vnd.ms-excel; name=\"งาน.xlsx\"\r\nContent-Disposition: attachment; filename=\"งาน.xlsx\"\r\nContent-Transfer-Encoding: base64\r\n\r\nSGVsbG8=\r\n\
--M--\r\n").into_bytes()
    }

    #[test]
    fn junk_plain_alternative_is_replaced_by_the_html_text_and_inline_images_are_not_attachments() {
        let r = render(&outlook_like()).unwrap();
        assert_eq!(r.body, "Q431 รายงานสรุป W\n\nขอแสดงความนับถือ", "{:?}", r.body);
        assert!(!r.body.contains("คำอธิบาย"));
        assert_eq!(r.attachments.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["งาน.xlsx"], "only the real attachment is listed");
        assert_eq!(r.inline_parts, 2);
    }

    #[test]
    fn healthy_plain_text_is_kept_even_when_html_exists() {
        let raw = b"From: a@x.com\r\nSubject: s\r\nContent-Type: multipart/alternative; boundary=A\r\n\r\n--A\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello Bob,\r\n\r\nThe plain version has the exact wording the sender wrote, including a long enough body to not be mistaken for a stub message.\r\n--A\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hello Bob,</p><p>The HTML version says it differently and also contains a lot more words than the plain one so the length rule cannot be what keeps this test passing at all.</p>\r\n--A--\r\n";
        let r = render(raw).unwrap();
        assert!(r.body.contains("exact wording the sender wrote") && !r.body.contains("HTML version"), "{:?}", r.body);
    }

    #[test]
    fn stub_plain_text_next_to_a_real_html_body_uses_the_html() {
        let raw = b"From: a@x.com\r\nSubject: s\r\nContent-Type: multipart/alternative; boundary=A\r\n\r\n--A\r\nContent-Type: text/plain\r\n\r\nPlease view this email in a web browser.\r\n--A\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<h1>Weekly report</h1><p>Sales were up this week across every region, with the strongest growth in the northern provinces and in online orders overall.</p><ul><li>North +12%</li><li>South +4%</li></ul>\r\n--A--\r\n";
        let r = render(raw).unwrap();
        assert!(r.body.starts_with("Weekly report\n\nSales were up") && r.body.contains("• North +12%\n• South +4%"), "{:?}", r.body);
    }

    #[test]
    fn html_only_and_plain_only_still_work_and_junk_without_an_alternative_is_kept() {
        let html_only = render(b"From: a@x.com\r\nSubject: s\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>\xe0\xb8\xaa\xe0\xb8\xa7\xe0\xb8\xb1\xe0\xb8\xaa\xe0\xb8\x94\xe0\xb8\xb5 <b>world</b></p>").unwrap();
        assert_eq!(html_only.body, "สวัสดี world");
        let plain_only = render(b"From: a@x.com\r\nSubject: s\r\n\r\njust text\r\n").unwrap();
        assert_eq!(plain_only.body.trim(), "just text");
        let repetitive = "ha ".repeat(40);
        let only_junk = render(format!("From: a@x.com\r\nSubject: s\r\n\r\n{repetitive}\r\n").as_bytes()).unwrap();
        assert!(only_junk.body.contains("ha ha"), "with nothing better available the text is shown, not dropped");
    }

    #[test]
    fn degenerate_detection_is_not_triggered_by_normal_prose_or_short_text() {
        assert!(!looks_degenerate("the quick brown fox jumps over the lazy dog and then the dog sleeps while the fox runs far away"));
        assert!(!looks_degenerate("ha ha ha"), "too short to judge");
        assert!(looks_degenerate(&"คำอธิบาย: ".repeat(30)));
        assert!(!looks_degenerate("สวัสดีครับ ขอแจ้งกำหนดการประชุมคณะทำงานผู้จำหน่ายทางไกลผ่านทางวีดีโอคอลครั้งที่ 10 ในวันที่ 18 มกราคม 2567 เวลา 10.30 น."));
    }

    // ---- Source tab ---------------------------------------------------------

    #[test]
    fn source_view_shows_the_mime_tree_with_charsets_encodings_ids_and_sizes() {
        let v = source_view(&outlook_like());
        let lines: Vec<&str> = v.structure.lines().collect();
        assert_eq!(lines[0].trim(), "multipart/mixed");
        assert!(lines[1].starts_with("    multipart/related"), "{lines:?}");
        assert!(lines[2].starts_with("      multipart/alternative"));
        assert!(lines[3].starts_with("        text/plain; charset=utf-8") && lines[3].contains(" bytes"));
        assert!(lines[4].starts_with("        text/html; charset=utf-8"));
        assert!(lines[5].contains("image/png") && lines[5].contains("base64") && lines[5].contains("cid=<image001.png@x>"), "{}", lines[5]);
        assert!(lines.iter().any(|l| l.contains("attachment") && l.contains("name=\"งาน.xlsx\"")), "{lines:?}");
        assert!(v.raw.starts_with("From: a@x.com\nSubject: s\n"), "CRs are removed for display: {:?}", &v.raw[..40]);
        assert!(!v.truncated);
        assert!(v.text().starts_with("MIME structure\n") && v.text().contains("\n\nSource ("));
    }

    #[test]
    fn source_view_caps_huge_messages_but_keeps_the_structure_complete() {
        let big = "A".repeat(3 * SOURCE_CAP);
        let raw = format!("From: a@x.com\r\nSubject: big\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nhi\r\n--B\r\nContent-Type: application/octet-stream; name=\"x.bin\"\r\nContent-Disposition: attachment\r\n\r\n{big}\r\n--B--\r\n");
        let v = source_view(raw.as_bytes());
        assert!(v.truncated && v.raw.len() <= SOURCE_CAP && v.total_bytes == raw.len());
        assert!(v.structure.contains("x.bin"), "the structure outline is never truncated");
        assert!(v.text().contains("[showing the first 1024 KB of 3073 KB]"), "{}", &v.text()[v.text().len() - 60..]);
    }

    #[test]
    fn source_view_survives_garbage_and_8bit_data() {
        for raw in [&b""[..], b"\x00\xff\xfe", b"not a message at all", &[0xE0, 0xB8, 0xAA, b'\n', 0xFF][..], b"From: a@b.c\r\n\r\n\x80\x81"] {
            let v = source_view(raw);
            assert!(!v.structure.is_empty());
            let _ = v.text();
        }
    }

    // ---- rich body and embedded images ------------------------------------------

    #[test]
    fn rich_body_uses_the_html_for_the_outlook_message_and_marks_its_embedded_images() {
        let d = rich_body(&outlook_like());
        assert_eq!(d.plain(), "Q431 รายงานสรุป W\n\nขอแสดงความนับถือ", "junk plain alternative is not used");
        assert_eq!(d.images.len(), 1);
        assert_eq!(d.images[0].src, "cid:image001.png@x");
    }

    #[test]
    fn rich_body_falls_back_to_plain_text_as_one_style() {
        let d = rich_body(b"From: a@x.com\r\nSubject: s\r\n\r\nhello\r\nworld\r\n");
        assert_eq!(d.text, "hello\nworld", "line endings are normalised");
        assert_eq!(d.runs.len(), 1);
        assert_eq!(rich_body(b"").text, "");
    }

    fn with_png(cid_header: &str, ctype: &str, payload: &[u8]) -> Vec<u8> {
        let b64 = {
            const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut o = String::new();
            for c in payload.chunks(3) {
                let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
                for k in 0..4 { o.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); }
            }
            o
        };
        format!("From: a@x.com\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=R\r\n\r\n--R\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:pic@x\">\r\n--R\r\nContent-Type: {ctype}\r\n{cid_header}Content-Transfer-Encoding: base64\r\n\r\n{b64}\r\n--R--\r\n").into_bytes()
    }

    #[test]
    fn inline_image_returns_only_real_small_png_jpeg_gif_with_matching_bytes() {
        let png = [&b"\x89PNG\r\n\x1a\n"[..], &[0u8; 64][..]].concat();
        let ok = with_png("Content-ID: <pic@x>\r\n", "image/png", &png);
        let (mime, data) = inline_image(&ok, "cid:pic@x").unwrap();
        assert_eq!((mime.as_str(), data), ("image/png", png.clone()));
        assert!(inline_image(&ok, "pic@x").is_some() && inline_image(&ok, "<pic@x>").is_some(), "cid: prefix and brackets are optional");
        assert!(inline_image(&ok, "other@x").is_none(), "unknown id");
        // label says PNG but the bytes are not: refused
        assert!(inline_image(&with_png("Content-ID: <pic@x>\r\n", "image/png", b"not really a png file at all"), "pic@x").is_none());
        // types we do not decode
        for t in ["image/tiff", "image/svg+xml", "image/bmp", "application/pdf", "image/heic"] {
            assert!(inline_image(&with_png("Content-ID: <pic@x>\r\n", t, &png), "pic@x").is_none(), "{t}");
        }
        let jpg = [&[0xFF, 0xD8, 0xFF, 0xE0][..], &[0u8; 32][..]].concat();
        assert!(inline_image(&with_png("Content-ID: <pic@x>\r\n", "image/jpeg", &jpg), "pic@x").is_some());
        let big = [&b"\x89PNG\r\n\x1a\n"[..], &vec![0u8; IMAGE_CAP][..]].concat();
        assert!(inline_image(&with_png("Content-ID: <pic@x>\r\n", "image/png", &big), "pic@x").is_none(), "over the size cap");
    }

    #[test]
    fn the_reading_pane_subject_is_decoded_robustly() {
        let thai = "รายงานประจำวัน";
        let b = thai.as_bytes();
        let enc = |d: &[u8]| { const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"; let mut o = String::new(); for c in d.chunks(3) { let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32; for k in 0..4 { o.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); } } o };
        let raw = format!("From: a@x.com\r\nSubject: =?UTF-8?B?{}?=\r\n =?UTF-8?B?{}?=\r\n\r\nbody\r\n", enc(&b[..11]), enc(&b[11..]));
        assert_eq!(render(raw.as_bytes()).unwrap().subject, thai);
    }

    #[test]
    fn a_data_table_in_the_html_beats_the_senders_flattened_plain_text() {
        let table = "<table border=1><tr><th>Item</th><th>Count</th><th>Premium</th><th>Tax</th><th>Total</th></tr><tr><td>A</td><td>40</td><td>28,435.03</td><td>2,100.00</td><td>30,535.03</td></tr><tr><td>B</td><td>68</td><td>44,196.35</td><td>0.00</td><td>44,196.35</td></tr></table>";
        let raw = format!("From: a@x.com\r\nSubject: s\r\nContent-Type: multipart/alternative; boundary=A\r\n\r\n--A\r\nContent-Type: text/plain\r\n\r\nDear team, details below.\r\n Item\r\n Count\r\n Premium\r\n Tax\r\n Total\r\n A 40 28,435.03 2,100.00 30,535.03\r\n B 68 44,196.35 0.00 44,196.35\r\n--A\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Dear team, details below.</p>{table}\r\n--A--\r\n");
        let r = render(raw.as_bytes()).unwrap();
        assert!(r.body.contains("Item: A\nCount: 40\nPremium: 28,435.03") && r.body.contains("Item: B\nCount: 68"), "{}", r.body);
        // without a data table the sender's own plain text is still preferred
        let plain_only_diff = format!("From: a@x.com\r\nSubject: s\r\nContent-Type: multipart/alternative; boundary=A\r\n\r\n--A\r\nContent-Type: text/plain\r\n\r\nHello Bob, this is the plain version written by a person with enough words to not be a stub at all, really.\r\n--A\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Hello Bob, this is the HTML version which differs a little and has plenty of words too, so length is not the reason.</p>\r\n--A--\r\n");
        assert!(render(plain_only_diff.as_bytes()).unwrap().body.contains("plain version written by a person"));
        assert_eq!(choose_body_with_tables("a long plain text with several words in it here", "x", true), "a long plain text with several words in it here", "a tiny HTML text does not win just because it has a table");
    }
}
