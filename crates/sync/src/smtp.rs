//! SMTP submission client over our own TLS layer (same pinning, OpenSSL fallback and security reporting as IMAP).
//!
//! Safety rules, each covered by a test:
//! - Credentials are never sent before TLS. STARTTLS is mandatory: if the server does not offer it we refuse, we never downgrade.
//! - Bytes a server sends after its STARTTLS "220" (a classic injection attack) abort the send.
//! - Nothing is sent unless every recipient is accepted (no partial sends); the failure names the recipient.
//! - Server lines are length-limited and every wait has a timeout.
//! - A rejected password is a permanent failure, so a retry loop can never hammer an account into lockout.
use crate::{secrets::Secret, tls::{self, Attempt, Policy, TlsInfo}};
use mail_core::compose::{normalize_crlf, valid_address};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Security {
    /// TLS from the first byte (port 465).
    Implicit,
    /// Plain greeting, then STARTTLS (port 587).
    StartTls,
}

#[derive(Clone, Debug)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub security: Security,
    /// Empty = no authentication (only for servers that need none).
    pub username: String,
    pub password: Secret,
    /// OAuth2 account: sign in with XOAUTH2 and a token from here instead of the password.
    pub oauth: Option<std::sync::Arc<crate::oauth::OAuthSource>>,
    pub tls: Policy,
    /// Name we give in EHLO.
    pub helo: String,
    pub timeout: Duration,
    pub data_timeout: Duration,
}

impl SmtpConfig {
    pub fn new(host: &str, port: u16, security: Security, username: &str, password: Secret) -> Self {
        SmtpConfig { host: host.into(), port, security, username: username.into(), password, oauth: None, tls: Policy::default(),
                     helo: "localhost".into(), timeout: Duration::from_secs(30), data_timeout: Duration::from_secs(120) }
    }
}

pub struct Envelope<'a> {
    pub from: &'a str,
    pub to: &'a [String],
}

#[derive(Debug, Clone)]
pub struct Sent {
    pub info: TlsInfo,
    /// The server's final reply (usually contains its queue id).
    pub reply: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmtpError {
    Network(String),
    Tls(String),
    /// The certificate is not the pinned one. Never retried.
    PinMismatch(String),
    /// Server does not offer STARTTLS on a STARTTLS port: we refuse to continue unencrypted.
    StartTlsUnavailable,
    NoAuth(String),
    Auth { code: u16, text: String },
    Sender { code: u16, text: String },
    Recipient { addr: String, code: u16, text: String },
    Data { code: u16, text: String },
    TooLarge { size: usize, limit: u64 },
    Protocol(String),
    BadMessage(String),
}

impl SmtpError {
    /// Permanent = retrying cannot help (or could do harm). Temporary = try again later.
    pub fn is_permanent(&self) -> bool {
        match self {
            SmtpError::Network(_) | SmtpError::Tls(_) | SmtpError::Protocol(_) => false,
            SmtpError::Sender { code, .. } | SmtpError::Recipient { code, .. } | SmtpError::Data { code, .. } => *code >= 500,
            _ => true,
        }
    }
}

impl std::fmt::Display for SmtpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SmtpError::Network(e) => write!(f, "network error: {e}"),
            SmtpError::Tls(e) => write!(f, "TLS error: {e}"),
            SmtpError::PinMismatch(e) => write!(f, "{e}"),
            SmtpError::StartTlsUnavailable => write!(f, "server does not offer STARTTLS; refusing to send unencrypted"),
            SmtpError::NoAuth(e) => write!(f, "cannot authenticate: {e}"),
            SmtpError::Auth { code, text } => write!(f, "login rejected ({code} {text})"),
            SmtpError::Sender { code, text } => write!(f, "sender rejected ({code} {text})"),
            SmtpError::Recipient { addr, code, text } => write!(f, "recipient {addr} rejected ({code} {text})"),
            SmtpError::Data { code, text } => write!(f, "message rejected ({code} {text})"),
            SmtpError::TooLarge { size, limit } => write!(f, "message is {size} bytes; the server accepts at most {limit}"),
            SmtpError::Protocol(e) => write!(f, "protocol error: {e}"),
            SmtpError::BadMessage(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for SmtpError {}

// ---------------------------------------------------------------- wire format

/// Normalise to CRLF, dot-stuff, and add the terminating ".". The receiver undoes the stuffing, so the message arrives unchanged.
pub fn prepare_data(raw: &[u8]) -> Vec<u8> {
    let norm = normalize_crlf(raw);
    let mut out = Vec::with_capacity(norm.len() + 16);
    let mut line_start = true;
    for &b in &norm {
        if line_start && b == b'.' { out.push(b'.'); }
        out.push(b);
        line_start = b == b'\n';
    }
    if !out.ends_with(b"\r\n") { out.extend_from_slice(b"\r\n"); }
    out.extend_from_slice(b".\r\n");
    out
}

fn b64(data: &[u8]) -> Zeroizing<String> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Zeroizing::new(String::with_capacity(data.len() * 4 / 3 + 4));
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 { out.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); }
    }
    out
}

#[derive(Debug)]
struct Reply {
    code: u16,
    lines: Vec<String>,
}
impl Reply {
    fn text(&self) -> String { self.lines.join(" ") }
    fn ok(&self) -> bool { (200..300).contains(&self.code) }
}

#[derive(Default, Debug)]
struct Caps {
    starttls: bool,
    auth: Vec<String>,
    size: Option<u64>,
}

const MAX_LINE: usize = 4096;
const MAX_REPLY_LINES: usize = 100;

