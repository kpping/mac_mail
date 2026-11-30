//! Show the MIME structure of the first message whose subject contains a substring (no body text printed).
use mail_parser::{MessageParser, MimeHeaders, PartType};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let hit = if let Ok(id) = a[2].parse::<i64>() { st.list(None, 0, 1).unwrap().into_iter().map(|mut r| { r.id = id; r }).collect() } else { st.search_rows(&a[2], 5).unwrap() };
    for h in hit.iter().take(a.get(3).and_then(|n| n.parse().ok()).unwrap_or(1)) {
        let raw = st.raw(h.id).unwrap();
        let m = MessageParser::default().parse(&raw).unwrap();
        println!("id {} date {} size {} parts {}", h.id, h.date, raw.len(), m.parts.len());
        println!("html bodies: {:?}  text bodies: {:?}", m.html_body, m.text_body);
        for (i, p) in m.parts.iter().enumerate() {
            let ct = p.content_type().map(|c| format!("{}/{}", c.ctype(), c.subtype().unwrap_or(""))).unwrap_or_default();
            let kind = match &p.body { PartType::Text(_) => "text", PartType::Html(h) => { let n = h.matches("คำอธิบาย").count(); if n > 0 { println!("   (html part has {n} occurrences of 'คำอธิบาย')"); } "html" }, PartType::Binary(_) => "binary", PartType::InlineBinary(_) => "inline-binary", PartType::Message(_) => "message", PartType::Multipart(_) => "multipart" };
            println!("  part {i}: {ct:<28} {kind:<13} len {:>7}  disp {:?} cid {:?} name {:?}", p.len(), p.content_disposition().map(|d| d.ctype().to_string()), p.content_id(), p.attachment_name());
        }
        let r = mail_core::render::render(&raw).unwrap();
        println!("--- NEW renderer: body {} chars, 'คำอธิบาย' x{}, attachments {:?}, inline parts left out: {}", r.body.chars().count(), r.body.matches("คำอธิบาย").count(), r.attachments.iter().map(|a| (&a.name, a.size)).collect::<Vec<_>>(), r.inline_parts);
        println!("{}\n---", r.body);
        let text = m.body_text(0).map(|t| t.into_owned()).unwrap_or_default();
        println!("body_text length {} chars; 'คำอธิบาย' x{}", text.chars().count(), text.matches("คำอธิบาย").count());
        // where in the html does the repeated word live?
        if let Some(h) = m.body_html(0) {
            if let Some(i) = h.find("คำอธิบาย") {
                let start = h[..i].rfind('<').unwrap_or(i);
                let ctx: String = h[start..].chars().take(260).collect();
                println!("html context: {ctx:?}");
            }
        }
    }
}
