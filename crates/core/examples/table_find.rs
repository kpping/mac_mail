//! Find real messages with data tables, a few per shape, so they can be opened and checked by eye.
use mail_core::html_text::data_tables;
use mail_parser::{MessageParser, PartType};
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let cats = ["wide table shown as stacked records", "narrow table shown as a | b | c rows", "long table (13+ rows) as pipe rows", "has merged cells (colspan/rowspan)", "has a title row (caption)", "Thai column headers"];
    let mut found: Vec<Vec<String>> = vec![vec![]; cats.len()];
    let want = 3;
    for id in (1..=st.max_id().unwrap()).step_by(23) {
        if found.iter().all(|f| f.len() >= want) { break; }
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(h) => Some(h.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        if !html.to_ascii_lowercase().contains("<table") { continue; }
        let ts = data_tables(&html);
        if ts.is_empty() { continue; }
        let r = st.list(None, st.position(id, None).ok().flatten().unwrap_or(0), 1).unwrap_or_default();
        let Some(row) = r.first().filter(|x| x.id == id) else { continue };
        let dims = |t: &mail_core::html_text::TableData| format!("{}x{}", t.rows.first().map_or(0, |r| r.len()), t.rows.len());
        let subj: String = row.subject.chars().take(58).collect();
        let when = mail_core::compose::fmt_utc(row.date);
        for t in &ts {
            let thai = t.rows.first().is_some_and(|r| r.iter().any(|c| c.chars().any(|ch| ('\u{0E00}'..='\u{0E7F}').contains(&ch))));
            let hits = [t.is_stacked(), !t.is_stacked() && t.rows.len() <= 12, t.rows.len() >= 13, t.info.spans > 0, t.caption.is_some(), thai];
            for (k, h) in hits.iter().enumerate() {
                if *h && found[k].len() < want && !found[k].iter().any(|e| e.starts_with(&format!("id {id} "))) {
                    found[k].push(format!("id {id} | {when} | {} | {subj} | {} cols x rows", row_mailbox(&st, id), dims(t)));
                }
            }
        }
    }
    for (c, f) in cats.iter().zip(&found) { println!("\n{c}:"); for e in f { println!("   {e}"); } }
}
fn row_mailbox(st: &mail_core::Store, id: i64) -> String {
    st.folders().ok().and_then(|_| None::<String>).unwrap_or_else(|| { let _ = id; String::new() })
}
