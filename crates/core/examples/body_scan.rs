//! Counts only (no message text): stray whitespace in cleaned bodies, and reply/forward patterns with how much of a body is history.
use mail_parser::{MessageParser, PartType};
use std::collections::BTreeMap;

fn indent(l: &str) -> usize { l.chars().take_while(|c| *c == ' ' || *c == '\t' || *c == '\u{3000}').count() }
fn starts_ci(l: &str, p: &str) -> bool { l.trim_start().to_lowercase().starts_with(p) }

fn main() {
    let st = mail_core::Store::open(&std::env::args().nth(1).unwrap()).unwrap();
    // ---- whitespace
    let (mut msgs, mut lines_total) = (0u64, 0u64);
    let mut w: BTreeMap<&str, [u64; 2]> = BTreeMap::new(); // metric -> [plain-sourced msgs, html-sourced msgs]
    let mut wl: BTreeMap<&str, u64> = BTreeMap::new(); // metric -> lines
    let (mut src_plain, mut src_html) = (0u64, 0u64);
    // ---- quotes
    let mut q: BTreeMap<&str, u64> = BTreeMap::new();
    let mut depth_hist: BTreeMap<usize, u64> = BTreeMap::new();
    let mut shares: Vec<f64> = vec![];
    let mut share_by_depth: BTreeMap<usize, (f64, u64)> = BTreeMap::new();
    for id in 1..=st.max_id().unwrap() {
        let Ok(raw) = st.raw(id) else { continue };
        let Some(r) = mail_core::render::render(&raw) else { continue };
        msgs += 1;
        let body = r.body.as_str();
        let col = if r.body_from_html { src_html += 1; 1 } else { src_plain += 1; 0 };
        let lines: Vec<&str> = body.lines().collect();
        lines_total += lines.len() as u64;
        let mut bump = |k: &'static str, n: u64, lines_n: u64| { if n > 0 { w.entry(k).or_default()[col] += 1; } *wl.entry(k).or_default() += lines_n; };
        let trailing = lines.iter().filter(|l| l.ends_with([' ', '\t'])).count() as u64;
        bump("lines with trailing spaces", trailing, trailing);
        let lead1 = lines.iter().filter(|l| indent(l) >= 1).count() as u64;
        bump("lines with leading spaces (1+)", lead1, lead1);
        let lead4 = lines.iter().filter(|l| indent(l) >= 4).count() as u64;
        bump("lines with leading spaces (4+)", lead4, lead4);
        // indentation that looks structural: 3+ consecutive non-blank lines all indented 2+
        let mut structural = 0u64; let mut run = 0usize;
        for l in lines.iter().chain(std::iter::once(&"")) { if !l.trim().is_empty() && indent(l) >= 2 { run += 1; } else { if run >= 3 { structural += run as u64; } run = 0; } }
        let isolated = lines.iter().filter(|l| indent(l) >= 2 && !l.trim().is_empty()).count() as u64 - structural.min(lines.iter().filter(|l| indent(l) >= 2 && !l.trim().is_empty()).count() as u64);
        bump("indented lines in blocks of 3+ (likely meaningful)", structural, structural);
        bump("indented lines NOT in a block (candidates to trim)", isolated, isolated);
        let mut blanks_runs3 = 0u64; let mut blanks = 0usize;
        for l in lines.iter().chain(std::iter::once(&"x")) { if l.trim().is_empty() { blanks += 1; } else { if blanks >= 3 { blanks_runs3 += 1; } blanks = 0; } }
        bump("runs of 3+ blank lines", blanks_runs3, blanks_runs3);
        let lead_blank = lines.iter().take_while(|l| l.trim().is_empty()).count() as u64;
        bump("blank lines at the very top", lead_blank, lead_blank);
        let trail_blank = lines.iter().rev().take_while(|l| l.trim().is_empty()).count() as u64;
        bump("blank lines at the very bottom", trail_blank, trail_blank);
        let wide = lines.iter().filter(|l| l.chars().count() > 160).count() as u64;
        bump("very long lines (160+ chars)", wide, wide);

        // ---- quote patterns on the cleaned body
        let n = lines.len();
        let mut hdr_en = 0usize; let mut hdr_th = 0usize; let mut wrote = 0usize; let mut gt_lines = 0usize; let mut orig = 0usize; let mut fwd = 0usize;
        let mut first_marker: Option<usize> = None;
        let mut mark = |i: usize, fm: &mut Option<usize>| { if fm.is_none() { *fm = Some(i); } };
        for (i, l) in lines.iter().enumerate() {
            let t = l.trim();
            if t.starts_with('>') { gt_lines += 1; mark(i, &mut first_marker); }
            let ahead = |keys: &[&str], span: usize| lines[i + 1..(i + 1 + span).min(n)].iter().any(|x| keys.iter().any(|k| starts_ci(x, k)));
            if starts_ci(l, "from:") && ahead(&["sent:", "date:"], 5) && ahead(&["subject:"], 8) { hdr_en += 1; mark(i, &mut first_marker); }
            if (t.starts_with("จาก:") || t.starts_with("จาก :")) && ahead(&["ส่ง:", "วันที่:", "ส่งเมื่อ"], 5) && ahead(&["ชื่อเรื่อง", "เรื่อง"], 8) { hdr_th += 1; mark(i, &mut first_marker); }
            let low = t.to_lowercase();
            if (low.starts_with("on ") && (low.ends_with("wrote:") || low.contains(" wrote:"))) || t.contains("เขียนว่า") { wrote += 1; mark(i, &mut first_marker); }
            if low.contains("original message") && low.contains("---") { orig += 1; mark(i, &mut first_marker); }
            if low.contains("forwarded message") || low.contains("begin forwarded") || t.contains("ข้อความที่ส่งต่อ") || t.contains("ข้อความที่ถูกส่งต่อ") { fwd += 1; mark(i, &mut first_marker); }
        }
        let mut any = false;
        for (k, c) in [("lines starting with '>'", gt_lines), ("Outlook header block (English: From/Sent/Subject)", hdr_en), ("Outlook header block (Thai: จาก/ส่ง/เรื่อง)", hdr_th), ("'On ... wrote:' / เขียนว่า", wrote), ("'-----Original Message-----'", orig), ("'Forwarded message' markers", fwd)] {
            if c > 0 { *q.entry(k).or_default() += 1; any = true; }
        }
        if any { *q.entry("ANY reply/forward marker in the body").or_default() += 1; }
        let depth = hdr_en + hdr_th + wrote + orig + fwd;
        *depth_hist.entry(depth.min(6)).or_default() += 1;
        if let Some(fm) = first_marker {
            let chars_before: usize = lines[..fm].iter().map(|l| l.chars().count() + 1).sum();
            let total: usize = lines.iter().map(|l| l.chars().count() + 1).sum::<usize>().max(1);
            let share = 1.0 - chars_before as f64 / total as f64;
            shares.push(share);
            let e = share_by_depth.entry(depth.min(5)).or_default(); e.0 += share; e.1 += 1;
            if chars_before < 200 { *q.entry("first marker within the first 200 chars (forward-only or top-posted shell)").or_default() += 1; }
            let subj = r.subject.to_lowercase();
            if (subj.starts_with("fw:") || subj.starts_with("fwd:") || subj.starts_with("ส่งต่อ")) && chars_before < 400 { *q.entry("FW/Fwd/ส่งต่อ subject whose body is mostly the forward").or_default() += 1; }
            // inline reply: a '>' line, then a long unquoted line, then another '>' line
            let qi: Vec<usize> = lines.iter().enumerate().filter(|(_, l)| l.trim().starts_with('>')).map(|(i, _)| i).collect();
            if qi.len() >= 2 && (qi[0]..*qi.last().unwrap()).any(|i| { let t = lines[i].trim(); !t.starts_with('>') && t.chars().count() >= 30 }) { *q.entry("possible INLINE reply (unquoted text between '>' lines)").or_default() += 1; }
        }
        let subj = r.subject.to_lowercase();
        if subj.starts_with("re:") || subj.starts_with("ตอบกลับ") || subj.starts_with("ตอบ:") { *q.entry("subject starts with Re:/ตอบกลับ").or_default() += 1; }
        if subj.starts_with("fw:") || subj.starts_with("fwd:") || subj.starts_with("ส่งต่อ") { *q.entry("subject starts with FW:/Fwd:/ส่งต่อ").or_default() += 1; }
        // HTML structure markers
        if let Some(m) = MessageParser::default().parse(&raw) {
            let html: String = m.html_body.iter().filter_map(|&i| match &m.parts[i as usize].body { PartType::Html(h) => Some(h.to_lowercase()), _ => None }).collect::<Vec<_>>().join("\n");
            if !html.is_empty() {
                for (k, needle) in [("HTML <blockquote>", "<blockquote"), ("HTML gmail_quote", "gmail_quote"), ("HTML divRplyFwdMsg (Outlook)", "divrplyfwdmsg"), ("HTML OutlookMessageHeader", "outlookmessageheader"), ("HTML appendonsend (Outlook)", "appendonsend"), ("HTML moz-cite-prefix (Thunderbird)", "moz-cite-prefix"), ("HTML yahoo_quoted", "yahoo_quoted"), ("HTML Outlook header border-top rule", "border-top:solid #e1e1e1"), ("HTML Outlook 2010 header rule", "border-top:solid #b5c4df")] {
                    if html.contains(needle) { *q.entry(k).or_default() += 1; }
                }
            }
        }
        if id % 10000 == 0 { eprintln!("{id}"); }
    }
    let pct = |a: u64, b: u64| if b == 0 { 0.0 } else { a as f64 * 100.0 / b as f64 };
    println!("messages {msgs} | bodies from the sender's plain text {src_plain}, from HTML {src_html} | lines {lines_total}");
    println!("\\nWHITESPACE (messages affected: plain-sourced / html-sourced; total lines):");
    for (k, [p, h]) in &w { println!("  {k:<58} {p:>6} ({:.1}%) / {h:>6} ({:.1}%)   lines {}", pct(*p, src_plain), pct(*h, src_html), wl[k]); }
    println!("\\nREPLY / FORWARD PATTERNS (messages):");
    let mut qv: Vec<_> = q.iter().collect(); qv.sort_by(|a, b| b.1.cmp(a.1));
    for (k, n) in qv { println!("  {k:<78} {n:>6} ({:.1}%)", pct(*n, msgs)); }
    println!("\\nnesting depth (number of reply/forward markers) per message: {depth_hist:?}");
    shares.sort_by(|a, b| a.partial_cmp(b).unwrap());
    if !shares.is_empty() { let p = |x: f64| shares[((shares.len() - 1) as f64 * x) as usize]; println!("share of the body that is AFTER the first marker (messages with a marker: {}): p25 {:.0}%  median {:.0}%  p75 {:.0}%  p90 {:.0}%", shares.len(), p(0.25) * 100.0, p(0.5) * 100.0, p(0.75) * 100.0, p(0.9) * 100.0); }
    for (d, (sum, n)) in &share_by_depth { println!("   with {d}{} markers: {n} messages, average {:.0}% is history", if *d == 5 { "+" } else { "" }, sum / *n as f64 * 100.0); }
}
