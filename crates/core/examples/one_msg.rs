//! Diagnose one message: cargo run --example one_msg -- STORE ID
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let id: i64 = a[2].parse().unwrap();
    let raw = st.raw(id).unwrap();
    let r = mail_core::render::render(&raw).unwrap();
    println!("subject: {} | body from html: {} | body bytes {}", r.subject, r.body_from_html, r.body.len());
    {
        use mail_parser::{MessageParser, PartType};
        let m = MessageParser::default().parse(&raw).unwrap();
        let t = |idx: &[u32], h: bool| idx.iter().filter_map(|&i| match (&m.parts[i as usize].body, h) { (PartType::Text(t), false) => Some(t.to_string()), (PartType::Html(x), true) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        let (plain, html) = (t(&m.text_body, false), t(&m.html_body, true));
        let ht = mail_core::html_text::html_to_text(&html);
        println!("plain {} chars, {} paragraphs; html text {} chars; has <table: {}", plain.chars().count(), plain.split("\n\n").filter(|x| !x.trim().is_empty()).count(), ht.chars().count(), html.to_ascii_lowercase().contains("<table"));
        let words = |t: &str| -> std::collections::HashSet<String> { t.split_whitespace().map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()).filter(|w| w.chars().count() >= 3 && !w.chars().all(|c| c.is_ascii_digit())).collect() };
        let (pw, hw) = (words(&plain), words(&ht));
        println!("plain words {} missing from html {}: {:?}", pw.len(), pw.difference(&hw).count(), pw.difference(&hw).take(10).collect::<Vec<_>>());
    }
    let h = mail_core::quotes::find_history(&r.body, &r.subject);
    println!("text history: {:?}", h.as_ref().map(|h| (h.hidden, h.summary())));
    let sc = mail_core::quotes::scan_segments(&r.body);
    println!("segments: {sc:?}");
    let rich = mail_core::render::rich_body(&raw);
    println!("rich history: {:?}", mail_core::quotes::compose_rich(&rich, &r.subject, &[]).map(|(_, c)| c.blocks));
    for (i, l) in r.body.lines().enumerate().filter(|(_, l)| l.starts_with("From:") || l.starts_with("Sent:") || l.starts_with("Subject:") || l.starts_with("To:")) { println!("{i}: {}", l.chars().take(90).collect::<String>()); }
}