struct Session<S> {
    io: BufReader<S>,
    timeout: Duration,
    data_timeout: Duration,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Session<S> {
    fn new(s: S, cfg: &SmtpConfig) -> Self { Session { io: BufReader::new(s), timeout: cfg.timeout, data_timeout: cfg.data_timeout } }

    /// One line, bounded: a hostile server cannot make us buffer without limit.
    async fn line(&mut self) -> Result<String, SmtpError> {
        let mut out: Vec<u8> = Vec::new();
        loop {
            let buf = self.io.fill_buf().await.map_err(|e| SmtpError::Network(e.to_string()))?;
            if buf.is_empty() { return Err(SmtpError::Network("connection closed by server".into())); }
            match buf.iter().position(|&b| b == b'\n') {
                Some(i) => { out.extend_from_slice(&buf[..=i]); self.io.consume(i + 1); break; }
                None => { let n = buf.len(); out.extend_from_slice(buf); self.io.consume(n); }
            }
            if out.len() > MAX_LINE { return Err(SmtpError::Protocol("server line too long".into())); }
        }
        if out.len() > MAX_LINE { return Err(SmtpError::Protocol("server line too long".into())); }
        Ok(String::from_utf8_lossy(&out).trim_end_matches(['\r', '\n']).to_string())
    }

    async fn reply(&mut self, wait: Duration) -> Result<Reply, SmtpError> {
        tokio::time::timeout(wait, async {
            let mut lines = Vec::new();
            loop {
                let l = self.line().await?;
                let b = l.as_bytes();
                if b.len() < 3 || !b[..3].iter().all(u8::is_ascii_digit) || (b.len() > 3 && b[3] != b' ' && b[3] != b'-') {
                    return Err(SmtpError::Protocol(format!("malformed reply: {:?}", l.chars().take(60).collect::<String>())));
                }
                let code: u16 = l[..3].parse().unwrap();
                lines.push(l.get(4..).unwrap_or("").to_string());
                if b.len() == 3 || b[3] == b' ' { return Ok(Reply { code, lines }); }
                if lines.len() > MAX_REPLY_LINES { return Err(SmtpError::Protocol("reply too long".into())); }
            }
        }).await.map_err(|_| SmtpError::Network("timed out waiting for the server".into()))?
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), SmtpError> {
        tokio::time::timeout(self.timeout.max(self.data_timeout), async {
            self.io.get_mut().write_all(bytes).await?;
            self.io.get_mut().flush().await
        }).await.map_err(|_| SmtpError::Network("timed out sending".into()))?.map_err(|e| SmtpError::Network(e.to_string()))
    }

    async fn cmd(&mut self, line: &str) -> Result<Reply, SmtpError> {
        if line.contains(['\r', '\n']) { return Err(SmtpError::BadMessage("line break in an SMTP command".into())); }
        self.write(format!("{line}\r\n").as_bytes()).await?;
        self.reply(self.timeout).await
    }

    async fn ehlo(&mut self, helo: &str) -> Result<Caps, SmtpError> {
        let r = self.cmd(&format!("EHLO {helo}")).await?;
        if !r.ok() { return Err(SmtpError::Protocol(format!("EHLO refused: {} {}", r.code, r.text()))); }
        let mut c = Caps::default();
        for l in r.lines.iter().skip(1) {
            let u = l.to_ascii_uppercase();
            let mut w = u.split_whitespace();
            match w.next() {
                Some("STARTTLS") => c.starttls = true,
                Some("AUTH") => c.auth.extend(w.map(String::from)),
                Some("SIZE") => c.size = w.next().and_then(|n| n.parse().ok()),
                _ => {}
            }
        }
        Ok(c)
    }

    async fn authenticate(&mut self, cfg: &SmtpConfig, caps: &Caps) -> Result<(), SmtpError> {
        if cfg.username.is_empty() { return Ok(()); }
        let bad = |r: Reply| SmtpError::Auth { code: r.code, text: r.text() };
        if let Some(o) = &cfg.oauth {
            if !caps.auth.iter().any(|m| m == "XOAUTH2") {
                return Err(SmtpError::NoAuth(format!("the server does not offer XOAUTH2 (offers {:?})", caps.auth)));
            }
            for attempt in 0..2 {
                let tok = o.access_token().await.map_err(|e| match e {
                    crate::oauth::OAuthError::NeedsSignIn(_) | crate::oauth::OAuthError::Denied(_) => SmtpError::Auth { code: 535, text: e.to_string() },
                    other => SmtpError::Network(other.to_string()),
                })?;
                let line = Zeroizing::new(format!("AUTH XOAUTH2 {}", &**b64(&crate::oauth::xoauth2(&cfg.username, tok.expose()))));
                let mut r = self.cmd(&line).await?;
                if r.code == 235 { return Ok(()); }
                if r.code == 334 { r = self.cmd("").await?; } // the server's JSON error: an empty line gets the final refusal, which is the real answer
                o.invalidate().await; // maybe revoked early: one more try with a fresh token
                if attempt == 1 { return Err(bad(r)); }
            }
        }
        if caps.auth.iter().any(|m| m == "PLAIN") {
            let mut raw = Zeroizing::new(Vec::new());
            raw.push(0);
            raw.extend_from_slice(cfg.username.as_bytes());
            raw.push(0);
            raw.extend_from_slice(cfg.password.expose().as_bytes());
            let line = Zeroizing::new(format!("AUTH PLAIN {}", &**b64(&raw)));
            let r = self.cmd(&line).await?;
            return if r.code == 235 { Ok(()) } else { Err(bad(r)) };
        }
        if caps.auth.iter().any(|m| m == "LOGIN") {
            let r = self.cmd("AUTH LOGIN").await?;
            if r.code != 334 { return Err(bad(r)); }
            let r = self.cmd(&b64(cfg.username.as_bytes())).await?;
            if r.code != 334 { return Err(bad(r)); }
            let r = self.cmd(&b64(cfg.password.expose().as_bytes())).await?;
            return if r.code == 235 { Ok(()) } else { Err(bad(r)) };
        }
        Err(SmtpError::NoAuth(if caps.auth.is_empty() { "the server offers no authentication".into() } else { format!("no supported method among {:?}", caps.auth) }))
    }

    async fn transaction(&mut self, caps: &Caps, env: &Envelope<'_>, raw: &[u8], data: &[u8]) -> Result<String, SmtpError> {
        if let Some(limit) = caps.size {
            if limit > 0 && raw.len() as u64 > limit { return Err(SmtpError::TooLarge { size: raw.len(), limit }); }
        }
        let r = self.cmd(&format!("MAIL FROM:<{}>", env.from)).await?;
        if !r.ok() { return Err(SmtpError::Sender { code: r.code, text: r.text() }); }
        for addr in env.to {
            let r = self.cmd(&format!("RCPT TO:<{addr}>")).await?;
            if !r.ok() {
                let _ = self.cmd("RSET").await; // nothing has been sent: no partial delivery
                return Err(SmtpError::Recipient { addr: addr.clone(), code: r.code, text: r.text() });
            }
        }
        let r = self.cmd("DATA").await?;
        if r.code != 354 { return Err(SmtpError::Data { code: r.code, text: r.text() }); }
        self.write(data).await?;
        let r = self.reply(self.data_timeout).await?;
        if !r.ok() { return Err(SmtpError::Data { code: r.code, text: r.text() }); }
        Ok(r.text())
    }
}

// ---------------------------------------------------------------- the send

/// Outcome of one connection attempt: try another TLS backend, or stop.
enum Step {
    Next(SmtpError),
    Final(SmtpError),
}

fn tls_error(e: std::io::Error) -> Step {
    if let Some(m) = e.get_ref().and_then(|x| x.downcast_ref::<tls::PinMismatch>()) { return Step::Final(SmtpError::PinMismatch(m.to_string())); }
    if tls::worth_retrying(&e) { Step::Next(SmtpError::Tls(e.to_string())) } else { Step::Final(SmtpError::Tls(e.to_string())) }
}

/// Deliver one message. Succeeds only if the server accepted it for every recipient.
pub async fn send(cfg: &SmtpConfig, env: &Envelope<'_>, raw: &[u8]) -> Result<Sent, SmtpError> {
    if raw.is_empty() { return Err(SmtpError::BadMessage("empty message".into())); }
    if env.to.is_empty() { return Err(SmtpError::BadMessage("no recipients".into())); }
    for a in std::iter::once(&env.from.to_string()).chain(env.to.iter()) {
        if !valid_address(a) { return Err(SmtpError::BadMessage(format!("not a valid address: {a:?}"))); }
    }
    let data = prepare_data(raw);
    let mut last = SmtpError::Tls("no TLS method available".into());
    for attempt in tls::attempts(cfg.tls) {
        match once(cfg, attempt, env, raw, &data).await {
            Ok(s) => return Ok(s),
            Err(Step::Next(e)) => last = e, // handshake incompatibility: fresh connection, next backend
            Err(Step::Final(e)) => return Err(e),
        }
    }
    Err(last)
}

async fn once(cfg: &SmtpConfig, attempt: Attempt, env: &Envelope<'_>, raw: &[u8], data: &[u8]) -> Result<Sent, Step> {
    let net = |e: std::io::Error| Step::Final(SmtpError::Network(e.to_string()));
    let tcp = tls::open_tcp(&cfg.host, cfg.port).await.map_err(net)?;
    let (tls_stream, info, greeted) = match cfg.security {
        Security::Implicit => {
            let (t, i) = tls::upgrade(tcp, &cfg.host, attempt, cfg.tls).await.map_err(tls_error)?;
            (t, i, false)
        }
        Security::StartTls => {
            let mut s = Session::new(tcp, cfg);
            let g = s.reply(cfg.timeout).await.map_err(Step::Final)?;
            if g.code != 220 { return Err(Step::Final(SmtpError::Protocol(format!("greeting: {} {}", g.code, g.text())))); }
            let caps = s.ehlo(&cfg.helo).await.map_err(Step::Final)?;
            if !caps.starttls { return Err(Step::Final(SmtpError::StartTlsUnavailable)); }
            let r = s.cmd("STARTTLS").await.map_err(Step::Final)?;
            if r.code != 220 { return Err(Step::Final(SmtpError::Protocol(format!("STARTTLS refused: {} {}", r.code, r.text())))); }
            // Anything already buffered was sent in the clear before the handshake: an injection attempt.
            if !s.io.buffer().is_empty() { return Err(Step::Final(SmtpError::Protocol("data received after STARTTLS reply (possible injection attack)".into()))); }
            let (t, i) = tls::upgrade(s.io.into_inner(), &cfg.host, attempt, cfg.tls).await.map_err(tls_error)?;
            (t, i, true)
        }
    };

    let mut s = Session::new(tls_stream, cfg);
    let run = async {
        if !greeted {
            let g = s.reply(cfg.timeout).await?;
            if g.code != 220 { return Err(SmtpError::Protocol(format!("greeting: {} {}", g.code, g.text()))); }
        }
        let caps = s.ehlo(&cfg.helo).await?; // capabilities are re-read after TLS
        s.authenticate(cfg, &caps).await?;
        let reply = s.transaction(&caps, env, raw, data).await?;
        let _ = s.cmd("QUIT").await;
        Ok(reply)
    };
    match run.await {
        Ok(reply) => Ok(Sent { info, reply }),
        Err(e) => Err(Step::Final(e)),
    }
}

// ================================================================ tests

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::tls::{testcert, Backend, Fingerprint, Prefer};
    use openssl::ssl::{Ssl, SslAcceptor, SslMethod, SslVersion};
    use std::{pin::Pin, sync::{Arc, Mutex}};
    use tokio::net::{TcpListener, TcpStream};

    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum Mode { Implicit, StartTls }

