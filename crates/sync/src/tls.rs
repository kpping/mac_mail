//! TLS: rustls first (TLS 1.3, modern suites); vendored OpenSSL as a fallback for legacy servers.
//! Both report what was actually negotiated so the UI can show an honest security level.
//! Trust roots: Mozilla's list (webpki-root-certs) for both backends, independent of the macOS stack.
//! Certificate pinning: a pinned leaf (SHA-256) is accepted even when normal validation fails
//! (expired, self-signed, untrusted); any other invalid certificate is rejected as `PinMismatch`.
use std::{
    io,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

pub type Fingerprint = [u8; 32];

pub fn sha256(data: &[u8]) -> Fingerprint { openssl::sha::sha256(data) }

pub fn fmt_fingerprint(f: &Fingerprint) -> String {
    f.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// Accepts "91:D9:8B..." or plain hex, any case.
pub fn parse_fingerprint(s: &str) -> Option<Fingerprint> {
    let hex: String = s.chars().filter(|c| *c != ':' && !c.is_whitespace()).collect();
    if hex.len() != 64 || !hex.is_ascii() { return None; }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Security {
    /// TLS 1.3, or TLS 1.2 with forward secrecy.
    Secure,
    /// TLS 1.2 without forward secrecy (RSA key exchange, or a weak DH group).
    Degraded,
    /// TLS 1.1 or older.
    Insecure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Rustls,
    OpenSsl,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefer {
    /// rustls; fall back to OpenSSL only if the server is incompatible (never on certificate errors).
    Auto,
    RustlsOnly,
    /// Remembered per account once a server was found to need it, so a forced failure can't silently downgrade.
    OpenSslOnly,
}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub prefer: Prefer,
    /// Allow TLS 1.0/1.1 and weak ciphers (OpenSSL SECLEVEL=0). The result is flagged Insecure.
    pub allow_insecure: bool,
    /// SHA-256 of the server's leaf certificate (DER) that the user chose to trust.
    pub pinned: Option<Fingerprint>,
}
impl Default for Policy {
    fn default() -> Self { Self { prefer: Prefer::Auto, allow_insecure: false, pinned: None } }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertStatus {
    /// Validated against the trust roots and hostname.
    Valid,
    /// Failed normal validation (reason given) but matches the user's pin. The UI must keep warning.
    PinnedInvalid(String),
}

#[derive(Debug, Clone)]
pub struct TlsInfo {
    pub backend: Backend,
    pub protocol: String,
    pub cipher: String,
    pub level: Security,
    pub cert: CertStatus,
}

/// The certificate presented is invalid and is not the pinned one.
#[derive(Debug)]
pub struct PinMismatch {
    pub expected: String,
    pub got: String,
}
impl std::fmt::Display for PinMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "certificate does not match pin (expected {}, got {})", self.expected, self.got)
    }
}
impl std::error::Error for PinMismatch {}

fn mismatch(pin: &Fingerprint, got: &Fingerprint) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, PinMismatch { expected: fmt_fingerprint(pin), got: fmt_fingerprint(got) })
}

pub enum TlsStream {
    Rustls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    OpenSsl(Box<tokio_openssl::SslStream<TcpStream>>),
}

impl std::fmt::Debug for TlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("TlsStream") }
}

macro_rules! delegate {
    ($self:ident, $s:ident => $e:expr) => {
        match $self.get_mut() {
            TlsStream::Rustls($s) => $e(Pin::new($s.as_mut())),
            TlsStream::OpenSsl($s) => $e(Pin::new($s.as_mut())),
        }
    };
}
impl AsyncRead for TlsStream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        delegate!(self, s => |p: Pin<&mut _>| AsyncRead::poll_read(p, cx, buf))
    }
}
impl AsyncWrite for TlsStream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[u8]) -> Poll<io::Result<usize>> {
        delegate!(self, s => |p: Pin<&mut _>| AsyncWrite::poll_write(p, cx, b))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate!(self, s => |p: Pin<&mut _>| AsyncWrite::poll_flush(p, cx))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        delegate!(self, s => |p: Pin<&mut _>| AsyncWrite::poll_shutdown(p, cx))
    }
}

