//! Counts, and a few redacted before/after lines: the plain-text tidy of the Text tab against the one before it (ends trimmed and blank lines
//! cut only). Checks that no character other than a space or an invisible one is lost, added or moved. Reads only.
use mail_core::render::tidy_plain;
use mail_parser::{MessageParser, PartType};

fn tidy_v1(s: &str) -> String {
    let s = s.replace("\r\n", "\n").replace('\r', "\n");
    let (mut out, mut blank) = (String::with_capacity(s.len()), 0usize);
    for line in s.split('\n') {
        let l = line.trim_end();
        if l.is_empty() { blank += 1; continue; }
        if out.is_empty() { out.push_str(l.trim_start()); } else { out.push('\n'); if blank > 0 { out.push('\n'); } out.push_str(l); }
        blank = 0;
    }
    out
}
fn core_chars(s: &str) -> String { s.chars().filter(|c| !c.is_whitespace() && !matches!(c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{034f}' | '\u{00ad}')).collect() }
fn url_only(l: &str) -> bool { let t = l.trim().trim_start_matches('<').trim_end_matches('>'); (t.starts_with("http://") || t.starts_with("https://")) && !t.contains(char::is_whitespace) }
fn red(l: &str) -> String { l.chars().take(64).map(|c| if c.is_ascii_digit() { '#' } else if c.is_alphabetic() { 'x' } else { c }).collect() }

fn main() {
    let dir = std::env::args().nth(1).unwrap();
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let max = mail_core::Store::open(&dir).unwrap().max_id().unwrap();
    // 0 plain messages, 1 changed, 2 changed by more than blank lines/ends (a line differs), 3 a non-space character differs (must be 0), 4 lines changed, 5 not idempotent (must be 0)
    let r: Vec<([u64; 8], Vec<(i64, String, String)>)> = std::thread::scope(|sc| {
        (0..n).map(|t| { let dir = dir.clone(); sc.spawn(move || {
            let st = mail_core::Store::open(&dir).unwrap();
            let (mut c, mut ex) = ([0u64; 8], Vec::new());
            let mut id = 1 + t as i64;
            while id <= max {
                if let Ok(raw) = st.raw(id) { if let Some(m) = MessageParser::default().parse(&raw) {
                    let text: String = m.text_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Text(x) => Some(x.to_string()), _ => None }).collect::<Vec<_>>().join("\n");
                    if !text.trim().is_empty() {
                        c[0] += 1;
                        let (old, new) = (tidy_v1(&text.chars().map(|c| if matches!(c, '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{202f}' | '\u{205f}') { ' ' } else { c }).collect::<String>()), tidy_plain(&text));
                        let indented = |t: &str| t.lines().filter(|l| l.starts_with("  ") && !l.trim_start().starts_with('>')).count() as u64;
                        c[6] += indented(&old); c[7] += indented(&new); // a no-break space and a space look the same: not a change
                        if old != new {
                            c[1] += 1;
                            if core_chars(&old) != core_chars(&new) { c[3] += 1; }
                            let (ol, nl): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
                            let changed = ol.iter().zip(&nl).filter(|(a, b)| a != b).count() + ol.len().abs_diff(nl.len());
                            c[4] += changed as u64;
                            if changed > 0 { c[2] += 1; }
                            if ex.len() < 6 && id % 13 == 0 { if let Some((a, b)) = ol.iter().zip(&nl).find(|(a, b)| a != b) { ex.push((id, red(a), red(b))); } }
                        }
                        if core_chars(&text) != core_chars(&new) { c[3] += 1; } // against the original text, not only the older tidy
                        { let l: Vec<&str> = new.lines().collect(); if (1..l.len().saturating_sub(1)).any(|i| l[i].trim().is_empty() && url_only(l[i - 1]) && url_only(l[i + 1])) { c[3] += 1; } } // a blank line left between two URL-only lines counts as a failure
                        let again = tidy_plain(&new);
                        if again != new { c[5] += 1; if ex.len() < 12 { if let Some((a, b)) = new.lines().zip(again.lines()).find(|(a, b)| a != b) { ex.push((-id, red(a), red(b))); } } }
                    }
                } }
                id += n as i64;
            }
            (c, ex)
        }) }).collect::<Vec<_>>().into_iter().map(|h| h.join().unwrap()).collect()
    });
    let s = |i: usize| r.iter().map(|x| x.0[i]).sum::<u64>();
    println!("lines indented by 2+ spaces (unquoted): before {} after {} | plain messages {} | changed by the new rules {} | a line changed {} ({} lines) | a non-space character differs {} | not idempotent {}", s(6), s(7), s(0), s(1), s(2), s(4), s(3), s(5));
    for (id, a, b) in r.iter().flat_map(|x| x.1.iter()).filter(|e| e.0 > 0).take(5) { println!("-- id {id}\n   before |{a}\n   after  |{b}"); }
    for (id, a, b) in r.iter().flat_map(|x| x.1.iter()).filter(|e| e.0 < 0).take(5) { println!("-- NOT IDEMPOTENT id {}\n   pass 1 |{a}\n   pass 2 |{b}", -id); }
}
