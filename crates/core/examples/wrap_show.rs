use mail_parser::{MessageParser, PartType};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let raw = st.raw(a[2].parse().unwrap()).unwrap();
    let m = MessageParser::default().parse(&raw).unwrap();
    let t = |idx: &[u32], h: bool| idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, h) { (PartType::Text(t), false) => Some(t.to_string()), (PartType::Html(x), true) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
    let (p, h) = (t(&m.text_body, false), t(&m.html_body, true));
    let ht = mail_core::html_text::html_to_text(&h);
    let n: usize = a.get(3).and_then(|x| x.parse().ok()).unwrap_or(14);
    println!("=== PLAIN\n{}\n=== HTML TEXT\n{}", p.lines().take(n).collect::<Vec<_>>().join("\n"), ht.lines().take(n).collect::<Vec<_>>().join("\n"));
}
