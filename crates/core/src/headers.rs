//! Robust decoding of RFC 2047 encoded-words in headers.
//!
//! Some senders split an encoded word in the middle of a multi-byte character (every Thai letter is 3 bytes in UTF-8), which
//! the standard forbids. Decoding each word alone then yields U+FFFD at every cut. Mail clients that read such mail correctly
//! first JOIN adjacent encoded words of the same charset and decode the joined bytes once. That is what this does.

fn b64_decode(s: &str) -> Vec<u8> {
    let v = |c: u8| -> Option<u32> { match c { b'A'..=b'Z' => Some((c - b'A') as u32), b'a'..=b'z' => Some((c - b'a' + 26) as u32), b'0'..=b'9' => Some((c - b'0' + 52) as u32), b'+' => Some(62), b'/' => Some(63), _ => None } };
    let (mut out, mut acc, mut n) = (Vec::with_capacity(s.len() * 3 / 4), 0u32, 0);
    for c in s.bytes() {
        let Some(x) = v(c) else { continue }; // padding and stray characters are skipped
        acc = acc << 6 | x;
        n += 1;
        if n == 4 { out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]); acc = 0; n = 0; }
    }
    match n { 2 => out.push((acc >> 4) as u8), 3 => out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]), _ => {} }
    out
}

fn q_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match b[i] {
            b'_' => out.push(b' '),
            b'=' if i + 2 < b.len() + 0 && b[i + 1].is_ascii_hexdigit() && b[i + 2].is_ascii_hexdigit() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    out
}

enum Tok { Lit(String), Enc { charset: String, bytes: Vec<u8> } }

fn tokenize(v: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut lit = String::new();
    let mut rest = v;
    while !rest.is_empty() {
        if rest.starts_with("=?") {
            // =?charset?B|Q?text?=
            let body = &rest[2..];
            let parsed = (|| {
                let cs_end = body.find('?')?;
                let charset = &body[..cs_end];
                let after = &body[cs_end + 1..];
                let enc = after.chars().next()?;
                if !after[enc.len_utf8()..].starts_with('?') { return None; }
                let text_start = enc.len_utf8() + 1;
                let text_end = after[text_start..].find("?=")? + text_start;
                let text = &after[text_start..text_end];
                if charset.is_empty() || charset.contains(char::is_whitespace) || text.contains(char::is_whitespace) { return None; }
                let bytes = match enc { 'B' | 'b' => b64_decode(text), 'Q' | 'q' => q_decode(text), _ => return None };
                let consumed = 2 + cs_end + 1 + text_start + (text_end - text_start) + 2;
                Some((charset.to_ascii_lowercase().split('*').next().unwrap_or("").to_string(), bytes, consumed))
            })();
            if let Some((charset, bytes, used)) = parsed {
                if !lit.is_empty() { toks.push(Tok::Lit(std::mem::take(&mut lit))); }
                toks.push(Tok::Enc { charset, bytes });
                rest = &rest[used..];
                continue;
            }
        }
        let c = rest.chars().next().unwrap();
        lit.push(c);
        rest = &rest[c.len_utf8()..];
    }
    if !lit.is_empty() { toks.push(Tok::Lit(lit)); }
    toks
}

