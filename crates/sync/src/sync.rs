//! UID-based IMAP sync. Read-only on the server: EXAMINE + BODY.PEEK, never changes flags or deletes.
use crate::tls::{self, TlsInfo, TlsStream};
use async_imap::{error::Error as ImapError, types::{Fetch, Flag, NameAttribute}, Client, Session};
use mail_core::ingest::Prepared;
use futures::TryStreamExt;
use mail_core::{AccountTrust, Store};
use std::{collections::HashMap, fmt::Debug};
use tokio::io::{AsyncRead, AsyncWrite};

/// Anything we can run IMAP over: the real TLS stream, or a plain socket in tests.
pub trait Link: AsyncRead + AsyncWrite + Unpin + Send + Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Debug> Link for T {}

/// async-imap treats end-of-stream as a normal end of response, so a connection that dies mid-command looks like
/// "no more data" (a short FETCH, an OK NOOP). That silently loses mail. This wrapper makes EOF a real error.
#[derive(Debug)]
pub struct Strict<S>(pub S);

impl<S: AsyncRead + Unpin> AsyncRead for Strict<S> {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        match std::pin::Pin::new(&mut self.0).poll_read(cx, buf) {
            std::task::Poll::Ready(Ok(())) if buf.filled().len() == before && buf.remaining() > 0 => {
                std::task::Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "connection closed by server")))
            }
            r => r,
        }
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Strict<S> {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, b: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.0).poll_write(cx, b)
    }
    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

pub type Sess = Session<Strict<TlsStream>>;
pub type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Max bytes / messages fetched in one round trip (bounds memory).
const BATCH_BYTES: u64 = 16 << 20;
const BATCH_MSGS: usize = 50;

#[derive(Clone, Debug)]
pub struct Account {
    pub id: String, // stable key in the store, e.g. "user@host"
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Empty for an OAuth account (its credential is `oauth`).
    pub password: crate::secrets::Secret,
    /// OAuth2 token source: sign in with XOAUTH2 instead of the password (IMAP and SMTP).
    pub oauth: Option<std::sync::Arc<crate::oauth::OAuthSource>>,
    pub tls: tls::Policy,
    /// Pinned certificate of the outgoing server when it differs from the incoming one.
    pub smtp_pinned: Option<tls::Fingerprint>,
    pub smtp: Option<mail_core::SmtpSettings>,
    /// From identity for outgoing mail (empty address = use the username).
    pub from_addr: String,
    pub from_name: String,
}

impl Account {
    /// Settings from the store, password from the Keychain. Fails clearly if either is missing.
    pub fn load(store: &Store, secrets: &dyn crate::secrets::SecretStore, id: &str) -> Res<Account> {
        let row = store.accounts()?.into_iter().find(|r| r.id == id).ok_or_else(|| format!("no account '{id}' in the store"))?;
        let oauth = if row.auth == "oauth2" {
            let p = crate::oauth::provider(&row.oauth_provider).ok_or_else(|| format!("account '{id}': unknown OAuth provider '{}'", row.oauth_provider))?;
            if row.oauth_client_id.is_empty() { return Err(format!("account '{id}' has no OAuth client id (register an app with the provider and set it with oauth_cli)").into()); }
            let refresh = secrets.get(&crate::secrets::oauth_key(id))?.ok_or_else(|| format!("account '{id}' is not signed in (run oauth_cli login)"))?;
            let client_secret = secrets.get(&crate::secrets::oauth_client_secret_key(id))?;
            Some(crate::oauth::OAuthSource::new(&p, id, &row.oauth_client_id, client_secret, refresh, secrets.persister()))
        } else { None };
        let password = if oauth.is_some() { crate::secrets::Secret::new("") }
            else { secrets.get(id)?.ok_or_else(|| format!("no password stored for '{id}' (add it with account_cli)"))? };
        // What the user pinned applies to every connection of the account (IMAP and SMTP), not only to the sync connection.
        let trust = store.trust(id)?;
        let fp = |v: &Option<Vec<u8>>| v.as_deref().and_then(|b| <[u8; 32]>::try_from(b).ok());
        let tls = tls::Policy { pinned: trust.as_ref().and_then(|t| fp(&t.pin_sha256)), allow_insecure: trust.as_ref().is_some_and(|t| t.allow_insecure), ..Default::default() };
        let smtp_pinned = trust.as_ref().and_then(|t| fp(&t.smtp_pin_sha256));
        Ok(Account { id: row.id, host: row.host, port: row.port, username: row.username, password, oauth, tls, smtp_pinned,
                     smtp: row.smtp, from_addr: row.from_addr, from_name: row.from_name })
    }

    /// The address that appears in From and in MAIL FROM.
    pub fn from_address(&self) -> &str { if self.from_addr.is_empty() { &self.username } else { &self.from_addr } }

    /// SMTP settings ready to use, or None if sending is not configured for this account.
    pub fn smtp_config(&self) -> Option<crate::smtp::SmtpConfig> {
        let s = self.smtp.as_ref()?;
        let security = if s.security == "implicit" { crate::smtp::Security::Implicit } else { crate::smtp::Security::StartTls };
        let mut c = crate::smtp::SmtpConfig::new(&s.host, s.port, security, s.username.as_deref().unwrap_or(&self.username), self.password.clone());
        c.oauth = self.oauth.clone();
        c.tls = self.tls;
        if self.smtp_pinned.is_some() { c.tls.pinned = self.smtp_pinned; }
        Some(c)
    }

    pub fn load_all(store: &Store, secrets: &dyn crate::secrets::SecretStore) -> Res<Vec<Account>> {
        store.accounts()?.iter().map(|r| Account::load(store, secrets, &r.id)).collect()
    }

    /// Every account that loads, plus `(id, reason)` for each one that does not (no password yet, OAuth without a client id, not signed in...).
    /// One broken account must never stop the others from syncing: the engine and tools use this, not `load_all`.
    /// Only a failure to read the account list itself is an error. A reason never contains a secret.
    pub fn load_each(store: &Store, secrets: &dyn crate::secrets::SecretStore) -> Res<(Vec<Account>, Vec<(String, String)>)> {
        let (mut ok, mut bad) = (Vec::new(), Vec::new());
        for r in store.accounts()? {
            match Account::load(store, secrets, &r.id) { Ok(a) => ok.push(a), Err(e) => bad.push((r.id, e.to_string())) }
        }
        Ok((ok, bad))
    }
}

#[derive(Default, Debug, Clone)]
pub struct SyncStats {
    pub folders: u32,
    /// How many folders this pass will visit (0 until the folder list is known). `folders` of them are done.
    pub folders_total: u32,
    pub fetched: u32,
    pub added: u32,
    pub duplicates: u32,
    pub unparsable: u32,
    pub missing: u32,       // announced by the server but not returned (e.g. expunged meanwhile)
    pub reset_folders: u32, // UIDVALIDITY changed
    pub flag_updates: u32,  // flags changed on the server since last time
    pub expunged: u32,      // gone from the server (kept locally)
    pub skipped_unchanged: u32, // folders the server's CONDSTORE number proved unchanged (no fetch at all)
    pub failed_folders: Vec<(String, String)>,
}

