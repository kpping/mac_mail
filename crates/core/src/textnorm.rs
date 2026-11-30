//! Whitespace clean-up for text shown to people. Only whitespace changes; words never do.
//!
//! - trailing spaces on every line are removed;
//! - blank lines at the very top and bottom are removed, and any run of blank lines becomes one;
//! - indentation is removed from isolated lines (it is noise: non-breaking-space padding, stray tabs), but kept for
//!   BLOCKS of 3 or more consecutive indented lines (code, aligned columns, preformatted text), where it carries meaning.

fn is_pad(c: char) -> bool { matches!(c, ' ' | '\t' | '\u{a0}' | '\u{3000}' | '\u{2002}' | '\u{2003}' | '\u{2009}') }

fn indent(l: &str) -> usize { l.chars().take_while(|c| is_pad(*c)).count() }

pub fn normalize_text(s: &str) -> String {
    let unified = s.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = unified.split('\n').map(|l| l.trim_end_matches(|c: char| is_pad(c) || c.is_whitespace())).collect();
    let n = lines.len();

    // blocks of 3+ consecutive non-blank lines that are all indented 2+ keep their indentation
    let mut keep = vec![false; n];
    let mut i = 0;
    while i < n {
        if !lines[i].is_empty() && indent(lines[i]) >= 2 {
            let mut j = i;
            while j < n && !lines[j].is_empty() && indent(lines[j]) >= 2 { j += 1; }
            if j - i >= 3 { for k in keep.iter_mut().take(j).skip(i) { *k = true; } }
            i = j;
        } else { i += 1; }
    }

    let mut out = String::with_capacity(s.len());
    let mut blank = false;
    for (i, l) in lines.iter().enumerate() {
        let text = if keep[i] { *l } else { l.trim_start_matches(is_pad) };
        if text.is_empty() { blank = true; continue; }
        if !out.is_empty() { out.push('\n'); if blank { out.push('\n'); } }
        blank = false;
        out.push_str(text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_spaces_and_blank_edges_and_blank_runs_are_cleaned() {
        assert_eq!(normalize_text("\n\n  \nHello  \nworld\t\n\n\n\n\nnext paragraph   \n\n\n"), "Hello\nworld\n\nnext paragraph");
        assert_eq!(normalize_text("a\r\nb\r\n\r\n\r\nc"), "a\nb\n\nc", "CRLF is normalised");
        assert_eq!(normalize_text(""), "");
        assert_eq!(normalize_text("   \n \n"), "");
    }

    #[test]
    fn isolated_indentation_goes_but_blocks_of_three_or_more_keep_theirs() {
        assert_eq!(normalize_text("    intro line\nnormal\n\u{a0}\u{a0}\u{a0}ขอแจ้งให้ทราบ\ntext"), "intro line\nnormal\nขอแจ้งให้ทราบ\ntext");
        let code = "Example:\n    fn a() {\n        b();\n    }\nend";
        assert_eq!(normalize_text(code), code, "a block of 3+ indented lines is preserved exactly");
        // two indented lines are not a block
        assert_eq!(normalize_text("x\n  a\n  b\ny"), "x\na\nb\ny");
        // a blank line ends a block: 3 indented lines, blank, 2 indented lines -> first kept, second trimmed
        assert_eq!(normalize_text("  a\n  b\n  c\n\n  d\n  e"), "  a\n  b\n  c\n\nd\ne");
    }

    #[test]
    fn words_never_change_only_whitespace() {
        let samples = ["Dear สมชาย  \n\n\n\n   ขอบคุณ 你好 🎉\t\n    ‐ item one\n    ‐ item two\n    ‐ item three\n\n\n", "a\u{3000}b  \n\u{3000}c", "x \n y \n z"];
        for s in samples {
            let words = |t: &str| t.split_whitespace().map(String::from).collect::<Vec<_>>();
            assert_eq!(words(&normalize_text(s)), words(s), "{s:?}");
        }
    }

    #[test]
    fn it_is_idempotent_and_survives_garbage_and_huge_input() {
        for s in ["", "\n", "\u{0}\u{1}  \n\u{ff}", "   a", "a   "] { let once = normalize_text(s); assert_eq!(normalize_text(&once), once); }
        let big = "  line with indent  \n".repeat(200_000);
        let t = std::time::Instant::now();
        let out = normalize_text(&big);
        assert!(t.elapsed() < std::time::Duration::from_secs(2) && out.lines().count() == 200_000);
        assert!(out.starts_with("  line with indent\n"), "a huge indented block is a block: kept");
    }
}
