//! Time searches on a real store, using terms cut from real subjects, grouped by script.
use std::{collections::BTreeMap, time::Instant};

fn script(c: char) -> &'static str {
    match c as u32 {
        0x0E00..=0x0E7F => "thai",
        0x3040..=0x30FF => "japanese(kana)",
        0x4E00..=0x9FFF => "cjk(han)",
        0x1F300..=0x1FAFF => "emoji",
        0x41..=0x7A => "latin",
        _ => "other",
    }
}

fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let st = mail_core::Store::open(&dir).unwrap();
    println!("messages: {}", st.count().unwrap());
    let mut by: BTreeMap<&str, Vec<(String, f64, usize)>> = BTreeMap::new();
    for subj in st.sample_subjects(4000).unwrap() {
        let chars: Vec<char> = subj.chars().collect();
        for w in [4usize, 3] {
            if chars.len() < w + 2 { continue; }
            let mid = chars.len() / 2 - w / 2;
            let term: String = chars[mid..mid + w].iter().collect();
            if term.trim().chars().count() < 3 { continue; }
            let sc = script(chars[mid]);
            let t = Instant::now();
            let hits = st.search(&term).unwrap().len();
            by.entry(sc).or_default().push((term, t.elapsed().as_secs_f64() * 1000.0, hits));
            break;
        }
    }
    println!("{:<16}{:>7}{:>10}{:>10}{:>10}{:>12}", "script", "n", "median ms", "p95 ms", "max ms", "zero-hit %");
    for (sc, mut v) in by {
        v.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        let n = v.len();
        let zero = v.iter().filter(|x| x.2 == 0).count() as f64 * 100.0 / n as f64;
        println!("{:<16}{:>7}{:>10.2}{:>10.2}{:>10.2}{:>11.1}%", sc, n, v[n / 2].1, v[n * 95 / 100].1, v[n - 1].1, zero);
    }
}
