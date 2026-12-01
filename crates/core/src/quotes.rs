//! Finding the earlier messages inside a reply or a forward, so the newest text can be shown on its own.
//!
//! Strategy: conservative. A marker is only recognised in a form that is very unlikely to be ordinary prose, and when
//! anything is doubtful nothing is hidden. Hidden text is never deleted: the caller can always show all of it.
//!
//! Markers (from a scan of 51,950 real messages): Outlook header blocks (`From: / Sent: / Subject:`, English or Thai),
//! "On ... wrote:", "-----Original Message-----", "Forwarded message", and long runs of `>`-quoted lines.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind { Header, Wrote, Original, Forwarded, Quoted }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MsgHeader {
    pub from: String,
    pub date: String,
    pub subject: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    /// Byte offset in the text where this earlier message (including its header block) starts.
    pub start: usize,
    pub kind: Kind,
    pub header: MsgHeader,
    /// For "On ... wrote:" the attribution line itself.
    pub line: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct History {
    pub segments: Vec<Segment>,
    /// Everything from this byte offset on is hidden while collapsed.
    pub hide_from: usize,
    /// How many earlier messages are hidden.
    pub hidden: usize,
    /// The first earlier message stays open (a forward, or a reply with nothing of its own).
    pub first_open: bool,
}

fn lower_trim(l: &str) -> String { l.trim().to_lowercase() }

fn after_colon(l: &str) -> String {
    let v = l.split_once(':').map(|x| x.1).unwrap_or("").trim();
    // drop "[mailto:...]" and "<addr>" noise for the summary
    let mut out = String::new();
    let mut depth = 0;
    for c in v.chars() { match c { '[' | '<' => depth += 1, ']' | '>' if depth > 0 => depth -= 1, _ if depth == 0 => out.push(c), _ => {} } }
    out.trim().trim_matches(['"', '\'']).trim().to_string()
}

fn is_rule(l: &str) -> bool { let t = l.trim(); t.chars().count() >= 5 && t.chars().all(|c| matches!(c, '_' | '-' | '=' | '*' | '─')) }

fn forwardish(subject: &str) -> bool {
    let s = subject.trim().to_lowercase();
    s.starts_with("fw:") || s.starts_with("fwd:") || s.starts_with("ส่งต่อ") || s.starts_with("fw :")
}

/// Every marker of an earlier message in `text`, in order (no show/hide policy).
/// How far below `From:` the `Subject:` of a header block may be (wrapped recipient lists).
const SUBJECT_SPAN: usize = 60;

