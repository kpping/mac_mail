//! OAuth2 for mail accounts (Microsoft, Google, any provider with the standard endpoints).
//!
//! Authorization code flow with PKCE (RFC 7636) and a loopback redirect (RFC 8252): no client secret is needed for a
//! public client (Microsoft); Google's installed-app flow takes an optional one, kept in the Keychain. The refresh token
//! is the long-lived credential and belongs in the Keychain; access tokens live in memory only.
//! The token endpoint is reached over our own TLS layer (certificate validation, no system proxy); plain HTTP is accepted
//! only for 127.0.0.1/localhost (tests), so a secret never travels unencrypted. Nothing here prints a token.
use crate::secrets::Secret;
use crate::tls;
use std::{io, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, net::TcpListener};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthError {
    /// The refresh token was rejected or is gone: the user must sign in again.
    NeedsSignIn(String),
    /// The user (or provider) refused the sign-in.
    Denied(String),
    /// The redirect carried a different `state` than we sent: not our request (possible forgery). Nothing was used.
    StateMismatch,
    /// Network, TLS or HTTP failure; may be temporary.
    Transport(String),
    /// The provider answered with something we cannot use.
    Protocol(String),
}
impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OAuthError::NeedsSignIn(m) => write!(f, "sign in again: {m}"),
            OAuthError::Denied(m) => write!(f, "sign-in refused: {m}"),
            OAuthError::StateMismatch => write!(f, "sign-in response did not match the request"),
            OAuthError::Transport(m) => write!(f, "cannot reach the sign-in server: {m}"),
            OAuthError::Protocol(m) => write!(f, "unexpected sign-in answer: {m}"),
        }
    }
}
impl std::error::Error for OAuthError {}
type Res<T> = Result<T, OAuthError>;

#[derive(Debug, Clone, Copy)]
pub struct Provider {
    pub name: &'static str,
    pub auth_url: &'static str,
    pub token_url: &'static str,
    pub scopes: &'static str,
    /// The client registered exactly this redirect with Yahoo and accepts no loopback port:
    /// sign-in needs the redirect captured out-of-band instead of a local listener.
    pub fixed_redirect: Option<&'static str>,
    /// Yahoo's registered-client refresh sends only `client_id` + the token; Yahoo may reject an added `scope`.
    pub refresh_with_scope: bool,
}

pub const MICROSOFT: Provider = Provider {
    name: "microsoft",
    // "common" accepts personal and work/school accounts (Thunderbird does the same); the app registration must allow both.
    auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize",
    token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token",
    scopes: "https://outlook.office.com/IMAP.AccessAsUser.All https://outlook.office.com/SMTP.Send offline_access",
    fixed_redirect: None,
    refresh_with_scope: true,
};
pub const GOOGLE: Provider = Provider {
    name: "google",
    auth_url: "https://accounts.google.com/o/oauth2/v2/auth",
    token_url: "https://oauth2.googleapis.com/token",
    scopes: "https://mail.google.com/",
    fixed_redirect: None,
    refresh_with_scope: true,
};
pub const YAHOO: Provider = Provider {
    name: "yahoo",
    // Same endpoints, scope and PKCE-only shape as the existing registered Yahoo client. The client id is
    // NOT ours (nor stored here): it is set per account while Yahoo considers our own registration.
    auth_url: "https://api.login.yahoo.com/oauth2/request_auth",
    token_url: "https://api.login.yahoo.com/oauth2/get_token",
    scopes: "mail-w",
    fixed_redirect: Some("https://127.0.0.1"),
    refresh_with_scope: false,
};

pub fn provider(name: &str) -> Option<Provider> {
    match name { "microsoft" => Some(MICROSOFT), "google" => Some(GOOGLE), "yahoo" => Some(YAHOO), _ => None }
}

/// Which provider signs in for a mail server, by host name.
pub fn provider_for_host(host: &str) -> Option<&'static str> {
    let h = host.to_lowercase();
    if h.ends_with("office365.com") || h.ends_with("outlook.com") || h.ends_with("hotmail.com") { Some("microsoft") }
    else if h.ends_with("gmail.com") || h.ends_with("googlemail.com") || h.ends_with("google.com") { Some("google") }
    else if h == "yahoo.com" || h.ends_with(".yahoo.com") { Some("yahoo") }
    else { None }
}

// ---------------------------------------------------------------------------------------------------- encoding