    #[derive(Clone)]
    pub(crate) struct Cfg {
        pub(crate) mode: Mode,
        pub(crate) offer_starttls: bool,
        pub(crate) auth_mechs: &'static str,
        pub(crate) reject_rcpt: Vec<(&'static str, u16)>,
        pub(crate) data_reply: (u16, &'static str),
        pub(crate) size: Option<u64>,
        pub(crate) inject_after_starttls: bool,
        /// XOAUTH2 succeeds only with this bearer token.
        pub(crate) expect_token: Option<&'static str>,
        pub(crate) stall_on_ehlo: bool,
        pub(crate) drop_at_data: bool,
        pub(crate) endless_greeting: bool,
        /// Only TLS 1.2 with a plain-RSA CBC suite: what rustls refuses, and what some real servers still use.
        pub(crate) legacy_tls_only: bool,
    }
    impl Default for Cfg {
        fn default() -> Self {
            Cfg { mode: Mode::Implicit, offer_starttls: true, auth_mechs: "PLAIN LOGIN", reject_rcpt: vec![], data_reply: (250, "queued as ABC123"),
                  size: None, inject_after_starttls: false, stall_on_ehlo: false, drop_at_data: false, endless_greeting: false, legacy_tls_only: false, expect_token: None }
        }
    }

    #[derive(Debug, Clone)]
    pub(crate) struct Msg { pub(crate) from: String, pub(crate) rcpts: Vec<String>, pub(crate) data: Vec<u8>, pub(crate) authed: Option<String>, pub(crate) tls: bool }
    #[derive(Default)]
    pub(crate) struct Log { pub(crate) commands: Vec<(bool, String)>, pub(crate) messages: Vec<Msg> }

    pub(crate) struct Mock { pub(crate) port: u16, pub(crate) log: Arc<Mutex<Log>>, pub(crate) fp: Fingerprint }
    impl Mock {
        pub(crate) fn plaintext_lines(&self) -> Vec<String> { self.log.lock().unwrap().commands.iter().filter(|(t, _)| !t).map(|(_, l)| l.clone()).collect() }
        pub(crate) fn all_lines(&self) -> Vec<String> { self.log.lock().unwrap().commands.iter().map(|(_, l)| l.clone()).collect() }
        pub(crate) fn messages(&self) -> Vec<Msg> { self.log.lock().unwrap().messages.clone() }
    }

    fn unb64(s: &str) -> Vec<u8> {
        let v = |c: u8| match c { b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' => 62, b'/' => 63, _ => 0 };
        let b: Vec<u8> = s.bytes().filter(|c| *c != b'=').collect();
        let mut out = vec![];
        for c in b.chunks(4) {
            let n = c.iter().enumerate().fold(0u32, |a, (i, &x)| a | (v(x) as u32) << (18 - 6 * i));
            out.extend_from_slice(&n.to_be_bytes()[1..=(c.len() * 6 / 8)]);
        }
        out
    }

    pub(crate) async fn start(cfg: Cfg) -> Mock {
        let (cert, key, fp) = testcert::make();
        let mut a = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
        a.set_private_key(&key).unwrap();
        a.set_certificate(&cert).unwrap();
        if cfg.legacy_tls_only {
            a.set_max_proto_version(Some(SslVersion::TLS1_2)).unwrap();
            a.set_cipher_list("AES256-SHA:@SECLEVEL=0").unwrap();
        }
        let acceptor = Arc::new(a.build());
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let log = Arc::new(Mutex::new(Log::default()));
        let lg = log.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = l.accept().await {
                let (cfg, lg, acceptor) = (cfg.clone(), lg.clone(), acceptor.clone());
                tokio::spawn(async move { handle(tcp, cfg, lg, acceptor).await });
            }
        });
        Mock { port, log, fp }
    }

