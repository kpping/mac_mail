//! Messages where the HTML now wins over a cell-per-paragraph plain text: how many, and are words lost?
use mail_parser::{MessageParser, PartType};
use std::collections::HashSet;
fn words(t: &str) -> HashSet<String> { t.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).filter(|w| w.chars().count() >= 3 && !w.chars().all(|c| c.is_ascii_digit())).collect() }
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let (mut seen, mut flipped, mut lossy) = (0, 0, 0);
    let mut ex: Vec<(i64, usize, usize, f64)> = vec![];
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let t = |idx: &[u32], h: bool| idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, h) { (PartType::Text(t), false) => Some(t.to_string()), (PartType::Html(x), true) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        let (plain, html) = (t(&m.text_body, false), t(&m.html_body, true));
        if plain.trim().is_empty() || html.is_empty() { continue; }
        seen += 1;
        let ht = mail_core::html_text::html_to_text(&html);
        let dt = !mail_core::html_text::data_tables(&html).is_empty();
        let any = html.to_ascii_lowercase().contains("<table");
        let old = mail_core::render::choose_body_with_tables(&plain, &ht, dt);
        let new = mail_core::render::choose_body_full(&plain, &ht, dt, any);
        if old == new { continue; }
        flipped += 1;
        let (pw, hw) = (words(&plain), words(&ht));
        let miss = pw.difference(&hw).count();
        let frac = if pw.is_empty() { 0.0 } else { miss as f64 / pw.len() as f64 };
        if frac > 0.15 { lossy += 1; }
        if ex.len() < 8 { ex.push((id, pw.len(), miss, frac)); }
    }
    println!("messages with both parts {seen}: HTML now wins in {flipped}; of those >15% of plain words missing from the HTML text: {lossy}");
    println!("examples (id, plain words, missing, fraction): {ex:?}");
}
