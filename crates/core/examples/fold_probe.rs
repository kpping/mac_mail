//! Messages the text detector collapses but the Web fold does not: print structure around the first header marker (tags only).
use mail_core::web::{web_page_look, Look};
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let mut shown = 0;
    for id in 1..=st.max_id().unwrap() {
        if shown >= 6 { break; }
        let Ok(raw) = st.raw(id) else { continue };
        let Some(r) = mail_core::render::render(&raw) else { continue };
        if mail_core::quotes::find_history(&r.body, &r.subject).is_none() { continue; }
        let Some(w) = web_page_look(&raw, Look::Clean) else { continue };
        if w.stats.folded_blocks > 0 || !w.html.contains("<div") { continue; }
        shown += 1;
        let lo = w.html.to_ascii_lowercase();
        let pos = ["divrplyfwdmsg", "border-top:solid", "gmail_quote", "<blockquote", "moz-cite"].iter().filter_map(|k| lo.find(k).map(|p| (p, *k))).min();
        println!("id {id}: html {} bytes, marker {:?}", w.html.len(), pos.map(|p| p.1));
        if let Some((p, _)) = pos {
            let a = lo[..p].rfind('<').unwrap_or(0);
            let ctx: String = w.html[a.saturating_sub(120)..(a + 260).min(w.html.len())].chars().filter(|c| *c != '\n').collect();
            println!("   {}", ctx);
        } else {
            let t = mail_core::html_text::html_to_text(&w.html);
            let i = t.find("From:").or(t.find("จาก:")).unwrap_or(0);
            println!("   no HTML marker; text around header: {:?}", t.chars().skip(i.saturating_sub(0)).take(60).collect::<String>());
            let h = lo.find("from:").unwrap_or(0);
            println!("   html around: {}", w.html[h.saturating_sub(200)..(h + 120).min(w.html.len())].replace('\n', " "));
        }
    }
}