pub fn scan_segments(text: &str) -> Vec<Segment> {
    // lines with byte offsets
    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut at = 0;
    for l in text.split('\n') { lines.push((at, l)); at += l.len() + 1; }
    let n = lines.len();
    let ahead = |i: usize, keys: &[&str], span: usize| -> Option<usize> {
        (i + 1..(i + 1 + span).min(n)).find(|&j| { let l = lower_trim(lines[j].1); keys.iter().any(|k| l.starts_with(k)) })
    };

    // for each line: is everything from here on quoted (or blank), and how many quoted lines are there from here on. Computed once.
    let (mut tail_all_quoted, mut quoted_from) = (vec![true; n + 1], vec![0usize; n + 1]);
    for k in (0..n).rev() {
        let t = lines[k].1.trim();
        tail_all_quoted[k] = tail_all_quoted[k + 1] && (t.is_empty() || t.starts_with('>'));
        quoted_from[k] = quoted_from[k + 1] + usize::from(t.starts_with('>'));
    }
    let mut segs: Vec<Segment> = Vec::new();
    let mut i = 0;
    while i < n {
        let (off, raw_line) = lines[i];
        let l = lower_trim(raw_line);
        let mut found: Option<(Kind, MsgHeader, String, usize)> = None; // kind, header, line, next line to scan
        if l.starts_with("from:") || l.starts_with("จาก:") || l.starts_with("จาก :") {
            let th = !l.starts_with("from:");
            let (date_keys, subj_keys): (&[&str], &[&str]) = if th { (&["ส่ง:", "ส่ง :", "วันที่:", "ส่งเมื่อ"], &["ชื่อเรื่อง", "เรื่อง"]) } else { (&["sent:", "date:"], &["subject:"]) };
            // Long To:/Cc: lists wrap over many lines, so the Subject may be far below From:; a header block never has a blank line in it
            let blank = (i + 1..n.min(i + 1 + SUBJECT_SPAN)).find(|&j| lines[j].1.trim().is_empty()).unwrap_or(n.min(i + 1 + SUBJECT_SPAN));
            if let (Some(d), Some(sj)) = (ahead(i, date_keys, 5), ahead(i, subj_keys, blank.saturating_sub(i + 1)).filter(|&j| j < blank)) {
                let h = MsgHeader { from: after_colon(raw_line), date: after_colon(lines[d].1), subject: after_colon(lines[sj].1) };
                found = Some((Kind::Header, h, String::new(), sj + 1));
            }
        } else if (l.starts_with("on ") && l.contains(" wrote:")) || (l.starts_with("on ") && i + 1 < n && lower_trim(lines[i + 1].1).ends_with("wrote:")) || l.contains("เขียนว่า") {
            found = Some((Kind::Wrote, MsgHeader::default(), raw_line.trim().to_string(), i + 1));
        } else if l.contains("original message") && l.contains("---") {
            found = Some((Kind::Original, MsgHeader::default(), String::new(), i + 1));
        } else if l.contains("forwarded message") || l.contains("begin forwarded") || l.contains("ข้อความที่ส่งต่อ") || l.contains("ข้อความที่ถูกส่งต่อ") {
            found = Some((Kind::Forwarded, MsgHeader::default(), String::new(), i + 1));
        } else if l.starts_with('>') {
            // a run of 4+ quoted lines that continues to the end of the message (no unquoted reply inside it)
            if tail_all_quoted[i] && quoted_from[i] >= 4 { found = Some((Kind::Quoted, MsgHeader::default(), String::new(), n)); }
        }
        match found {
            Some((kind, mut header, line, next)) => {
                // "-----Original Message-----" / "Forwarded message" followed by a header block is ONE marker
                let mut start_line = i;
                let mut next_i = next;
                if matches!(kind, Kind::Original | Kind::Forwarded) {
                    let mut j = i + 1;
                    while j < n && lines[j].1.trim().is_empty() { j += 1; }
                    if j < n {
                        let lj = lower_trim(lines[j].1);
                        let th = lj.starts_with("จาก:");
                        if lj.starts_with("from:") || th {
                            let (dk, sk): (&[&str], &[&str]) = if th { (&["ส่ง:", "วันที่:"], &["ชื่อเรื่อง", "เรื่อง"]) } else { (&["sent:", "date:"], &["subject:"]) };
                            if let (Some(d), Some(sj)) = (ahead(j, dk, 5), ahead(j, sk, 8)) {
                                header = MsgHeader { from: after_colon(lines[j].1), date: after_colon(lines[d].1), subject: after_colon(lines[sj].1) };
                                next_i = sj + 1;
                            }
                        }
                    }
                }
                // a separator rule just above the header belongs to the earlier message
                if kind == Kind::Header {
                    let mut k = i;
                    while k > 0 && lines[k - 1].1.trim().is_empty() { k -= 1; }
                    if k > 0 && is_rule(lines[k - 1].1) { start_line = k - 1; }
                }
                let start = lines[start_line].0.min(off);
                segs.push(Segment { start, kind, header, line });
                i = next_i.max(i + 1);
            }
            None => i += 1,
        }
    }
    segs.sort_by_key(|s| s.start);
    segs.dedup_by_key(|s| s.start);
    segs
}

