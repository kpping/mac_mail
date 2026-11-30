//! For every HTML part in the store: rich.plain() must equal html_to_text(), and the runs must be well formed.
use mail_parser::{MessageParser, PartType};
use mail_core::html_text::{html_to_rich, html_to_text};
fn norm(s: &str) -> String {
    // ordered-list numbers are a rich-only nicety
    s.lines().map(|l| { let t = l.trim_start_matches(|c: char| c.is_ascii_digit()); if t.len() < l.len() && t.starts_with(". ") { format!("• {}", &t[2..]) } else { l.to_string() } }).collect::<Vec<_>>().join("\n")
}
fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    std::panic::set_hook(Box::new(|_| {}));
    // words only: whitespace and list markers ("•", "3.") are presentation, not content
    let ws = |s: &str| s.split_whitespace().filter(|t| *t != "•" && !(t.len() > 1 && t.ends_with('.') && t[..t.len() - 1].chars().all(|c| c.is_ascii_digit()))).collect::<Vec<_>>().join(" ");
    let (mut parts, mut same, mut diff, mut bad_runs, mut panics, mut imgs, mut links, mut styled) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut examples: Vec<(i64, String)> = vec![];
    let mut slowest = (0f64, 0i64);
    let step: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(1);
    for id in (1..=st.max_id().unwrap()).step_by(step) {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(m) = MessageParser::default().parse(&raw) else { continue };
        for &pi in &m.html_body {
            let PartType::Html(h) = &m.parts[pi as usize].body else { continue };
            parts += 1;
            let t0 = std::time::Instant::now();
            let r = std::panic::catch_unwind(|| (html_to_rich(h), html_to_text(h)));
            let el = t0.elapsed().as_secs_f64() * 1000.0;
            if el > slowest.0 { slowest = (el, id); }
            let Ok((rich, plain)) = r else { panics += 1; continue };
            imgs += rich.images.len() as u64; links += rich.links.len() as u64;
            styled += rich.runs.iter().filter(|r| r.style.bold || r.style.italic || r.style.underline).count() as u64;
            let mut at = 0; let mut ok = true;
            for r in &rich.runs { if !(r.start >= at && r.end > r.start && r.end <= rich.text.len() && rich.text.is_char_boundary(r.start) && rich.text.is_char_boundary(r.end)) { ok = false; } at = r.end; }
            for im in &rich.images { if rich.text[im.at..].chars().next() != Some('\u{FFFC}') { ok = false; } }
            if !ok { bad_runs += 1; }
            if norm(&rich.plain()) == norm(&plain) { same += 1; }
            if ws(&norm(&rich.plain())) != ws(&norm(&plain)) {
                diff += 1;
                if examples.len() < 5 {
                    let (a, b) = (ws(&norm(&rich.plain())), ws(&norm(&plain)));
                    let pos = a.chars().zip(b.chars()).position(|(x, y)| x != y).unwrap_or(a.chars().count().min(b.chars().count()));
                    let ctx = |s: &str| s.chars().skip(pos.saturating_sub(15)).take(40).collect::<String>().replace('\n', "⏎");
                    examples.push((id, format!("rich {:?} | plain {:?}", ctx(&a), ctx(&b))));
                }
            }
        }
        if id % 10000 == 0 { eprintln!("{id}"); }
    }
    println!("HTML parts: {parts} | exactly identical text: {same} | CONTENT differs (words, ignoring all whitespace): {diff} | malformed runs/images: {bad_runs} | panics: {panics}");
    println!("totals: {imgs} images, {links} links, {styled} styled runs | slowest {:.1} ms (id {})", slowest.0, slowest.1);
    for (id, e) in examples { println!("  id {id}: {e}"); }
}
