//! Draft -> RFC 5322 message, ready for SMTP. Output is 7-bit ASCII with CRLF line endings, so it is safe
//! for every server (no 8BITMIME or SMTPUTF8 needed). Thai/CJK/emoji live in encoded words and encoded bodies.
use mail_builder::MessageBuilder;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    pub name: Option<String>,
    pub addr: String,
}

impl Mailbox {
    pub fn new(addr: &str) -> Self { Mailbox { name: None, addr: addr.to_string() } }
    pub fn named(name: &str, addr: &str) -> Self { Mailbox { name: Some(name.to_string()), addr: addr.to_string() } }
}

#[derive(Debug, Clone)]
pub struct AttachmentIn {
    pub name: String,
    pub content_type: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct Draft {
    pub from: Mailbox,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    /// Receives the message but is never written into the headers.
    pub bcc: Vec<Mailbox>,
    pub subject: String,
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<AttachmentIn>,
}

impl Draft {
    pub fn new(from: Mailbox) -> Self {
        Draft { from, to: vec![], cc: vec![], bcc: vec![], subject: String::new(), body: String::new(),
                in_reply_to: None, references: vec![], attachments: vec![] }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComposeError {
    NoRecipients,
    /// Not a plain ASCII `local@domain`. (Internationalised addresses need SMTPUTF8, which we do not support.)
    BadAddress(String),
    /// A header value contained a line break or NUL: refused, never silently stripped.
    HeaderInjection(&'static str),
    Build(String),
}

impl std::fmt::Display for ComposeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ComposeError::NoRecipients => write!(f, "no recipients"),
            ComposeError::BadAddress(a) => write!(f, "not a valid address: {a:?}"),
            ComposeError::HeaderInjection(w) => write!(f, "line break not allowed in {w}"),
            ComposeError::Build(e) => write!(f, "cannot build message: {e}"),
        }
    }
}
impl std::error::Error for ComposeError {}

#[derive(Debug, Clone)]
pub struct Built {
    pub raw: Vec<u8>,
    pub message_id: String,
    /// Envelope recipients: to + cc + bcc, de-duplicated (case-insensitive).
    pub recipients: Vec<String>,
}

/// Plain ASCII `local@domain` with no characters that could change meaning in a header or an SMTP command.
pub fn valid_address(a: &str) -> bool {
    let Some((local, domain)) = a.split_once('@') else { return false };
    let ok = |s: &str| !s.is_empty() && s.len() <= 254 && s.bytes().all(|b| b.is_ascii_graphic() && !b"<>()[]\\,;:\"@".contains(&b));
    ok(local) && ok(domain) && !domain.starts_with('.') && !domain.ends_with('.') && !domain.contains("..")
}

fn no_breaks(s: &str, what: &'static str) -> Result<(), ComposeError> {
    if s.contains(['\r', '\n', '\0']) { Err(ComposeError::HeaderInjection(what)) } else { Ok(()) }
}

fn check(m: &Mailbox) -> Result<(), ComposeError> {
    no_breaks(&m.addr, "an address")?;
    if let Some(n) = &m.name { no_breaks(n, "a display name")?; }
    if !valid_address(&m.addr) { return Err(ComposeError::BadAddress(m.addr.clone())); }
    Ok(())
}

/// A new `local@domain` message id (no angle brackets).
pub fn fresh_message_id(domain: &str) -> String { fresh_id(domain) }

fn fresh_id(domain: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut h = blake3::Hasher::new();
    h.update(&nanos.to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    h.update(&N.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    format!("{}@{domain}", &h.finalize().to_hex()[..24])
}

fn addr_list(v: &[Mailbox]) -> Vec<mail_builder::headers::address::Address<'static>> {
    v.iter().map(|m| match &m.name {
        Some(n) if !n.is_empty() => mail_builder::headers::address::Address::new_address(Some(n.clone()), m.addr.clone()),
        _ => mail_builder::headers::address::Address::new_address(None::<String>, m.addr.clone()),
    }).collect()
}

/// `now` is Unix seconds (passed in so tests are deterministic).
pub fn build(d: &Draft, now: i64) -> Result<Built, ComposeError> {
    check(&d.from)?;
    for m in d.to.iter().chain(&d.cc).chain(&d.bcc) { check(m)?; }
    no_breaks(&d.subject, "the subject")?;
    if let Some(r) = &d.in_reply_to { no_breaks(r, "In-Reply-To")?; }
    for r in &d.references { no_breaks(r, "References")?; }
    for a in &d.attachments { no_breaks(&a.name, "an attachment name")?; no_breaks(&a.content_type, "an attachment type")?; }

    let mut recipients: Vec<String> = Vec::new();
    for m in d.to.iter().chain(&d.cc).chain(&d.bcc) {
        if !recipients.iter().any(|r| r.eq_ignore_ascii_case(&m.addr)) { recipients.push(m.addr.clone()); }
    }
    if recipients.is_empty() { return Err(ComposeError::NoRecipients); }

    let domain = d.from.addr.rsplit('@').next().unwrap_or("localhost");
    let id = fresh_id(domain);
    let mut b = MessageBuilder::new()
        .from(addr_list(std::slice::from_ref(&d.from)))
        .subject(d.subject.clone())
        .message_id(id.clone())
        .date(now)
        .text_body(d.body.clone());
    if !d.to.is_empty() { b = b.to(addr_list(&d.to)); }
    if !d.cc.is_empty() { b = b.cc(addr_list(&d.cc)); }
    if let Some(r) = &d.in_reply_to { b = b.in_reply_to(r.trim_matches(['<', '>']).to_string()); }
    if !d.references.is_empty() {
        b = b.references(d.references.iter().map(|r| r.trim_matches(['<', '>']).to_string()).collect::<Vec<_>>());
    }
    for a in &d.attachments { b = b.attachment(a.content_type.clone(), a.name.clone(), a.data.clone()); }

    let raw = b.write_to_vec().map_err(|e| ComposeError::Build(e.to_string()))?;
    Ok(Built { raw, message_id: format!("<{id}>"), recipients })
}

/// Bare LF / CR -> CRLF, leaving existing CRLF alone. Idempotent.
pub fn normalize_crlf(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 40);
    let mut i = 0;
    while i < raw.len() {
        match raw[i] {
            b'\r' if raw.get(i + 1) == Some(&b'\n') => { out.extend_from_slice(b"\r\n"); i += 2; }
            b'\r' | b'\n' => { out.extend_from_slice(b"\r\n"); i += 1; }
            c => { out.push(c); i += 1; }
        }
    }
    out
}

/// Parse what a person types in To/Cc: `a@b.c`, `Name <a@b.c>`, `"Last, First" <a@b.c>`, separated by commas,
/// semicolons or newlines. Returns the first thing that is not an address as an error, so nothing is silently dropped.
pub fn parse_mailboxes(input: &str) -> Result<Vec<Mailbox>, ComposeError> {
    // split on separators that are not inside quotes or angle brackets
    let (mut parts, mut cur, mut in_q, mut in_a) = (Vec::<String>::new(), String::new(), false, false);
    for c in input.chars() {
        match c {
            '"' => { in_q = !in_q; cur.push(c); }
            '<' if !in_q => { in_a = true; cur.push(c); }
            '>' if !in_q => { in_a = false; cur.push(c); }
            ',' | ';' | '\n' | '\r' if !in_q && !in_a => { parts.push(std::mem::take(&mut cur)); }
            _ => cur.push(c),
        }
    }
    parts.push(cur);
    let mut out = vec![];
    for p in parts.iter().map(|p| p.trim()).filter(|p| !p.is_empty()) {
        let m = match (p.rfind('<'), p.ends_with('>')) {
            (Some(i), true) => {
                let name = p[..i].trim().trim_matches('"').trim();
                Mailbox { name: (!name.is_empty()).then(|| name.to_string()), addr: p[i + 1..p.len() - 1].trim().to_string() }
            }
            _ => Mailbox { name: None, addr: p.to_string() },
        };
        check(&m)?;
        out.push(m);
    }
    Ok(out)
}

/// The inverse of `parse_mailboxes`, for showing recipients in a To field.
pub fn format_mailboxes(v: &[Mailbox]) -> String {
    v.iter().map(|m| match &m.name {
        Some(n) if n.contains([',', ';', '<', '>', '"']) => format!("\"{}\" <{}>", n.replace('"', "'"), m.addr),
        Some(n) if !n.is_empty() => format!("{n} <{}>", m.addr),
        _ => m.addr.clone(),
    }).collect::<Vec<_>>().join(", ")
}

/// Unix seconds -> "2026-11-29 10:30 UTC" (no time-zone database needed).
pub fn fmt_utc(ts: i64) -> String {
    let (days, secs) = (ts.div_euclid(86400), ts.rem_euclid(86400));
    // civil-from-days (Howard Hinnant)
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", secs / 3600, secs % 3600 / 60)
}

fn re_subject(s: &str) -> String {
    let t = s.trim();
    let lower = t.to_lowercase();
    if lower.starts_with("re:") || lower.starts_with("re :") { t.to_string() } else if t.is_empty() { "Re:".into() } else { format!("Re: {t}") }
}

/// A reply to `orig`: addressed to Reply-To (else From), quoted text, and the threading headers set.
/// With `all`, the other recipients are kept, except the sender's own address.
pub fn reply_draft(orig: &crate::render::Rendered, me: &Mailbox, all: bool) -> Draft {
    let is_me = |m: &Mailbox| m.addr.eq_ignore_ascii_case(&me.addr);
    let mut d = Draft::new(me.clone());
    d.to = if !orig.reply_to_list.is_empty() { orig.reply_to_list.clone() } else { orig.from_list.clone() };
    if all {
        for m in orig.to_list.iter().chain(&orig.cc_list) {
            let seen = d.to.iter().chain(&d.cc).any(|x| x.addr.eq_ignore_ascii_case(&m.addr));
            if !is_me(m) && !seen { d.cc.push(m.clone()); }
        }
    }
    d.to.retain(|m| !is_me(m) || orig.from_list.iter().all(is_me)); // replying to yourself keeps the address
    d.subject = re_subject(&orig.subject);
    let who = orig.from_list.first().map(|m| m.name.clone().unwrap_or_else(|| m.addr.clone())).unwrap_or_default();
    let quoted: String = orig.body.lines().map(|l| if l.is_empty() { ">\n".to_string() } else { format!("> {l}\n") }).collect();
    d.body = format!("\n\nOn {}, {who} wrote:\n{quoted}", fmt_utc(orig.date));
    if !orig.message_id.is_empty() { d.in_reply_to = Some(orig.message_id.clone()); }
    d.references = orig.references.clone();
    if !orig.message_id.is_empty() { d.references.push(orig.message_id.clone()); }
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::render;

    const NOW: i64 = 1_790_000_000; // fixed clock

    fn draft() -> Draft {
        let mut d = Draft::new(Mailbox::named("สมชาย ใจดี", "somchai@example.co.th"));
        d.to = vec![Mailbox::named("田中太郎", "tanaka@example.jp"), Mailbox::new("plain@example.com")];
        d.subject = "ประชุมพรุ่งนี้ 会議 🎉".into();
        d.body = "สวัสดีครับ\n明日の会議は10時です。\n你好，世界 🎉\n".into();
        d
    }

    #[test]
    fn multilingual_message_roundtrips_through_our_own_renderer() {
        let b = build(&draft(), NOW).unwrap();
        let r = render(&b.raw).expect("parses");
        assert_eq!(r.subject, "ประชุมพรุ่งนี้ 会議 🎉");
        assert_eq!(r.from, "สมชาย ใจดี <somchai@example.co.th>");
        assert_eq!(r.to, "田中太郎 <tanaka@example.jp>, plain@example.com");
        assert!(r.body.contains("สวัสดีครับ") && r.body.contains("明日の会議は10時です。") && r.body.contains("你好，世界 🎉"), "{:?}", r.body);
        assert_eq!(r.date, NOW);
    }

    #[test]
    fn output_is_seven_bit_crlf_with_short_lines() {
        let mut d = draft();
        d.body = "ก".repeat(5000); // one very long non-ASCII line
        let b = build(&d, NOW).unwrap();
        assert!(b.raw.is_ascii(), "must be 7-bit clean");
        let s = String::from_utf8(b.raw.clone()).unwrap();
        assert!(!s.replace("\r\n", "").contains(['\r', '\n']), "only CRLF line endings");
        assert!(s.split("\r\n").all(|l| l.len() <= 998), "RFC 5322 line limit");
        assert_eq!(normalize_crlf(&b.raw), b.raw, "already normalized");
    }

    #[test]
    fn bcc_gets_the_mail_but_never_appears_in_the_headers() {
        let mut d = draft();
        d.bcc = vec![Mailbox::new("secret@example.org")];
        let b = build(&d, NOW).unwrap();
        assert!(b.recipients.contains(&"secret@example.org".to_string()));
        assert!(!String::from_utf8_lossy(&b.raw).to_lowercase().contains("secret@example.org"));
        assert!(!String::from_utf8_lossy(&b.raw).to_lowercase().contains("bcc:"));
    }

    #[test]
    fn recipients_are_deduplicated_case_insensitively() {
        let mut d = draft();
        d.cc = vec![Mailbox::new("PLAIN@example.com")];
        d.bcc = vec![Mailbox::new("plain@Example.com")];
        assert_eq!(build(&d, NOW).unwrap().recipients, ["tanaka@example.jp", "plain@example.com"]);
    }

    #[test]
    fn header_injection_is_refused_everywhere() {
        let evil = "x\r\nBcc: attacker@evil.example";
        let cases: Vec<Box<dyn Fn(&mut Draft)>> = vec![
            Box::new(move |d| d.subject = evil.into()),
            Box::new(move |d| d.from.name = Some(evil.into())),
            Box::new(move |d| d.to[0].name = Some(evil.into())),
            Box::new(move |d| d.to[0].addr = format!("a@b.c{evil}")),
            Box::new(move |d| d.in_reply_to = Some(evil.into())),
            Box::new(move |d| d.references = vec![evil.into()]),
            Box::new(move |d| d.attachments = vec![AttachmentIn { name: evil.into(), content_type: "text/plain".into(), data: vec![1] }]),
            Box::new(|d| d.subject = "lf only\nBcc: a@b.c".into()),
            Box::new(|d| d.subject = "nul\0".into()),
        ];
        for (i, f) in cases.iter().enumerate() {
            let mut d = draft();
            f(&mut d);
            assert!(matches!(build(&d, NOW), Err(ComposeError::HeaderInjection(_)) | Err(ComposeError::BadAddress(_))), "case {i} must be refused");
        }
    }

    #[test]
    fn bad_addresses_and_empty_recipients_are_errors() {
        for a in ["", "nobody", "a@", "@b.c", "a b@c.d", "a@b..c", "a@.b", "a<b>@c.d", "a@b.c,d@e.f", "สมชาย@example.co.th", "a@เว็บ.ไทย", "a@b.c;rm -rf"] {
            assert!(!valid_address(a), "{a:?} must be rejected");
        }
        for a in ["a@b.c", "first.last+tag@sub.example.co.th", "o'neil@example.com", "x@localhost"] {
            assert!(valid_address(a), "{a:?} must be accepted");
        }
        let mut d = draft();
        d.to.clear();
        assert_eq!(build(&d, NOW).unwrap_err(), ComposeError::NoRecipients);
        d.to = vec![Mailbox::new("not an address")];
        assert!(matches!(build(&d, NOW), Err(ComposeError::BadAddress(_))));
    }

    #[test]
    fn attachments_survive_with_unicode_names() {
        let mut d = draft();
        let data: Vec<u8> = (0..=255u8).cycle().take(30_000).collect();
        d.attachments = vec![AttachmentIn { name: "รายงานสรุป 2026.pdf".into(), content_type: "application/pdf".into(), data: data.clone() }];
        let b = build(&d, NOW).unwrap();
        assert!(b.raw.is_ascii());
        let r = render(&b.raw).unwrap();
        assert_eq!(r.attachments.len(), 1);
        assert_eq!((r.attachments[0].name.as_str(), r.attachments[0].size), ("รายงานสรุป 2026.pdf", 30_000));
        let m = mail_parser::MessageParser::default().parse(&b.raw).unwrap();
        assert_eq!(m.attachment(0).unwrap().contents(), &data[..], "bytes identical after the round trip");
    }

    #[test]
    fn replies_carry_threading_headers_and_ids_are_unique() {
        let mut d = draft();
        d.in_reply_to = Some("<orig@x.example>".into());
        d.references = vec!["<root@x.example>".into(), "<orig@x.example>".into()];
        let (a, b) = (build(&d, NOW).unwrap(), build(&d, NOW).unwrap());
        assert_ne!(a.message_id, b.message_id);
        assert!(a.message_id.starts_with('<') && a.message_id.ends_with("@example.co.th>"), "{}", a.message_id);
        let m = mail_parser::MessageParser::default().parse(&a.raw).unwrap();
        assert_eq!(m.in_reply_to().as_text(), Some("orig@x.example"));
        assert_eq!(m.message_id(), Some(a.message_id.trim_matches(['<', '>'])));
    }

    #[test]
    fn normalize_crlf_fixes_bare_line_endings_only() {
        assert_eq!(normalize_crlf(b"a\nb\r\nc\rd"), b"a\r\nb\r\nc\r\nd");
        assert_eq!(normalize_crlf(b""), b"");
    }

    #[test]
    fn typed_recipients_are_parsed_without_dropping_anything() {
        let v = parse_mailboxes("a@b.c, สมชาย ใจดี <somchai@example.co.th>; \"Last, First\" <lf@x.org>\n田中 <t@x.jp>").unwrap();
        assert_eq!(v, vec![
            Mailbox::new("a@b.c"), Mailbox::named("สมชาย ใจดี", "somchai@example.co.th"),
            Mailbox::named("Last, First", "lf@x.org"), Mailbox::named("田中", "t@x.jp")]);
        assert!(parse_mailboxes("").unwrap().is_empty() && parse_mailboxes(" , ; ").unwrap().is_empty());
        assert!(matches!(parse_mailboxes("a@b.c, not an address"), Err(ComposeError::BadAddress(_))), "a bad entry is an error, not skipped");
        assert!(matches!(parse_mailboxes("Name <broken>"), Err(ComposeError::BadAddress(_))));
        assert!(parse_mailboxes("a@b.c\r\nBcc: x@y.z").is_err(), "a pasted line break cannot smuggle a header: the second line is not an address");
    }

    #[test]
    fn utc_formatting_is_correct_across_edge_cases() {
        assert_eq!(fmt_utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(fmt_utc(951_782_400), "2000-02-29 00:00 UTC", "leap day");
        assert_eq!(fmt_utc(1_772_422_200), "2026-03-02 03:30 UTC");
        assert_eq!(fmt_utc(-86_400), "1969-12-31 00:00 UTC");
        assert_eq!(fmt_utc(4_102_444_799), "2099-12-31 23:59 UTC");
    }

    fn original() -> crate::render::Rendered {
        render("From: =?UTF-8?B?4Liq4Lih4LiK4Liy4Lii?= <somchai@example.co.th>\r\nTo: me@example.com, other@example.org\r\nCc: third@example.net, ME@example.com\r\nSubject: ประชุมพรุ่งนี้\r\nDate: Mon, 02 Mar 2026 10:30:00 +0700\r\nMessage-ID: <orig@host>\r\nReferences: <root@host>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nสวัสดีครับ\r\n\r\n会議は10時です".as_bytes()).unwrap()
    }

    #[test]
    fn reply_quotes_threads_and_addresses_the_sender() {
        let me = Mailbox::new("me@example.com");
        let d = reply_draft(&original(), &me, false);
        assert_eq!(d.to, vec![Mailbox::named("สมชาย", "somchai@example.co.th")]);
        assert!(d.cc.is_empty());
        assert_eq!(d.subject, "Re: ประชุมพรุ่งนี้");
        assert_eq!(d.in_reply_to.as_deref(), Some("<orig@host>"));
        assert_eq!(d.references, ["<root@host>", "<orig@host>"]);
        assert!(d.body.starts_with("\n\nOn 2026-03-02 03:30 UTC, สมชาย wrote:\n> สวัสดีครับ\n>\n> 会議は10時です"), "{:?}", d.body);
        // and it must be buildable and read back
        let b = build(&Draft { to: d.to.clone(), ..d }, NOW).unwrap();
        assert!(render(&b.raw).unwrap().body.contains("> 会議は10時です"));
    }

    #[test]
    fn reply_all_keeps_others_but_never_the_senders_own_address_or_duplicates() {
        let me = Mailbox::new("me@example.com");
        let d = reply_draft(&original(), &me, true);
        assert_eq!(d.to.iter().map(|m| m.addr.as_str()).collect::<Vec<_>>(), ["somchai@example.co.th"]);
        assert_eq!(d.cc.iter().map(|m| m.addr.as_str()).collect::<Vec<_>>(), ["other@example.org", "third@example.net"], "no 'me', in any letter case");
    }

    #[test]
    fn reply_prefers_reply_to_and_does_not_stack_re_prefixes() {
        let r = render(b"From: a@x.com\r\nReply-To: list@x.org\r\nSubject: RE: already\r\n\r\nhi\r\n").unwrap();
        let d = reply_draft(&r, &Mailbox::new("me@example.com"), false);
        assert_eq!((d.to[0].addr.as_str(), d.subject.as_str()), ("list@x.org", "RE: already"));
        assert!(d.in_reply_to.is_none(), "no Message-ID, so no In-Reply-To");
        assert_eq!(reply_draft(&render(b"From: a@x.com\r\n\r\nhi").unwrap(), &Mailbox::new("me@example.com"), false).subject, "Re:");
    }

    #[test]
    fn formatting_recipients_round_trips_through_the_parser() {
        let v = vec![Mailbox::new("a@b.c"), Mailbox::named("สมชาย ใจดี", "s@x.th"), Mailbox::named("Last, First", "lf@x.org"), Mailbox::named("田中", "t@x.jp")];
        assert_eq!(parse_mailboxes(&format_mailboxes(&v)).unwrap(), v);
        assert_eq!(format_mailboxes(&[]), "");
    }
}