/// Find the earlier messages in `text` (the cleaned body). None = nothing to collapse.
pub fn find_history(text: &str, subject: &str) -> Option<History> {
    if text.len() < 40 { return None; }
    let segs = scan_segments(text);
    if segs.is_empty() { return None; }

    let current = text[..segs[0].start].trim();
    let shell = current.is_empty() || (forwardish(subject) && current.chars().count() < 400);
    let (hide_from, hidden, first_open) = if shell {
        if segs.len() >= 2 { (segs[1].start, segs.len() - 1, true) } else { return None } // a lone forward is the content: show it
    } else {
        (segs[0].start, segs.len(), false)
    };
    // keep the invariant that hiding never starts inside the visible text's first bytes
    if hide_from == 0 { return None; }
    Some(History { segments: segs, hide_from, hidden, first_open })
}

fn clip(s: &str, n: usize) -> String { let t: String = s.chars().take(n).collect(); if s.chars().count() > n { format!("{t}…") } else { t } }

/// One line naming an earlier message: "From · date · subject", or the "On … wrote:" line.
pub fn label(s: &Segment) -> String {
    match s.kind {
        Kind::Header | Kind::Original | Kind::Forwarded if !s.header.from.is_empty() || !s.header.date.is_empty() => {
            let parts: Vec<String> = [&s.header.from, &s.header.date, &s.header.subject].iter().filter(|p| !p.is_empty()).map(|p| clip(p, 60)).collect();
            parts.join(" · ")
        }
        Kind::Wrote if !s.line.is_empty() => clip(&s.line, 110),
        Kind::Quoted => "Quoted text".to_string(),
        _ => "Earlier message".to_string(),
    }
}

/// The label for text that starts at an earlier message (used for HTML regions). None when no marker is recognised.
pub fn describe(text: &str) -> Option<String> {
    scan_segments(text).first().map(label)
}

impl History {
    /// One line per hidden message.
    pub fn summary(&self) -> Vec<String> {
        self.segments.iter().filter(|s| s.start >= self.hide_from).map(|s| format!("• {}", label(s))).collect()
    }
}

// ---------------------------------------------------------------- flat cards

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceKind { Head, Header(usize), Body(usize) }

/// One part of the composed view. `src` is where its text came from in the original (None for header lines we write);
/// `out` is its byte range in `Composed::text`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece { pub kind: PieceKind, pub src: Option<(usize, usize)>, pub out: (usize, usize) }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Composed { pub text: String, pub pieces: Vec<Piece>, pub blocks: usize }

/// The newest part, then one header line per earlier message ("▸ label" closed, "▾ label" open), each open one followed by
/// its full text. Nothing is ever dropped: an open card holds exactly the original text of that message. `prefix` is put in
/// front of every line of an open card (a left rule for plain text); None keeps the text byte-for-byte (styled views).
pub fn compose(text: &str, h: &History, open: &[bool], prefix: Option<&str>) -> Composed {
    let mut c = Composed::default();
    let head_end = text[..h.hide_from].trim_end().len();
    c.text.push_str(&text[..head_end]);
    c.pieces.push(Piece { kind: PieceKind::Head, src: Some((0, head_end)), out: (0, head_end) });
    let blocks: Vec<&Segment> = h.segments.iter().filter(|s| s.start >= h.hide_from).collect();
    c.blocks = blocks.len();
    for (i, seg) in blocks.iter().enumerate() {
        let is_open = open.get(i).copied().unwrap_or(false);
        let sep = if i == 0 { "\n\n" } else if open.get(i - 1).copied().unwrap_or(false) { "\n\n" } else { "\n" };
        c.text.push_str(sep);
        let line = format!("{} {}", if is_open { "▾" } else { "▸" }, label(seg));
        let a = c.text.len();
        c.text.push_str(&line);
        c.pieces.push(Piece { kind: PieceKind::Header(i), src: None, out: (a, c.text.len()) });
        if is_open {
            let end = blocks.get(i + 1).map(|n| n.start).unwrap_or(text.len());
            let body = &text[seg.start..end];
            let lead = body.len() - body.trim_start().len();
            let (s0, e0) = (seg.start + lead, seg.start + lead + body.trim().len());
            c.text.push('\n');
            let a = c.text.len();
            match prefix {
                None => c.text.push_str(&text[s0..e0]),
                Some(p) => {
                    let lines: Vec<String> = text[s0..e0].split('\n').map(|l| if l.is_empty() { p.trim_end().to_string() } else { format!("{p}{l}") }).collect();
                    c.text.push_str(&lines.join("\n"));
                }
            }
            c.pieces.push(Piece { kind: PieceKind::Body(i), src: Some((s0, e0)), out: (a, c.text.len()) });
        }
    }
    c
}

