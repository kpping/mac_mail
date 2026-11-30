//! How much of the archive is the same attachment stored again? (decoded bytes, >=10 KB)
use mail_parser::MessageParser;
use std::collections::HashMap;

fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    let max = st.max_id().unwrap();
    let mut seen: HashMap<[u8; 32], (u64, u64)> = HashMap::new(); // hash -> (count, size)
    let mut enc: HashMap<[u8; 32], (u64, u64)> = HashMap::new(); // encoded body as it appears in the message
    let (mut n, mut total, mut enc_total) = (0u64, 0u64, 0u64);
    for id in 1..=max {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        for a in m.attachments() {
            let c = a.contents();
            if c.len() < 10_000 { continue }
            n += 1;
            total += c.len() as u64;
            let e = seen.entry(*blake3::hash(c).as_bytes()).or_insert((0, c.len() as u64));
            e.0 += 1;
            let (b, en) = (a.raw_body_offset() as usize, a.raw_end_offset() as usize);
            if let Some(body) = raw.get(b..en) {
                enc_total += body.len() as u64;
                enc.entry(*blake3::hash(body).as_bytes()).or_insert((0, body.len() as u64)).0 += 1;
            }
        }
        if id % 10000 == 0 { eprintln!("{id}/{max}"); }
    }
    let unique: u64 = seen.values().map(|v| v.1).sum();
    let dups = seen.values().filter(|v| v.0 > 1).count();
    let mut top: Vec<_> = seen.values().filter(|v| v.0 > 1).map(|v| (v.1 * (v.0 - 1), v.0, v.1)).collect();
    top.sort_unstable_by(|a, b| b.cmp(a));
    println!("attachments >=10KB: {n}, {:.2} GB decoded", total as f64 / 1e9);
    println!("unique: {}, {:.2} GB   duplicated blobs: {dups}", seen.len(), unique as f64 / 1e9);
    println!("WASTED by duplicates: {:.2} GB ({:.1}% of attachment bytes)", (total - unique) as f64 / 1e9, (total - unique) as f64 * 100.0 / total as f64);
    let enc_unique: u64 = enc.values().map(|v| v.1).sum();
    println!("ENCODED-bytes dedup: {:.2} GB as stored -> {:.2} GB unique: saves {:.2} GB ({:.1}%)  [vs {:.2} GB if decoded-hash dedup]",
        enc_total as f64 / 1e9, enc_unique as f64 / 1e9, (enc_total - enc_unique) as f64 / 1e9,
        (enc_total - enc_unique) as f64 * 100.0 / enc_total as f64, (total - unique) as f64 / 1e9);
    for (w, c, s) in top.iter().take(0) { println!("{w} {c} {s}"); }
    for (w, c, s) in top.iter().take(5) { println!("  {:>8.1} MB wasted: {c} copies of {:.1} MB", *w as f64 / 1e6, *s as f64 / 1e6); }
}