pub fn b64url(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len() * 4 / 3 + 3);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        if c.len() > 1 { out.push(A[(n >> 6) as usize & 63] as char); }
        if c.len() > 2 { out.push(A[n as usize & 63] as char); }
    }
    out
}

fn urlencode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { o.push(b as char) } else { o.push_str(&format!("%{b:02X}")) }
    }
    o
}

fn urldecode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        match b[i] {
            b'+' => { out.push(b' '); i += 1; }
            b'%' => {
                // `get` (not `[..]`): a multi-byte character after '%' must not panic on a non-boundary slice.
                match s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) { Some(v) => { out.push(v); i += 3; } None => { out.push(b'%'); i += 1; } }
            }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn random_b64url(n: usize) -> String {
    let mut buf = vec![0u8; n];
    openssl::rand::rand_bytes(&mut buf).expect("system random");
    b64url(&buf)
}

/// (code_verifier, code_challenge) for S256.
pub fn pkce() -> (String, String) {
    let verifier = random_b64url(32); // 43 characters, within RFC 7636's 43..128
    let challenge = b64url(&openssl::sha::sha256(verifier.as_bytes()));
    (verifier, challenge)
}
pub fn new_state() -> String { random_b64url(16) }

pub fn authorize_url(p: &Provider, client_id: &str, redirect_uri: &str, state: &str, challenge: &str, login_hint: &str) -> String {
    let mut q = vec![("client_id", client_id), ("response_type", "code"), ("redirect_uri", redirect_uri), ("scope", p.scopes),
                     ("state", state), ("code_challenge", challenge), ("code_challenge_method", "S256")];
    if p.name == "google" { q.push(("access_type", "offline")); q.push(("prompt", "consent")); } // Google issues a refresh token only then
    if !login_hint.is_empty() && p.name != "yahoo" { q.push(("login_hint", login_hint)); } // The registered Yahoo client sends none; stay close to its request
    let qs: Vec<String> = q.iter().map(|(k, v)| format!("{k}={}", urlencode(v))).collect();
    format!("{}?{}", p.auth_url, qs.join("&"))
}

/// The SASL XOAUTH2 initial response (not yet base64): `user=U^Aauth=Bearer T^A^A`.
pub fn xoauth2(user: &str, token: &str) -> Vec<u8> {
    format!("user={user}\x01auth=Bearer {token}\x01\x01").into_bytes()
}

// ---------------------------------------------------------------------------------------------------- tokens

#[derive(Clone)]
pub struct Tokens {
    pub access: Secret,
    /// Absent when the provider keeps the old refresh token valid (the caller keeps what it has).
    pub refresh: Option<Secret>,
    /// Unix seconds.
    pub expires_at: i64,
}
impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "Tokens(expires_at={}, refresh={})", self.expires_at, self.refresh.is_some()) }
}
impl Tokens {
    /// Usable for the next 60 seconds at least.
    pub fn fresh(&self, now: i64) -> bool { self.expires_at - 60 > now }
}

pub fn unix_now() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

fn parse_tokens(status: u16, body: &str, now: i64) -> Res<Tokens> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|_| OAuthError::Protocol(format!("HTTP {status}, not JSON")))?;
    if let Some(err) = v.get("error").and_then(|e| e.as_str()) {
        let desc: String = v.get("error_description").and_then(|d| d.as_str()).unwrap_or("").chars().take(160).collect();
        let msg = if desc.is_empty() { err.to_string() } else { format!("{err}: {desc}") };
        return Err(match err {
            "invalid_grant" | "interaction_required" | "consent_required" | "login_required" => OAuthError::NeedsSignIn(msg),
            "access_denied" => OAuthError::Denied(msg),
            _ => OAuthError::Protocol(msg),
        });
    }
    let access = v.get("access_token").and_then(|t| t.as_str()).ok_or_else(|| OAuthError::Protocol(format!("HTTP {status}, no access_token")))?;
    let expires_in = v.get("expires_in").and_then(|e| e.as_i64().or_else(|| e.as_str().and_then(|s| s.parse().ok()))).unwrap_or(3600);
    Ok(Tokens { access: Secret::new(access), refresh: v.get("refresh_token").and_then(|t| t.as_str()).map(Secret::new), expires_at: now + expires_in })
}

pub async fn exchange_code(p: &Provider, client_id: &str, secret: Option<&Secret>, code: &str, verifier: &str, redirect_uri: &str) -> Res<Tokens> {
    exchange_code_at(p.token_url, client_id, secret, code, verifier, redirect_uri).await
}
pub async fn refresh(p: &Provider, client_id: &str, secret: Option<&Secret>, refresh_token: &Secret) -> Res<Tokens> {
    refresh_at(p.token_url, p.scopes, client_id, secret, refresh_token).await
}