    async fn tls_accept(tcp: TcpStream, a: &SslAcceptor) -> Option<tokio_openssl::SslStream<TcpStream>> {
        let mut st = tokio_openssl::SslStream::new(Ssl::new(a.context()).unwrap(), tcp).unwrap();
        Pin::new(&mut st).accept().await.ok()?;
        Some(st)
    }

    async fn handle(mut tcp: TcpStream, cfg: Cfg, log: Arc<Mutex<Log>>, acceptor: Arc<SslAcceptor>) {
        if cfg.endless_greeting {
            let _ = tcp.write_all(&vec![b'x'; 1 << 20]).await; // 1 MB, never a newline
            tokio::time::sleep(Duration::from_secs(5)).await;
            return;
        }
        if cfg.mode == Mode::Implicit {
            if let Some(st) = tls_accept(tcp, &acceptor).await { phase(BufReader::new(st), &cfg, &log, true, true).await; }
        } else if let Some(tcp) = phase(BufReader::new(tcp), &cfg, &log, false, true).await {
            if let Some(st) = tls_accept(tcp, &acceptor).await { phase(BufReader::new(st), &cfg, &log, true, false).await; }
        }
    }

    /// Serve until QUIT/EOF (returns None) or until STARTTLS is accepted (returns the raw stream to upgrade).
    async fn phase<S: AsyncRead + AsyncWrite + Unpin>(mut io: BufReader<S>, cfg: &Cfg, log: &Arc<Mutex<Log>>, tls: bool, greet: bool) -> Option<S> {
        let (mut from, mut rcpts, mut authed): (String, Vec<String>, Option<String>) = (String::new(), vec![], None);
        if greet { io.get_mut().write_all(b"220 mock ESMTP\r\n").await.ok()?; }
        let mut line = String::new();
        loop {
            line.clear();
            if io.read_line(&mut line).await.ok()? == 0 { return None; }
            let l = line.trim_end().to_string();
            log.lock().unwrap().commands.push((tls, l.clone()));
            let up = l.to_uppercase();
            let w = io.get_mut();
            if up.starts_with("EHLO") {
                if cfg.stall_on_ehlo { tokio::time::sleep(Duration::from_secs(10)).await; return None; }
                let mut items = vec!["mock".to_string()];
                if !tls && cfg.mode == Mode::StartTls && cfg.offer_starttls { items.push("STARTTLS".into()); }
                if !cfg.auth_mechs.is_empty() { items.push(format!("AUTH {}", cfg.auth_mechs)); }
                if let Some(s) = cfg.size { items.push(format!("SIZE {s}")); }
                items.push("8BITMIME".into());
                let n = items.len();
                let out: String = items.iter().enumerate().map(|(i, t)| format!("250{}{t}\r\n", if i + 1 == n { ' ' } else { '-' })).collect();
                w.write_all(out.as_bytes()).await.ok()?;
            } else if up == "STARTTLS" {
                let out: &[u8] = if cfg.inject_after_starttls { b"220 go ahead\r\n250 INJECTED\r\n" } else { b"220 go ahead\r\n" };
                w.write_all(out).await.ok()?;
                return Some(io.into_inner());
            } else if up.starts_with("AUTH XOAUTH2") {
                let raw = String::from_utf8_lossy(&unb64(l[12..].trim())).into_owned();
                let token = raw.split("auth=Bearer ").nth(1).and_then(|t| t.split('\x01').next()).unwrap_or("").to_string();
                log.lock().unwrap().commands.push((tls, "<xoauth2>".into()));
                if cfg.expect_token == Some(token.as_str()) {
                    authed = Some("user".into());
                    w.write_all(b"235 ok\r\n").await.ok()?;
                } else {
                    w.write_all(b"334 eyJzdGF0dXMiOiI0MDEifQ==\r\n").await.ok()?;
                    line.clear();
                    io.read_line(&mut line).await.ok()?;
                    io.get_mut().write_all(b"535 5.7.8 token rejected\r\n").await.ok()?;
                }
            } else if up.starts_with("AUTH PLAIN") {
                let tok = unb64(l[10..].trim());
                let ok = tok == b"\0user\0pw";
                if ok { authed = Some("user".into()); }
                w.write_all(if ok { b"235 ok\r\n".as_slice() } else { b"535 5.7.8 authentication failed\r\n".as_slice() }).await.ok()?;
            } else if up == "AUTH LOGIN" {
                w.write_all(b"334 VXNlcm5hbWU6\r\n").await.ok()?;
                line.clear();
                io.read_line(&mut line).await.ok()?;
                let u = unb64(line.trim());
                log.lock().unwrap().commands.push((tls, "<login user>".into()));
                io.get_mut().write_all(b"334 UGFzc3dvcmQ6\r\n").await.ok()?;
                line.clear();
                io.read_line(&mut line).await.ok()?;
                let p = unb64(line.trim());
                let ok = u == b"user" && p == b"pw";
                if ok { authed = Some("user".into()); }
                io.get_mut().write_all(if ok { b"235 ok\r\n".as_slice() } else { b"535 bad\r\n".as_slice() }).await.ok()?;
            } else if up.starts_with("MAIL FROM:") {
                from = l[10..].trim().trim_matches(['<', '>']).to_string();
                w.write_all(b"250 ok\r\n").await.ok()?;
            } else if up.starts_with("RCPT TO:") {
                let a = l[8..].trim().trim_matches(['<', '>']).to_string();
                match cfg.reject_rcpt.iter().find(|(r, _)| *r == a) {
                    Some((_, code)) => w.write_all(format!("{code} no\r\n").as_bytes()).await.ok()?,
                    None => { rcpts.push(a); w.write_all(b"250 ok\r\n").await.ok()?; }
                }
            } else if up == "DATA" {
                if cfg.drop_at_data { return None; }
                w.write_all(b"354 go\r\n").await.ok()?;
                let mut data = Vec::new();
                loop {
                    line.clear();
                    if io.read_line(&mut line).await.ok()? == 0 { return None; }
                    if line == ".\r\n" { break; }
                    let l = line.strip_prefix('.').filter(|_| line.starts_with("..")).unwrap_or(&line); // undo dot-stuffing
                    data.extend_from_slice(l.as_bytes());
                }
                let (code, text) = cfg.data_reply;
                if (200..300).contains(&code) {
                    log.lock().unwrap().messages.push(Msg { from: from.clone(), rcpts: rcpts.clone(), data, authed: authed.clone(), tls });
                }
                io.get_mut().write_all(format!("{code} {text}\r\n").as_bytes()).await.ok()?;
            } else if up == "RSET" {
                rcpts.clear();
                w.write_all(b"250 ok\r\n").await.ok()?;
            } else if up == "QUIT" {
                w.write_all(b"221 bye\r\n").await.ok()?;
                return None;
            } else {
                w.write_all(b"500 unknown\r\n").await.ok()?;
            }
        }
    }