/// SASL XOAUTH2: the first response carries the token; if the server then sends its JSON error challenge, answer with nothing.
struct XOAuth2(Vec<u8>);
impl async_imap::Authenticator for XOAuth2 {
    type Response = Vec<u8>;
    fn process(&mut self, _challenge: &[u8]) -> Vec<u8> { std::mem::take(&mut self.0) }
}

/// Sign in with the account's credential: XOAUTH2 for an OAuth account, LOGIN otherwise. A refused access token is
/// dropped and one more is tried (it may have been revoked early); a refused refresh token is a clear "sign in again".
pub(crate) async fn sign_in<S: Link>(client: Client<Strict<S>>, a: &Account) -> Res<Session<Strict<S>>> {
    let Some(o) = &a.oauth else {
        return Ok(client.login(&a.username, a.password.expose()).await.map_err(|(e, _)| e)?);
    };
    let mut client = client;
    // login() skips the server's greeting, authenticate() does not: read it first or it is mistaken for the answer to our command
    match client.read_response().await { Ok(Some(_)) => {} Ok(None) => return Err("connection closed before the server greeting".into()), Err(e) => return Err(e.into()) }
    for attempt in 0..2 {
        let token = o.access_token().await?;
        match client.authenticate("XOAUTH2", XOAuth2(crate::oauth::xoauth2(&a.username, token.expose()))).await {
            Ok(s) => return Ok(s),
            Err((ImapError::No(m), c)) => {
                o.invalidate().await;
                if attempt == 1 { return Err(format!("the server refused the sign-in token: {m}").into()); }
                client = c;
            }
            Err((e, _)) => return Err(e.into()),
        }
    }
    unreachable!("the loop returns on both attempts")
}

/// Plain connect with the account's own policy (no stored memory, no warnings).
pub async fn connect(a: &Account) -> Res<(Sess, TlsInfo)> {
    let (stream, info) = tls::connect(&a.host, a.port, a.tls).await?;
    let session = sign_in(Client::new(Strict(stream)), a).await?;
    Ok((session, info))
}

pub struct Connected {
    pub session: Sess,
    pub info: TlsInfo,
    /// Things the user must be told about. Empty = nothing unusual.
    pub warnings: Vec<String>,
}

fn level_num(l: tls::Security) -> i64 {
    match l { tls::Security::Secure => 0, tls::Security::Degraded => 1, tls::Security::Insecure => 2 }
}

/// Connect using what we remember about this account (pin, best level/backend seen), and report
/// anything worse than before. A drop in security is the signature of a downgrade attack.
pub async fn connect_checked(store: &Store, a: &Account) -> Res<Connected> {
    let known = store.trust(&a.id)?;
    let mut policy = a.tls;
    if let Some(t) = &known {
        if policy.pinned.is_none() {
            policy.pinned = t.pin_sha256.as_deref().and_then(|v| <[u8; 32]>::try_from(v).ok());
        }
        policy.allow_insecure |= t.allow_insecure;
    }
    let (stream, info) = tls::connect(&a.host, a.port, policy).await?;
    let session = sign_in(Client::new(Strict(stream)), a).await?;
    let (warnings, next) = assess(known.as_ref(), &info, policy.pinned, policy.allow_insecure);
    store.set_trust(&a.id, &next)?;
    Ok(Connected { session, info, warnings })
}

/// Compare this connection with what we remember. Returns user-facing warnings and the record to store.
/// A drop in level, or a fall from rustls to the legacy path, is the signature of a downgrade attack.
pub fn assess(known: Option<&AccountTrust>, info: &TlsInfo, pin: Option<[u8; 32]>, allow_insecure: bool) -> (Vec<String>, AccountTrust) {
    let mut warnings = Vec::new();
    if let tls::CertStatus::PinnedInvalid(why) = &info.cert {
        warnings.push(format!("Certificate is not valid ({why}); connection is trusted only because you pinned it."));
    }
    let backend = if info.backend == tls::Backend::Rustls { "rustls" } else { "openssl" };
    let lvl = level_num(info.level);
    let mut next = known.cloned().unwrap_or(AccountTrust {
        pin_sha256: pin.map(|p| p.to_vec()), baseline_level: lvl, backend: backend.into(), allow_insecure, smtp_pin_sha256: None,
    });
    if let Some(k) = known {
        if lvl > k.baseline_level {
            warnings.push(format!("Connection security DROPPED: was level {}, now {:?} ({} {}). This can mean a downgrade attack.",
                k.baseline_level, info.level, info.protocol, info.cipher));
        } else {
            next.baseline_level = lvl; // improvements are remembered, so any later drop is noticed
        }
        if k.backend == "rustls" && backend == "openssl" {
            warnings.push("Server no longer works with modern TLS and fell back to the legacy path. Possible downgrade or server change.".into());
        } else if backend == "rustls" {
            next.backend = "rustls".into();
        }
    }
    (warnings, next)
}

/// Fatal = the connection itself is gone, so stop and reconnect. Anything else (NO/BAD on one folder) is local.
pub fn is_connection_error(e: &(dyn std::error::Error + 'static)) -> bool {
    matches!(e.downcast_ref::<ImapError>(), Some(ImapError::Io(_) | ImapError::ConnectionLost))
}

fn flag_bits<'a>(flags: impl Iterator<Item = Flag<'a>>) -> u8 {
    flags.fold(0, |m, f| m | match f {
        Flag::Seen => mail_core::SEEN,
        Flag::Answered => mail_core::ANSWERED,
        Flag::Flagged => mail_core::FLAGGED,
        Flag::Deleted => mail_core::DELETED,
        Flag::Draft => mail_core::DRAFT,
        Flag::Custom(k) if k.eq_ignore_ascii_case("$MDNSent") => mail_core::MDNSENT,
        Flag::Custom(k) if k.eq_ignore_ascii_case("$Forwarded") => mail_core::FORWARDED,
        Flag::Custom(k) if k.eq_ignore_ascii_case("$Junk") || k.eq_ignore_ascii_case("Junk") => mail_core::JUNK, // some servers keep it without the $
        _ => 0,
    })
}

/// The keywords of a message that are not kept as flag bits (tags, `$NotJunk`, anything else), sorted.
fn keywords<'a>(flags: impl Iterator<Item = Flag<'a>>) -> Vec<String> {
    let mut v: Vec<String> = flags.filter_map(|f| match f {
        // keywords are case-insensitive: one spelling here (a server may say $Label1 where we say $label1)
        Flag::Custom(k) if !["$MDNSent", "$Forwarded", "$Junk", "Junk"].iter().any(|b| k.eq_ignore_ascii_case(b)) && !k.starts_with('\\') => Some(if k.starts_with('$') { k.to_lowercase() } else { k.to_string() }),
        _ => None,
    }).collect();
    v.sort(); v.dedup();
    v
}