async fn exchange_code_at(url: &str, client_id: &str, secret: Option<&Secret>, code: &str, verifier: &str, redirect_uri: &str) -> Res<Tokens> {
    let mut f = vec![("grant_type", "authorization_code"), ("code", code), ("code_verifier", verifier), ("client_id", client_id), ("redirect_uri", redirect_uri)];
    if let Some(s) = secret { f.push(("client_secret", s.expose())); }
    let (status, body) = post_form(url, &f).await?;
    parse_tokens(status, &body, unix_now())
}

async fn refresh_at(url: &str, scopes: &str, client_id: &str, secret: Option<&Secret>, rt: &Secret) -> Res<Tokens> {
    let mut f = vec![("grant_type", "refresh_token"), ("refresh_token", rt.expose()), ("client_id", client_id)];
    if !scopes.is_empty() { f.push(("scope", scopes)); }
    if let Some(s) = secret { f.push(("client_secret", s.expose())); }
    let (status, body) = post_form(url, &f).await?;
    parse_tokens(status, &body, unix_now())
}

// ---------------------------------------------------------------------------------------------------- HTTP (minimal)

struct Url { tls: bool, host: String, port: u16, path: String }

fn parse_url(u: &str) -> Res<Url> {
    let (tls, rest) = if let Some(r) = u.strip_prefix("https://") { (true, r) } else if let Some(r) = u.strip_prefix("http://") { (false, r) } else { return Err(OAuthError::Protocol("unsupported URL scheme".into())) };
    let (hostport, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let (host, port) = match hostport.rsplit_once(':') { Some((h, p)) => (h, p.parse().map_err(|_| OAuthError::Protocol("bad port".into()))?), None => (hostport, if tls { 443 } else { 80 }) };
    // Secrets (refresh token, code, client secret) must never go out unencrypted: plain HTTP only to this machine.
    if !tls && !(host == "127.0.0.1" || host == "localhost") { return Err(OAuthError::Transport("refusing plain HTTP to a remote host".into())); }
    Ok(Url { tls, host: host.into(), port, path })
}

async fn post_form(url: &str, fields: &[(&str, &str)]) -> Res<(u16, String)> {
    let u = parse_url(url)?;
    let body: String = fields.iter().map(|(k, v)| format!("{}={}", urlencode(k), urlencode(v))).collect::<Vec<_>>().join("&");
    let req = format!("POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\nContent-Length: {}\r\nConnection: close\r\nUser-Agent: mMail\r\n\r\n{}",
        u.path, u.host, body.len(), body);
    let work = async {
        let mut raw = Vec::new();
        if u.tls {
            let (mut s, _) = tls::connect(&u.host, u.port, tls::Policy::default()).await.map_err(|e| OAuthError::Transport(e.to_string()))?;
            s.write_all(req.as_bytes()).await.map_err(io_err)?;
            read_all(&mut s, &mut raw).await?;
        } else {
            let mut s = tokio::net::TcpStream::connect((u.host.as_str(), u.port)).await.map_err(io_err)?;
            s.write_all(req.as_bytes()).await.map_err(io_err)?;
            read_all(&mut s, &mut raw).await?;
        }
        parse_response(&raw)
    };
    tokio::time::timeout(Duration::from_secs(30), work).await.map_err(|_| OAuthError::Transport("timed out".into()))?
}

fn io_err(e: io::Error) -> OAuthError { OAuthError::Transport(e.to_string()) }

async fn read_all<R: AsyncReadExt + Unpin>(s: &mut R, out: &mut Vec<u8>) -> Res<()> {
    let mut buf = [0u8; 4096];
    loop {
        match s.read(&mut buf).await {
            Ok(0) => return Ok(()),
            Ok(n) => { out.extend_from_slice(&buf[..n]); if out.len() > 1 << 20 { return Err(OAuthError::Protocol("answer too large".into())); } }
            // a TLS peer that closes without close_notify is common for Connection: close; what we have is complete enough to parse
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !out.is_empty() => return Ok(()),
            Err(e) => return Err(io_err(e)),
        }
    }
}

fn parse_response(raw: &[u8]) -> Res<(u16, String)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| OAuthError::Protocol("no HTTP header".into()))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u16 = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).and_then(|s| s.parse().ok()).ok_or_else(|| OAuthError::Protocol("bad status line".into()))?;
    let body = &raw[split + 4..];
    let chunked = head.lines().any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked"));
    let body = if chunked { dechunk(body)? } else { body.to_vec() };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut b: &[u8]) -> Res<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").ok_or_else(|| OAuthError::Protocol("bad chunk".into()))?;
        let size = usize::from_str_radix(String::from_utf8_lossy(&b[..eol]).split(';').next().unwrap_or("").trim(), 16).map_err(|_| OAuthError::Protocol("bad chunk size".into()))?;
        b = &b[eol + 2..];
        if size == 0 { return Ok(out); }
        if b.len() < size + 2 { return Err(OAuthError::Protocol("truncated chunk".into())); }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