fn classify(protocol: &str, forward_secrecy: bool) -> Security {
    match protocol {
        "TLS 1.3" => Security::Secure,
        "TLS 1.2" if forward_secrecy => Security::Secure,
        "TLS 1.2" => Security::Degraded,
        _ => Security::Insecure,
    }
}

pub async fn connect(host: &str, port: u16, policy: Policy) -> io::Result<(TlsStream, TlsInfo)> {
    if policy.prefer != Prefer::OpenSslOnly {
        match connect_rustls(host, port, policy.pinned).await {
            Ok(r) => return Ok(r),
            Err(e) if policy.prefer == Prefer::Auto && is_incompatibility(&e) => { /* fall through to OpenSSL */ }
            Err(e) => return Err(e),
        }
    }
    connect_openssl(host, port, policy.allow_insecure, policy.pinned).await
}

/// True for "server and we can't agree on a protocol/suite"; false for certificate problems etc.
fn is_incompatibility(e: &io::Error) -> bool {
    use rustls::{AlertDescription as A, Error as E};
    match e.get_ref().and_then(|x| x.downcast_ref::<E>()) {
        Some(E::AlertReceived(a)) => matches!(a, A::HandshakeFailure | A::ProtocolVersion | A::InsufficientSecurity),
        Some(E::PeerIncompatible(_)) | Some(E::PeerMisbehaved(_)) => true,
        _ => false,
    }
}

async fn tcp(host: &str, port: u16) -> io::Result<TcpStream> {
    let s = tokio::time::timeout(std::time::Duration::from_secs(15), TcpStream::connect((host, port)))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))??;
    s.set_nodelay(true)?;
    Ok(s)
}

fn root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(webpki_root_certs::TLS_SERVER_ROOT_CERTS.iter().cloned());
    roots
}

// ---------------------------------------------------------------- rustls

use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, SignatureScheme,
};

#[derive(Debug)]
struct PinVerifier {
    inner: Arc<rustls::client::WebPkiServerVerifier>,
    provider: Arc<CryptoProvider>,
    pin: Fingerprint,
    seen: Arc<Mutex<Option<Fingerprint>>>,
    why: Arc<Mutex<Option<String>>>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = sha256(end_entity.as_ref());
        *self.seen.lock().unwrap() = Some(fp);
        match self.inner.verify_server_cert(end_entity, intermediates, server_name, ocsp, now) {
            Ok(v) => Ok(v),
            Err(rustls::Error::InvalidCertificate(reason)) if fp == self.pin => {
                *self.why.lock().unwrap() = Some(format!("{reason:?}"));
                Ok(ServerCertVerified::assertion()) // the pin identifies this exact certificate
            }
            Err(e) => Err(e),
        }
    }
    fn verify_tls12_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.provider.signature_verification_algorithms)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

async fn connect_rustls(host: &str, port: u16, pin: Option<Fingerprint>) -> io::Result<(TlsStream, TlsInfo)> {
    rustls_over(tcp(host, port).await?, host, pin).await
}

async fn rustls_over(s: TcpStream, host: &str, pin: Option<Fingerprint>) -> io::Result<(TlsStream, TlsInfo)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?;
    let seen = Arc::new(Mutex::new(None));
    let why = Arc::new(Mutex::new(None));
    let cfg = match pin {
        None => builder.with_root_certificates(root_store()).with_no_client_auth(),
        Some(pin) => {
            let inner = rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(root_store()), provider.clone())
                .build()
                .map_err(io::Error::other)?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(PinVerifier { inner, provider, pin, seen: seen.clone(), why: why.clone() }))
                .with_no_client_auth()
        }
    };
    let name = ServerName::try_from(host.to_string()).map_err(io::Error::other)?;
    let tls = match tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, s).await {
        Ok(t) => t,
        Err(e) => {
            if let (Some(p), Some(got)) = (pin, *seen.lock().unwrap()) {
                if got != p { return Err(mismatch(&p, &got)); }
            }
            return Err(e);
        }
    };
    let (_, conn) = tls.get_ref();
    let protocol = match conn.protocol_version() {
        Some(rustls::ProtocolVersion::TLSv1_3) => "TLS 1.3",
        Some(rustls::ProtocolVersion::TLSv1_2) => "TLS 1.2",
        _ => "unknown",
    }
    .to_string();
    let cipher = conn.negotiated_cipher_suite().map(|c| format!("{:?}", c.suite())).unwrap_or_default();
    let level = classify(&protocol, true); // rustls only implements forward-secret suites
    let cert = match why.lock().unwrap().take() { Some(w) => CertStatus::PinnedInvalid(w), None => CertStatus::Valid };
    Ok((TlsStream::Rustls(Box::new(tls)), TlsInfo { backend: Backend::Rustls, protocol, cipher, level, cert }))
}

