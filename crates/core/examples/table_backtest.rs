//! Backtest of table rendering over a store: one line per HTML message that has a table, with a hash of the plain and the
//! Rich text it renders to and a short shape summary of its tables. Run it before and after a change and diff the two files.
//! No message text is printed. Reads only (point it at a scratch copy of the store).
//!   cargo run --release --example table_backtest -- STORE > out.tsv
use mail_core::html_text::{analyze_tables, html_to_rich, html_to_text};
use mail_parser::{MessageParser, PartType};
use std::hash::{Hash, Hasher};

fn h(s: &str) -> u64 { let mut x = std::collections::hash_map::DefaultHasher::new(); s.hash(&mut x); x.finish() }

fn main() {
    let dir = std::env::args().nth(1).expect("store dir");
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let max = mail_core::Store::open(&dir).unwrap().max_id().unwrap();
    let mut lines: Vec<(i64, String)> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..n).map(|t| {
            let dir = dir.clone();
            sc.spawn(move || {
                let st = mail_core::Store::open(&dir).unwrap();
                let mut out = Vec::new();
                let mut id = 1 + t as i64;
                while id <= max {
                    if let Ok(raw) = st.raw(id) {
                        if let Some(m) = MessageParser::default().parse(&raw) {
                            let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(x) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
                            if html.to_ascii_lowercase().contains("<table") {
                                let ts = analyze_tables(&html);
                                let shape: Vec<String> = ts.iter().take(12).map(|t| format!("{}{}x{}d{}n{}m{}", match t.kind { mail_core::html_text::TableKind::Data => 'D', mail_core::html_text::TableKind::Layout => 'L', _ => 'U' }, t.rows, t.cols, t.depth, t.nested_tables, t.max_cell_chars)).collect();
                                let sender = m.from().and_then(|a| a.first()).and_then(|a| a.address()).and_then(|a| a.rsplit('@').next()).unwrap_or("").to_ascii_lowercase();
                                out.push((id, format!("{id}\t{:x}\t{:x}\t{sender}\t{}", h(&html_to_text(&html)), h(&html_to_rich(&html).text), shape.join(","))));
                            }
                        }
                    }
                    id += n as i64;
                }
                out
            })
        }).collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    lines.sort_by_key(|l| l.0);
    for (_, l) in lines { println!("{l}"); }
}
