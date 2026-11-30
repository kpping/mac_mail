//! Looser rewrap rule, measured only: plain with <mailto:..>/<http..> tokens dropped vs HTML text, by 6-char gram coverage.
use mail_parser::{MessageParser, PartType};
use std::collections::HashSet;
fn key(t: &str) -> Vec<char> { t.chars().filter(|c| !c.is_whitespace() && !c.is_ascii_punctuation() && *c != '\u{200b}' && *c != '\u{feff}').collect() }
fn strip_links(t: &str) -> String {
    let mut out = String::new(); let mut rest = t;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let low: String = tail.chars().take(8).collect::<String>().to_ascii_lowercase();
        match tail.find('>') { Some(j) if (low.starts_with("<mailto:") || low.starts_with("<http")) && j < 600 => rest = &tail[j + 1..], _ => { out.push('<'); rest = &tail[1..]; } }
    }
    out.push_str(rest); out
}
fn grams(k: &[char]) -> HashSet<&[char]> { if k.len() < 6 { HashSet::new() } else { k.windows(6).collect() } }
fn cover(a: &HashSet<&[char]>, b: &HashSet<&[char]>) -> f64 { if a.is_empty() { 1.0 } else { a.iter().filter(|g| b.contains(*g)).count() as f64 / a.len() as f64 } }
fn lines(t: &str) -> usize { t.lines().filter(|l| !l.trim().is_empty()).count() }
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let (mut seen, mut strict, mut loose) = (0, 0, 0);
    let mut buckets = [0usize; 5]; // plain->html coverage of the switched ones: >=1.0, >=.995, >=.99, >=.98, below
    let mut ex = vec![]; let mut worst: Vec<(f64, i64)> = vec![];
    let only: Option<i64> = std::env::var("ONLY").ok().and_then(|x| x.parse().ok());
    for id in 1..=st.max_id().unwrap() {
        if only.is_some_and(|o| o != id) { continue; }
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let t = |idx: &[u32], h: bool| idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, h) { (PartType::Text(t), false) => Some(t.to_string()), (PartType::Html(x), true) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        let (plain, html) = (t(&m.text_body, false), t(&m.html_body, true));
        if plain.trim().is_empty() || html.is_empty() { continue; }
        seen += 1;
        let ht = mail_core::html_text::html_to_text(&html);
        let was = mail_core::render::rewrapped(plain.trim(), ht.trim());
        if was { strict += 1; continue; }
        if plain.lines().any(|l| l.trim_start().starts_with('>')) { continue; }
        let ps = strip_links(&plain);
        if lines(&ps) <= lines(&ht) { continue; }
        let (kp, kh) = (key(&ps), key(&ht));
        if kp.len() < 40 { continue; }
        let (gp, gh) = (grams(&kp), grams(&kh));
        let (p2h, h2p) = (cover(&gp, &gh), cover(&gh, &gp));
        if only.is_some() { println!("id {id}: plain->html {p2h:.4}, html->plain {h2p:.4}, lines plain {} html {}", lines(&ps), lines(&ht)); }
        if p2h >= 0.98 && h2p >= 0.90 {
            loose += 1;
            let b = if p2h >= 1.0 { 0 } else if p2h >= 0.995 { 1 } else if p2h >= 0.99 { 2 } else { 3 };
            buckets[b] += 1;
            if ex.len() < 12 { ex.push(id); }
            worst.push((p2h, id));
        }
    }
    worst.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!("both parts {seen}; strict rule {strict}; additional under the looser rule {loose}");
    println!("plain->html coverage of the additional ones: =100% {}, >=99.5% {}, >=99% {}, >=98% {}", buckets[0], buckets[1], buckets[2], buckets[3]);
    println!("examples {ex:?}\nlowest coverage (cov, id): {:?}", &worst[..worst.len().min(8)]);
}
