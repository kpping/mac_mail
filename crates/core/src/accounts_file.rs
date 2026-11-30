//! Account connection settings exported by `tools/export_accounts.py`: `[name]` blocks of `key = value`. No passwords.
//! Only plain IMAP over implicit TLS with a password can sync today; everything else is reported with its reason.
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry { pub name: String, pub f: BTreeMap<String, String> }

impl Entry {
    pub fn get(&self, k: &str) -> &str { self.f.get(k).map(String::as_str).unwrap_or("") }
}

pub fn parse(text: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') { continue; }
        if let Some(n) = l.strip_prefix('[').and_then(|x| x.strip_suffix(']')) { out.push(Entry { name: n.to_string(), f: BTreeMap::new() }); }
        else if let (Some(e), Some((k, v))) = (out.last_mut(), l.split_once('=')) { e.f.insert(k.trim().to_string(), v.trim().to_string()); }
    }
    out
}

/// A SHA-256 certificate fingerprint as hex, with or without `:` separators, any case. Exactly 32 bytes.
pub fn parse_pin(s: &str) -> Option<[u8; 32]> {
    let hex: String = s.chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
    if hex.len() != 64 || !hex.is_ascii() { return None; }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() { *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?; }
    Some(out)
}

/// Certificate pins an entry asks for: `tls_pin` (incoming, and outgoing unless `smtp_tls_pin` is given) and `smtp_tls_pin`.
/// A pin that is present but malformed is an error, never silently dropped.
pub fn pins(e: &Entry) -> Result<(Option<[u8; 32]>, Option<[u8; 32]>), String> {
    let one = |k: &str| -> Result<Option<[u8; 32]>, String> {
        match e.get(k) { "" => Ok(None), v => parse_pin(v).map(Some).ok_or_else(|| format!("{k} is not a SHA-256 fingerprint")) }
    };
    Ok((one("tls_pin")?, one("smtp_tls_pin")?))
}

/// What importing an entry would do.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan { Import(crate::AccountRow), Skip(String) }

pub fn plan(e: &Entry) -> Plan {
    let (proto, sec, auth) = (e.get("protocol"), e.get("security"), e.get("auth"));
    if proto == "unknown" && !e.get("status").is_empty() { return Plan::Skip(e.get("status").chars().take(110).collect()); }
    if proto != "imap" { return Plan::Skip(format!("{proto} is not supported yet (sync is IMAP only)")); }
    let oauth = auth == "oauth2";
    if auth != "password" && !oauth { return Plan::Skip(format!("auth '{auth}' is not supported yet (password or oauth2 only)")); }
    if oauth && !matches!(e.get("oauth_provider"), "microsoft" | "google" | "yahoo") { return Plan::Skip("oauth2 needs oauth_provider = microsoft, google or yahoo".into()); }
    if sec != "implicit" { return Plan::Skip(format!("security '{sec}' is not supported yet (implicit TLS only)")); }
    let (host, user) = (e.get("host"), e.get("username"));
    let Ok(port) = e.get("port").parse::<u16>() else { return Plan::Skip("no valid port".into()) };
    if host.is_empty() || user.is_empty() { return Plan::Skip("host or username missing".into()); }
    let from = if crate::compose::valid_address(e.get("from_addr")) { e.get("from_addr") } else { "" };
    let smtp = match (e.get("smtp_host"), e.get("smtp_port").parse::<u16>(), e.get("smtp_security")) {
        (h, Ok(p), s @ ("implicit" | "starttls")) if !h.is_empty() => Some(crate::SmtpSettings { host: h.into(), port: p, security: s.into(), username: None }),
        _ => None,
    };
    Plan::Import(crate::AccountRow { id: format!("{user}@{host}"), host: host.into(), port, username: user.into(), smtp, from_addr: from.into(), from_name: e.get("from_name").into(),
        auth: if oauth { "oauth2" } else { "password" }.into(), oauth_provider: if oauth { e.get("oauth_provider").into() } else { String::new() }, oauth_client_id: if oauth { e.get("oauth_client_id").into() } else { String::new() }, display_name: String::new() })
}

