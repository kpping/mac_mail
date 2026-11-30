use mail_core::web::{fold_history, web_page_look, Look};
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let st = mail_core::Store::open(&a[1]).unwrap();
    let id: i64 = a[2].parse().unwrap();
    let raw = st.raw(id).unwrap();
    let t = std::time::Instant::now(); let d = web_page_look(&raw, Look::Clean).unwrap(); println!("whole web_page_look: {:?} (folded {}), html {} bytes", t.elapsed(), d.stats.folded_blocks, d.html.len());
    let t = std::time::Instant::now(); let _ = fold_history(&d.html); println!("fold_history alone: {:?}", t.elapsed());
    let t = std::time::Instant::now(); let txt = mail_core::html_text::html_to_text(&d.html); println!("html_to_text of the page: {:?} -> {} bytes, {} lines", t.elapsed(), txt.len(), txt.lines().count());
    let t = std::time::Instant::now(); let _ = mail_core::quotes::scan_segments(&txt); println!("scan_segments on it: {:?}", t.elapsed());
    let t = std::time::Instant::now(); let _ = d.html.to_ascii_lowercase(); println!("lowercase: {:?}", t.elapsed());
}