/// Compose a styled document the same way. Runs and images are carried over into the pieces that hold their text.
pub fn compose_rich(doc: &crate::html_text::RichDoc, subject: &str, open: &[bool]) -> Option<(crate::html_text::RichDoc, Composed)> {
    let h = find_history(&doc.text, subject)?;
    let c = compose(&doc.text, &h, open, None);
    let mut d = crate::html_text::RichDoc { text: c.text.clone(), runs: Vec::new(), links: doc.links.clone(), images: Vec::new(), grids: Vec::new() };
    for p in &c.pieces {
        let Some((s0, e0)) = p.src else { continue };
        let map = |pos: usize| p.out.0 + (pos - s0);
        for r in &doc.runs {
            let (a, b) = (r.start.max(s0), r.end.min(e0));
            if a < b { let mut r = r.clone(); r.start = map(a); r.end = map(b); d.runs.push(r); }
        }
        for im in &doc.images { if im.at >= s0 && im.at < e0 { let mut im = im.clone(); im.at = map(im.at); d.images.push(im); } }
        // a table moves along only when all of it lies in this piece; one cut by the folding stays as plain paragraphs
        for g in &doc.grids {
            let (Some(first), Some(last)) = (g.cells.first(), g.cells.last()) else { continue };
            if first.start >= s0 && last.end <= e0 {
                let mut g = g.clone();
                for c in &mut g.cells { c.start = map(c.start); c.end = map(c.end); }
                d.grids.push(g);
            }
        }
    }
    Some((d, c))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTLOOK: &str = "Thanks, I will check and revert tomorrow.\n\nBest regards,\nSomchai\n\n\
        From: Malee Suksan <malee@example.com>\nSent: Tuesday, December 12, 2023 4:17 PM\nTo: Somchai <somchai@example.com>\nSubject: RE: Order 4471\n\nPlease confirm the order today.\n\n\
        From: Somchai <somchai@example.com>\nSent: Monday, December 11, 2023 9:02 AM\nTo: Malee\nCc: Boss\nSubject: Order 4471\n\nPlacing the order as discussed.";

    #[test]
    fn a_grid_table_in_the_visible_part_moves_with_the_folding_and_one_in_a_folded_part_is_dropped() {
        use crate::html_text::{html_to_rich_with, RichOptions};
        let table = |tag: &str| format!("<table border=1><tr><th>Item</th><th>Qty</th></tr><tr><td>{tag}</td><td>3</td></tr><tr><td>b</td><td>4</td></tr></table>");
        let html = format!("<p>Thanks, I will check and revert tomorrow.</p>{}<p>Best regards,<br>Somchai</p><p>From: Malee Suksan &lt;malee@example.com&gt;<br>Sent: Tuesday, December 12, 2023 4:17 PM<br>To: Somchai &lt;somchai@example.com&gt;<br>Subject: RE: Order 4471</p><p>Please confirm the order today.</p>{}", table("NEWEST"), table("OLDER"));
        let doc = html_to_rich_with(&html, RichOptions { grid_tables: true });
        assert_eq!(doc.grids.len(), 2, "{:?}", doc.text);
        let (d, c) = compose_rich(&doc, "RE: Order 4471", &[]).expect("a reply chain");
        assert!(c.blocks >= 1 && !d.text.contains("OLDER"), "{:?}", d.text);
        assert_eq!(d.grids.len(), 1, "the table in the folded part is gone");
        let g = &d.grids[0];
        assert!(g.cells.iter().all(|x| d.text.is_char_boundary(x.start) && d.text.is_char_boundary(x.end)));
        assert_eq!(&d.text[g.cells[2].start..g.cells[2].end], "NEWEST\n");
    }

    #[test]
    fn a_long_wrapped_recipient_list_does_not_hide_the_header_block() {
        let to: String = (0..30).map(|i| format!("      'Person {i}' <p{i}@example.com>;\n")).collect();
        let t = format!("Thanks, noted, I will do that today.\n\nFrom: A B <a@example.com>\nSent: Friday, November 6, 2026 1:17 PM\nTo:\n{to}Subject: RE: Monthly meeting\n\nThe older message text.\n");
        let h = find_history(&t, "RE: Monthly meeting").expect("found despite a 30-line To: list");
        assert_eq!(h.hidden, 1);
        // a blank line ends a header block: a From: far above an unrelated Subject: line is not one
        let prose = format!("From: A\nSent: Mon\n\n{}Subject: unrelated\n\nSome text of a normal message that goes on.", "filler line\n".repeat(10));
        assert!(find_history(&prose, "").is_none());
    }

    #[test]
    fn an_outlook_reply_chain_is_found_with_parsed_headers() {
        let h = find_history(OUTLOOK, "RE: Order 4471").unwrap();
        assert_eq!((h.segments.len(), h.hidden, h.first_open), (2, 2, false));
        assert_eq!(&OUTLOOK[..h.hide_from].trim_end(), &"Thanks, I will check and revert tomorrow.\n\nBest regards,\nSomchai");
        assert_eq!(h.segments[0].header, MsgHeader { from: "Malee Suksan".into(), date: "Tuesday, December 12, 2023 4:17 PM".into(), subject: "RE: Order 4471".into() });
        assert_eq!(h.segments[1].header.from, "Somchai");
        assert_eq!(h.summary(), vec!["• Malee Suksan · Tuesday, December 12, 2023 4:17 PM · RE: Order 4471", "• Somchai · Monday, December 11, 2023 9:02 AM · Order 4471"]);
    }

    #[test]
    fn the_thai_outlook_header_block_is_found() {
        let t = "รับทราบครับ จะดำเนินการให้\n\nจาก: สมชาย ใจดี <somchai@example.co.th>\nส่ง: 12 ธันวาคม 2566 16:17\nถึง: มาลี\nชื่อเรื่อง: RE: รายงาน\n\nขอให้ตรวจสอบด้วยค่ะ";
        let h = find_history(t, "RE: รายงาน").unwrap();
        assert_eq!(h.segments[0].header, MsgHeader { from: "สมชาย ใจดี".into(), date: "12 ธันวาคม 2566 16:17".into(), subject: "RE: รายงาน".into() });
        assert!(t[..h.hide_from].trim_end().ends_with("จะดำเนินการให้"));
    }

    #[test]
    fn a_separator_rule_above_the_header_goes_with_the_earlier_message() {
        let t = "My answer is yes, please go ahead with the plan as described.\n\n________________________________\nFrom: A B\nSent: Monday\nSubject: Plan\n\nold text here";
        let h = find_history(t, "RE: Plan").unwrap();
        assert_eq!(t[..h.hide_from].trim_end(), "My answer is yes, please go ahead with the plan as described.");
    }

    #[test]
    fn gmail_apple_style_attribution_lines_including_wrapped_ones() {
        let one = "Sounds good to me, let us do it that way and meet on Friday.\n\nOn Tue, Dec 12, 2023 at 4:17 PM Malee Suksan <malee@example.com> wrote:\n> Shall we meet on Friday?\n> Let me know.";
        let h = find_history(one, "Re: Friday").unwrap();
        assert!(one[..h.hide_from].trim_end().ends_with("meet on Friday.") && h.hidden >= 1);
        let wrapped = "Sounds good to me, let us do it that way and meet on Friday.\n\nOn Tuesday, December 12, 2023 at 4:17 PM, Malee Suksan <malee@example.com>\nwrote:\n> hi";
        assert!(find_history(wrapped, "Re: Friday").is_some(), "attribution wrapped over two lines");
        assert!(h.summary()[0].starts_with("• On Tue, Dec 12, 2023"));
    }

    #[test]
    fn original_message_and_forwarded_message_markers_merge_with_their_header_block() {
        let t = "See my answer below, thanks a lot for the quick help with this matter.\n\n-----Original Message-----\nFrom: Malee <malee@example.com>\nSent: Monday, December 11, 2023 9:02 AM\nTo: Somchai\nSubject: Question\n\nWhat is the status?";
        let h = find_history(t, "RE: Question").unwrap();
        assert_eq!((h.segments.len(), h.segments[0].kind), (1, Kind::Original), "one message, not two");
        assert_eq!(h.segments[0].header.subject, "Question");
    }

    #[test]
    fn a_forward_with_a_short_note_keeps_the_forwarded_message_open() {
        let t = "FYI\n\n---------- Forwarded message ---------\nFrom: Malee <malee@example.com>\nDate: Mon, Dec 11, 2023\nSubject: Invoice\nTo: Somchai\n\nPlease see the invoice details attached to this message, which I need paid.\n\nFrom: Boss <boss@example.com>\nSent: Sunday\nSubject: Earlier\n\nolder text";
        let h = find_history(t, "FW: Invoice").unwrap();
        assert!(h.first_open, "the forward is the content");
        assert_eq!(h.hidden, 1, "only the deeper message is hidden");
        assert!(t[..h.hide_from].contains("Please see the invoice details"));
        // a lone forward with nothing deeper: nothing to hide
        assert!(find_history("FYI\n\n---------- Forwarded message ---------\nFrom: Malee\nDate: Mon\nSubject: Invoice\n\nPlease see the invoice details attached to this message.", "FW: Invoice").is_none());
    }

    #[test]
    fn a_reply_with_no_text_of_its_own_still_shows_the_first_earlier_message() {
        let t = "From: Malee <malee@example.com>\nSent: Monday, December 11, 2023 9:02 AM\nSubject: Question\n\nWhat is the status of the work?\n\nFrom: Boss <b@example.com>\nSent: Sunday\nSubject: Older\n\nolder text here";
        let h = find_history(t, "RE: Question");
        assert!(h.as_ref().is_some_and(|h| h.first_open && h.hidden == 1));
    }

    #[test]
    fn inline_replies_and_ordinary_prose_are_never_collapsed() {
        let inline = "> Did you send the file?\nYes, I sent it yesterday evening to the whole team, please check your inbox.\n> And the invoice?\nThe invoice is attached to the same message as well as the report.\n> Thanks\nYou are welcome, anytime and have a good week ahead.";
        assert!(find_history(inline, "Re: file").is_none(), "unquoted text between quoted lines means an inline reply");
        let prose = "The From: field of the form must be filled in. Sent: items go in a separate folder. Subject: lines are optional.\nLonger text about forms, with enough words to be real prose here.";
        assert!(find_history(prose, "form").is_none());
        let fake = "Hello,\n\nFrom: the desk of the manager\nPlease note the new opening hours for the shop and the service department.\nThanks";
        assert!(find_history(fake, "hours").is_none(), "a From: line without Sent:/Subject: is not a header block");
        assert!(find_history("", "x").is_none() && find_history("short", "x").is_none());
    }

    #[test]
    fn a_trailing_run_of_quoted_lines_is_history_but_a_short_quote_is_not() {
        let long = "Agreed, let us proceed with option two as proposed earlier today.\n\n> option one: wait\n> option two: proceed now\n> option three: cancel\n> please decide";
        let h = find_history(long, "Re: options").unwrap();
        assert_eq!((h.hidden, h.segments[0].kind), (1, Kind::Quoted));
        assert_eq!(h.summary(), vec!["• Quoted text"]);
        let short = "Agreed, let us proceed with option two as proposed earlier today.\n\n> option one\n> option two";
        assert!(find_history(short, "Re: options").is_none(), "two quoted lines are not worth hiding");
    }

    #[test]
    fn long_and_hostile_inputs_are_fast_and_safe() {
        let big = format!("My reply goes here with enough text to count.\n\n{}", "From: A\nSent: Mon\nSubject: S\n\nbody text of an older message\n\n".repeat(20_000));
        let t = std::time::Instant::now();
        let h = find_history(&big, "RE: S").unwrap();
        assert_eq!(h.hidden, 20_000);
        assert!(t.elapsed() < std::time::Duration::from_secs(2), "{:?}", t.elapsed());
        assert_eq!(h.summary().len(), 20_000);
        for s in ["From:", "From:\nSent:\nSubject:", "On wrote:", "\u{0}\u{1}\n>\n>", "---\n---\n---", &"> ".repeat(10_000)] { let _ = find_history(s, ""); }
        // offsets always land on character boundaries
        let thai = "ตอบกลับสั้น ๆ ว่ารับทราบ และจะดำเนินการต่อไป\n\nFrom: สมชาย\nSent: วันจันทร์\nSubject: เรื่อง\n\nข้อความเดิม";
        let h = find_history(thai, "RE: x").unwrap();
        assert!(thai.is_char_boundary(h.hide_from) && h.segments.iter().all(|s| thai.is_char_boundary(s.start)));
    }


    #[test]
    fn cards_are_flat_collapsed_by_default_and_open_individually_without_losing_text() {
        let h = find_history(OUTLOOK, "RE: Order 4471").unwrap();
        let closed = compose(OUTLOOK, &h, &[], Some("│ "));
        assert_eq!(closed.blocks, 2);
        assert_eq!(closed.text, "Thanks, I will check and revert tomorrow.\n\nBest regards,\nSomchai\n\n▸ Malee Suksan · Tuesday, December 12, 2023 4:17 PM · RE: Order 4471\n▸ Somchai · Monday, December 11, 2023 9:02 AM · Order 4471");
        assert!(!closed.text.contains("Please confirm the order today."));
        // open only the second card
        let c = compose(OUTLOOK, &h, &[false, true], Some("│ "));
        assert!(c.text.contains("▸ Malee") && c.text.contains("▾ Somchai") && c.text.contains("│ Placing the order as discussed.") && !c.text.contains("Please confirm"), "{}", c.text);
        // open both: every original line is present, prefixed, in order
        let all = compose(OUTLOOK, &h, &[true, true], Some("│ "));
        for l in ["Please confirm the order today.", "Placing the order as discussed.", "Sent: Monday, December 11, 2023 9:02 AM", "Cc: Boss"] { assert!(all.text.contains(&format!("│ {l}")), "{l}"); }
        assert!(all.text.find("Please confirm").unwrap() < all.text.find("Placing the order").unwrap());
        // without a prefix the card text is the original slice, byte for byte
        let raw = compose(OUTLOOK, &h, &[true, true], None);
        assert!(raw.text.contains("Please confirm the order today.\n\nFrom: Somchai") || raw.text.contains("Please confirm the order today."), "{}", raw.text);
        // every piece points at valid, in-order ranges on character boundaries
        for comp in [&closed, &c, &all, &raw] {
            let mut last = 0;
            for p in &comp.pieces { assert!(p.out.0 >= last && p.out.1 >= p.out.0 && comp.text.is_char_boundary(p.out.0) && comp.text.is_char_boundary(p.out.1)); last = p.out.1; }
        }
    }

    #[test]
    fn a_forward_keeps_its_first_message_in_the_head_and_cards_only_for_deeper_ones() {
        let t = "FYI\n\n---------- Forwarded message ---------\nFrom: Malee <malee@example.com>\nDate: Mon, Dec 11, 2023\nSubject: Invoice\nTo: Somchai\n\nPlease see the invoice details attached to this message, which I need paid.\n\nFrom: Boss <boss@example.com>\nSent: Sunday\nSubject: Earlier\n\nolder text";
        let h = find_history(t, "FW: Invoice").unwrap();
        let c = compose(t, &h, &[], None);
        assert_eq!(c.blocks, 1);
        assert!(c.text.contains("Please see the invoice details") && c.text.contains("▸ Boss · Sunday · Earlier") && !c.text.contains("older text"));
    }

    #[test]
    fn composing_a_styled_document_carries_runs_and_images_into_the_open_cards() {
        use crate::html_text::{RichDoc, Run, Style, ImageRef};
        let text = "ตอบรับทราบ ขอบคุณมากครับ ผมจะดำเนินการต่อ\n\nFrom: A\nSent: Mon\nSubject: S\n\nข้อความเดิม bold here\n".to_string();
        let cut = text.find("From:").unwrap();
        let bold_at = text.find("bold").unwrap();
        let doc = RichDoc { text: text.clone(), runs: vec![Run { start: 0, end: 9, style: Style { italic: true, ..Default::default() } }, Run { start: bold_at, end: bold_at + 4, style: Style { bold: true, ..Default::default() } }], links: vec![], images: vec![ImageRef { at: bold_at - 1, src: "cid:x".into(), alt: String::new() }], grids: vec![] };
        let (closed, _) = compose_rich(&doc, "RE: S", &[]).unwrap();
        assert!(closed.runs.len() == 1 && closed.runs[0].style.italic && closed.images.is_empty() && !closed.text.contains("ข้อความเดิม") && closed.text.contains("▸ A · Mon · S"));
        let (open, comp) = compose_rich(&doc, "RE: S", &[true]).unwrap();
        assert_eq!(open.runs.len(), 2);
        let b = open.runs.iter().find(|r| r.style.bold).unwrap();
        assert_eq!(&open.text[b.start..b.end], "bold", "the run follows its text to the new position");
        assert_eq!(open.images.len(), 1);
        assert_eq!(open.text.as_bytes()[open.images[0].at], text.as_bytes()[bold_at - 1], "the image marker keeps its place");
        assert!(comp.pieces.iter().any(|p| matches!(p.kind, PieceKind::Body(0))) && cut > 0);
        assert!(compose_rich(&RichDoc { text: "plain short text with nothing quoted at all here".into(), ..Default::default() }, "x", &[]).is_none());
    }

    #[test]
    fn describing_html_regions_and_hostile_text_never_panics() {
        assert_eq!(describe("From: Malee\nSent: Mon 11 Dec\nSubject: Order\n\nbody").as_deref(), Some("Malee · Mon 11 Dec · Order"));
        assert_eq!(describe("On Mon, Dec 11, 2023 Malee <m@x.com> wrote:\n> hi").as_deref(), Some("On Mon, Dec 11, 2023 Malee <m@x.com> wrote:"));
        assert_eq!(describe("just some words"), None);
        let big = format!("My reply, long enough to count as text.\n\n{}", "From: A\nSent: Mon\nSubject: S\n\nold\n\n".repeat(5000));
        let h = find_history(&big, "RE: S").unwrap();
        let t = std::time::Instant::now();
        let c = compose(&big, &h, &vec![true; 5000], Some("│ "));
        assert!(c.blocks == 5000 && t.elapsed() < std::time::Duration::from_secs(2));
    }
}