// ---------------------------------------------------------------------------------------------------- one sign-in, shared by the app and oauth_cli

/// One interactive sign-in: `begin` gives the address to open in the browser, `finish` turns the provider's answer into a refresh token.
/// Providers that accept a loopback port (Microsoft, Google) finish by themselves; Yahoo's fixed redirect needs the address the browser
/// ends up on, pasted back (`needs_paste`).
pub struct SignIn {
    pub url: String,
    provider: Provider,
    client_id: String,
    secret: Option<Secret>,
    state: String,
    verifier: String,
    redirect_uri: String,
    loopback: Option<Loopback>,
}

impl SignIn {
    pub async fn begin(p: &Provider, client_id: &str, secret: Option<Secret>, login_hint: &str) -> Res<SignIn> {
        if client_id.is_empty() { return Err(OAuthError::Protocol("this account has no client id (Edit Connection)".into())); }
        let (verifier, challenge) = pkce();
        let state = new_state();
        let (redirect_uri, loopback) = match p.fixed_redirect {
            Some(fixed) => (fixed.to_string(), None),
            None => { let lb = Loopback::bind().await.map_err(io_err)?; (lb.redirect_uri.clone(), Some(lb)) }
        };
        let url = authorize_url(p, client_id, &redirect_uri, &state, &challenge, login_hint);
        Ok(SignIn { url, provider: *p, client_id: client_id.into(), secret, state, verifier, redirect_uri, loopback })
    }

    pub fn needs_paste(&self) -> bool { self.loopback.is_none() }

    /// Wait for the redirect (loopback) or read the pasted address, exchange the code, return the refresh token.
    /// The pasted address carries a one-time code and is checked against our `state` before anything is sent.
    pub async fn finish(self, pasted: Option<&str>, timeout: Duration) -> Res<Secret> {
        let code = match (&self.loopback, pasted) {
            (Some(lb), _) => lb.wait_code(&self.state, timeout).await?,
            (None, Some(p)) => code_from_redirect(p, &self.state)?,
            (None, None) => return Err(OAuthError::Protocol("paste the address the browser ended up on".into())),
        };
        let t = exchange_code(&self.provider, &self.client_id, self.secret.as_ref(), &code, &self.verifier, &self.redirect_uri).await?;
        t.refresh.ok_or_else(|| OAuthError::Protocol("the provider issued no refresh token (offline access not granted); nothing was stored".into()))
    }
}

// ---------------------------------------------------------------------------------------------------- loopback redirect

/// A one-shot local web server that receives the provider's redirect.
pub struct Loopback { listener: TcpListener, pub redirect_uri: String }

impl Loopback {
    pub async fn bind() -> io::Result<Loopback> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        // `localhost` (not the numeric address) is what Microsoft's "http://localhost" redirect registration matches; the port is free.
        Ok(Loopback { listener, redirect_uri: format!("http://localhost:{port}/") })
    }

    /// Wait for the redirect and return the authorization code. A request with another `state` is answered and ignored
    /// (the wait continues); a refusal by the user ends it.
    pub async fn wait_code(&self, state: &str, timeout: Duration) -> Res<String> {
        let work = async {
            loop {
                let (s, _) = self.listener.accept().await.map_err(io_err)?;
                let mut r = BufReader::new(s);
                let mut line = String::new();
                if tokio::time::timeout(Duration::from_secs(5), r.read_line(&mut line)).await.is_err() { continue; }
                let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                let q: Vec<(String, String)> = target.split_once('?').map(|x| x.1).unwrap_or("").split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (urldecode(k), urldecode(v))).collect();
                let get = |k: &str| q.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
                let respond = |msg: &'static str| async move {
                    let body = format!("<html><body style=\"font-family:-apple-system\"><p>{msg}</p></body></html>");
                    let _ = r.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).as_bytes()).await;
                };
                if get("code").is_none() && get("error").is_none() { respond("Not a sign-in response.").await; continue; } // favicon etc.
                if get("state").as_deref() != Some(state) { respond("This sign-in response was not expected and was ignored.").await; return Err(OAuthError::StateMismatch); }
                if let Some(e) = get("error") {
                    respond("Sign-in was cancelled. You can close this window.").await;
                    return Err(OAuthError::Denied(format!("{e}{}", get("error_description").map(|d| format!(": {}", d.chars().take(160).collect::<String>())).unwrap_or_default())));
                }
                respond("Signed in. You can close this window and return to mMail.").await;
                return Ok(get("code").unwrap());
            }
        };
        tokio::time::timeout(timeout, work).await.map_err(|_| OAuthError::Transport("no sign-in response before the time limit".into()))?
    }
}

