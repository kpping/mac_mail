//! How many messages have tables, and are they data tables or layout tables? (counts only; no message text is printed)
use mail_core::html_text::{analyze_tables, TableKind};
use mail_parser::{MessageParser, PartType};
use std::collections::BTreeMap;

fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let (mut msgs, mut html_msgs, mut with_tables, mut with_data, mut only_layout, mut with_unsure) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let (mut tables, mut data, mut layout, mut unsure) = (0u64, 0u64, 0u64, 0u64);
    let mut per_msg: BTreeMap<usize, u64> = BTreeMap::new();
    let mut data_cols: BTreeMap<usize, u64> = BTreeMap::new();
    let mut data_rows_buckets: BTreeMap<&str, u64> = BTreeMap::new();
    let (mut data_header, mut data_numeric, mut data_border, mut data_spans, mut data_top, mut data_nested_in_layout) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut data_msgs_by_cols: BTreeMap<&str, u64> = BTreeMap::new();
    let mut slowest = (0f64, 0i64);
    let mut unsure_shape: BTreeMap<String, u64> = BTreeMap::new();
    let (mut unsure_leaf, mut unsure_css, mut unsure_2col, mut unsure_likely_data) = (0u64, 0u64, 0u64, 0u64);
    let mut examples: Vec<(i64, usize, usize)> = vec![];
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        msgs += 1;
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(h) => Some(h.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
        if html.trim().is_empty() { continue; }
        html_msgs += 1;
        let t0 = std::time::Instant::now();
        let ts = analyze_tables(&html);
        let el = t0.elapsed().as_secs_f64() * 1000.0;
        if el > slowest.0 { slowest = (el, id); }
        if ts.is_empty() { *per_msg.entry(0).or_default() += 1; continue; }
        with_tables += 1;
        *per_msg.entry(ts.len().min(10)).or_default() += 1;
        let (mut d, mut l, mut u) = (0, 0, 0);
        let mut widest = 0;
        for t in &ts {
            tables += 1;
            match t.kind {
                TableKind::Data => {
                    d += 1; data += 1;
                    *data_cols.entry(t.cols.min(12)).or_default() += 1;
                    widest = widest.max(t.cols);
                    *data_rows_buckets.entry(match t.rows { 2..=3 => "2-3", 4..=10 => "4-10", 11..=30 => "11-30", _ => "31+" }).or_default() += 1;
                    if t.has_header { data_header += 1; } if t.numeric_cells * 5 >= t.text_cells.max(1) { data_numeric += 1; } if t.border { data_border += 1; }
                    if t.spans > 0 { data_spans += 1; } if t.depth == 0 { data_top += 1; } else { data_nested_in_layout += 1; }
                }
                TableKind::Layout => { l += 1; layout += 1; }
                TableKind::Unsure => {
                    u += 1; unsure += 1;
                    let rb = match t.rows { 2 => "2 rows", 3..=5 => "3-5 rows", _ => "6+ rows" };
                    let cb = match t.cols { 2 => "2 cols", 3..=4 => "3-4 cols", _ => "5+ cols" };
                    let ab = if t.avg_cell_chars <= 15.0 { "short cells" } else if t.avg_cell_chars <= 40.0 { "medium cells" } else { "long cells" };
                    *unsure_shape.entry(format!("{rb}, {cb}, {ab}")).or_default() += 1;
                    if t.nested_tables == 0 { unsure_leaf += 1; } if t.css_border { unsure_css += 1; } if t.cols == 2 { unsure_2col += 1; }
                    if t.rows >= 3 && t.cols >= 2 && t.uniform >= 0.8 && t.avg_cell_chars <= 40.0 && t.nested_tables == 0 && t.image_cells == 0 { unsure_likely_data += 1; }
                }
            }
        }
        if d > 0 { with_data += 1; *data_msgs_by_cols.entry(match widest { 0..=3 => "<=3 cols", 4..=5 => "4-5 cols", 6..=8 => "6-8 cols", _ => "9+ cols" }).or_default() += 1; if examples.len() < 6 && widest >= 6 { examples.push((id, widest, ts.iter().filter(|t| t.kind == TableKind::Data).map(|t| t.rows).max().unwrap_or(0))); } }
        if d == 0 && u == 0 { only_layout += 1; }
        if d == 0 && u > 0 { with_unsure += 1; }
    }
    let pct = |a: u64, b: u64| if b == 0 { 0.0 } else { a as f64 * 100.0 / b as f64 };
    println!("messages {msgs} | with an HTML body {html_msgs} | slowest analysis {:.1} ms (id {})", slowest.0, slowest.1);
    println!("HTML messages containing any table: {with_tables} ({:.1}%)", pct(with_tables, html_msgs));
    println!("  with at least one DATA table:           {with_data} ({:.1}% of HTML mail)", pct(with_data, html_msgs));
    println!("  whose tables are ONLY layout:            {only_layout} ({:.1}%)", pct(only_layout, html_msgs));
    println!("  with unsure tables but no data table:    {with_unsure} ({:.1}%)", pct(with_unsure, html_msgs));
    println!("tables in total: {tables} -> data {data} ({:.1}%), layout {layout} ({:.1}%), unsure {unsure} ({:.1}%)", pct(data, tables), pct(layout, tables), pct(unsure, tables));
    let mut sh: Vec<_> = unsure_shape.into_iter().collect();
    sh.sort_by(|a, b| b.1.cmp(&a.1));
    println!("UNSURE tables: leaf (no table inside) {unsure_leaf}, CSS borders {unsure_css}, exactly 2 columns {unsure_2col}, look like data by shape (>=3 rows, uniform, short, no images) {unsure_likely_data}");
    println!("UNSURE tables by shape (top 8): {:?}", &sh[..sh.len().min(8)]);
    println!("tables per HTML message (0..10+): {per_msg:?}");
    println!("DATA tables: columns {data_cols:?}");
    println!("DATA tables: rows {data_rows_buckets:?}");
    println!("DATA tables: header row {data_header}, mostly numeric {data_numeric}, bordered {data_border}, with colspan/rowspan {data_spans}, top-level {data_top}, nested inside another table {data_nested_in_layout}");
    println!("messages by their widest data table: {data_msgs_by_cols:?}");
    println!("examples of wide data tables (id, cols, rows): {examples:?}");
}