    // ------------------------------------------------------------ helpers

    fn config(m: &Mock, sec: Security) -> SmtpConfig {
        let mut c = SmtpConfig::new("localhost", m.port, sec, "user", Secret::new("pw"));
        c.tls = Policy { prefer: Prefer::Auto, allow_insecure: false, pinned: Some(m.fp) };
        c.timeout = Duration::from_secs(3);
        c.data_timeout = Duration::from_secs(3);
        c
    }
    fn to() -> Vec<String> { vec!["a@example.org".into(), "b@example.net".into()] }
    const MSG: &[u8] = b"From: me@example.com\r\nSubject: hi\r\n\r\nline one\r\n.starts with a dot\r\n.\r\n..two dots\r\nlast line";

    // ------------------------------------------------------------ pure wire format

    #[test]
    fn data_is_normalised_dot_stuffed_and_terminated() {
        assert_eq!(prepare_data(b"a\r\n.b\r\n.\r\nc"), b"a\r\n..b\r\n..\r\nc\r\n.\r\n");
        assert_eq!(prepare_data(b"x\r\n"), b"x\r\n.\r\n");
        assert_eq!(prepare_data(b".hidden\n"), b"..hidden\r\n.\r\n", "bare LF becomes CRLF, a leading dot on the first line is stuffed");
        assert_eq!(prepare_data(b"a\r\n.\r\nb"), b"a\r\n..\r\nb\r\n.\r\n", "a lone dot must not end the message early");
    }

