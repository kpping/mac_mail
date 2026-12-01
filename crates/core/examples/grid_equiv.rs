//! Counts only: with data tables as cells ON, is the Rich text the same words in the same order as with it OFF? Whitespace, `|` and the
//! en dash the old table text adds, and the SARA AM split are ignored. Also how many messages get a grid, how many cells, and any whose
//! grid ranges are not in order. Reads only; prints ids of the first few differences.
use mail_core::html_text::{html_to_rich, html_to_rich_with, RichOptions};
use mail_parser::{MessageParser, PartType};

fn norm(t: &str) -> String {
    t.chars().filter(|c| !c.is_whitespace() && !matches!(c, '|' | '–' | '•' | '\u{0E33}' | '\u{0E4D}' | '\u{0E32}' | '\u{FFFC}' | '\u{200b}')).collect()
}

fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let max = mail_core::Store::open(&dir).unwrap().max_id().unwrap();
    let r: Vec<([u64; 6], Vec<i64>)> = std::thread::scope(|sc| {
        (0..n).map(|t| { let dir = dir.clone(); sc.spawn(move || {
            let st = mail_core::Store::open(&dir).unwrap();
            let (mut c, mut diffs) = ([0u64; 6], Vec::new());
            let mut id = 1 + t as i64;
            while id <= max {
                if let Ok(raw) = st.raw(id) { if let Some(m) = MessageParser::default().parse(&raw) {
                    let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(x) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
                    if html.to_ascii_lowercase().contains("<table") {
                        c[0] += 1;
                        let (off, on) = (html_to_rich(&html), html_to_rich_with(&html, RichOptions { grid_tables: true }));
                        if !on.grids.is_empty() {
                            c[1] += 1; c[2] += on.grids.len() as u64; c[3] += on.grids.iter().map(|g| g.cells.len() as u64).sum::<u64>();
                            let ordered = on.grids.iter().all(|g| g.cells.windows(2).all(|w| w[0].end == w[1].start) && g.cells.iter().all(|x| on.text.is_char_boundary(x.start) && on.text.is_char_boundary(x.end) && x.end > x.start));
                            if !ordered { c[4] += 1; }
                            if norm(&off.text) != norm(&on.text) { c[5] += 1; if diffs.len() < 6 { diffs.push(id); } }
                        }
                    }
                } }
                id += n as i64;
            }
            (c, diffs)
        }) }).collect::<Vec<_>>().into_iter().map(|h| h.join().unwrap()).collect()
    });
    let s = |i: usize| r.iter().map(|x| x.0[i]).sum::<u64>();
    println!("messages with a table {} | with at least one grid {} ({} grids, {} cells) | grids with cell ranges out of order {} | text differs beyond whitespace/pipes/SARA AM {}", s(0), s(1), s(2), s(3), s(4), s(5));
    let mut d: Vec<i64> = r.iter().flat_map(|x| x.1.clone()).collect(); d.sort(); println!("first differing ids: {:?}", &d[..d.len().min(8)]);
}
