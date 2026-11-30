//! Counts only: where the visual variety in HTML mail comes from (font sizes/families, spacing, fake line breaks, widths).
use mail_parser::{MessageParser, PartType};
use std::collections::{BTreeMap, BTreeSet};

fn count(h: &str, needle: &str) -> usize { h.matches(needle).count() }

/// all values of a CSS property found in style attributes/blocks, e.g. "font-size:12px" -> "12px"
fn values<'a>(h: &'a str, prop: &str) -> Vec<&'a str> {
    let mut v = vec![]; let mut from = 0;
    while let Some(p) = h[from..].find(prop) {
        let at = from + p; from = at + prop.len();
        let before_ok = at == 0 || !h.as_bytes()[at - 1].is_ascii_alphanumeric() && h.as_bytes()[at - 1] != b'-';
        let rest = h[from..].trim_start();
        if before_ok && rest.starts_with(':') {
            let val = &rest[1..]; let end = val.find([';', '"', '\'', '}']).unwrap_or(val.len().min(40));
            v.push(val[..end].trim());
        }
    }
    v
}

/// runs of 3+ <br> in a row (optionally with whitespace/nbsp between)
fn br_runs(h: &str) -> usize {
    let (mut runs, mut cur, mut i) = (0, 0, 0);
    let b = h.as_bytes();
    while i < b.len() {
        if h[i..].starts_with("<br") { cur += 1; i += h[i..].find('>').map(|e| e + 1).unwrap_or(3); }
        else if b[i].is_ascii_whitespace() { i += 1; }
        else if h[i..].starts_with("&nbsp;") { i += 6; }
        else { if cur >= 3 { runs += 1; } cur = 0; i += h[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1); }
    }
    if cur >= 3 { runs += 1; }
    runs
}

fn empty_blocks(h: &str) -> usize {
    let mut n = 0;
    for tag in ["p", "div"] {
        let open = format!("<{tag}"); let close = format!("</{tag}>");
        let mut from = 0;
        while let Some(p) = h[from..].find(&open) {
            let at = from + p; from = at + open.len();
            if !matches!(h.as_bytes().get(from), Some(b' ' | b'>' | b'\n' | b'\t' | b'\r')) { continue; }
            let Some(gt) = h[at..].find('>') else { break };
            let inner = &h[at + gt + 1..];
            let Some(c) = inner.find(&close) else { continue };
            let content = inner[..c].replace("&nbsp;", "").replace("<br>", "").replace("<br/>", "").replace("<br />", "").replace("<o:p>", "").replace("</o:p>", "");
            if content.trim().is_empty() && !content.contains('<') { n += 1; }
        }
    }
    n
}

fn px(v: &str) -> Option<f64> {
    let v = v.trim().trim_end_matches("!important").trim();
    if let Some(n) = v.strip_suffix("px") { n.trim().parse().ok() } else if let Some(n) = v.strip_suffix("pt") { n.trim().parse::<f64>().ok().map(|x| x * 1.333) } else { None }
}

fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let mut msgs = 0u64;
    let mut has: BTreeMap<&str, u64> = BTreeMap::new();
    let mut sizes_hist: BTreeMap<usize, u64> = BTreeMap::new();
    let mut fam_hist: BTreeMap<usize, u64> = BTreeMap::new();
    let mut size_values: BTreeMap<String, u64> = BTreeMap::new();
    let mut tiny = 0u64; let mut huge = 0u64;
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(h) => Some(h.to_ascii_lowercase()), _ => None }).collect::<Vec<_>>().join("\n");
        if html.trim().is_empty() { continue; }
        msgs += 1;
        let mut flag = |k: &'static str, c: bool| { if c { *has.entry(k).or_default() += 1; } };
        let fs = values(&html, "font-size");
        let fam = values(&html, "font-family");
        let distinct_sizes: BTreeSet<String> = fs.iter().map(|s| s.replace(' ', "")).collect();
        let distinct_fam: BTreeSet<String> = fam.iter().map(|s| s.split(',').next().unwrap_or("").trim().trim_matches(['"', '\'']).to_string()).collect();
        *sizes_hist.entry(distinct_sizes.len().min(8)).or_default() += 1;
        *fam_hist.entry(distinct_fam.len().min(6)).or_default() += 1;
        for s in &distinct_sizes { *size_values.entry(s.clone()).or_default() += 1; }
        let pxs: Vec<f64> = fs.iter().filter_map(|v| px(v)).collect();
        if pxs.iter().any(|&p| p < 10.0) { tiny += 1; }
        if pxs.iter().any(|&p| p > 24.0) { huge += 1; }
        flag("inline font-size", !fs.is_empty());
        flag("inline font-family", !fam.is_empty());
        flag("line-height", !values(&html, "line-height").is_empty());
        flag("margin", !values(&html, "margin").is_empty() || !values(&html, "margin-top").is_empty() || !values(&html, "margin-bottom").is_empty());
        flag("padding", !values(&html, "padding").is_empty());
        flag("<font> tag", html.contains("<font"));
        flag("<font size=…>", html.contains("<font") && html.contains(" size="));
        flag("<center>", html.contains("<center"));
        flag("align= attribute", html.contains(" align="));
        flag("text-align", !values(&html, "text-align").is_empty());
        flag("fixed width >= 500px (style or attr)", values(&html, "width").iter().filter_map(|v| px(v)).any(|p| p >= 500.0) || html.contains("width=\"6") || html.contains("width=\"7") || html.contains("width=\"8") || html.contains("width=\"5"));
        flag("min-width", !values(&html, "min-width").is_empty());
        flag("runs of 3+ <br>", br_runs(&html) > 0);
        flag("empty <p>/<div> (spacers)", empty_blocks(&html) > 0);
        flag("<style> block", html.contains("<style"));
        flag("MsoNormal (Word/Outlook)", html.contains("msonormal"));
        flag("3+ distinct font sizes", distinct_sizes.len() >= 3);
        flag("3+ distinct font families", distinct_fam.len() >= 3);
        flag("<pre>/<code>/<tt>", html.contains("<pre") || html.contains("<code") || html.contains("<tt"));
        let _ = count(&html, "<p");
        if id % 10000 == 0 { eprintln!("{id}"); }
    }
    let pct = |a: u64| a as f64 * 100.0 / msgs as f64;
    println!("HTML messages: {msgs}");
    let mut v: Vec<_> = has.iter().collect(); v.sort_by(|a, b| b.1.cmp(a.1));
    for (k, n) in v { println!("  {k:<44} {n:>6} ({:.1}%)", pct(*n)); }
    println!("tiny text (<10px) in {tiny} ({:.1}%), huge (>24px) in {huge} ({:.1}%)", pct(tiny), pct(huge));
    println!("distinct font sizes per message (0..8+): {sizes_hist:?}");
    println!("distinct first font families per message (0..6+): {fam_hist:?}");
    let mut sv: Vec<_> = size_values.into_iter().collect(); sv.sort_by(|a, b| b.1.cmp(&a.1)); sv.truncate(14);
    println!("most common font-size values (messages): {sv:?}");
}