/// What changed on the server for messages we already know: (uid, new flags) and UIDs that are gone.
pub fn reconcile(local: &HashMap<u32, u8>, server: &[(u32, u8)]) -> (Vec<(u32, u8)>, Vec<u32>) {
    let on_server: HashMap<u32, u8> = server.iter().copied().collect();
    let mut changed: Vec<(u32, u8)> = server.iter().filter(|(u, f)| local.get(u).is_some_and(|old| old != f)).copied().collect();
    let mut gone: Vec<u32> = local.keys().filter(|u| !on_server.contains_key(u)).copied().collect();
    changed.sort_unstable();
    gone.sort_unstable();
    (changed, gone)
}

/// A folder as LIST gave it.
#[derive(Clone, Debug)]
pub struct Listed { pub name: String, pub delim: Option<String>, pub attrs: Vec<String>, pub unreadable: bool }

impl Listed {
    fn from_name(n: &async_imap::types::Name) -> Listed {
        Listed { name: n.name().to_string(), delim: n.delimiter().map(String::from), attrs: n.attributes().iter().map(list_attr).collect(), unreadable: n.attributes().iter().any(unreadable_attr) }
    }
}

/// What STATUS said about a folder (LIST-STATUS, RFC 5819): enough to see that nothing changed without opening it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FolderStatus { pub messages: u32, pub uid_next: Option<u32>, pub uid_validity: Option<u32>, pub modseq: Option<u64> }

async fn list_folders<S: Link>(s: &mut Session<S>) -> Res<Vec<Listed>> {
    let names: Vec<async_imap::types::Name> = s.list(Some(""), Some("*")).await?.try_collect().await?;
    Ok(names.iter().map(Listed::from_name).collect())
}

/// LIST with the STATUS of every folder in the same answer (RFC 5819): one command instead of one EXAMINE per folder just to find out
/// that nothing changed. Anything unexpected in the answer is an error and the caller falls back to the plain LIST.
pub async fn list_with_status<S: Link>(s: &mut Session<S>, modseq: bool) -> Res<(Vec<Listed>, HashMap<String, FolderStatus>)> {
    use async_imap::imap_proto::{MailboxDatum, Response, StatusAttribute};
    let id = s.run_command(format!("LIST \"\" \"*\" RETURN (STATUS (MESSAGES UIDNEXT UIDVALIDITY{}))", if modseq { " HIGHESTMODSEQ" } else { "" })).await?;
    let (mut names, mut status) = (Vec::new(), HashMap::new());
    loop {
        let Some(r) = s.read_response().await.map_err(ImapError::Io)? else { return Err(Box::new(ImapError::ConnectionLost)) };
        match r.parsed() {
            Response::MailboxData(MailboxDatum::List(l)) => {
                let attrs: Vec<String> = l.name_attributes.iter().map(list_attr).collect();
                names.push(Listed { name: l.name.to_string(), delim: l.delimiter.as_ref().map(|d| d.to_string()), attrs, unreadable: l.name_attributes.iter().any(unreadable_attr) });
            }
            Response::MailboxData(MailboxDatum::Status { mailbox, status: items }) => {
                let mut f = FolderStatus::default();
                for it in items { match it {
                    StatusAttribute::Messages(n) => f.messages = *n,
                    StatusAttribute::UidNext(n) => f.uid_next = Some(*n),
                    StatusAttribute::UidValidity(n) => f.uid_validity = Some(*n),
                    StatusAttribute::HighestModSeq(n) => f.modseq = Some(*n),
                    _ => {}
                } }
                status.insert(mailbox.to_string(), f);
            }
            Response::Done { tag, status: st, .. } if *tag == id => {
                if !matches!(st, async_imap::imap_proto::Status::Ok) { return Err("the server refused LIST-STATUS".into()); }
                return Ok((names, status));
            }
            _ => {}
        }
    }
}

/// What the server said about every folder (delimiter, SPECIAL-USE roles, \Noselect containers): the sidebar is built from it,
/// so empty folders and parents show up too.
fn store_names(store: &Store, account: &str, names: &[Listed]) -> Res<()> {
    let listed: Vec<mail_core::sidebar::ListedFolder> = names.iter()
        .map(|n| mail_core::sidebar::ListedFolder::new(&n.name, n.delim.as_deref(), n.attrs.iter())).collect();
    store.set_listed_folders(account, &listed)?;
    Ok(())
}

/// Read the server's folder list again and keep it (after a folder was created, renamed or deleted).
pub async fn store_listing<S: Link>(store: &Store, s: &mut Session<S>, account: &str) -> Res<()> {
    let names = list_folders(s).await?;
    store_names(store, account, &names)
}

/// A LIST attribute as plain text (`\\Sent` stays `\\Sent`; the crate's known ones print as their names).
fn list_attr(a: &NameAttribute<'_>) -> String {
    match a { NameAttribute::Extension(s) => s.to_string(), other => format!("{other:?}") }
}

/// `\Noselect` and `\NonExistent` folders cannot be opened.
fn unreadable_attr(a: &NameAttribute<'_>) -> bool {
    match a { NameAttribute::NoSelect => true, NameAttribute::Extension(s) => s.eq_ignore_ascii_case("\\NonExistent"), _ => false }
}

/// Sync every selectable folder once. A problem in one folder does not stop the others,
/// but a dead connection does.
pub async fn sync_account<S: Link>(store: &Store, s: &mut Session<S>, a: &Account) -> Res<SyncStats> {
    sync_account_progress(store, s, a, &mut |_, _, _| {}).await
}

/// Called as work advances: the counters so far, the folder being read (decoded name) and how many of its messages are still to fetch.
pub type Progress<'a> = &'a mut dyn FnMut(&SyncStats, &str, usize);

/// `sync_account` that reports progress: before each folder and after each fetched batch.
pub async fn sync_account_progress<S: Link>(store: &Store, s: &mut Session<S>, a: &Account, prog: Progress<'_>) -> Res<SyncStats> {
    sync_account_opts(store, s, a, prog, None).await
}

/// How long a folder that shows the same EXISTS and UIDNEXT as at its last complete check is trusted not to have had a flag change
/// (servers without CONDSTORE have no cheaper proof). Only quiet periodic passes use it; "Sync Now" and the Inbox's IDLE never do.
pub const FLAG_RECHECK: std::time::Duration = std::time::Duration::from_secs(3600);

