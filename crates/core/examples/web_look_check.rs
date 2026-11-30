//! Clean vs Original over the whole archive: no panics, no lost words, how much smaller/faster.
use mail_core::web::{web_page_look, Look};
fn words(h: &str) -> String {
    let mut stripped = String::new(); let mut r0 = h;
    while let Some(a) = r0.find("<summary>") { stripped.push_str(&r0[..a]); r0 = r0[a..].find("</summary>").map(|e| &r0[a + e + 10..]).unwrap_or(""); }
    stripped.push_str(r0);
    let h = stripped.as_str();
    // visible text only: drop <style> blocks, then tags
    let mut s = String::new(); let mut rest = h;
    while let Some(a) = rest.find("<style>") { s.push_str(&rest[..a]); rest = &rest[a..]; rest = rest.find("</style>").map(|e| &rest[e + 8..]).unwrap_or(""); }
    s.push_str(rest);
    let mut r = String::new(); let mut tag = false;
    for ch in s.chars() { match ch { '<' => tag = true, '>' => tag = false, c if !tag => r.push(c), _ => {} } }
    r.replace("&nbsp;", " ").replace("&#160;", " ").replace("&#xa0;", " ").chars().filter(|c| !c.is_whitespace()).collect()
}
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let (mut n, mut diff, mut shrink_o, mut shrink_c) = (0u64, 0u64, 0usize, 0usize);
    let (mut t_o, mut t_c, mut slow) = (0u128, 0u128, (0u128, 0i64));
    let mut ex = vec![]; let (mut folded_msgs, mut folded_blocks, mut unbalanced) = (0u64, 0u64, 0u64); let mut per: std::collections::BTreeMap<usize, u64> = Default::default();
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let t = std::time::Instant::now(); let Some(o) = web_page_look(&raw, Look::Original) else { continue }; t_o += t.elapsed().as_micros();
        let t = std::time::Instant::now(); let Some(c) = web_page_look(&raw, Look::Clean) else { continue }; let us = t.elapsed().as_micros(); t_c += us;
        if us > slow.0 { slow = (us, id); }
        if c.stats.folded_blocks > 0 { folded_msgs += 1; folded_blocks += c.stats.folded_blocks as u64; *per.entry(c.stats.folded_blocks.min(8)).or_default() += 1; }
        if c.html.matches("<details>").count() != c.html.matches("</details>").count() { unbalanced += 1; }
        n += 1; shrink_o += o.html.len(); shrink_c += c.html.len();
        let (a, b) = (words(&o.html), words(&c.html));
        if a != b { diff += 1; if ex.len() < 6 { let k0 = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count(); let sn = |t: &str| t.chars().skip(k0.saturating_sub(15)).take(45).collect::<String>(); println!("id {id}: ORIG {:?} | CLEAN {:?}", sn(&a), sn(&b)); let k = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count(); ex.push((id, k, a.chars().count(), b.chars().count())); } }
        if id % 10000 == 0 { eprintln!("{id}"); }
    }
    println!("messages {n}: words differ between looks in {diff} | html bytes original {} MB -> clean {} MB | avg {} us -> {} us, slowest clean {} us (id {})", shrink_o / 1_000_000, shrink_c / 1_000_000, t_o / n as u128, t_c / n as u128, slow.0, slow.1);
    println!("web folding: {folded_msgs} messages ({:.1}%) have earlier messages folded, {folded_blocks} blocks in total, blocks per message {per:?}, unbalanced pages: {unbalanced}", folded_msgs as f64 * 100.0 / n as f64);
    println!("first differences (id, common prefix chars, chars original, chars clean): {ex:?}");
}