    #[test]
    fn errors_are_classified_permanent_or_temporary() {
        use SmtpError::*;
        let t = |e: SmtpError| e.is_permanent();
        assert!(!t(Network("x".into())) && !t(Tls("x".into())) && !t(Protocol("x".into())));
        assert!(t(Auth { code: 535, text: "".into() }), "a wrong password must never be retried automatically");
        assert!(t(PinMismatch("x".into())) && t(StartTlsUnavailable) && t(NoAuth("x".into())) && t(BadMessage("x".into())));
        assert!(t(Recipient { addr: "a@b.c".into(), code: 550, text: "".into() }));
        assert!(!t(Recipient { addr: "a@b.c".into(), code: 451, text: "greylisted".into() }));
        assert!(!t(Data { code: 452, text: "".into() }) && t(Data { code: 554, text: "".into() }));
    }

    // ------------------------------------------------------------ delivery

    #[tokio::test]
    async fn implicit_tls_delivers_the_message_unchanged() {
        let m = start(Cfg::default()).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let sent = send(&config(&m, Security::Implicit), &env, MSG).await.unwrap();
        assert!(sent.reply.contains("ABC123"));
        assert_eq!(sent.info.backend, Backend::Rustls);
        assert!(matches!(sent.info.cert, tls::CertStatus::PinnedInvalid(_)), "self-signed + pin must be flagged");
        let got = m.messages();
        assert_eq!(got.len(), 1);
        let g = &got[0];
        assert_eq!((g.from.as_str(), g.rcpts.clone(), g.authed.as_deref(), g.tls), ("me@example.com", to(), Some("user"), true));
        let mut expect = normalize_crlf(MSG);
        expect.extend_from_slice(b"\r\n");
        assert_eq!(g.data, expect, "dot-stuffing must be undone exactly by the receiver");
    }

    #[tokio::test]
    async fn starttls_delivers_and_never_sends_credentials_in_the_clear() {
        let m = start(Cfg { mode: Mode::StartTls, ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        send(&config(&m, Security::StartTls), &env, MSG).await.unwrap();
        assert_eq!(m.messages().len(), 1);
        assert!(m.messages()[0].tls, "the message itself travelled over TLS");
        let plain = m.plaintext_lines();
        assert!(plain.iter().all(|l| !l.to_uppercase().starts_with("AUTH") && !l.starts_with("MAIL") && !l.starts_with("DATA")), "plaintext phase: {plain:?}");
        assert_eq!(plain.last().map(String::as_str), Some("STARTTLS"));
        let secret = String::from_utf8(b64(b"\0user\0pw").to_string().into_bytes()).unwrap();
        assert!(plain.iter().all(|l| !l.contains(&secret) && !l.contains("pw")), "the password must not appear before TLS");
    }

    #[tokio::test]
    async fn missing_starttls_is_refused_not_downgraded() {
        let m = start(Cfg { mode: Mode::StartTls, offer_starttls: false, ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::StartTls), &env, MSG).await.unwrap_err();
        assert_eq!(e, SmtpError::StartTlsUnavailable);
        assert!(e.is_permanent());
        assert!(m.all_lines().iter().all(|l| !l.to_uppercase().starts_with("AUTH") && !l.starts_with("MAIL")), "nothing sensitive was sent: {:?}", m.all_lines());
        assert!(m.messages().is_empty());
    }

    #[tokio::test]
    async fn bytes_injected_after_the_starttls_reply_abort_the_send() {
        let m = start(Cfg { mode: Mode::StartTls, inject_after_starttls: true, ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::StartTls), &env, MSG).await.unwrap_err();
        assert!(matches!(&e, SmtpError::Protocol(t) if t.contains("injection")), "{e:?}");
        assert!(m.messages().is_empty() && m.all_lines().iter().all(|l| !l.to_uppercase().starts_with("AUTH")));
    }

    // ------------------------------------------------------------ certificates

    #[tokio::test]
    async fn untrusted_certificate_is_rejected_without_a_pin_and_nothing_is_sent() {
        let m = start(Cfg::default()).await;
        let mut c = config(&m, Security::Implicit);
        c.tls.pinned = None;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&c, &env, MSG).await.unwrap_err();
        assert!(matches!(e, SmtpError::Tls(_)), "{e:?}");
        assert!(m.all_lines().is_empty() && m.messages().is_empty(), "no SMTP command may be sent over an unverified connection");
    }

    #[tokio::test]
    async fn wrong_pin_is_a_permanent_mismatch() {
        let m = start(Cfg::default()).await;
        let mut c = config(&m, Security::Implicit);
        let mut bad = m.fp;
        bad[0] ^= 1;
        c.tls.pinned = Some(bad);
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&c, &env, MSG).await.unwrap_err();
        assert!(matches!(e, SmtpError::PinMismatch(_)) && e.is_permanent(), "{e:?}");
        assert!(m.all_lines().is_empty());
    }