fn decode_bytes(charset: &str, bytes: &[u8]) -> String {
    if charset == "utf-8" || charset == "utf8" || charset == "us-ascii" || charset.is_empty() { return String::from_utf8_lossy(bytes).into_owned(); }
    match encoding_rs::Encoding::for_label(charset.as_bytes()) {
        Some(e) => e.decode_without_bom_handling(bytes).0.into_owned(),
        None => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Decode a header value, joining adjacent encoded words of the same charset first.
pub fn decode_words(value: &str) -> String {
    let toks = tokenize(value);
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < toks.len() {
        match &toks[i] {
            Tok::Lit(t) => {
                // whitespace between two encoded words is not part of the text
                let between = t.chars().all(char::is_whitespace) && i > 0 && matches!(toks[i - 1], Tok::Enc { .. }) && matches!(toks.get(i + 1), Some(Tok::Enc { .. }));
                if !between { out.push_str(t); }
                i += 1;
            }
            Tok::Enc { charset, bytes } => {
                let mut joined = bytes.clone();
                let mut j = i + 1;
                loop {
                    let skip = match toks.get(j) { Some(Tok::Lit(t)) if t.chars().all(char::is_whitespace) => 1, _ => 0 };
                    match toks.get(j + skip) {
                        Some(Tok::Enc { charset: c2, bytes: b2 }) if c2 == charset => { joined.extend_from_slice(b2); j += skip + 1; }
                        _ => break,
                    }
                }
                out.push_str(&decode_bytes(charset, &joined));
                i = j;
            }
        }
    }
    out
}

/// The value of the first header called `name` (unfolded), from raw message bytes.
pub fn raw_header(raw: &[u8], name: &str) -> Option<String> {
    let head = &raw[..raw.len().min(64 * 1024)];
    let text = String::from_utf8_lossy(head);
    let end = text.find("\r\n\r\n").or_else(|| text.find("\n\n")).unwrap_or(text.len());
    let (mut value, mut found) = (String::new(), false);
    for line in text[..end].lines() {
        if found {
            if line.starts_with([' ', '\t']) { value.push(' '); value.push_str(line.trim_start()); continue; }
            break;
        }
        if let Some((n, v)) = line.split_once(':') {
            if n.trim().eq_ignore_ascii_case(name) { found = true; value = v.trim().to_string(); }
        }
    }
    found.then_some(value)
}

/// If the parser's result for a header has replacement characters and the raw header has encoded words, decode it again robustly.
pub fn repair(raw: &[u8], header: &str, parsed: &str) -> String {
    if !parsed.contains('\u{FFFD}') { return parsed.to_string(); }
    match raw_header(raw, header) {
        Some(v) if v.contains("=?") => { let fixed = decode_words(&v); if fixed.matches('\u{FFFD}').count() < parsed.matches('\u{FFFD}').count() { fixed } else { parsed.to_string() } }
        _ => parsed.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(data: &[u8]) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut o = String::new();
        for c in data.chunks(3) {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for k in 0..4 { o.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); }
        }
        o
    }

    /// Split a string's UTF-8 bytes at the given offsets (which fall inside characters) into B-encoded words.
    fn split_words(s: &str, cuts: &[usize]) -> String {
        let b = s.as_bytes();
        let mut parts = vec![];
        let mut at = 0;
        for &c in cuts.iter().chain([&b.len()]) { parts.push(format!("=?UTF-8?B?{}?=", b64(&b[at..c]))); at = c; }
        parts.join("\r\n ")
    }

    const THAI: &str = "รายงานการแบ่งตัวอักษรไทยกลางคัน [62004] แจ้งยกเลิก";

    #[test]
    fn encoded_words_cut_inside_thai_characters_are_joined_before_decoding() {
        let h = split_words(THAI, &[7, 20, 41]); // none of these offsets is a character boundary
        assert!(!THAI.is_char_boundary(7) && !THAI.is_char_boundary(20) && !THAI.is_char_boundary(41), "the test needs cuts inside characters");
        assert_eq!(decode_words(&h), THAI);
        // what a one-word-at-a-time decoder produces: damage at every cut
        let naive: String = h.split("\r\n ").map(|w| decode_words(w)).collect();
        assert!(naive.contains('\u{FFFD}'), "sanity: separate decoding really is broken");
    }

    #[test]
    fn q_encoding_split_mid_character_and_mixed_literals() {
        assert_eq!(decode_words("=?UTF-8?Q?=E0=B8?= =?UTF-8?Q?=AA=E0=B8=A7?="), "สว");
        assert_eq!(decode_words("Re: =?utf-8?B?4Liq?= =?utf-8?B?4Lin4Lix?= end"), "Re: สวั end");
        assert_eq!(decode_words("a =?UTF-8?Q?b_c?= d"), "a b c d");
        assert_eq!(decode_words("plain subject, no encoding"), "plain subject, no encoding");
    }

    #[test]
    fn different_charsets_are_not_merged_and_legacy_charsets_decode() {
        assert_eq!(decode_words("=?UTF-8?B?4Liq?= =?ISO-8859-1?Q?caf=E9?="), "สcafé");
        assert_eq!(decode_words("=?windows-874?B?ysfRyrTV?="), "สวัสดี");
        assert_eq!(decode_words("=?Shift_JIS?B?k/qWe4zq?="), "日本語");
        assert_eq!(decode_words("=?x-unknown-charset?Q?abc?="), "abc", "unknown charsets fall back instead of failing");
    }

    #[test]
    fn malformed_words_do_not_panic_and_stay_visible() {
        for h in ["=?", "=?utf-8?", "=?utf-8?B?", "=?utf-8?B?!!!!?=", "=?utf-8?X?abc?=", "=??B??=", "=?utf-8?Q?=?=", "=?utf-8?Q?=E?=", "?==?", "=?a?B?" ] { let _ = decode_words(h); }
        assert_eq!(decode_words("=?utf-8?X?abc?= tail"), "=?utf-8?X?abc?= tail", "an invalid word is left as text, not dropped");
    }

    #[test]
    fn raw_header_is_found_unfolded_and_case_insensitively() {
        let raw = b"From: a@x.com\r\nSUBJECT: first\r\n second part\r\n\tthird\r\nTo: b@x.com\r\n\r\nbody Subject: not this\r\n";
        assert_eq!(raw_header(raw, "subject").as_deref(), Some("first second part third"));
        assert_eq!(raw_header(raw, "to").as_deref(), Some("b@x.com"));
        assert_eq!(raw_header(raw, "cc"), None);
    }

    #[test]
    fn repair_fixes_only_broken_subjects_and_leaves_everything_else_alone() {
        let raw = format!("From: a@x.com\r\nSubject: {}\r\n\r\nx\r\n", split_words(THAI, &[7, 20])).into_bytes();
        let broken: String = split_words(THAI, &[7, 20]).split("\r\n ").map(|w| decode_words(w)).collect();
        assert_eq!(repair(&raw, "subject", &broken), THAI);
        assert_eq!(repair(&raw, "subject", "already fine"), "already fine", "no replacement characters: untouched");
        // a subject that really contains U+FFFD in plain text stays as it is
        let plain = b"From: a@x.com\r\nSubject: price \xef\xbf\xbd 5\r\n\r\nx";
        assert_eq!(repair(plain, "subject", "price \u{FFFD} 5"), "price \u{FFFD} 5");
        assert_eq!(repair(b"", "subject", "x\u{FFFD}"), "x\u{FFFD}");
    }
}
