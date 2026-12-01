//! For the ids on stdin: id, hash of the text with all whitespace removed (plain and Rich). Content is never printed.
use mail_parser::{MessageParser, PartType};
use std::hash::{Hash, Hasher};
use std::io::BufRead;
fn h(s: &str) -> u64 { let mut x = std::collections::hash_map::DefaultHasher::new(); s.chars().filter(|c| !c.is_whitespace()).collect::<String>().hash(&mut x); x.finish() }
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    for l in std::io::stdin().lock().lines() {
        let id: i64 = l.unwrap().trim().parse().unwrap();
        let raw = st.raw(id).unwrap();
        let m = MessageParser::default().parse(&raw).unwrap();
        let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(x) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        println!("{id}\t{:x}\t{:x}", h(&mail_core::html_text::html_to_text(&html)), h(&mail_core::html_text::html_to_rich(&html).text));
    }
}