/// Extract the authorization code from a redirect address the user copied out of their browser (for providers
/// whose registered redirect cannot be listened on, Yahoo's `https://127.0.0.1`). The `state` must match ours:
/// a pasted address from any other sign-in attempt is rejected, never exchanged. The code itself is never printed.
pub fn code_from_redirect(input: &str, state: &str) -> Res<String> {
    let query = input.trim().split_once('?').map(|x| x.1).unwrap_or(input.trim());
    let query = query.split('#').next().unwrap_or("");
    let pairs: Vec<(String, String)> = query.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (urldecode(k), urldecode(v))).collect();
    let get = |k: &str| pairs.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
    if let Some(e) = get("error") {
        return Err(OAuthError::Denied(format!("{e}{}", get("error_description").map(|d| format!(": {}", d.chars().take(160).collect::<String>())).unwrap_or_default())));
    }
    if get("state").as_deref() != Some(state) { return Err(OAuthError::StateMismatch); }
    get("code").filter(|c| !c.is_empty()).ok_or_else(|| OAuthError::Protocol("the pasted address carries no code".into()))
}

// ---------------------------------------------------------------------------------------------------- token source

use crate::secrets::{oauth_key, Persist};
use std::sync::Arc;

struct Inner { refresh: Secret, access: Option<Tokens> }

/// Hands out a valid access token for one account: cached while fresh, refreshed when about to expire. A new refresh
/// token from the provider (Microsoft rotates them) replaces the old one and is saved at once through `persist`.
/// One refresh at a time per account: concurrent users (sync and sending) share the result.
pub struct OAuthSource {
    account: String,
    token_url: String,
    scopes: String,
    client_id: String,
    client_secret: Option<Secret>,
    persist: Persist,
    inner: tokio::sync::Mutex<Inner>,
}

impl OAuthSource {
    pub fn new(p: &Provider, account: &str, client_id: &str, client_secret: Option<Secret>, refresh: Secret, persist: Persist) -> Arc<OAuthSource> {
        Arc::new(OAuthSource {
            account: account.into(), token_url: p.token_url.into(), scopes: if p.refresh_with_scope { p.scopes.into() } else { String::new() }, client_id: client_id.into(), client_secret, persist,
            inner: tokio::sync::Mutex::new(Inner { refresh, access: None }),
        })
    }

    /// Another token endpoint (tests only: a local mock server).
    #[cfg(test)]
    pub(crate) fn at(self: Arc<Self>, url: &str) -> Arc<OAuthSource> {
        let o = Arc::try_unwrap(self).ok().expect("unshared");
        Arc::new(OAuthSource { token_url: url.into(), ..o })
    }

    pub async fn access_token(&self) -> Res<Secret> {
        let mut g = self.inner.lock().await;
        if let Some(t) = &g.access { if t.fresh(unix_now()) { return Ok(t.access.clone()); } }
        let t = refresh_at(&self.token_url, &self.scopes, &self.client_id, self.client_secret.as_ref(), &g.refresh).await?;
        if let Some(new) = &t.refresh {
            g.refresh = new.clone();
            (self.persist)(&oauth_key(&self.account), new);
        }
        let access = t.access.clone();
        g.access = Some(t);
        Ok(access)
    }

    /// The server refused the access token we handed out (revoked early): drop it so the next call refreshes.
    pub async fn invalidate(&self) { self.inner.lock().await.access = None; }
}

impl std::fmt::Debug for OAuthSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "OAuthSource({})", self.account) }
}

