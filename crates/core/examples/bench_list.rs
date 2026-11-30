use std::time::Instant;
fn t<R>(label: &str, f: impl FnOnce() -> R) -> R { let s = Instant::now(); let r = f(); println!("{label:<44}{:>9.2} ms", s.elapsed().as_secs_f64() * 1000.0); r }
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    t("open + create new indexes (first time only)", || ());
    let folders = t("folders() with counts + unread", || st.folders().unwrap());
    println!("  {} folders; biggest: {:?}", folders.len(), folders.iter().max_by_key(|f| f.count).map(|f| (&f.name, f.count)));
    let n = t("count_in(None)", || st.count_in(None).unwrap());
    for off in [0usize, 1000, 25_000, n as usize - 60] {
        t(&format!("list(None, offset {off}, 50)"), || st.list(None, off, 50).unwrap());
    }
    let big = folders.iter().max_by_key(|f| f.count).unwrap().name.clone();
    t(&format!("list(big folder, 0, 50)"), || st.list(Some(&big), 0, 50).unwrap());
    t("list(big folder, near end, 50)", || st.list(Some(&big), (folders.iter().map(|f| f.count).max().unwrap() - 60) as usize, 50).unwrap());
    let rows = t("search_rows(\"ประชุม\", 100)", || st.search_rows("ประชุม", 100).unwrap());
    println!("  {} rows", rows.len());
    let id = rows.first().map(|r| r.id).unwrap_or(1);
    let raw = t("raw(id) (decompress + splice parts)", || st.raw(id).unwrap());
    t("render(raw)", || mail_core::render::render(&raw).unwrap());
}
