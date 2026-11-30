//! Counts only: how the reply/forward detector behaves over the whole archive.
use mail_core::quotes::find_history;
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let (mut msgs, mut hit, mut first_open, mut hidden_msgs) = (0u64, 0u64, 0u64, 0u64);
    let mut visible_empty = 0u64; let mut shares: Vec<f64> = vec![]; let mut slow = (0u128, 0i64);
    let mut tiny_visible = vec![]; let mut bad_boundary = 0u64;
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(r) = mail_core::render::render(&raw) else { continue };
        msgs += 1;
        let t = std::time::Instant::now();
        let h = find_history(&r.body, &r.subject);
        let us = t.elapsed().as_micros(); if us > slow.0 { slow = (us, id); }
        if let Some(h) = h {
            hit += 1; hidden_msgs += h.hidden as u64; if h.first_open { first_open += 1; }
            if !r.body.is_char_boundary(h.hide_from) { bad_boundary += 1; }
            let vis = r.body[..h.hide_from].trim();
            if vis.is_empty() { visible_empty += 1; }
            if vis.chars().count() < 40 && tiny_visible.len() < 8 { tiny_visible.push((id, vis.chars().count())); }
            shares.push(1.0 - h.hide_from as f64 / r.body.len().max(1) as f64);
        }
    }
    shares.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p = |x: f64| shares[((shares.len() - 1) as f64 * x) as usize] * 100.0;
    println!("messages {msgs}: collapsible {hit} ({:.1}%), earlier messages hidden in total {hidden_msgs}, with the first earlier message left open {first_open}", hit as f64 * 100.0 / msgs as f64);
    println!("share of the body hidden: p25 {:.0}% median {:.0}% p75 {:.0}% | visible part empty: {visible_empty} | bad char boundary: {bad_boundary} | slowest {} us (id {})", p(0.25), p(0.5), p(0.75), slow.0, slow.1);
    println!("very short visible parts (id, chars): {tiny_visible:?}");
}
