//! How many messages switch from the plain part to the HTML text under `render::rewrapped`, and do any lose words?
use mail_parser::{MessageParser, PartType};
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let (mut seen, mut flipped) = (0, 0);
    let mut ex: Vec<i64> = vec![];
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let t = |idx: &[u32], h: bool| idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, h) { (PartType::Text(t), false) => Some(t.to_string()), (PartType::Html(x), true) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        let (plain, html) = (t(&m.text_body, false), t(&m.html_body, true));
        if plain.trim().is_empty() || html.is_empty() { continue; }
        seen += 1;
        let ht = mail_core::html_text::html_to_text(&html);
        if mail_core::render::rewrapped(plain.trim(), ht.trim()) { flipped += 1; if ex.len() < 12 { ex.push(id); } }
    }
    println!("both parts {seen}; switch to HTML text (same content, same paragraphs, plain wrapped inside them): {flipped}; examples {ex:?}");
}