// ---------------------------------------------------------------- OpenSSL

use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode, SslVersion};
use openssl::x509::X509;

fn openssl_builder(min: SslVersion, ciphers: &str) -> io::Result<openssl::ssl::SslConnectorBuilder> {
    let mut b = SslConnector::builder(SslMethod::tls_client()).map_err(io::Error::other)?;
    {
        let store = b.cert_store_mut();
        for der in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
            if let Ok(c) = X509::from_der(der.as_ref()) { let _ = store.add_cert(c); }
        }
    }
    b.set_min_proto_version(Some(min)).map_err(io::Error::other)?;
    b.set_cipher_list(ciphers).map_err(io::Error::other)?;
    Ok(b)
}

/// Best first: forward-secret ECDHE; then OpenSSL defaults (CBC, DHE); weak suites only if permitted.
fn openssl_attempts(allow_insecure: bool) -> Vec<(&'static str, SslVersion)> {
    let mut v = vec![
        ("ECDHE:!aNULL:!eNULL:!MD5:!RC4:@SECLEVEL=1", SslVersion::TLS1_2),
        ("DEFAULT:@SECLEVEL=1", SslVersion::TLS1_2),
    ];
    if allow_insecure { v.push(("ALL:@SECLEVEL=0", SslVersion::TLS1)); }
    v
}