/// `sync_account_progress`; with `quiet_for`, a folder with unchanged EXISTS/UIDNEXT checked completely less than that long ago is not fetched.
pub async fn sync_account_opts<S: Link>(store: &Store, s: &mut Session<S>, a: &Account, prog: Progress<'_>, quiet_for: Option<std::time::Duration>) -> Res<SyncStats> {
    let mut st = SyncStats::default();
    let caps = s.capabilities().await.ok();
    let has = |c: &str| caps.as_ref().is_some_and(|k| k.has_str(c));
    let condstore = has("CONDSTORE") && has("ENABLE");
    // CONDSTORE has to be switched on for EXAMINE to report HIGHESTMODSEQ; a server that does not offer it just never does
    if condstore { let _ = s.run_command_and_check_ok("ENABLE CONDSTORE").await; }
    // LIST-STATUS: the folder list and every folder's counts in one answer; a folder that shows no change is then never opened
    let (names, pre) = if has("LIST-STATUS") {
        match list_with_status(s, condstore).await {
            Ok(x) => x,
            Err(e) if is_connection_error(&*e) => return Err(e),
            Err(_) => (list_folders(s).await?, HashMap::new()),
        }
    } else { (list_folders(s).await?, HashMap::new()) };
    store_names(store, &a.id, &names)?;
    // folders the user switched off on the Manage Folders page are not read (the inbox always is)
    let prefs = store.folder_prefs(&a.id)?;
    let readable = |n: &Listed| !n.unreadable
        && (n.name.eq_ignore_ascii_case("INBOX") || prefs.get(&n.name).map(|p| p.sync).unwrap_or(true));
    st.folders_total = names.iter().filter(|n| readable(n)).count() as u32;
    for n in &names {
        if !readable(n) { continue; }
        prog(&st, &utf7_imap::decode_utf7_imap(n.name.clone()), 0);
        match sync_folder_pre(store, s, a, &n.name, &mut st, prog, quiet_for, pre.get(&n.name)).await {
            Ok(()) => st.folders += 1,
            Err(e) if is_connection_error(&*e) => return Err(e),
            Err(e) => st.failed_folders.push((n.name.clone(), e.to_string())),
        }
    }
    // how full the mailbox is (read-only, two short commands); a server without QUOTA, or any trouble here, changes nothing
    if let Err(e) = read_quota(store, s, &a.id).await { if is_connection_error(&*e) { return Err(e); } }
    Ok(st)
}

/// Ask the server for the account's storage quota (RFC 2087) and remember it. Servers without QUOTA are skipped.
pub async fn read_quota<S: Link>(store: &Store, s: &mut Session<S>, account: &str) -> Res<()> {
    use async_imap::types::QuotaResourceName;
    if !s.capabilities().await?.has_str("QUOTA") { return Ok(()); }
    let (_, quotas) = s.get_quota_root("INBOX").await?;
    for q in quotas {
        if let Some(r) = q.resources.iter().find(|r| r.name == QuotaResourceName::Storage && r.limit > 0) {
            store.set_quota(account, r.usage, r.limit)?;
            return Ok(());
        }
    }
    Ok(())
}

pub async fn sync_folder<S: Link>(store: &Store, s: &mut Session<S>, a: &Account, raw: &str, st: &mut SyncStats, prog: Progress<'_>) -> Res<()> {
    sync_folder_opts(store, s, a, raw, st, prog, None).await
}

/// What a folder showed when it was opened, kept for after it was read completely.
#[derive(Default)]
struct Seen { modseq: Option<u64>, exists: u32, uid_next: Option<u32>, skipped: bool }

fn now_secs() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

pub async fn sync_folder_opts<S: Link>(store: &Store, s: &mut Session<S>, a: &Account, raw: &str, st: &mut SyncStats, prog: Progress<'_>, quiet_for: Option<std::time::Duration>) -> Res<()> {
    sync_folder_pre(store, s, a, raw, st, prog, quiet_for, None).await
}

/// `pre`: what LIST-STATUS already said about the folder. If that shows no change, the folder is not even opened.
async fn sync_folder_pre<S: Link>(store: &Store, s: &mut Session<S>, a: &Account, raw: &str, st: &mut SyncStats, prog: Progress<'_>, quiet_for: Option<std::time::Duration>, pre: Option<&FolderStatus>) -> Res<()> {
    if let Some(p) = pre {
        if let Some(v) = p.uid_validity {
            if unchanged(store, a, raw, v, p.modseq, p.messages, p.uid_next, quiet_for)? { st.skipped_unchanged += 1; return Ok(()); }
        }
    }
    let mut seen = Seen::default();
    let r = sync_folder_inner(store, s, a, raw, st, prog, &mut seen, quiet_for).await;
    // remembered only after the folder was read completely; the values are the ones from BEFORE the reads, so a change in between is seen next time
    if r.is_ok() && !seen.skipped {
        if let Some(m) = seen.modseq { store.set_folder_modseq(&a.id, raw, m)?; }
        if let Some(n) = seen.uid_next { store.set_folder_seen(&a.id, raw, seen.exists, n, now_secs())?; }
    }
    r
}

/// True when what the server says about a folder proves nothing in it changed since it was read completely.
/// CONDSTORE (RFC 7162): HIGHESTMODSEQ is what we saw after reading it, and no new UID exists: no flag, no deletion, no new mail.
/// Without it: the same EXISTS and UIDNEXT as at the last complete check mean no new mail and no deletion (a deletion lowers EXISTS, a
/// new message raises UIDNEXT); only a flag change could hide, so a quiet periodic pass (`quiet_for`) trusts that for a limited time.
fn unchanged(store: &Store, a: &Account, raw: &str, validity: u32, modseq: Option<u64>, exists: u32, uid_next: Option<u32>, quiet_for: Option<std::time::Duration>) -> Res<bool> {
    let Some((v, last)) = store.folder_state(&a.id, raw)? else { return Ok(false) };
    if v != validity { return Ok(false); }
    if let (Some(now), Some(then)) = (modseq, store.folder_modseq(&a.id, raw)?) {
        if now == then && uid_next == Some(last + 1) { return Ok(true); }
    }
    if let (Some(max), Some((ex, nx, at))) = (quiet_for, store.folder_seen(&a.id, raw)?) {
        let age = now_secs() - at;
        if (0..max.as_secs() as i64).contains(&age) && exists == ex && uid_next == Some(nx) && uid_next == Some(last + 1) && last > 0 { return Ok(true); }
    }
    Ok(false)
}

