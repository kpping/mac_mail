//! For every data table in the store: no cell text may be lost in the rendered output; rich and plain must agree.
use mail_core::html_text::{data_tables, html_to_rich, html_to_text};
use mail_parser::{MessageParser, PartType};
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    std::panic::set_hook(Box::new(|_| {}));
    // words only: whitespace and list markers ("•", "3.") are presentation
    let ws = |s: &str| s.split_whitespace().filter(|t| *t != "•" && !(t.len() > 1 && t.ends_with('.') && t[..t.len() - 1].chars().all(|c| c.is_ascii_digit()))).collect::<Vec<_>>().join(" ");
    let (mut lost_soft, mut lost_zw, mut lost_other) = (0u64, 0u64, 0u64);
    let (mut msgs, mut tables, mut stacked, mut pipes, mut cells, mut lost_cells, mut lost_tables, mut disagree, mut panics) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut bad: Vec<(i64, String)> = vec![];
    let mut slowest = (0f64, 0i64);
    let mut longest_out = (0usize, 0i64);
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(h) => Some(h.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        if !html.to_ascii_lowercase().contains("<table") { continue; }
        let t0 = std::time::Instant::now();
        let r = std::panic::catch_unwind(|| (data_tables(&html), html_to_text(&html), html_to_rich(&html).plain()));
        let el = t0.elapsed().as_secs_f64() * 1000.0;
        if el > slowest.0 { slowest = (el, id); }
        let Ok((ts, text, rich)) = r else { panics += 1; continue };
        if ts.is_empty() { continue; }
        msgs += 1;
        if text.len() > longest_out.0 { longest_out = (text.len(), id); }
        let squashed: String = text.split_whitespace().collect();
        let mut msg_lost = false;
        for t in &ts {
            tables += 1;
            if t.is_stacked() { stacked += 1 } else { pipes += 1 }
            let mut lost_here = false;
            let empty_col: Vec<bool> = (0..t.rows.first().map_or(0, |r| r.len())).map(|ci| t.rows[t.header_rows.min(t.rows.len())..].iter().all(|r| r.get(ci).map_or(true, |c| c.is_empty()))).collect();
            let mut cellno = 0usize;
            for c in t.rows.iter().flatten().chain(t.caption.iter()).filter(|c| !c.is_empty()) {
                // a header label above a column with no values anywhere is intentionally not shown in the stacked view
                let in_header = t.header_rows == 1 && t.rows[0].iter().enumerate().any(|(ci, h)| h == c && empty_col.get(ci) == Some(&true));
                cellno += 1; let _ = cellno;
                if in_header && t.is_stacked() { continue; }
                cells += 1;
                let needle: String = c.split_whitespace().collect();
                if !squashed.contains(&needle) {
                    lost_cells += 1; lost_here = true;
                    let invisible = |ch: char| matches!(ch, '\u{ad}' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' | '\u{2060}');
                    let stripped: String = needle.chars().filter(|ch| !invisible(*ch)).collect();
                    if needle.contains('\u{ad}') && squashed.contains(&stripped) { lost_soft += 1; }
                    else if needle.chars().any(invisible) && squashed.contains(&stripped) { lost_zw += 1; }
                    else { lost_other += 1; if bad.len() < 6 { bad.push((id, format!("cell of {} chars missing: codepoints of first 10 = {:?}", c.chars().count(), c.chars().take(10).map(|x| x as u32).collect::<Vec<_>>()))); } }
                }
            }
            if lost_here { lost_tables += 1; msg_lost = true; }
        }
        if ws(&text) != ws(&rich) {
            disagree += 1;
            if bad.len() < 10 {
                let (a, b) = (ws(&text), ws(&rich));
                let pos = a.chars().zip(b.chars()).position(|(x, y)| x != y).unwrap_or(a.chars().count().min(b.chars().count()));
                let ctx = |s: &str| s.chars().skip(pos.saturating_sub(12)).take(30).collect::<String>().replace('\n', "⏎");
                bad.push((id, format!("rich != plain at word-char {pos}: plain {:?} | rich {:?}", ctx(&a), ctx(&b))));
            }
        }
        let _ = msg_lost;
    }
    println!("messages with a data table: {msgs} | data tables: {tables} (stacked {stacked}, pipe rows {pipes}) | cells checked: {cells}");
    println!("LOST cells: {lost_cells} in {lost_tables} tables (only an invisible soft hyphen differs: {lost_soft}, other invisible chars: {lost_zw}, REAL: {lost_other}) | rich vs plain disagree: {disagree} | panics: {panics}");
    println!("slowest message {:.1} ms (id {}) | longest rendered text {} bytes (id {})", slowest.0, slowest.1, longest_out.0, longest_out.1);
    for b in bad { println!("  id {}: {}", b.0, b.1); }
}