async fn connect_openssl(host: &str, port: u16, allow_insecure: bool, pin: Option<Fingerprint>) -> io::Result<(TlsStream, TlsInfo)> {
    let mut last = io::Error::other("no attempt");
    for (ciphers, min) in openssl_attempts(allow_insecure) {
        match openssl_once(host, port, ciphers, min, pin).await {
            Ok(r) => return Ok(r),
            // A certificate problem will not be fixed by other ciphers; stop and report it.
            Err(e) if e.get_ref().is_some_and(|x| x.is::<PinMismatch>()) || e.to_string().contains("certificate verify failed") => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

async fn openssl_once(host: &str, port: u16, ciphers: &str, min: SslVersion, pin: Option<Fingerprint>) -> io::Result<(TlsStream, TlsInfo)> {
    openssl_over(tcp(host, port).await?, host, ciphers, min, pin).await
}

async fn openssl_over(s: TcpStream, host: &str, ciphers: &str, min: SslVersion, pin: Option<Fingerprint>) -> io::Result<(TlsStream, TlsInfo)> {
    use openssl::pkey::Id;
    let mut b = openssl_builder(min, ciphers)?;
    let seen: Arc<Mutex<Option<Fingerprint>>> = Arc::new(Mutex::new(None));
    let why: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    match pin {
        None => b.set_verify(SslVerifyMode::PEER),
        Some(pin) => {
            let (seen, why) = (seen.clone(), why.clone());
            b.set_verify_callback(SslVerifyMode::PEER, move |ok, ctx| {
                if let Some(leaf) = ctx.chain().and_then(|c| c.get(0)) {
                    if let Ok(der) = leaf.to_der() { *seen.lock().unwrap() = Some(sha256(&der)); }
                }
                if ok { return true; }
                if *seen.lock().unwrap() == Some(pin) {
                    let (e, mut w) = (ctx.error().to_string(), why.lock().unwrap());
                    match w.as_mut() {
                        None => *w = Some(e),
                        Some(prev) if !prev.contains(&e) => { prev.push_str("; "); prev.push_str(&e); }
                        _ => {}
                    }
                    true // the pin identifies this exact certificate
                } else {
                    false
                }
            });
        }
    }
    let ssl = b.build().configure().map_err(io::Error::other)?.into_ssl(host).map_err(io::Error::other)?;
    let mut st = tokio_openssl::SslStream::new(ssl, s).map_err(io::Error::other)?;
    if let Err(e) = Pin::new(&mut st).connect().await {
        if let (Some(p), Some(got)) = (pin, *seen.lock().unwrap()) {
            if got != p { return Err(mismatch(&p, &got)); }
        }
        return Err(io::Error::other(format!("OpenSSL handshake: {e}")));
    }

    let ssl = st.ssl();
    let protocol = match ssl.version2() {
        Some(SslVersion::TLS1_3) => "TLS 1.3",
        Some(SslVersion::TLS1_2) => "TLS 1.2",
        Some(SslVersion::TLS1_1) => "TLS 1.1",
        Some(SslVersion::TLS1) => "TLS 1.0",
        _ => "SSL/other",
    }
    .to_string();
    let c = ssl.current_cipher().ok_or_else(|| io::Error::other("no cipher"))?;
    let mut cipher = c.name().to_string();
    let mut fs = protocol == "TLS 1.3" || cipher.starts_with("ECDHE");
    if cipher.starts_with("DHE") || cipher.starts_with("EDH") {
        // Finite-field DH only counts as forward-secret with a strong group (>= 2048 bits).
        let bits = ssl.peer_tmp_key().ok().filter(|k| k.id() == Id::DH).map(|k| k.bits()).unwrap_or(0);
        cipher = format!("{cipher} (DH {bits}-bit)");
        fs = bits >= 2048;
    }
    let level = classify(&protocol, fs);
    let cert = match why.lock().unwrap().take() { Some(w) => CertStatus::PinnedInvalid(w), None => CertStatus::Valid };
    Ok((TlsStream::OpenSsl(Box::new(st)), TlsInfo { backend: Backend::OpenSsl, protocol, cipher, level, cert }))
}

// ---------------------------------------------------------------- STARTTLS-style upgrades

/// One way of doing the handshake. A failed handshake kills the connection, so each attempt needs a fresh socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    Rustls,
    /// Index into the OpenSSL cipher/version ladder (best first).
    OpenSsl(usize),
}

/// The attempts to make, in order, for a policy: rustls, then OpenSSL from strongest to weakest allowed.
pub fn attempts(policy: Policy) -> Vec<Attempt> {
    let mut v = vec![];
    if policy.prefer != Prefer::OpenSslOnly { v.push(Attempt::Rustls); }
    if policy.prefer != Prefer::RustlsOnly {
        v.extend((0..openssl_attempts(policy.allow_insecure).len()).map(Attempt::OpenSsl));
    }
    v
}

pub async fn open_tcp(host: &str, port: u16) -> io::Result<TcpStream> { tcp(host, port).await }

/// Handshake over a socket the caller already has (implicit TLS, or after a plaintext STARTTLS exchange).
pub async fn upgrade(s: TcpStream, host: &str, attempt: Attempt, policy: Policy) -> io::Result<(TlsStream, TlsInfo)> {
    match attempt {
        Attempt::Rustls => rustls_over(s, host, policy.pinned).await,
        Attempt::OpenSsl(i) => {
            let (ciphers, min) = *openssl_attempts(policy.allow_insecure).get(i).ok_or_else(|| io::Error::other("no such attempt"))?;
            openssl_over(s, host, ciphers, min, policy.pinned).await
        }
    }
}

/// Should the next attempt (different backend, fresh connection) be tried after this failure?
/// Certificate and pin problems are final: another cipher will not fix them.
pub fn worth_retrying(e: &io::Error) -> bool {
    if e.get_ref().is_some_and(|x| x.is::<PinMismatch>()) || e.to_string().contains("certificate verify failed") { return false; }
    if e.get_ref().is_some_and(|x| x.is::<rustls::Error>()) { return is_incompatibility(e); }
    true
}

// ---------------------------------------------------------------- certificate discovery

#[derive(Debug, Clone)]
pub struct CertDetails {
    pub sha256: Fingerprint,
    pub subject: String,
    pub issuer: String,
    pub not_before: String,
    pub not_after: String,
    pub dns_names: Vec<String>,
    /// None if the certificate validates normally; otherwise why not (expired, untrusted, wrong host...).
    pub problem: Option<String>,
}

fn name_to_string(n: &openssl::x509::X509NameRef) -> String {
    n.entries()
        .map(|e| format!("{}={}", e.object().nid().short_name().unwrap_or("?"), e.data().to_string().unwrap_or_default()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Read the certificate a server presents WITHOUT trusting it, so a user can decide whether to pin it.
/// Only identification happens on this connection: no credentials are ever sent over it.
pub async fn fetch_cert_details(host: &str, port: u16) -> io::Result<CertDetails> {
    let mut b = openssl_builder(SslVersion::TLS1, "ALL:@SECLEVEL=0")?;
    b.set_verify(SslVerifyMode::NONE);
    let ssl = b.build().configure().map_err(io::Error::other)?.into_ssl(host).map_err(io::Error::other)?;
    let s = tcp(host, port).await?;
    let mut st = tokio_openssl::SslStream::new(ssl, s).map_err(io::Error::other)?;
    Pin::new(&mut st).connect().await.map_err(|e| io::Error::other(format!("OpenSSL handshake: {e}")))?;
    let ssl = st.ssl();
    let cert = ssl.peer_certificate().ok_or_else(|| io::Error::other("server sent no certificate"))?;
    let vr = ssl.verify_result();
    // Report every problem, not just the first one OpenSSL happens to hit.
    let mut problems = Vec::new();
    let now = openssl::asn1::Asn1Time::days_from_now(0).map_err(io::Error::other)?;
    if *cert.not_after() < *now { problems.push(format!("expired on {}", cert.not_after())); }
    if *cert.not_before() > *now { problems.push(format!("not valid until {}", cert.not_before())); }
    if vr != openssl::x509::X509VerifyResult::OK {
        problems.push(match vr.as_raw() {
            20 => "issuer is not in the trust list (chain cannot be completed)".to_string(),
            18 | 19 => "self-signed".to_string(),
            62 => "does not match the host name".to_string(),
            _ => vr.to_string(),
        });
    }
    Ok(CertDetails {
        sha256: sha256(&cert.to_der().map_err(io::Error::other)?),
        subject: name_to_string(cert.subject_name()),
        issuer: name_to_string(cert.issuer_name()),
        not_before: cert.not_before().to_string(),
        not_after: cert.not_after().to_string(),
        dns_names: cert.subject_alt_names().map(|s| s.iter().filter_map(|n| n.dnsname().map(String::from)).collect()).unwrap_or_default(),
        problem: if problems.is_empty() { None } else { Some(problems.join("; ")) },
    })
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
pub(crate) mod testcert {
    use super::*;
    use openssl::{asn1::Asn1Time, bn::BigNum, hash::MessageDigest, pkey::{PKey, Private}, rsa::Rsa,
                  x509::{extension::SubjectAlternativeName, X509NameBuilder}};

    /// A self-signed certificate for "localhost": untrusted by every root, so it exercises pinning.
    pub fn make() -> (X509, PKey<Private>, Fingerprint) {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut n = X509NameBuilder::new().unwrap();
        n.append_entry_by_text("CN", "localhost").unwrap();
        let n = n.build();
        let mut b = X509::builder().unwrap();
        b.set_version(2).unwrap();
        b.set_serial_number(&BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap()).unwrap();
        b.set_subject_name(&n).unwrap();
        b.set_issuer_name(&n).unwrap();
        b.set_pubkey(&key).unwrap();
        b.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
        b.set_not_after(&Asn1Time::days_from_now(30).unwrap()).unwrap();
        let san = SubjectAlternativeName::new().dns("localhost").build(&b.x509v3_context(None, None)).unwrap();
        b.append_extension(san).unwrap();
        b.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = b.build();
        let fp = sha256(&cert.to_der().unwrap());
        (cert, key, fp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openssl::{
        asn1::Asn1Time,
        bn::BigNum,
        hash::MessageDigest,
        pkey::PKey,
        rsa::Rsa,
        ssl::{SslAcceptor, SslMethod as M},
        x509::{extension::SubjectAlternativeName, X509NameBuilder},
    };

    /// A self-signed cert for "localhost" (untrusted by any root) served on a random local port.
    fn spawn_server() -> (u16, Fingerprint, tokio::task::JoinHandle<()>) {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut n = X509NameBuilder::new().unwrap();
        n.append_entry_by_text("CN", "localhost").unwrap();
        let n = n.build();
        let mut b = X509::builder().unwrap();
        b.set_version(2).unwrap();
        b.set_serial_number(&BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap()).unwrap();
        b.set_subject_name(&n).unwrap();
        b.set_issuer_name(&n).unwrap();
        b.set_pubkey(&key).unwrap();
        b.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
        b.set_not_after(&Asn1Time::days_from_now(30).unwrap()).unwrap();
        let san = SubjectAlternativeName::new().dns("localhost").build(&b.x509v3_context(None, None)).unwrap();
        b.append_extension(san).unwrap();
        b.sign(&key, MessageDigest::sha256()).unwrap();
        let cert = b.build();
        let fp = sha256(&cert.to_der().unwrap());

        let mut a = SslAcceptor::mozilla_intermediate_v5(M::tls_server()).unwrap();
        a.set_private_key(&key).unwrap();
        a.set_certificate(&cert).unwrap();
        let acceptor = Arc::new(a.build());

        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            loop {
                let Ok((s, _)) = l.accept().await else { return };
                let ssl = openssl::ssl::Ssl::new(acceptor.context()).unwrap();
                tokio::spawn(async move {
                    let mut st = tokio_openssl::SslStream::new(ssl, s).unwrap();
                    if Pin::new(&mut st).accept().await.is_ok() {
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                });
            }
        });
        (port, fp, h)
    }

    fn pol(prefer: Prefer, pinned: Option<Fingerprint>) -> Policy { Policy { prefer, allow_insecure: false, pinned } }

    #[test]
    fn fingerprint_roundtrip() {
        let f = sha256(b"x");
        assert_eq!(parse_fingerprint(&fmt_fingerprint(&f)), Some(f));
        assert_eq!(parse_fingerprint(&fmt_fingerprint(&f).to_lowercase().replace(':', "")), Some(f));
        assert_eq!(parse_fingerprint("zz"), None);
    }

    #[tokio::test]
    async fn untrusted_cert_is_rejected_without_pin_on_both_backends() {
        let (port, _fp, _h) = spawn_server();
        for p in [Prefer::RustlsOnly, Prefer::OpenSslOnly] {
            let r = connect("localhost", port, pol(p, None)).await;
            assert!(r.is_err(), "{p:?} must reject an untrusted certificate");
        }
    }

    #[tokio::test]
    async fn correct_pin_accepts_and_flags_cert_on_both_backends() {
        let (port, fp, _h) = spawn_server();
        for (p, be) in [(Prefer::RustlsOnly, Backend::Rustls), (Prefer::OpenSslOnly, Backend::OpenSsl)] {
            let (_, info) = connect("localhost", port, pol(p, Some(fp))).await.unwrap_or_else(|e| panic!("{p:?}: {e}"));
            assert_eq!(info.backend, be);
            assert!(matches!(info.cert, CertStatus::PinnedInvalid(_)), "{p:?}: must be flagged, got {:?}", info.cert);
            assert_eq!(info.level, Security::Secure);
        }
    }

    #[tokio::test]
    async fn wrong_pin_is_a_mismatch_on_both_backends() {
        let (port, fp, _h) = spawn_server();
        let mut wrong = fp;
        wrong[0] ^= 0xFF;
        for p in [Prefer::RustlsOnly, Prefer::OpenSslOnly] {
            let e = connect("localhost", port, pol(p, Some(wrong))).await.err().unwrap_or_else(|| panic!("{p:?}: wrong pin accepted!"));
            let m = e.get_ref().and_then(|x| x.downcast_ref::<PinMismatch>()).unwrap_or_else(|| panic!("{p:?}: expected PinMismatch, got {e}"));
            assert_eq!(m.got, fmt_fingerprint(&fp));
        }
    }

    #[tokio::test]
    async fn discovery_reports_fingerprint_and_problem() {
        let (port, fp, _h) = spawn_server();
        let d = fetch_cert_details("localhost", port).await.unwrap();
        assert_eq!(d.sha256, fp);
        assert!(d.subject.contains("localhost") && d.dns_names == ["localhost"]);
        assert!(d.problem.is_some(), "self-signed must be reported as a problem");
    }
}