async fn sync_folder_inner<S: Link>(store: &Store, s: &mut Session<S>, a: &Account, raw: &str, st: &mut SyncStats, prog: Progress<'_>, seen: &mut Seen, quiet_for: Option<std::time::Duration>) -> Res<()> {
    let mb = s.examine(raw).await?; // EXAMINE = read-only
    let validity = mb.uid_validity.unwrap_or(0);
    let display = utf7_imap::decode_utf7_imap(raw.to_string()); // Thai/CJK folder names arrive as modified UTF-7

    let mut reset = false;
    let mut last = match store.folder_state(&a.id, raw)? {
        Some((v, l)) if v == validity => l,
        Some(_) => { store.reset_folder(&a.id, raw)?; st.reset_folders += 1; reset = true; 0 }
        None => 0,
    };

    // CONDSTORE (RFC 7162): when the folder's HIGHESTMODSEQ is what we saw after reading it completely, and no new UID exists, nothing
    // changed in it (no flag, no deletion, no new mail): skip both full-folder fetches. Servers without it report no value.
    (seen.modseq, seen.exists, seen.uid_next) = (mb.highest_modseq, mb.exists, mb.uid_next);
    if !reset && unchanged(store, a, raw, validity, mb.highest_modseq, mb.exists, mb.uid_next, quiet_for)? {
        st.skipped_unchanged += 1;
        seen.skipped = true;
        return Ok(());
    }

    // 1) Messages we already have: pick up flag changes and detect server-side deletions.
    if last > 0 {
        let local = store.remote_flags(&a.id, raw)?;
        // CONDSTORE (RFC 7162): the server names only what changed since the last complete read (CHANGEDSINCE), so a big folder costs a few
        // lines, not one per message. (This is not QRESYNC: deletions are found below by comparing counts, then by a UID SEARCH.)
        let since = if reset { None } else { mb.highest_modseq.and(store.folder_modseq(&a.id, raw)?) };
        let fetched: Vec<(u32, u8, Vec<String>)> = s
            .uid_fetch(format!("1:{last}"), match since { Some(m) => format!("(UID FLAGS) (CHANGEDSINCE {m})"), None => "(UID FLAGS)".to_string() }).await?
            .try_collect::<Vec<_>>().await?
            .into_iter()
            .filter_map(|f| Some((f.uid?, flag_bits(f.flags()), keywords(f.flags()))))
            .collect();
        let (mut changed, gone) = if since.is_some() {
            let changed: Vec<(u32, u8)> = fetched.iter().filter(|(u, b, _)| local.get(u).is_some_and(|old| old != b)).map(|(u, b, _)| (*u, *b)).collect();
            // no new UID and as many messages as we know of: nothing was deleted. Anything else: ask which UIDs are still there.
            let gone: Vec<u32> = if mb.uid_next == Some(last + 1) && mb.exists as usize == local.len() { vec![] } else {
                let there: std::collections::HashSet<u32> = s.uid_search(format!("UID 1:{last}")).await?;
                let mut g: Vec<u32> = local.keys().filter(|u| !there.contains(u)).copied().collect();
                g.sort_unstable();
                g
            };
            (changed, gone)
        } else {
            let server: Vec<(u32, u8)> = fetched.iter().map(|(u, b, _)| (*u, *b)).collect();
            reconcile(&local, &server)
        };
        // a flag the user changed here and the server has not been told yet stays as the user left it
        let waiting = store.pending_uids(&a.id, raw)?;
        if !waiting.is_empty() { changed.retain(|(u, _)| !waiting.contains(u)); }
        let local_kw = store.folder_keywords(&a.id, raw)?;
        let kw_changed: Vec<(u32, Vec<String>)> = fetched.into_iter()
            .filter(|(u, _, k)| local.contains_key(u) && !waiting.contains(u) && local_kw.get(u).map_or(!k.is_empty(), |l| l != k))
            .map(|(u, _, k)| (u, k)).collect();
        if !changed.is_empty() || !gone.is_empty() || !kw_changed.is_empty() {
            store.in_transaction::<_, mail_core::rusqlite::Error>(|| {
                store.update_flags(&a.id, raw, &changed)?;
                store.replace_keywords(&a.id, raw, &kw_changed)?;
                store.remove_remote(&a.id, raw, &gone)
            })?;
            st.flag_updates += (changed.len().max(kw_changed.len())) as u32;
            st.expunged += gone.len() as u32;
        }
    }
    if mb.exists == 0 {
        store.set_folder_state(&a.id, raw, validity, last)?;
        return Ok(());
    }

    // 2) New messages: UIDs + sizes of everything newer than `last`. ("N:*" always returns the last message, so filter.)
    let mut todo: Vec<(u32, u64)> = s
        .uid_fetch(format!("{}:*", last + 1), "(UID RFC822.SIZE)").await?
        .try_collect::<Vec<_>>().await?
        .into_iter()
        .filter_map(|f| Some((f.uid?, f.size.unwrap_or(0) as u64)))
        .filter(|(u, _)| *u > last)
        .collect();
    todo.sort_unstable();

    // The pipeline, three stages on three kinds of threads: this thread fetches batch k+1 over the network while the pool prepares batch k
    // (hash, parse, compress, write files, on other cores) and the writer thread stores batch k-1 (the only one that writes to the database).
    let mut i = 0;
    let mut pending: Option<Pending> = None;
    let mut writing: std::collections::VecDeque<Writing> = Default::default();
    let (budget, budget_kb) = memory_budget();
    while i < todo.len() {
        let (mut j, mut bytes) = (i, 0u64);
        while j < todo.len() && j - i < BATCH_MSGS && (j == i || bytes + todo[j].1 <= BATCH_BYTES) {
            bytes += todo[j].1;
            j += 1;
        }
        let batch = &todo[i..j];
        let set = batch.iter().map(|(u, _)| u.to_string()).collect::<Vec<_>>().join(",");
        // Memory: only so many bytes of fetched mail may be in flight over ALL accounts. If it is short, finish what this account holds first.
        let need = ((bytes / 1024) as u32).clamp(1, budget_kb); // a batch bigger than the whole budget takes all of it, never more
        let permit = match budget.clone().try_acquire_many_owned(need) {
            Ok(p) => p,
            Err(_) => {
                flush(store, a, raw, validity, &display, st, &mut pending, &mut writing, prog).await?;
                budget.clone().acquire_many_owned(need).await.map_err(|e| e.to_string())?
            }
        };
        // BODY.PEEK[] = whole message without setting \Seen.
        let fetched: Result<Vec<Fetch>, ImapError> = async { Ok(s.uid_fetch(set, "(UID FLAGS BODY.PEEK[])").await?.try_collect::<Vec<_>>().await?) }.await;
        let got = match fetched {
            Ok(g) => g,
            Err(e) => {
                // a dead connection: what is already prepared is still good, so it is written before the error is reported
                let _ = flush(store, a, raw, validity, &display, st, &mut pending, &mut writing, prog).await;
                return Err(e.into());
            }
        };
        let got_uids: std::collections::HashSet<u32> = got.iter().filter(|f| f.body().is_some()).filter_map(|f| f.uid).collect();
        // The transport turns a dead connection into an error (see `Strict`), so a short result that arrives
        // here means the server really no longer has those messages (expunged since we listed them).
        st.missing += batch.iter().filter(|(u, _)| !got_uids.contains(u)).count() as u32;
        let batch_last = batch.last().unwrap().0;

        let next = start_batch(store, got, batch_last, todo.len() - j, permit).await?;
        if let Some(prev) = pending.replace(next) { writing.push_back(submit_write(store, a, raw, validity, &display, prev).await?); }
        while writing.len() > 1 { finish_write(writing.pop_front().expect("len > 1"), st, &display, prog).await?; }
        last = batch_last;
        i = j;
    }
    flush(store, a, raw, validity, &display, st, &mut pending, &mut writing, prog).await?;
    let _ = last;
    Ok(())
}

