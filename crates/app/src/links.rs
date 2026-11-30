//! What may happen when someone clicks a link in a message. Pure logic, no AppKit, so it can be tested hard.
//! Only web and mail links are ever opened; everything else is refused. Opening always goes through a confirmation that
//! shows the REAL destination, because the text a link displays can say anything.

#[derive(Debug, PartialEq, Eq)]
pub enum LinkAction {
    /// Open in the default browser after confirmation.
    Open { url: String, host: String },
    /// Start a new message to this address.
    Compose { to: String },
    Refuse(&'static str),
}

pub fn decide(url: &str) -> LinkAction {
    let u = url.trim();
    if u.is_empty() || u.len() > 2048 { return LinkAction::Refuse("empty or too long"); }
    if u.chars().any(|c| c.is_control() || c == '\u{202E}' || c == '\u{200B}') { return LinkAction::Refuse("contains hidden or control characters"); }
    let lower = u.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("mailto:") {
        let addr = u[7..7 + rest.len()].split(['?', '#']).next().unwrap_or("").trim();
        let addr = addr.replace("%40", "@");
        return if mail_core::compose::valid_address(&addr) { LinkAction::Compose { to: addr } } else { LinkAction::Refuse("not a valid mail address") };
    }
    let scheme_len = if lower.starts_with("https://") { 8 } else if lower.starts_with("http://") { 7 } else { return LinkAction::Refuse("only web and mail links are opened") };
    let after = &u[scheme_len..];
    let authority = after.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') { return LinkAction::Refuse("user@host in a web address is a classic disguise"); }
    let host = authority.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map(|(h, _)| h).unwrap_or(authority);
    if host.is_empty() || host.contains(' ') { return LinkAction::Refuse("no host"); }
    LinkAction::Open { url: u.to_string(), host: host.to_ascii_lowercase() }
}

/// If the visible text of a link looks like an address but leads somewhere else, say so.
pub fn mismatch_warning(shown: &str, host: &str) -> Option<String> {
    let s = shown.trim().trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
    let looks_like_host = s.contains('.') && !s.contains(' ') && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric());
    if !looks_like_host { return None; }
    let shown_host = s.split(['/', '?', '#', ':']).next().unwrap_or("").to_ascii_lowercase();
    let host = host.trim_start_matches("www.");
    if shown_host == host || host.ends_with(&format!(".{shown_host}")) || shown_host.ends_with(&format!(".{host}")) { return None; }
    Some(format!("The link text says \"{}\" but it goes to {host}.", shown.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_links_open_with_their_real_host_and_mail_links_compose() {
        assert_eq!(decide("https://Example.COM/a?b=c#d"), LinkAction::Open { url: "https://Example.COM/a?b=c#d".into(), host: "example.com".into() });
        assert_eq!(decide("http://example.com:8080/x"), LinkAction::Open { url: "http://example.com:8080/x".into(), host: "example.com".into() });
        assert_eq!(decide("  HTTPS://a.b  "), LinkAction::Open { url: "HTTPS://a.b".into(), host: "a.b".into() });
        assert_eq!(decide("mailto:Bob@Example.org?subject=Hi%20there"), LinkAction::Compose { to: "Bob@Example.org".into() });
        assert_eq!(decide("mailto:bob%40example.org"), LinkAction::Compose { to: "bob@example.org".into() });
    }

    #[test]
    fn everything_else_is_refused() {
        for bad in ["javascript:alert(1)", "JaVaScRiPt:alert(1)", "file:///etc/passwd", "data:text/html,<script>1</script>", "ftp://x.y/z", "tel:+66123456789",
                    "x-apple.systempreferences:", "ssh://host", "smb://host/share", "vbscript:x", "//evil.example/x", "cid:logo@x", "", "   ", "https://", "https:///path",
                    "mailto:", "mailto:not an address", "mailto:a@b.c,d@e.f"] {
            assert!(matches!(decide(bad), LinkAction::Refuse(_)), "{bad:?} must be refused, got {:?}", decide(bad));
        }
    }

    #[test]
    fn disguises_and_hidden_characters_are_refused() {
        assert!(matches!(decide("https://paypal.com@evil.example/login"), LinkAction::Refuse(_)), "user@host trick");
        assert!(matches!(decide("https://example.com/\u{202E}gpj.exe"), LinkAction::Refuse(_)), "right-to-left override");
        assert!(matches!(decide("https://exa\u{200B}mple.com"), LinkAction::Refuse(_)), "zero-width space");
        assert!(matches!(decide("https://example.com/\npath"), LinkAction::Refuse(_)), "line break");
        assert!(matches!(decide(&format!("https://example.com/{}", "a".repeat(3000))), LinkAction::Refuse(_)), "absurd length");
    }

    #[test]
    fn mismatched_link_text_is_called_out_but_honest_links_are_not() {
        assert!(mismatch_warning("www.paypal.com", "evil.example").unwrap().contains("evil.example"));
        assert!(mismatch_warning("https://bank.example/login", "phish.example").is_some());
        assert!(mismatch_warning("example.com", "example.com").is_none());
        assert!(mismatch_warning("www.example.com", "example.com").is_none());
        assert!(mismatch_warning("example.com", "www.example.com").is_none());
        assert!(mismatch_warning("shop.example.com", "example.com").is_none());
        assert!(mismatch_warning("Click here", "evil.example").is_none(), "ordinary words are not addresses");
        assert!(mismatch_warning("ดูรายละเอียด", "x.example").is_none());
    }
}
