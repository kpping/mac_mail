use mail_core::html_text::analyze_tables;
use mail_parser::{MessageParser, PartType};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let raw = st.raw(a[2].parse().unwrap()).unwrap();
    let m = MessageParser::default().parse(&raw).unwrap();
    let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(h) => Some(h.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
    for (n, t) in analyze_tables(&html).iter().enumerate() {
        println!("table {n}: depth {} {:?} rows {} cols {} cells {} text_cells {} avg {:.1} max {} numeric {} img_cells {} block_cells {} nested {} header {} border {} css_border {} spans {} uniform {:.2}",
            t.depth, t.kind, t.rows, t.cols, t.cells, t.text_cells, t.avg_cell_chars, t.max_cell_chars, t.numeric_cells, t.image_cells, t.block_cells, t.nested_tables, t.has_header, t.border, t.css_border, t.spans, t.uniform);
    }
}