/// Shared by the tests of this module and of the IMAP/SMTP sign-in: a local plain-HTTP token endpoint.
#[cfg(test)]
pub(crate) mod testkit {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers the i-th request with `replies[min(i, len-1)]`. Returns (url, captured request bodies).
    pub(crate) async fn token_server_seq(replies: Vec<&'static str>, chunked: bool) -> (String, Arc<Mutex<Vec<String>>>) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(vec![]));
        let s2 = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = vec![0u8; 8192];
                let mut got = Vec::new();
                loop {
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    if n == 0 { break; }
                    got.extend_from_slice(&buf[..n]);
                    if let Some(p) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&got[..p]).to_lowercase();
                        let len: usize = head.lines().find_map(|l| l.strip_prefix("content-length:")).and_then(|v| v.trim().parse().ok()).unwrap_or(0);
                        if got.len() >= p + 4 + len { break; }
                    }
                }
                let p = got.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
                let i = { let mut v = s2.lock().unwrap(); v.push(String::from_utf8_lossy(&got[p + 4..]).into_owned()); v.len() - 1 };
                let reply = replies[i.min(replies.len() - 1)];
                let resp = if chunked {
                    let (a, b) = reply.split_at(reply.len() / 2);
                    format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n", a.len(), b.len())
                } else { format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()) };
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        (format!("http://127.0.0.1:{port}/token"), seen)
    }

    pub(crate) async fn token_server(reply: &'static str, chunked: bool) -> (String, Arc<Mutex<Vec<String>>>) { token_server_seq(vec![reply], chunked).await }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::testkit::token_server;
    use std::sync::{Arc, Mutex};

    #[test]
    fn pkce_matches_the_rfc_7636_example_and_is_random() {
        // RFC 7636 appendix B
        assert_eq!(b64url(&openssl::sha::sha256(b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let (v1, c1) = pkce();
        let (v2, _) = pkce();
        assert!(v1.len() >= 43 && v1 != v2 && !c1.contains('=') && !c1.contains('+') && !c1.contains('/'));
        assert_ne!(new_state(), new_state());
    }

    #[test]
    fn authorize_url_carries_pkce_state_and_scopes_but_no_secret() {
        let u = authorize_url(&MICROSOFT, "cid-123", "http://localhost:5555/", "st", "chal", "me@outlook.com");
        for want in ["client_id=cid-123", "response_type=code", "code_challenge=chal", "code_challenge_method=S256", "state=st",
                     "redirect_uri=http%3A%2F%2Flocalhost%3A5555%2F", "offline_access", "login_hint=me%40outlook.com", "IMAP.AccessAsUser.All"] {
            assert!(u.contains(want), "{want} missing in {u}");
        }
        assert!(!u.contains("secret") && !u.contains("access_type"));
        assert!(authorize_url(&GOOGLE, "c", "r", "s", "x", "").contains("access_type=offline"), "Google needs it for a refresh token");
    }

    #[test]
    fn xoauth2_string_is_exact() {
        assert_eq!(xoauth2("a@b.c", "tok"), b"user=a@b.c\x01auth=Bearer tok\x01\x01");
    }

    #[test]
    fn hosts_map_to_providers() {
        assert_eq!(provider_for_host("outlook.office365.com"), Some("microsoft"));
        assert_eq!(provider_for_host("imap.gmail.com"), Some("google"));
        assert_eq!(provider_for_host("imap.mail.yahoo.com"), Some("yahoo"));
        assert_eq!(provider_for_host("smtp.mail.yahoo.com"), Some("yahoo"));
        assert_eq!(provider_for_host("mail.example.com"), None);
        assert_eq!(provider_for_host("notyahoo.com"), None);
        assert!(provider("microsoft").is_some() && provider("yahoo").is_some() && provider("aol").is_none());
    }

    #[test]
    fn yahoo_authorize_url_matches_the_registered_clients_shape() {
        let y = provider("yahoo").unwrap();
        assert_eq!((y.token_url, y.scopes, y.fixed_redirect), ("https://api.login.yahoo.com/oauth2/get_token", "mail-w", Some("https://127.0.0.1")));
        let u = authorize_url(&y, "cid-y", "https://127.0.0.1", "st", "chal", "me@yahoo.com");
        for want in ["https://api.login.yahoo.com/oauth2/request_auth?", "client_id=cid-y", "scope=mail-w", "redirect_uri=https%3A%2F%2F127.0.0.1", "code_challenge=chal"] {
            assert!(u.contains(want), "{want} missing in {u}");
        }
        assert!(!u.contains("login_hint"), "the registered Yahoo client sends no login_hint: {u}");
    }

    #[test]
    fn urldecode_survives_malformed_percent_sequences() {
        assert_eq!(urldecode("a%2Fb%20c+d"), "a/b c d");
        assert_eq!(urldecode("100%"), "100%", "'%' at the end");
        assert_eq!(urldecode("%4"), "%4", "one hex digit only");
        assert_eq!(urldecode("%zz"), "%zz", "not hex");
        assert_eq!(urldecode("%é"), "%é", "multi-byte after '%' must not panic");
        assert_eq!(urldecode("%4é"), "%4é");
        assert_eq!(urldecode("x%"), "x%");
        assert_eq!(code_from_redirect("https://127.0.0.1/?code=%é&state=S", "S").unwrap(), "%é");
    }

    #[test]
    fn a_pasted_redirect_yields_its_code_only_for_our_state() {
        assert_eq!(code_from_redirect("https://127.0.0.1/?code=abc%2F123&state=S1", "S1").unwrap(), "abc/123");
        assert_eq!(code_from_redirect("https://127.0.0.1/?code=evil&state=OTHER", "S1"), Err(OAuthError::StateMismatch));
        assert_eq!(code_from_redirect("https://127.0.0.1/?state=S1", "S1").unwrap_err(), OAuthError::Protocol("the pasted address carries no code".into()));
        assert!(matches!(code_from_redirect("https://127.0.0.1/?error=access_denied&state=S1", "S1"), Err(OAuthError::Denied(m)) if m.contains("access_denied")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn code_exchange_sends_the_pkce_verifier_and_parses_tokens() {
        let (url, seen) = token_server(r#"{"access_token":"ACCESS-SECRET-1","refresh_token":"REFRESH-SECRET-1","expires_in":3599,"token_type":"Bearer"}"#, false).await;
        let t = exchange_code_at(&url, "cid", None, "the code", "ver ifier", "http://localhost:1/").await.unwrap();
        assert_eq!((t.access.expose(), t.refresh.as_ref().unwrap().expose()), ("ACCESS-SECRET-1", "REFRESH-SECRET-1"));
        assert!(t.fresh(unix_now()) && !t.fresh(unix_now() + 3600));
        let body = seen.lock().unwrap()[0].clone();
        for want in ["grant_type=authorization_code", "code=the%20code", "code_verifier=ver%20ifier", "client_id=cid", "redirect_uri=http%3A%2F%2Flocalhost%3A1%2F"] { assert!(body.contains(want), "{want} in {body}"); }
        assert!(!body.contains("client_secret"), "a public client sends no secret");
        let shown = format!("{t:?} {:?}", t.access);
        assert!(!shown.contains("SECRET"), "tokens never print: {shown}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn refresh_keeps_the_old_refresh_token_when_none_comes_back_and_sends_a_secret_only_when_given() {
        let (url, seen) = token_server(r#"{"access_token":"AT2","expires_in":"1800"}"#, true).await; // chunked + string expires_in
        let t = refresh_at(&url, "scope a b", "cid", Some(&Secret::new("shh")), &Secret::new("RT")).await.unwrap();
        assert_eq!((t.access.expose(), t.refresh.is_none()), ("AT2", true));
        let body = seen.lock().unwrap()[0].clone();
        for want in ["grant_type=refresh_token", "refresh_token=RT", "client_secret=shh", "scope=scope%20a%20b"] { assert!(body.contains(want), "{want} in {body}"); }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_yahoo_style_refresh_sends_no_scope() {
        let (url, seen) = token_server(r#"{"access_token":"ATY","expires_in":3600}"#, false).await;
        let t = refresh_at(&url, "", "cid-y", None, &Secret::new("RTY")).await.unwrap();
        assert_eq!(t.access.expose(), "ATY");
        let body = seen.lock().unwrap()[0].clone();
        assert!(body.contains("grant_type=refresh_token") && body.contains("refresh_token=RTY") && body.contains("client_id=cid-y"), "{body}");
        assert!(!body.contains("scope="), "Yahoo refresh must match the registered client's minimal request: {body}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_rejected_refresh_token_means_sign_in_again() {
        let (url, _) = token_server(r#"{"error":"invalid_grant","error_description":"AADSTS70008: The refresh token has expired"}"#, false).await;
        let e = refresh_at(&url, "s", "cid", None, &Secret::new("old")).await.unwrap_err();
        assert!(matches!(&e, OAuthError::NeedsSignIn(m) if m.contains("expired")), "{e:?}");
        assert!(!e.to_string().contains("old"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn plain_http_to_a_remote_host_is_refused_before_anything_is_sent() {
        let e = post_form("http://tokens.example.com/token", &[("refresh_token", "secret-value")]).await.unwrap_err();
        assert!(matches!(e, OAuthError::Transport(m) if m.contains("plain HTTP")));
    }

    async fn browser(redirect: &str, query: &str) {
        let (host, port) = redirect.trim_start_matches("http://").trim_end_matches('/').split_once(':').unwrap();
        let mut s = tokio::net::TcpStream::connect((if host == "localhost" { "127.0.0.1" } else { host }, port.parse::<u16>().unwrap())).await.unwrap();
        s.write_all(format!("GET /{query} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes()).await.unwrap();
        let mut r = Vec::new();
        let _ = s.read_to_end(&mut r).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn loopback_returns_the_code_for_our_state_and_ignores_favicon_requests() {
        let lb = Loopback::bind().await.unwrap();
        let uri = lb.redirect_uri.clone();
        let t = tokio::spawn(async move { browser(&uri, "favicon.ico").await; browser(&uri, "?code=abc%2F123&state=S1").await; });
        let code = lb.wait_code("S1", Duration::from_secs(5)).await.unwrap();
        t.await.unwrap();
        assert_eq!(code, "abc/123");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn loopback_rejects_a_response_with_the_wrong_state_and_reports_refusals() {
        let lb = Loopback::bind().await.unwrap();
        let uri = lb.redirect_uri.clone();
        tokio::spawn(async move { browser(&uri, "?code=evil&state=OTHER").await });
        assert_eq!(lb.wait_code("S1", Duration::from_secs(5)).await, Err(OAuthError::StateMismatch));

        let lb = Loopback::bind().await.unwrap();
        let uri = lb.redirect_uri.clone();
        tokio::spawn(async move { browser(&uri, "?error=access_denied&error_description=user%20said%20no&state=S2").await });
        assert!(matches!(lb.wait_code("S2", Duration::from_secs(5)).await, Err(OAuthError::Denied(m)) if m.contains("user said no")));

        let lb = Loopback::bind().await.unwrap();
        assert!(matches!(lb.wait_code("S3", Duration::from_millis(150)).await, Err(OAuthError::Transport(_))), "gives up instead of waiting forever");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_token_source_refreshes_once_caches_persists_a_rotated_refresh_token_and_can_be_invalidated() {
        let (url, seen) = token_server(r#"{"access_token":"ACC","refresh_token":"ROTATED","expires_in":3600}"#, false).await;
        let saved: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(vec![]));
        let s2 = saved.clone();
        let persist: Persist = Arc::new(move |k, v| s2.lock().unwrap().push((k.into(), v.expose().into())));
        let src = OAuthSource::new(&MICROSOFT, "me@x", "cid", None, Secret::new("OLD"), persist).at(&url);
        let (a, b) = tokio::join!(src.access_token(), src.access_token());
        assert_eq!((a.unwrap().expose(), b.unwrap().expose()), ("ACC", "ACC"));
        assert_eq!(seen.lock().unwrap().len(), 1, "two concurrent users share one refresh");
        assert!(seen.lock().unwrap()[0].contains("refresh_token=OLD"));
        assert_eq!(*saved.lock().unwrap(), vec![("oauth:me@x".to_string(), "ROTATED".to_string())], "the rotated refresh token is saved immediately");
        src.access_token().await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 1, "a fresh token is cached");
        src.invalidate().await;
        src.access_token().await.unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(seen.lock().unwrap()[1].contains("refresh_token=ROTATED"), "the next refresh uses the rotated token");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_revoked_refresh_token_surfaces_as_sign_in_again_and_nothing_is_saved() {
        let (url, _) = token_server(r#"{"error":"invalid_grant"}"#, false).await;
        let saved = Arc::new(Mutex::new(0));
        let s2 = saved.clone();
        let src = OAuthSource::new(&GOOGLE, "me@x", "cid", Some(Secret::new("cs")), Secret::new("gone"), Arc::new(move |_, _| *s2.lock().unwrap() += 1)).at(&url);
        assert!(matches!(src.access_token().await, Err(OAuthError::NeedsSignIn(_))));
        assert_eq!(*saved.lock().unwrap(), 0);
    }
}
