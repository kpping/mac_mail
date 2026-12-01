//! Counts only: the links the Text tab would collapse in the plain-text parts, and checks that every range is valid.
use mail_parser::{MessageParser, PartType};
fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let max = mail_core::Store::open(&dir).unwrap().max_id().unwrap();
    // 0 plain messages, 1 with a collapsible link, 2 links, 3 wrapped in <>, 4 with a user part, 5 invalid (must be 0), 6 chars of text, 7 chars hidden by placeholders, 8 messages at the 5000 cap, 9 links over 150 chars
    let r: Vec<[u64; 10]> = std::thread::scope(|sc| {
        (0..n).map(|t| { let dir = dir.clone(); sc.spawn(move || {
            let st = mail_core::Store::open(&dir).unwrap();
            let mut c = [0u64; 10];
            let mut id = 1 + t as i64;
            while id <= max {
                if let Ok(raw) = st.raw(id) { if let Some(rd) = mail_core::render::render(&raw) {
                    if rd.has_plain && !rd.text_raw.is_empty() {
                        c[0] += 1; c[6] += rd.text_raw.chars().count() as u64;
                        let t = &rd.text_raw;
                        if !rd.text_links.is_empty() { c[1] += 1; }
                        if rd.text_links.len() >= 5000 { c[8] += 1; }
                        let mut prev_end = 0;
                        for l in &rd.text_links {
                            c[2] += 1;
                            let ok = l.start >= prev_end && l.start < l.end && l.end <= t.len() && t.is_char_boundary(l.start) && t.is_char_boundary(l.end)
                                && l.start <= l.url.0 && l.url.1 <= l.end && t[l.url.0..l.url.1].to_ascii_lowercase().starts_with("http") && !l.host.is_empty() && !t[l.url.0..l.url.1].contains(char::is_whitespace);
                            if !ok { c[5] += 1; }
                            prev_end = l.end;
                            if l.start < l.url.0 { c[3] += 1; }
                            if l.userinfo { c[4] += 1; }
                            let url_chars = t[l.url.0..l.url.1].chars().count();
                            if url_chars > 150 { c[9] += 1; }
                            let placeholder = 2 + l.host.chars().count() + 2 + if l.userinfo { 2 } else { 0 };
                            c[7] += (t[l.start..l.end].chars().count().saturating_sub(placeholder)) as u64;
                        }
                    }
                } }
                id += n as i64;
            }
            c
        }) }).collect::<Vec<_>>().into_iter().map(|h| h.join().unwrap()).collect()
    });
    let s = |i: usize| r.iter().map(|c| c[i]).sum::<u64>();
    println!("plain messages {} | with a collapsible link {} | links {} (wrapped in <> {}, with a user part {}, over 150 chars {}) | invalid ranges {} | at the 5000 cap {}", s(0), s(1), s(2), s(3), s(4), s(9), s(5), s(8));
    println!("characters of plain text {} | hidden by placeholders {} ({:.1}%)", s(6), s(7), s(7) as f64 * 100.0 / s(6).max(1) as f64);
}