    #[tokio::test]
    async fn legacy_only_server_is_reached_through_the_openssl_fallback_on_both_security_modes() {
        for (mode, sec) in [(Mode::Implicit, Security::Implicit), (Mode::StartTls, Security::StartTls)] {
            let m = start(Cfg { mode, legacy_tls_only: true, ..Default::default() }).await;
            let env = Envelope { from: "me@example.com", to: &to() };
            let sent = send(&config(&m, sec), &env, MSG).await.unwrap_or_else(|e| panic!("{sec:?}: {e}"));
            assert_eq!(sent.info.backend, Backend::OpenSsl, "rustls cannot do plain-RSA CBC, so the fallback must have been used");
            assert_eq!(sent.info.level, tls::Security::Degraded, "RSA key exchange has no forward secrecy and must be reported as such");
            assert_eq!(m.messages().len(), 1, "{sec:?}");
        }
    }

    // ------------------------------------------------------------ authentication

    #[tokio::test]
    async fn auth_login_is_used_when_plain_is_not_offered() {
        let m = start(Cfg { auth_mechs: "LOGIN", ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        send(&config(&m, Security::Implicit), &env, MSG).await.unwrap();
        assert_eq!(m.messages()[0].authed.as_deref(), Some("user"));
    }

    // ---- XOAUTH2

    use crate::oauth::{testkit::token_server_seq, OAuthSource, MICROSOFT};

    async fn oauth_send(replies: Vec<&'static str>, accepts: &'static str) -> (Result<Sent, SmtpError>, Mock, usize) {
        let (url, seen) = token_server_seq(replies, false).await;
        let m = start(Cfg { auth_mechs: "XOAUTH2", expect_token: Some(accepts), ..Default::default() }).await;
        let mut c = config(&m, Security::Implicit);
        c.password = Secret::new("");
        c.oauth = Some(OAuthSource::new(&MICROSOFT, "o", "cid", None, Secret::new("RT"), std::sync::Arc::new(|_, _| {})).at(&url));
        let env = Envelope { from: "me@example.com", to: &to() };
        let r = send(&c, &env, MSG).await;
        let n = seen.lock().unwrap().len();
        (r, m, n)
    }

    #[tokio::test]
    async fn sending_with_xoauth2_uses_the_token_and_delivers() {
        let (r, m, n) = oauth_send(vec![r#"{"access_token":"GOOD","expires_in":3600}"#], "GOOD").await;
        r.unwrap();
        assert_eq!((m.messages().len(), n), (1, 1));
        assert_eq!(m.messages()[0].authed.as_deref(), Some("user"));
    }

    #[tokio::test]
    async fn a_refused_token_is_refreshed_once_then_the_message_goes_out() {
        let (r, m, n) = oauth_send(vec![r#"{"access_token":"STALE","expires_in":3600}"#, r#"{"access_token":"GOOD","expires_in":3600}"#], "GOOD").await;
        r.unwrap();
        assert_eq!((m.messages().len(), n), (1, 2));
    }

    #[tokio::test]
    async fn a_token_that_stays_refused_is_a_permanent_auth_error_and_nothing_is_sent() {
        let (r, m, n) = oauth_send(vec![r#"{"access_token":"A","expires_in":3600}"#, r#"{"access_token":"B","expires_in":3600}"#], "GOOD").await;
        let e = r.unwrap_err();
        assert!(matches!(e, SmtpError::Auth { code: 535, .. }) && e.is_permanent(), "{e:?}");
        assert!(m.messages().is_empty() && n == 2 && m.all_lines().iter().all(|l| !l.starts_with("MAIL")));
    }

    #[tokio::test]
    async fn a_revoked_refresh_token_is_a_permanent_auth_error_before_any_command() {
        let (r, m, _) = oauth_send(vec![r#"{"error":"invalid_grant"}"#], "GOOD").await;
        let e = r.unwrap_err();
        assert!(matches!(&e, SmtpError::Auth { code: 535, text } if text.contains("sign in again")) && e.is_permanent(), "{e:?}");
        assert!(m.all_lines().iter().all(|l| !l.contains("xoauth2") && !l.starts_with("MAIL")));
    }

    #[tokio::test]
    async fn an_oauth_account_does_not_fall_back_to_a_password_when_the_server_lacks_xoauth2() {
        let (url, _) = token_server_seq(vec![r#"{"access_token":"GOOD","expires_in":3600}"#], false).await;
        let m = start(Cfg { auth_mechs: "PLAIN LOGIN", ..Default::default() }).await;
        let mut c = config(&m, Security::Implicit);
        c.oauth = Some(OAuthSource::new(&MICROSOFT, "o", "cid", None, Secret::new("RT"), std::sync::Arc::new(|_, _| {})).at(&url));
        let e = send(&c, &Envelope { from: "me@example.com", to: &to() }, MSG).await.unwrap_err();
        assert!(matches!(e, SmtpError::NoAuth(_)), "{e:?}");
        assert!(m.messages().is_empty(), "the empty password was never offered");
    }

    #[tokio::test]
    async fn wrong_password_is_a_permanent_auth_error_and_sends_nothing() {
        let m = start(Cfg::default()).await;
        let mut c = config(&m, Security::Implicit);
        c.password = Secret::new("wrong");
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&c, &env, MSG).await.unwrap_err();
        assert!(matches!(e, SmtpError::Auth { code: 535, .. }) && e.is_permanent(), "{e:?}");
        assert!(m.messages().is_empty() && m.all_lines().iter().all(|l| !l.starts_with("MAIL")));
        assert!(!format!("{e}").contains("wrong"), "the password must not be echoed in errors");
    }

    #[tokio::test]
    async fn unauthenticated_send_is_refused_when_credentials_are_configured_but_the_server_offers_no_auth() {
        let m = start(Cfg { auth_mechs: "", ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::Implicit), &env, MSG).await.unwrap_err();
        assert!(matches!(e, SmtpError::NoAuth(_)), "{e:?}");
        assert!(m.messages().is_empty());
    }

    // ------------------------------------------------------------ recipients, size, data replies

    #[tokio::test]
    async fn one_rejected_recipient_means_nothing_is_sent() {
        let m = start(Cfg { reject_rcpt: vec![("b@example.net", 550)], ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::Implicit), &env, MSG).await.unwrap_err();
        assert!(matches!(&e, SmtpError::Recipient { addr, code: 550, .. } if addr == "b@example.net") && e.is_permanent(), "{e:?}");
        assert!(m.messages().is_empty(), "no partial delivery");
        assert!(m.all_lines().iter().any(|l| l == "RSET") && m.all_lines().iter().all(|l| l != "DATA"));
    }

    #[tokio::test]
    async fn greylisting_is_a_temporary_error() {
        let m = start(Cfg { reject_rcpt: vec![("a@example.org", 451)], ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::Implicit), &env, MSG).await.unwrap_err();
        assert!(!e.is_permanent(), "{e:?}");
    }

    #[tokio::test]
    async fn message_over_the_server_size_limit_is_refused_before_sending() {
        let m = start(Cfg { size: Some(10), ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::Implicit), &env, MSG).await.unwrap_err();
        assert!(matches!(e, SmtpError::TooLarge { limit: 10, .. }) && e.is_permanent(), "{e:?}");
        assert!(m.all_lines().iter().all(|l| !l.starts_with("MAIL")));
    }

    #[tokio::test]
    async fn data_rejection_codes_map_to_temporary_and_permanent() {
        for (code, perm) in [(451, false), (452, false), (554, true), (550, true)] {
            let m = start(Cfg { data_reply: (code, "no"), ..Default::default() }).await;
            let env = Envelope { from: "me@example.com", to: &to() };
            let e = send(&config(&m, Security::Implicit), &env, MSG).await.unwrap_err();
            assert!(matches!(e, SmtpError::Data { code: c, .. } if c == code) && e.is_permanent() == perm, "{code}: {e:?}");
        }
    }

    // ------------------------------------------------------------ hostile or broken servers

    #[tokio::test]
    async fn connection_dropped_mid_transaction_is_a_temporary_network_error() {
        let m = start(Cfg { drop_at_data: true, ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::Implicit), &env, MSG).await.unwrap_err();
        assert!(matches!(e, SmtpError::Network(_)) && !e.is_permanent(), "{e:?}");
        assert!(m.messages().is_empty());
    }

    #[tokio::test]
    async fn a_stalled_server_times_out_instead_of_hanging() {
        let m = start(Cfg { stall_on_ehlo: true, ..Default::default() }).await;
        let mut c = config(&m, Security::Implicit);
        c.timeout = Duration::from_millis(300);
        let env = Envelope { from: "me@example.com", to: &to() };
        let t = std::time::Instant::now();
        let e = send(&c, &env, MSG).await.unwrap_err();
        assert!(matches!(&e, SmtpError::Network(t) if t.contains("timed out")), "{e:?}");
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn an_endless_line_from_the_server_is_cut_off() {
        let m = start(Cfg { endless_greeting: true, mode: Mode::StartTls, ..Default::default() }).await;
        let env = Envelope { from: "me@example.com", to: &to() };
        let e = send(&config(&m, Security::StartTls), &env, MSG).await.unwrap_err();
        assert!(matches!(&e, SmtpError::Protocol(t) if t.contains("too long")), "{e:?}");
    }

    #[tokio::test]
    async fn bad_input_is_refused_before_any_connection() {
        let c = SmtpConfig::new("localhost", 1, Security::Implicit, "u", Secret::new("p"));
        let ok = to();
        for (from, rcpts, raw) in [("bad address", ok.clone(), &b"x"[..]), ("me@example.com", vec![], b"x"), ("me@example.com", vec!["a b@c.d".to_string()], b"x"),
                                   ("me@example.com", vec!["a@b.c>\r\nRCPT TO:<evil@x.y".to_string()], b"x"), ("me@example.com", ok.clone(), b"")] {
            let e = send(&c, &Envelope { from, to: &rcpts }, raw).await.unwrap_err();
            assert!(matches!(e, SmtpError::BadMessage(_)), "{from:?} {rcpts:?}: {e:?}");
        }
    }
}
