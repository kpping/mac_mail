use mail_parser::MessageParser;
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let raw = st.raw(a[2].parse().unwrap()).unwrap();
    let m = MessageParser::default().parse(&raw).unwrap();
    let html = m.body_html(0).unwrap().into_owned();
    match html.find(a[3].as_str()) {
        Some(i) => { let s = html[..i].char_indices().rev().nth(60).map(|(p, _)| p).unwrap_or(0); println!("{}", html[s..].chars().take(260).collect::<String>()); }
        None => println!("not found"),
    }
}
