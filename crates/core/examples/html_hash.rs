//! For every HTML message: id, an exact hash and a whitespace-free hash of what `html_to_text` and `html_to_rich` make of it, and how many blank
//! lines (a "\n\n") each has. Run before and after a change to a converter and compare; the whitespace-free hashes show whether content moved.
//! Prints no text. Reads only.
use mail_core::html_text::{html_to_rich, html_to_text};
use mail_parser::{MessageParser, PartType};
use std::hash::{Hash, Hasher};
fn h(s: &str) -> u64 { let mut x = std::collections::hash_map::DefaultHasher::new(); s.hash(&mut x); x.finish() }
fn nows(s: &str) -> String { s.chars().filter(|c| !c.is_whitespace()).collect() }
fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let max = mail_core::Store::open(&dir).unwrap().max_id().unwrap();
    let mut lines: Vec<(i64, String)> = std::thread::scope(|sc| {
        (0..n).map(|t| { let dir = dir.clone(); sc.spawn(move || {
            let st = mail_core::Store::open(&dir).unwrap();
            let mut out = Vec::new();
            let mut id = 1 + t as i64;
            while id <= max {
                if let Ok(raw) = st.raw(id) { if let Some(m) = MessageParser::default().parse(&raw) {
                    let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(x) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
                    if !html.is_empty() {
                        let (t, r) = (html_to_text(&html), html_to_rich(&html).text);
                        out.push((id, format!("{id}\t{:x}\t{:x}\t{:x}\t{:x}\t{}\t{}", h(&t), h(&r), h(&nows(&t)), h(&nows(&r)), t.matches("\n\n").count(), r.matches("\n\n").count())));
                    }
                } }
                id += n as i64;
            }
            out
        }) }).collect::<Vec<_>>().into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    lines.sort_by_key(|l| l.0);
    for (_, l) in lines { println!("{l}"); }
}