/// Most bytes of fetched mail in flight (fetched, being prepared, waiting to be written) over every account, in KiB.
const BUDGET_KB: u32 = 128 * 1024;
/// The budget in force on this thread and its size in KiB.
fn memory_budget() -> (std::sync::Arc<tokio::sync::Semaphore>, u32) {
    static B: std::sync::OnceLock<std::sync::Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    if let Some(local) = BUDGET_OVERRIDE.with(|o| o.borrow().clone()) { return local; }
    (B.get_or_init(|| std::sync::Arc::new(tokio::sync::Semaphore::new(BUDGET_KB as usize))).clone(), BUDGET_KB)
}
thread_local! {
    /// Tests give the thread they run on a small budget of its own.
    static BUDGET_OVERRIDE: std::cell::RefCell<Option<(std::sync::Arc<tokio::sync::Semaphore>, u32)>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
pub fn set_budget_for_this_thread(b: Option<(std::sync::Arc<tokio::sync::Semaphore>, u32)>) { BUDGET_OVERRIDE.with(|o| *o.borrow_mut() = b); }

/// A fetched batch being prepared on the pool.
struct Pending {
    got: std::sync::Arc<Vec<Fetch>>,
    /// Which entries of `got` have a uid and a body, in order; the pool's answers are numbered by position in this list.
    with_body: Vec<usize>,
    rx: tokio::sync::mpsc::UnboundedReceiver<(usize, Result<Prepared, String>)>,
    batch_last: u32,
    /// Messages of this folder still to fetch after this batch (for the progress report).
    remaining: usize,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// What the writer reports for a batch.
struct Outcome { fetched: u32, added: u32, duplicates: u32, unparsable: u32 }

/// A prepared batch handed to the writer; its memory permit comes back when the write has finished.
struct Writing {
    done: tokio::sync::oneshot::Receiver<Result<Outcome, String>>,
    remaining: usize,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// Hand a fetched batch to the pool. Two short steps: the pool hashes every message (in parallel), the store says which hashes it already
/// has, then the pool prepares only the others. A message the store already holds (the same mail in another folder or account, or imported
/// earlier) is not parsed and compressed again; the writer finds the stored one by its hash. Returns once the second step is queued.
async fn start_batch(store: &Store, got: Vec<Fetch>, batch_last: u32, remaining: usize, permit: tokio::sync::OwnedSemaphorePermit) -> Res<Pending> {
    let files = store.files();
    let got = std::sync::Arc::new(got);
    let with_body: Vec<usize> = got.iter().enumerate().filter(|(_, f)| f.uid.is_some() && f.body().is_some()).map(|(k, _)| k).collect();
    let (g1, w1) = (got.clone(), std::sync::Arc::new(with_body.clone()));
    let mut hashing = crate::ingest_pool::with_pool(|p| p.map(with_body.len(), std::sync::Arc::new(move |k| blake3::hash(g1[w1[k]].body().expect("checked above")))));
    let mut hashes = vec![None; with_body.len()];
    for _ in 0..with_body.len() {
        let (k, h) = hashing.recv().await.ok_or("the ingest pool stopped")?;
        hashes[k] = Some(h);
    }
    let hashes: Vec<blake3::Hash> = hashes.into_iter().map(|h| h.expect("every answer arrived")).collect();
    let known = std::sync::Arc::new(store.known_hashes(&hashes).unwrap_or_default());
    let hashes = std::sync::Arc::new(hashes);
    let (g2, w2) = (got.clone(), std::sync::Arc::new(with_body.clone()));
    let rx = crate::ingest_pool::with_pool(|p| p.map(with_body.len(), std::sync::Arc::new(move |k| {
        let body = g2[w2[k]].body().expect("checked above");
        if known.contains(&hashes[k]) { Ok(Prepared::known(hashes[k], body.len())) } else { files.prepare_with_hash(body, hashes[k]) }
    })));
    Ok(Pending { got, with_body, rx, batch_last, remaining, _permit: permit })
}

/// Wait for the pool's answers for a batch, then queue them for the writer (in server order, in one transaction). The fetched bytes are
/// freed here; only the prepared messages travel on. Folder progress is saved by the writer in the same transaction.
async fn submit_write(store: &Store, a: &Account, raw: &str, validity: u32, display: &str, mut p: Pending) -> Res<Writing> {
    let n = p.with_body.len();
    let mut done: Vec<Option<Result<Prepared, String>>> = (0..n).map(|_| None).collect();
    for _ in 0..n {
        let (k, r) = p.rx.recv().await.ok_or("the ingest pool stopped")?;
        done[k] = Some(r);
    }
    let items: Vec<(u32, u8, Vec<String>, Result<Prepared, String>)> = p.with_body.iter().enumerate()
        .map(|(k, &gi)| { let f = &p.got[gi]; (f.uid.expect("checked above"), flag_bits(f.flags()), keywords(f.flags()), done[k].take().expect("every answer arrived")) })
        .collect();
    let (account, folder, display, batch_last) = (a.id.clone(), raw.to_string(), display.to_string(), p.batch_last);
    let job = move |st: &Store| -> Result<Outcome, String> {
        let mut out = Outcome { fetched: 0, added: 0, duplicates: 0, unparsable: 0 };
        st.in_transaction::<_, mail_core::rusqlite::Error>(|| {
            for (uid, flags, kws, prep) in items {
                out.fetched += 1;
                match prep.and_then(|pr| st.commit_prepared(pr, &display)) {
                    Ok((id, added)) => {
                        st.record_remote(&account, &folder, uid, id, flags)?;
                        if !kws.is_empty() { st.replace_keywords(&account, &folder, &[(uid, kws)])?; }
                        if added { out.added += 1 } else { out.duplicates += 1 }
                    }
                    Err(_) => out.unparsable += 1,
                }
            }
            st.set_folder_state(&account, &folder, validity, batch_last) // resumable: saved per batch
        }).map_err(|e| e.to_string())?;
        Ok(out)
    };
    // no workers = everything on this thread, exactly as one thread would do it; otherwise the writer thread stores it
    let done = if crate::ingest_pool::with_pool(|pool| pool.threads()) == 0 {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(job(store));
        rx
    } else {
        crate::writer::writer_for(store).submit(job)
    };
    Ok(Writing { done, remaining: p.remaining, _permit: p._permit })
}

/// Wait for the writer to finish a batch and count it.
async fn finish_write(w: Writing, st: &mut SyncStats, display: &str, prog: Progress<'_>) -> Res<()> {
    let out = w.done.await.map_err(|_| "the writer thread stopped")??;
    st.fetched += out.fetched;
    st.added += out.added;
    st.duplicates += out.duplicates;
    st.unparsable += out.unparsable;
    prog(st, display, w.remaining);
    Ok(())
}

/// Bring everything this folder has in flight to the database, in order.
#[allow(clippy::too_many_arguments)]
async fn flush(store: &Store, a: &Account, raw: &str, validity: u32, display: &str, st: &mut SyncStats, pending: &mut Option<Pending>, writing: &mut std::collections::VecDeque<Writing>, prog: Progress<'_>) -> Res<()> {
    if let Some(p) = pending.take() { writing.push_back(submit_write(store, a, raw, validity, display, p).await?); }
    while let Some(w) = writing.pop_front() { finish_write(w, st, display, prog).await?; }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Wake { NewData, Timeout, Shutdown, /// The user asked to sync now.
    Nudge, /// The user switched this account offline.
    Offline }

/// Park on INBOX with IDLE: zero CPU until the server pushes something, `max` elapses, or shutdown is signalled.
/// (Servers drop idle sessions after ~30 min, so callers should keep `max` under ~25 min.)
pub async fn idle_inbox<S: Link>(
    mut s: Session<S>, max: std::time::Duration, shutdown: &mut tokio::sync::watch::Receiver<bool>, ctl: &crate::engine::Control,
) -> Res<(Session<S>, Wake)> {
    use async_imap::extensions::idle::IdleResponse;
    s.examine("INBOX").await?;
    let mut idle = s.idle();
    idle.init().await?;
    let mut off = ctl.offline.subscribe();
    let r = {
        let (fut, stop) = idle.wait_with_timeout(max);
        tokio::pin!(fut);
        tokio::select! {
            r = &mut fut => Some(Ok(r?)),
            _ = shutdown.changed() => { drop(stop); let _ = (&mut fut).await; None }
            _ = ctl.nudge.notified() => { drop(stop); let _ = (&mut fut).await; Some(Err(Wake::Nudge)) }
            _ = off.changed() => { drop(stop); let _ = (&mut fut).await; Some(Err(if *off.borrow() { Wake::Offline } else { Wake::Timeout })) }
        }
    }; // the wait future borrows `idle`; it must be gone before `done()`
    let s = idle.done().await?;
    Ok((s, match r {
        Some(Ok(IdleResponse::NewData(_))) => Wake::NewData,
        Some(Ok(_)) => Wake::Timeout,
        Some(Err(w)) => w,
        None => Wake::Shutdown,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::{Backend, CertStatus, Security};

    fn info(b: Backend, l: Security, cert: CertStatus) -> TlsInfo {
        TlsInfo { backend: b, protocol: "TLS 1.2".into(), cipher: "X".into(), level: l, cert }
    }
    fn known(level: i64, backend: &str) -> AccountTrust {
        AccountTrust { pin_sha256: None, baseline_level: level, backend: backend.into(), allow_insecure: false, smtp_pin_sha256: None }
    }

    #[test]
    fn first_connection_is_quiet_and_sets_baseline() {
        let (w, n) = assess(None, &info(Backend::OpenSsl, Security::Secure, CertStatus::Valid), None, false);
        assert!(w.is_empty());
        assert_eq!((n.baseline_level, n.backend.as_str()), (0, "openssl"));
    }

    #[test]
    fn legacy_server_staying_legacy_is_quiet() {
        let (w, _) = assess(Some(&known(0, "openssl")), &info(Backend::OpenSsl, Security::Secure, CertStatus::Valid), None, false);
        assert!(w.is_empty());
    }

    #[test]
    fn security_drop_warns_and_keeps_baseline() {
        let (w, n) = assess(Some(&known(0, "openssl")), &info(Backend::OpenSsl, Security::Degraded, CertStatus::Valid), None, false);
        assert!(w.iter().any(|m| m.contains("DROPPED")));
        assert_eq!(n.baseline_level, 0, "a drop must not lower the baseline");
    }

    #[test]
    fn forced_fallback_from_rustls_warns() {
        let (w, _) = assess(Some(&known(0, "rustls")), &info(Backend::OpenSsl, Security::Secure, CertStatus::Valid), None, false);
        assert!(w.iter().any(|m| m.contains("fell back")));
    }

    #[test]
    fn improvement_is_remembered() {
        let (w, n) = assess(Some(&known(1, "openssl")), &info(Backend::Rustls, Security::Secure, CertStatus::Valid), None, false);
        assert!(w.is_empty());
        assert_eq!((n.baseline_level, n.backend.as_str()), (0, "rustls"));
    }

    #[test]
    fn a_pinned_account_carries_its_pins_to_imap_and_smtp_and_smtp_may_have_its_own() {
        use crate::secrets::{MemorySecrets, Secret, SecretStore};
        let dir = std::env::temp_dir().join(format!("mailsync-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::open(dir.to_str().unwrap()).unwrap();
        st.add_account(&mail_core::AccountRow { id: "a".into(), host: "mail.x.com".into(), port: 993, username: "u".into(), ..Default::default() }).unwrap();
        st.set_smtp("a", &mail_core::SmtpSettings { host: "mail.x.com".into(), port: 465, security: "implicit".into(), username: None }, "u@x.com", "U").unwrap();
        let secrets = MemorySecrets::default();
        secrets.set("a", &Secret::new("pw")).unwrap();
        let unpinned = Account::load(&st, &secrets, "a").unwrap();
        assert_eq!((unpinned.tls.pinned, unpinned.smtp_config().unwrap().tls.pinned), (None, None));

        let (imap_pin, smtp_pin) = ([1u8; 32], [2u8; 32]);
        let mut t = AccountTrust { pin_sha256: Some(imap_pin.to_vec()), baseline_level: 0, backend: "rustls".into(), allow_insecure: false, smtp_pin_sha256: None };
        st.set_trust("a", &t).unwrap();
        let a = Account::load(&st, &secrets, "a").unwrap();
        assert_eq!(a.tls.pinned, Some(imap_pin), "IMAP uses the pin from the first connection on");
        assert_eq!(a.smtp_config().unwrap().tls.pinned, Some(imap_pin), "SMTP shares it when no own pin is set (same server)");

        t.smtp_pin_sha256 = Some(smtp_pin.to_vec());
        st.set_trust("a", &t).unwrap();
        let a = Account::load(&st, &secrets, "a").unwrap();
        assert_eq!((a.tls.pinned, a.smtp_config().unwrap().tls.pinned), (Some(imap_pin), Some(smtp_pin)), "a server with different certificates for IMAP and SMTP");
    }

    // ---- OAuth2 sign-in (XOAUTH2) against the mock IMAP server and a local token endpoint

    use crate::oauth::{testkit::token_server_seq, OAuthSource, MICROSOFT};
    use crate::secrets::Secret as Sec;
    const TOK_OLD: &str = r#"{"access_token":"ACC-OLD","expires_in":3600}"#;
    const TOK_NEW: &str = r#"{"access_token":"ACC-NEW","expires_in":3600}"#;

    async fn oauth_attempt(replies: Vec<&'static str>, accepts: &str) -> (Result<(), String>, Vec<String>, usize, Option<String>) {
        use std::sync::{Arc, Mutex};
        let (url, seen) = token_server_seq(replies, false).await;
        let m = crate::mock::Mock::start(vec![]).await;
        m.with(|s| s.expect_token = Some(accepts.into()));
        let saved: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let s2 = saved.clone();
        let src = OAuthSource::new(&MICROSOFT, "o", "cid", None, Sec::new("REFRESH"), Arc::new(move |_, v| *s2.lock().unwrap() = Some(v.expose().into()))).at(&url);
        let a = Account { id: "o".into(), host: "127.0.0.1".into(), port: 0, username: "me@outlook.com".into(), password: Sec::new(""), oauth: Some(src),
                          tls: Default::default(), smtp_pinned: None, smtp: None, from_addr: String::new(), from_name: String::new() };
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", m.port)).await.unwrap();
        let r = sign_in(Client::new(Strict(tcp)), &a).await.map(|_| ()).map_err(|e| e.to_string());
        let offered = m.with(|s| s.tokens_offered.clone());
        let requests = seen.lock().unwrap().len();
        let rotated = saved.lock().unwrap().clone();
        (r, offered, requests, rotated)
    }

    #[tokio::test]
    async fn an_oauth_account_signs_in_with_the_token_from_its_source() {
        let (r, offered, requests, _) = oauth_attempt(vec![TOK_OLD], "ACC-OLD").await;
        assert_eq!((r, offered, requests), (Ok(()), vec!["ACC-OLD".to_string()], 1));
    }

    #[tokio::test]
    async fn a_token_the_server_refuses_is_replaced_once_and_the_second_one_is_used() {
        let (r, offered, requests, _) = oauth_attempt(vec![TOK_OLD, TOK_NEW], "ACC-NEW").await;
        assert_eq!(r, Ok(()));
        assert_eq!((offered, requests), (vec!["ACC-OLD".to_string(), "ACC-NEW".to_string()], 2), "refused once, refreshed, accepted");
    }

    #[tokio::test]
    async fn a_server_that_keeps_refusing_is_tried_twice_and_then_reported_without_looping() {
        let (r, offered, requests, _) = oauth_attempt(vec![TOK_OLD, TOK_NEW], "something-else").await;
        let e = r.unwrap_err();
        assert!(e.contains("refused the sign-in token"), "{e}");
        assert_eq!((offered.len(), requests), (2, 2));
        assert!(!e.contains("ACC-") && !e.contains("REFRESH"), "no token in the message: {e}");
    }

    #[tokio::test]
    async fn a_revoked_refresh_token_says_sign_in_again_and_nothing_reaches_the_mail_server() {
        let (r, offered, _, _) = oauth_attempt(vec![r#"{"error":"invalid_grant","error_description":"expired"}"#], "x").await;
        assert!(r.unwrap_err().contains("sign in again"));
        assert!(offered.is_empty(), "no AUTHENTICATE without a token");
    }

    #[tokio::test]
    async fn a_rotated_refresh_token_is_saved_when_signing_in() {
        let (r, _, _, saved) = oauth_attempt(vec![r#"{"access_token":"ACC-OLD","refresh_token":"REFRESH-2","expires_in":3600}"#], "ACC-OLD").await;
        assert_eq!((r, saved.as_deref()), (Ok(()), Some("REFRESH-2")));
    }

    #[test]
    fn an_oauth_account_loads_from_the_store_and_keychain_without_a_password() {
        use crate::secrets::{oauth_key, MemorySecrets, SecretStore};
        let dir = std::env::temp_dir().join(format!("mailsync-oa-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::open(dir.to_str().unwrap()).unwrap();
        st.add_account(&mail_core::AccountRow { id: "o".into(), host: "outlook.office365.com".into(), port: 993, username: "me@outlook.com".into(),
            auth: "oauth2".into(), oauth_provider: "microsoft".into(), oauth_client_id: "cid".into(), ..Default::default() }).unwrap();
        let secrets = MemorySecrets::default();
        let e = Account::load(&st, &secrets, "o").err().expect("not signed in yet").to_string();
        assert!(e.contains("not signed in"), "{e}");
        secrets.set(&oauth_key("o"), &Sec::new("RT")).unwrap();
        let a = Account::load(&st, &secrets, "o").unwrap();
        assert!(a.oauth.is_some() && a.password.expose().is_empty());
        st.add_account(&mail_core::AccountRow { id: "o".into(), host: "outlook.office365.com".into(), port: 993, username: "me@outlook.com".into(),
            auth: "oauth2".into(), oauth_provider: "microsoft".into(), oauth_client_id: String::new(), ..Default::default() }).unwrap();
        assert!(Account::load(&st, &secrets, "o").err().unwrap().to_string().contains("client id"));
    }

    #[test]
    fn pinned_invalid_cert_always_warns() {
        let c = CertStatus::PinnedInvalid("expired".into());
        for _ in 0..2 {
            let (w, _) = assess(Some(&known(0, "openssl")), &info(Backend::OpenSsl, Security::Secure, c.clone()), None, false);
            assert!(w.iter().any(|m| m.contains("not valid")));
        }
    }

    #[test]
    fn account_loads_settings_from_store_and_password_from_secrets() {
        use crate::secrets::{MemorySecrets, Secret, SecretStore};
        let dir = std::env::temp_dir().join(format!("mailsync-acct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(dir.to_str().unwrap()).unwrap();
        let sec = MemorySecrets::default();

        let e = Account::load(&store, &sec, "me@x").err().unwrap().to_string();
        assert!(e.contains("no account"), "{e}");

        store.add_account(&mail_core::AccountRow { id: "me@x".into(), host: "imap.x".into(), port: 993, username: "me".into(), ..Default::default() }).unwrap();
        let e = Account::load(&store, &sec, "me@x").err().unwrap().to_string();
        assert!(e.contains("no password"), "{e}");

        sec.set("me@x", &Secret::new("pw")).unwrap();
        let a = Account::load(&store, &sec, "me@x").unwrap();
        assert_eq!((a.host.as_str(), a.port, a.username.as_str(), a.password.expose()), ("imap.x", 993, "me", "pw"));
        assert!(!format!("{a:?}").contains("pw\""), "Debug must not show the password: {a:?}");
        assert_eq!(Account::load_all(&store, &sec).unwrap().len(), 1);
    }

    #[test]
    fn one_unloadable_account_does_not_hide_the_others() {
        use crate::secrets::{MemorySecrets, Secret, SecretStore};
        let dir = std::env::temp_dir().join(format!("mailsync-each-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(dir.to_str().unwrap()).unwrap();
        let sec = MemorySecrets::default();
        let row = |id: &str| mail_core::AccountRow { id: id.into(), host: "h".into(), port: 993, username: "u".into(), ..Default::default() };
        store.add_account(&row("good@h")).unwrap();
        store.add_account(&row("nopw@h")).unwrap();
        store.add_account(&mail_core::AccountRow { auth: "oauth2".into(), oauth_provider: "microsoft".into(), ..row("noclient@h") }).unwrap();
        sec.set("good@h", &Secret::new("topsecret")).unwrap();

        assert!(Account::load_all(&store, &sec).is_err(), "load_all stays all-or-nothing");
        let (ok, bad) = Account::load_each(&store, &sec).unwrap();
        assert_eq!(ok.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), ["good@h"]);
        assert_eq!(bad.len(), 2);
        assert!(bad.iter().any(|(id, why)| id == "nopw@h" && why.contains("no password")), "{bad:?}");
        assert!(bad.iter().any(|(id, why)| id == "noclient@h" && why.contains("client id")), "{bad:?}");
        assert!(!format!("{bad:?}").contains("topsecret"));
    }

    #[test]
    fn removing_an_account_forgets_settings_and_locations_but_keeps_mail() {
        let dir = std::env::temp_dir().join(format!("mailsync-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(dir.to_str().unwrap()).unwrap();
        store.add_account(&mail_core::AccountRow { id: "a".into(), host: "h".into(), port: 993, username: "u".into(), ..Default::default() }).unwrap();
        let (id, _) = store.ingest(b"From: a@x.com\r\nSubject: keep me\r\n\r\nbody\r\n", "t").unwrap();
        store.record_remote("a", "INBOX", 1, id, 0).unwrap();
        store.set_folder_state("a", "INBOX", 1, 1).unwrap();
        store.remove_account("a").unwrap();
        assert!(store.accounts().unwrap().is_empty());
        assert_eq!(store.flags_of("a", "INBOX", 1).unwrap(), None);
        assert_eq!(store.folder_state("a", "INBOX").unwrap(), None);
        assert_eq!(store.count().unwrap(), 1, "removing an account must never delete downloaded mail");
    }
}