#[cfg(test)]
mod tests {
    use super::*;
    const T: &str = "# c\n\n[A]\nprotocol = imap\nhost = mail.x.com\nport = 993\nusername = a@x.com\nsecurity = implicit\nauth = password\nfrom_addr = a@x.com\nfrom_name = Aa\nsmtp_host = mail.x.com\nsmtp_port = 587\nsmtp_security = starttls\n\n[B]\nprotocol = pop3\nhost = p\nport = 995\nusername = b\nsecurity = implicit\nauth = password\n";
    #[test]
    fn imap_implicit_password_imports_with_smtp() {
        let es = parse(T);
        assert_eq!(es.len(), 2);
        let Plan::Import(r) = plan(&es[0]) else { panic!() };
        assert_eq!((r.id.as_str(), r.port, r.from_name.as_str()), ("a@x.com@mail.x.com", 993, "Aa"));
        assert_eq!(r.smtp.unwrap().port, 587);
    }
    #[test]
    fn unsupported_entries_say_why() {
        let es = parse(T);
        assert!(matches!(plan(&es[1]), Plan::Skip(m) if m.contains("pop3")));
        let mut e = es[0].clone();
        e.f.insert("auth".into(), "oauth2".into());
        assert!(matches!(plan(&e), Plan::Skip(m) if m.contains("oauth2")));
        e.f.insert("auth".into(), "password".into());
        e.f.insert("security".into(), "starttls".into());
        assert!(matches!(plan(&e), Plan::Skip(m) if m.contains("starttls")));
    }
    #[test]
    fn pins_parse_with_or_without_colons_and_malformed_ones_are_errors() {
        let hex = "91D98BE78ADA33D04AA82B8D00F8DBAB1DEC3B44A71FA5568F32D9AC4479647D";
        let colon: Vec<String> = (0..32).map(|i| hex[2 * i..2 * i + 2].to_string()).collect();
        assert_eq!(parse_pin(hex), parse_pin(&colon.join(":").to_lowercase()));
        assert_eq!(parse_pin(hex).unwrap()[0], 0x91);
        assert!(parse_pin(&hex[..62]).is_none() && parse_pin("zz").is_none());
        let e = &parse(&format!("[X]\ntls_pin = {hex}\nsmtp_tls_pin = 6B2C\n"))[0];
        assert!(pins(e).is_err(), "a malformed pin is reported, not dropped");
        let e = &parse(&format!("[X]\ntls_pin = {hex}\n"))[0];
        assert_eq!(pins(e).unwrap().1, None);
    }
    #[test]
    fn oauth_accounts_import_with_their_provider_and_client_id() {
        let mut e = parse(T)[0].clone();
        e.f.insert("auth".into(), "oauth2".into());
        assert!(matches!(plan(&e), Plan::Skip(m) if m.contains("oauth_provider")));
        e.f.insert("oauth_provider".into(), "microsoft".into());
        e.f.insert("oauth_client_id".into(), "cid-1".into());
        let Plan::Import(r) = plan(&e) else { panic!() };
        assert_eq!((r.auth.as_str(), r.oauth_provider.as_str(), r.oauth_client_id.as_str()), ("oauth2", "microsoft", "cid-1"));
        e.f.insert("auth".into(), "password".into());
        let Plan::Import(r) = plan(&e) else { panic!() };
        assert_eq!((r.auth.as_str(), r.oauth_provider.as_str()), ("password", ""), "a password account carries no OAuth settings");
    }
    #[test]
    fn a_failed_discovery_reports_its_finding() {
        let e = &parse("[X]\nprotocol = unknown\nstatus = no trusted IMAP endpoint; certificate has expired\n")[0];
        assert!(matches!(plan(e), Plan::Skip(m) if m.contains("certificate has expired")));
    }
    #[test]
    fn the_file_never_carries_a_password_field_into_the_account() {
        let mut e = parse(T)[0].clone();
        e.f.insert("password".into(), "hunter2".into());
        assert!(!format!("{:?}", plan(&e)).contains("hunter2"));
    }
}
