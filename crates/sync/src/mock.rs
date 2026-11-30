//! A tiny in-process IMAP server, just enough to exercise the sync engine deterministically:
//! LOGIN, LIST, EXAMINE/SELECT, UID FETCH (UID FLAGS RFC822.SIZE BODY[]), IDLE, LOGOUT, plus fault injection.
use std::sync::{Arc, Mutex};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Notify,
};

#[derive(Clone)]
pub struct Msg { pub uid: u32, pub flags: String, pub raw: Vec<u8>, pub modseq: u64 }

#[derive(Clone)]
pub struct Folder { pub name: String, pub validity: u32, pub next_uid: u32, pub msgs: Vec<Msg>, pub noselect: bool, pub examine_fails: bool,
    /// Extra LIST attributes the server sends for this folder, e.g. `\Sent` or `\NonExistent`.
    pub attrs: String,
    /// HIGHESTMODSEQ (reported only when the server has `condstore` on). Bumped by `add`, by STORE and EXPUNGE; a test that edits `msgs` directly calls `touch()`.
    pub modseq: u64 }

#[derive(Default)]
pub struct Server {
    pub folders: Vec<Folder>,
    /// Close the socket abruptly once this many body fetches have been served (fault injection).
    pub drop_after_body_fetches: Option<usize>,
    pub body_fetches: usize,
    pub body_fetch_log: Vec<String>, // UID sets requested with BODY, to prove nothing is refetched
    /// AUTHENTICATE XOAUTH2 succeeds only with this bearer token; every token offered is recorded.
    pub expect_token: Option<String>,
    pub tokens_offered: Vec<String>,
    /// Hierarchy delimiter LIST reports (empty = `/`).
    pub delimiter: String,
    /// Called (with the 1-based number of the body fetch) when a body fetch arrives, before it is answered.
    pub on_body_fetch: Option<std::sync::Arc<dyn Fn(usize) + Send + Sync>>,
    /// Every command that would change the server (STORE, EXPUNGE, CREATE, RENAME, DELETE), as received. A read-only sync must leave it empty.
    pub write_log: Vec<String>,
    /// Storage quota (used, limit) in KiB the server reports; None = the server has no QUOTA.
    pub quota: Option<(u64, u64)>,
    /// The server offers CONDSTORE + ENABLE; EXAMINE reports HIGHESTMODSEQ once a client has sent ENABLE CONDSTORE.
    pub condstore: bool,
    /// Every UID FETCH received, as sent (to prove what a pass did and did not ask for).
    pub fetch_log: Vec<String>,
    /// LOGIN is refused with AUTHENTICATIONFAILED; every attempt is counted in `logins`.
    pub refuse_login: bool,
    pub logins: usize,
    /// The server offers UIDPLUS (UID EXPUNGE).
    pub uidplus: bool,
    /// The server offers MOVE (RFC 6851): UID MOVE.
    pub mv: bool,
    /// The server offers LIST-STATUS (RFC 5819).
    pub liststatus: bool,
    /// The server offers CREATE-SPECIAL-USE: CREATE name (USE (\\Junk)) gives the folder that attribute in LIST.
    pub create_special_use: bool,
    /// The keywords this server will keep, as it lists them in PERMANENTFLAGS (no wildcard); anything else is accepted and silently forgotten, like Yahoo or Exchange. None = it keeps any.
    pub permanent: Option<Vec<String>>,
    /// Every folder opened with EXAMINE or SELECT, in order.
    pub opened: Vec<String>,
}

pub struct Mock { pub state: Arc<Mutex<Server>>, pub notify: Arc<Notify>, pub port: u16 }

pub fn email(n: u32) -> Vec<u8> {
    format!("From: a@x.com\r\nSubject: m{n}\r\nMessage-ID: <{n}@x>\r\n\r\nbody {n}\r\n").into_bytes()
}

impl Folder {
    pub fn new(name: &str, validity: u32) -> Self {
        Folder { name: name.into(), validity, next_uid: 1, msgs: vec![], noselect: false, examine_fails: false, attrs: String::new(), modseq: 1 }
    }
    pub fn add(&mut self, raw: Vec<u8>, flags: &str) -> u32 {
        let uid = self.next_uid;
        self.next_uid += 1;
        self.modseq += 1;
        self.msgs.push(Msg { uid, flags: flags.into(), raw, modseq: self.modseq });
        uid
    }
    /// Something changed that the test edited directly: every message counts as changed (a real server names the ones that did).
    pub fn touch(&mut self) { self.modseq += 1; let m = self.modseq; for x in &mut self.msgs { x.modseq = m; } }
}

impl Mock {
    pub async fn start(folders: Vec<Folder>) -> Mock {
        let state = Arc::new(Mutex::new(Server { folders, ..Default::default() }));
        let notify = Arc::new(Notify::new());
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (st, nt) = (state.clone(), notify.clone());
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let (st, nt) = (st.clone(), nt.clone());
                tokio::spawn(async move { let _ = serve(s, st, nt).await; });
            }
        });
        Mock { state, notify, port }
    }

    pub async fn connect(&self) -> async_imap::Session<crate::sync::Strict<TcpStream>> {
        let s = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        async_imap::Client::new(crate::sync::Strict(s)).login("u", "p").await.map_err(|(e, _)| e).unwrap()
    }

    /// Like `connect`, but returns the refusal instead of panicking.
    pub async fn try_connect(&self) -> crate::sync::Res<async_imap::Session<crate::sync::Strict<TcpStream>>> {
        let s = TcpStream::connect(("127.0.0.1", self.port)).await.unwrap();
        Ok(async_imap::Client::new(crate::sync::Strict(s)).login("u", "p").await.map_err(|(e, _)| e)?)
    }

    pub fn with<R>(&self, f: impl FnOnce(&mut Server) -> R) -> R { f(&mut self.state.lock().unwrap()) }
    pub fn folder<R>(&self, name: &str, f: impl FnOnce(&mut Folder) -> R) -> R {
        self.with(|s| f(s.folders.iter_mut().find(|x| x.name == name).unwrap()))
    }
    /// A new message arrives; wakes any IDLE.
    pub fn deliver(&self, folder: &str, raw: Vec<u8>) -> u32 {
        let uid = self.folder(folder, |f| f.add(raw, ""));
        self.notify.notify_waiters();
        uid
    }
}

/// "1:5", "7:*", "1,2,3" -> predicate over uids (with the IMAP quirk that `N:*` always includes the last message).
fn select_uids(set: &str, msgs: &[Msg]) -> Vec<usize> {
    let max = msgs.iter().map(|m| m.uid).max().unwrap_or(0);
    let mut out = std::collections::BTreeSet::new();
    for part in set.split(',') {
        let (lo, hi, star) = match part.split_once(':') {
            Some((a, "*")) => (a.parse().unwrap(), max, true),
            Some((a, b)) => (a.parse().unwrap(), b.parse().unwrap(), false),
            None => { let n: u32 = part.parse().unwrap(); (n, n, false) }
        };
        let mut any = false;
        for (i, m) in msgs.iter().enumerate() {
            if m.uid >= lo && m.uid <= hi { out.insert(i); any = true; }
        }
        if star && !any && !msgs.is_empty() { out.insert(msgs.len() - 1); }
    }
    out.into_iter().collect()
}

fn unb64(s: &str) -> Vec<u8> {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.bytes().filter(|c| *c != b'=') {
        let Some(v) = A.iter().position(|a| *a == c) else { continue };
        acc = acc << 6 | v as u32; bits += 6;
        if bits >= 8 { bits -= 8; out.push((acc >> bits) as u8); acc &= (1 << bits) - 1; }
    }
    out
}

async fn serve(s: TcpStream, st: Arc<Mutex<Server>>, notify: Arc<Notify>) -> std::io::Result<()> {
    let (r, mut w) = s.into_split();
    let mut r = BufReader::new(r);
    w.write_all(b"* OK mock ready\r\n").await?;
    let mut selected: Option<String> = None;
    let mut writable = false; // SELECT, not EXAMINE
    let mut enabled = false;  // ENABLE CONDSTORE was sent
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line).await? == 0 { return Ok(()); }
        let cmd = line.trim_end().to_string();
        let mut it = cmd.splitn(2, ' ');
        let tag = it.next().unwrap_or("").to_string();
        let rest = it.next().unwrap_or("").to_string();
        let upper = rest.to_uppercase();

        if upper.starts_with("AUTHENTICATE XOAUTH2") {
            w.write_all(b"+ \r\n").await?;
            line.clear();
            r.read_line(&mut line).await?;
            let raw = String::from_utf8_lossy(&unb64(line.trim())).into_owned();
            let token = raw.split("auth=Bearer ").nth(1).and_then(|t| t.split('\x01').next()).unwrap_or("").to_string();
            let ok = { let mut s = st.lock().unwrap(); s.tokens_offered.push(token.clone()); s.expect_token.as_deref() == Some(token.as_str()) };
            if ok {
                w.write_all(format!("{tag} OK authenticated\r\n").as_bytes()).await?;
            } else {
                w.write_all(b"+ eyJzdGF0dXMiOiI0MDEifQ==\r\n").await?; // the provider's JSON error; the client answers with an empty line
                line.clear();
                r.read_line(&mut line).await?;
                w.write_all(format!("{tag} NO [AUTHENTICATIONFAILED] invalid token\r\n").as_bytes()).await?;
            }
        } else if upper.starts_with("LOGIN") {
            let refuse = { let mut g = st.lock().unwrap(); g.logins += 1; g.refuse_login };
            if refuse { w.write_all(format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n").as_bytes()).await?; }
            else { w.write_all(format!("{tag} OK logged in\r\n").as_bytes()).await?; }
        } else if upper.starts_with("LIST") {
            let (names, delim): (Vec<(String, bool, String)>, String) = { let g = st.lock().unwrap(); (g.folders.iter().map(|f| (f.name.clone(), f.noselect, f.attrs.clone())).collect(), if g.delimiter.is_empty() { "/".into() } else { g.delimiter.clone() }) };
            let with_status = upper.contains("RETURN (STATUS") && st.lock().unwrap().liststatus;
            let cs = st.lock().unwrap().condstore;
            for (n, ns, extra) in names {
                let attr = if ns { "\\Noselect".to_string() } else { "\\HasNoChildren".to_string() };
                let attr = if extra.is_empty() { attr } else { format!("{attr} {extra}") };
                w.write_all(format!("* LIST ({attr}) \"{delim}\" \"{n}\"\r\n").as_bytes()).await?;
                if with_status && !ns {
                    let info = st.lock().unwrap().folders.iter().find(|f| f.name == n).map(|f| (f.msgs.len(), f.next_uid, f.validity, f.modseq));
                    if let Some((m, nu, v, ms)) = info {
                        w.write_all(format!("* STATUS \"{n}\" (MESSAGES {m} UIDNEXT {nu} UIDVALIDITY {v}{})\r\n", if cs && upper.contains("HIGHESTMODSEQ") { format!(" HIGHESTMODSEQ {ms}") } else { String::new() }).as_bytes()).await?;
                    }
                }
            }
            w.write_all(format!("{tag} OK done\r\n").as_bytes()).await?;
        } else if upper.starts_with("EXAMINE") || upper.starts_with("SELECT") {
            let name = rest.split_once(' ').unwrap().1.trim().trim_matches('"').to_string();
            let info = st.lock().unwrap().folders.iter().find(|f| f.name == name)
                .map(|f| (f.msgs.len(), f.validity, f.next_uid, f.examine_fails, f.modseq));
            match info {
                Some((_, _, _, true, _)) | None => w.write_all(format!("{tag} NO cannot open\r\n").as_bytes()).await?,
                Some((n, v, nu, false, ms)) => {
                    st.lock().unwrap().opened.push(name.clone());
                    selected = Some(name);
                    let ms = if enabled { format!("* OK [HIGHESTMODSEQ {ms}] ok\r\n") } else { String::new() };
                    writable = upper.starts_with("SELECT");
                    let mode = if writable { "READ-WRITE" } else { "READ-ONLY" };
                    let perm = match st.lock().unwrap().permanent.clone() { Some(p) => format!("* OK [PERMANENTFLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft {})] ok\r\n", p.join(" ")), None => String::new() };
                    w.write_all(format!("* {n} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {v}] ok\r\n* OK [UIDNEXT {nu}] ok\r\n{ms}* FLAGS (\\Seen \\Answered \\Flagged \\Deleted \\Draft)\r\n{perm}{tag} OK [{mode}] done\r\n").as_bytes()).await?;
                }
            }
        } else if upper.starts_with("CAPABILITY") {
            let q = st.lock().unwrap().quota.is_some();
            let cs = st.lock().unwrap().condstore;
            let up = st.lock().unwrap().uidplus;
            let mv = st.lock().unwrap().mv;
            let ls = st.lock().unwrap().liststatus;
            let csu = st.lock().unwrap().create_special_use;
            w.write_all(format!("* CAPABILITY IMAP4rev1 IDLE{}{}{}{}{}{}\r\n{tag} OK done\r\n", if q { " QUOTA" } else { "" }, if cs { " CONDSTORE ENABLE" } else { "" }, if up { " UIDPLUS" } else { "" }, if mv { " MOVE" } else { "" }, if ls { " LIST-STATUS" } else { "" }, if csu { " CREATE-SPECIAL-USE" } else { "" }).as_bytes()).await?;
        } else if upper.starts_with("ENABLE") {
            let cs = st.lock().unwrap().condstore;
            if cs { enabled = true; w.write_all(format!("* ENABLED CONDSTORE\r\n{tag} OK enabled\r\n").as_bytes()).await?; } else { w.write_all(format!("{tag} BAD unknown\r\n").as_bytes()).await?; }
        } else if upper.starts_with("GETQUOTAROOT") {
            let q = st.lock().unwrap().quota;
            match q {
                Some((u, l)) => w.write_all(format!("* QUOTAROOT \"INBOX\" \"\"\r\n* QUOTA \"\" (STORAGE {u} {l})\r\n{tag} OK done\r\n").as_bytes()).await?,
                None => w.write_all(format!("{tag} NO no quota\r\n").as_bytes()).await?,
            }
        } else if upper.starts_with("STATUS") {
            let name = rest.split_whitespace().nth(1).unwrap_or("").trim_matches('"').to_string();
            let n = st.lock().unwrap().folders.iter().find(|f| f.name == name).map(|f| f.msgs.len());
            match n {
                Some(n) => w.write_all(format!("* STATUS \"{name}\" (MESSAGES {n})\r\n{tag} OK done\r\n").as_bytes()).await?,
                None => w.write_all(format!("{tag} NO no such folder\r\n").as_bytes()).await?,
            }
        } else if upper.starts_with("UID STORE") {
            if !writable { w.write_all(format!("{tag} NO [READONLY] mailbox is read-only\r\n").as_bytes()).await?; continue; }
            {
            let mut g = st.lock().unwrap();
            g.write_log.push(cmd.clone());
            let t: Vec<&str> = rest.split_whitespace().collect(); // UID STORE <set> <mode> (<flags>)
            let (set, mode) = (t.get(2).copied().unwrap_or(""), t.get(3).copied().unwrap_or("").to_uppercase());
            let flags: Vec<String> = rest.split_once('(').map(|x| x.1.trim_end_matches(')').split_whitespace().map(String::from).collect()).unwrap_or_default();
            let g_perm = g.permanent.clone();
            if let Some(f) = g.folders.iter_mut().find(|f| Some(&f.name) == selected.as_ref()) {
                for i in select_uids(set, &f.msgs) {
                    let mut cur: Vec<String> = f.msgs[i].flags.split_whitespace().map(String::from).collect();
                    let kept = g_perm.clone();
                    for fl in &flags {
                        if fl.starts_with('$') || !fl.starts_with('\\') { if let Some(k) = &kept { if !k.iter().any(|x| x.eq_ignore_ascii_case(fl)) { continue; } } }
                        if mode.starts_with('+') { if !cur.contains(fl) { cur.push(fl.clone()); } } else if mode.starts_with('-') { cur.retain(|c| c != fl); }
                    }
                    f.msgs[i].flags = cur.join(" ");
                    f.msgs[i].modseq = f.modseq + 1;
                }
                f.modseq += 1;
            }
            }
            w.write_all(format!("{tag} OK stored\r\n").as_bytes()).await?;
        } else if upper.starts_with("UID MOVE") || upper.starts_with("UID COPY") {
            let moving = upper.starts_with("UID MOVE");
            if !writable { w.write_all(format!("{tag} NO [READONLY] mailbox is read-only\r\n").as_bytes()).await?; continue; }
            let t: Vec<&str> = rest.split_whitespace().collect(); // UID MOVE <set> <dest>
            let (set, dest) = (t.get(2).copied().unwrap_or("").to_string(), t.get(3).copied().unwrap_or("").trim_matches('"').to_string());
            let mut out = String::new();
            let ok = {
                let mut g = st.lock().unwrap();
                g.write_log.push(cmd.clone());
                if !g.folders.iter().any(|f| f.name == dest) || selected.as_ref() == Some(&dest) { false } else {
                    let src = selected.clone().unwrap_or_default();
                    let picked: Vec<(usize, Msg)> = { let f = g.folders.iter().find(|f| f.name == src).unwrap(); select_uids(&set, &f.msgs).into_iter().map(|i| (i, f.msgs[i].clone())).collect() };
                    let d = g.folders.iter_mut().find(|f| f.name == dest).unwrap();
                    for (_, m) in &picked { d.add(m.raw.clone(), &m.flags); }
                    if moving {
                        let f = g.folders.iter_mut().find(|f| f.name == src).unwrap();
                        for (i, _) in picked.iter().rev() { f.msgs.remove(*i); out += &format!("* {} EXPUNGE\r\n", i + 1); }
                        f.modseq += 1;
                    }
                    true
                }
            };
            if ok { w.write_all(format!("{out}{tag} OK done\r\n").as_bytes()).await?; } else { w.write_all(format!("{tag} NO [TRYCREATE] no such mailbox\r\n").as_bytes()).await?; }
        } else if upper.starts_with("UID SEARCH") {
            let ids: Vec<String> = { let g = st.lock().unwrap(); g.folders.iter().find(|f| Some(&f.name) == selected.as_ref()).map(|f| f.msgs.iter().map(|m| m.uid.to_string()).collect()).unwrap_or_default() };
            w.write_all(format!("* SEARCH {}\r\n{tag} OK searched\r\n", ids.join(" ")).as_bytes()).await?;
        } else if upper.starts_with("UID EXPUNGE") {
            if !writable { w.write_all(format!("{tag} NO [READONLY] mailbox is read-only\r\n").as_bytes()).await?; continue; }
            let mut out = String::new();
            {
            let mut g = st.lock().unwrap();
            g.write_log.push(cmd.clone());
            let set = rest.split_whitespace().nth(2).unwrap_or("").to_string();
            if let Some(f) = g.folders.iter_mut().find(|f| Some(&f.name) == selected.as_ref()) {
                let mut hit = select_uids(&set, &f.msgs);
                hit.reverse();
                for i in hit { if f.msgs[i].flags.contains("\\Deleted") { f.modseq += 1; f.msgs.remove(i); out += &format!("* {} EXPUNGE\r\n", i + 1); } }
            }
            }
            w.write_all(format!("{out}{tag} OK expunged\r\n").as_bytes()).await?;
        } else if upper == "EXPUNGE" {
            if !writable { w.write_all(format!("{tag} NO [READONLY] mailbox is read-only\r\n").as_bytes()).await?; continue; }
            let mut out = String::new();
            {
            let mut g = st.lock().unwrap();
            g.write_log.push(cmd.clone());
            if let Some(f) = g.folders.iter_mut().find(|f| Some(&f.name) == selected.as_ref()) {
                let mut i = 0;
                while i < f.msgs.len() {
                    if f.msgs[i].flags.contains("\\Deleted") { f.modseq += 1; f.msgs.remove(i); out += &format!("* {} EXPUNGE\r\n", i + 1); } else { i += 1; }
                }
            }
            }
            w.write_all(format!("{out}{tag} OK expunged\r\n").as_bytes()).await?;
        } else if upper.starts_with("CREATE") || upper.starts_with("DELETE") || upper.starts_with("RENAME") {
            let t: Vec<String> = rest.split_whitespace().map(|x| x.trim_matches('"').to_string()).collect();
            let reply = {
            let mut g = st.lock().unwrap();
            g.write_log.push(cmd.clone());
            let delim = if g.delimiter.is_empty() { "/".to_string() } else { g.delimiter.clone() };
            let verb = upper.split_whitespace().next().unwrap_or("").to_string();
            match (verb.as_str(), t.get(1), t.get(2)) {
                ("CREATE", Some(n), _) if !g.folders.iter().any(|f| &f.name == n) => {
                    let mut f = Folder::new(n, 1);
                    if g.create_special_use { if let Some(u) = upper.split("(USE (").nth(1) { f.attrs = cmd.split("(USE (").nth(1).unwrap_or(u).trim_end_matches(')').trim().to_string(); } }
                    g.folders.push(f);
                    "OK created".to_string()
                }
                ("CREATE", _, _) => "NO [ALREADYEXISTS] exists".to_string(),
                ("DELETE", Some(n), _) if g.folders.iter().any(|f| f.name.starts_with(&format!("{n}{delim}"))) => "NO [HASCHILDREN] folders inside it".to_string(),
                ("DELETE", Some(n), _) if g.folders.iter().any(|f| &f.name == n) => { g.folders.retain(|f| &f.name != n); "OK deleted".to_string() }
                ("DELETE", _, _) => "NO [NONEXISTENT] no such folder".to_string(),
                ("RENAME", Some(a), Some(b)) if g.folders.iter().any(|f| &f.name == a) && !g.folders.iter().any(|f| &f.name == b) => {
                    let below = format!("{a}{delim}");
                    for f in g.folders.iter_mut() {
                        if &f.name == a { f.name = b.clone(); } else if let Some(rest) = f.name.strip_prefix(&below) { f.name = format!("{b}{delim}{rest}"); }
                    }
                    "OK renamed".to_string()
                }
                _ => "NO cannot rename".to_string(),
            }
            };
            w.write_all(format!("{tag} {reply}\r\n").as_bytes()).await?;
        } else if upper.starts_with("UID FETCH") {
            st.lock().unwrap().fetch_log.push(rest.clone());
            let mut p = rest.splitn(4, ' ');
            let (_, _, set, items) = (p.next(), p.next(), p.next().unwrap_or(""), p.next().unwrap_or("").to_uppercase());
            let hook = if items.contains("BODY") { let mut g = st.lock().unwrap(); g.body_fetches += 1; let n = g.body_fetches; g.body_fetches -= 1; g.on_body_fetch.clone().map(|h| (h, n)) } else { None };
            if let Some((h, n)) = hook { h(n); }
            let (msgs, drop_now) = {
                let mut g = st.lock().unwrap();
                let m = g.folders.iter().find(|f| Some(&f.name) == selected.as_ref()).map(|f| f.msgs.clone()).unwrap_or_default();
                let wants_body = items.contains("BODY");
                if wants_body { g.body_fetches += 1; g.body_fetch_log.push(set.to_string()); }
                let drop_now = wants_body && g.drop_after_body_fetches.is_some_and(|n| g.body_fetches > n);
                (m, drop_now)
            };
            if drop_now { return Ok(()); } // abrupt close, no response
            let since: Option<u64> = items.split("CHANGEDSINCE").nth(1).and_then(|x| x.trim().trim_end_matches(')').trim().parse().ok());
            for i in select_uids(set, &msgs) {
                let m = &msgs[i];
                if since.is_some_and(|n| m.modseq <= n) { continue; }
                let mut head = format!("* {} FETCH (UID {}", i + 1, m.uid);
                if since.is_some() { head += &format!(" MODSEQ ({})", m.modseq); }
                if items.contains("FLAGS") { head += &format!(" FLAGS ({})", m.flags); }
                if items.contains("RFC822.SIZE") { head += &format!(" RFC822.SIZE {}", m.raw.len()); }
                if items.contains("BODY") {
                    w.write_all(format!("{head} BODY[] {{{}}}\r\n", m.raw.len()).as_bytes()).await?;
                    w.write_all(&m.raw).await?;
                    w.write_all(b")\r\n").await?;
                } else {
                    w.write_all(format!("{head})\r\n").as_bytes()).await?;
                }
            }
            w.write_all(format!("{tag} OK done\r\n").as_bytes()).await?;
        } else if upper.starts_with("IDLE") {
            w.write_all(b"+ idling\r\n").await?;
            loop {
                line.clear();
                tokio::select! {
                    n = r.read_line(&mut line) => { if n? == 0 { return Ok(()); } if line.trim().eq_ignore_ascii_case("DONE") { break; } }
                    _ = notify.notified() => {
                        let n = st.lock().unwrap().folders.iter().find(|f| Some(&f.name) == selected.as_ref()).map(|f| f.msgs.len()).unwrap_or(0);
                        w.write_all(format!("* {n} EXISTS\r\n").as_bytes()).await?;
                    }
                }
            }
            w.write_all(format!("{tag} OK IDLE terminated\r\n").as_bytes()).await?;
        } else if upper.starts_with("LOGOUT") {
            w.write_all(format!("* BYE\r\n{tag} OK bye\r\n").as_bytes()).await?;
            return Ok(());
        } else {
            w.write_all(format!("{tag} BAD unknown\r\n").as_bytes()).await?;
        }
    }
}

// ============================================================ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{run_session, Event, Settings};
    use crate::sync::{is_connection_error, sync_account, Account, SyncStats};
    use mail_core::{Store, DELETED, FLAGGED, SEEN};
    use std::time::Duration;

    fn acct() -> Account {
        Account { id: "acct".into(), host: "127.0.0.1".into(), port: 0, username: "u".into(), password: crate::secrets::Secret::new("p"), oauth: None, tls: Default::default(), smtp_pinned: None, smtp: None, from_addr: String::new(), from_name: String::new() }
    }
    fn store(n: &str) -> Store {
        let p = std::env::temp_dir().join(format!("mailsync-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        Store::open(p.to_str().unwrap()).unwrap()
    }
    fn inbox(n: u32) -> Folder {
        let mut f = Folder::new("INBOX", 100);
        for i in 1..=n { f.add(email(i), if i % 2 == 0 { "\\Seen" } else { "" }); }
        f
    }
    async fn sync(m: &Mock, st: &Store) -> SyncStats {
        let mut s = m.connect().await;
        sync_account(st, &mut s, &acct()).await.unwrap()
    }

    #[tokio::test]
    async fn first_sync_stores_messages_and_flags() {
        let (m, st) = (Mock::start(vec![inbox(4)]).await, store("a"));
        let r = sync(&m, &st).await;
        assert_eq!((r.added, r.fetched, r.folders), (4, 4, 1));
        assert_eq!(st.count().unwrap(), 4);
        assert_eq!(st.flags_of("acct", "INBOX", 1).unwrap(), Some(0));
        assert_eq!(st.flags_of("acct", "INBOX", 2).unwrap(), Some(SEEN));
    }

    #[tokio::test]
    async fn sync_reports_progress_for_every_folder_and_batch() {
        let mut other = Folder::new("Other", 200);
        for i in 1..=2 { other.add(email(i), ""); }
        let (m, st) = (Mock::start(vec![inbox(3), other]).await, store("prog"));
        let mut s = m.connect().await;
        let mut seen: Vec<(String, u32, u32, u32, usize)> = vec![];
        let r = crate::sync::sync_account_progress(&st, &mut s, &acct(), &mut |p, f, pending| seen.push((f.to_string(), p.folders, p.folders_total, p.fetched, pending))).await.unwrap();
        assert_eq!((r.folders, r.folders_total, r.fetched), (2, 2, 5));
        assert!(seen.iter().all(|x| x.2 == 2), "the folder total is known from the first report: {seen:?}");
        assert!(seen.iter().any(|x| x.0 == "INBOX" && x.1 == 0 && x.3 == 0), "reported before reading INBOX: {seen:?}");
        assert!(seen.iter().any(|x| x.0 == "Other" && x.1 == 1), "reported before the second folder, with one folder done: {seen:?}");
        let last = seen.last().unwrap();
        assert_eq!((last.3, last.4), (5, 0), "after the last batch: everything fetched, nothing pending: {seen:?}");
    }

    #[tokio::test]
    async fn sync_stores_the_list_result_with_delimiter_and_attributes() {
        let mut sent = Folder::new("Sent Messages", 300); sent.attrs = "\\Sent".into(); sent.add(email(1), "\\Seen");
        let mut container = Folder::new("Projects", 301); container.noselect = true;
        let mut ghost = Folder::new("Ghost", 302); ghost.attrs = "\\NonExistent".into(); ghost.examine_fails = true;
        let mut sub = Folder::new("Archive.2019", 303); sub.add(email(2), "");
        let (m, st) = (Mock::start(vec![inbox(1), sent, container, ghost, sub]).await, store("listed"));
        m.with(|s| s.delimiter = ".".into());
        let mut s = m.connect().await;
        let r = crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
        assert!(r.failed_folders.is_empty(), "\\NonExistent is not examined: {:?}", r.failed_folders);
        assert_eq!((r.folders, r.folders_total), (3, 3), "INBOX, Sent Messages, Archive.2019 are read; the container and the ghost are not");
        let got = st.listed_folders(&acct().id).unwrap();
        assert_eq!(got.len(), 5, "every listed folder is stored, selectable or not");
        let by = |n: &str| got.iter().find(|f| f.name == n).unwrap().clone();
        assert!(got.iter().all(|f| f.delimiter == "."), "the server's delimiter is kept");
        assert_eq!(by("Sent Messages").special_use(), Some(mail_core::sidebar::Role::Sent));
        assert!(!by("Projects").selectable() && !by("Ghost").selectable() && by("INBOX").selectable());
    }

    #[tokio::test]
    async fn a_folder_switched_off_is_not_read_but_the_inbox_always_is() {
        let mut other = Folder::new("Other", 200); for i in 1..=2 { other.add(email(i), ""); }
        let mut skip = Folder::new("Skipped", 201); for i in 3..=5 { skip.add(email(i), ""); }
        let (m, st) = (Mock::start(vec![inbox(2), other, skip]).await, store("noSync"));
        let id = acct().id;
        let mut p = std::collections::HashMap::new();
        p.insert("Skipped".to_string(), mail_core::sidebar::FolderPref { show: true, sync: false, ord: None });
        p.insert("INBOX".to_string(), mail_core::sidebar::FolderPref { show: true, sync: false, ord: None }); // cannot switch the inbox off
        st.set_folder_prefs(&id, &p).unwrap();
        let mut s = m.connect().await;
        let r = crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
        assert_eq!((r.folders, r.folders_total, r.fetched), (2, 2, 4), "INBOX and Other are read, Skipped is not");
        assert!(st.folder_state(&id, "Skipped").unwrap().is_none(), "never opened");
        assert!(st.folder_state(&id, "Other").unwrap().is_some() && st.folder_state(&id, "INBOX").unwrap().is_some());
        // switched back on: it is read at the next pass
        st.set_folder_prefs(&id, &std::collections::HashMap::new()).unwrap();
        let r = crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
        assert_eq!((r.folders, r.fetched), (3, 3));
    }

    /// Messages of varied size and weight: text + HTML bodies, and every fifth with a 40 KB attachment (some shared by all of them).
    fn weighty(n: u32) -> Vec<u8> {
        let line = |k: u32| -> String { (0..76).map(|j| b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"[((k * 31 + j * 7 + n * 13) % 64) as usize] as char).collect() };
        let text: String = (0..(40 + n % 90)).map(|k| format!("line {k} of message {n} ข้อความ unique-{n}-{k}\r\n")).collect();
        let mut raw = format!("From: s{n}@x.com\r\nSubject: weighty {n}\r\nMessage-ID: <w{n}@x>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{text}\r\n");
        if n % 5 == 0 {
            // every 15th shares one attachment with the others, the rest are distinct: threads race to write the shared file
            let seed = if n % 15 == 0 { 0 } else { n };
            raw += "--B\r\nContent-Type: application/pdf; name=\"f.pdf\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"f.pdf\"\r\n\r\n";
            for k in 0..540 { raw += &line(k + seed * 1000); raw += "\r\n"; }
        }
        raw += "--B--\r\n";
        raw.into_bytes()
    }
    fn weighty_server(n: u32) -> Vec<Folder> {
        let mut f = Folder::new("INBOX", 100);
        for i in 1..=n { f.add(weighty(i), if i % 3 == 0 { "\\Seen" } else { "" }); }
        // the first message is the heaviest, so it finishes last on the pool: results arrive out of order
        let mut other = Folder::new("Other", 200);
        for i in 1..=20 { other.add(weighty(i), ""); } // the same messages again in another folder: duplicates, one stored copy
        vec![f, other]
    }
    fn dump(st: &Store, id_max: i64) -> Vec<Vec<u8>> { (1..=id_max).map(|id| st.raw(id).unwrap()).collect() }

    #[tokio::test(flavor = "current_thread")]
    async fn the_pipeline_stores_exactly_what_one_thread_stores() {
        use crate::ingest_pool::{set_for_this_thread, Pool};
        let run = |threads: usize, name: &'static str| async move {
            set_for_this_thread(Some(std::sync::Arc::new(Pool::new(threads))));
            let (m, st) = (Mock::start(weighty_server(130)).await, store(name));
            let mut s = m.connect().await;
            let r = crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
            set_for_this_thread(None);
            (r, st)
        };
        let (ra, a) = run(0, "pipe-a").await;     // no workers: everything on the sync thread, as before
        let (rb, b) = run(6, "pipe-b").await;     // six workers: batches overlap, answers arrive out of order
        assert_eq!((ra.fetched, ra.added, ra.duplicates, ra.unparsable), (rb.fetched, rb.added, rb.duplicates, rb.unparsable));
        assert_eq!((rb.fetched, rb.added, rb.duplicates), (150, 130, 20));
        assert_eq!(a.count().unwrap(), 130);
        assert_eq!(b.count().unwrap(), 130);
        assert_eq!(dump(&a, 130), dump(&b, 130), "same messages under the same ids: written in server order, not completion order");
        for id in 1..=130i64 { assert_eq!(b.raw(id).unwrap(), weighty(id as u32), "byte-exact, in UID order"); }
        assert_eq!(b.verify_all(|_, _| {}).unwrap().1, Vec::<i64>::new());
        for folder in ["INBOX", "Other"] {
            assert_eq!(a.remote_flags(&acct().id, folder).unwrap(), b.remote_flags(&acct().id, folder).unwrap(), "flags of {folder}");
            assert_eq!(a.folder_state(&acct().id, folder).unwrap(), b.folder_state(&acct().id, folder).unwrap());
        }
        assert_eq!(b.search("unique-77-5").unwrap().len(), 1, "the new text is searchable");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_next_batch_is_asked_for_while_the_previous_one_is_still_being_prepared() {
        use crate::ingest_pool::{set_for_this_thread, Pool};
        set_for_this_thread(Some(std::sync::Arc::new(Pool::new(4))));
        let dir = std::env::temp_dir().join(format!("mailsync-overlap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::open(dir.to_str().unwrap()).unwrap();
        let m = Mock::start(vec![inbox(120)]).await; // batches of 50, 50, 20
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
        let (seen2, dir2) = (seen.clone(), dir.clone());
        m.with(|s| s.on_body_fetch = Some(std::sync::Arc::new(move |_n| {
            // the stored count at the moment each batch is requested (another connection, WAL)
            let c = Store::open(dir2.to_str().unwrap()).and_then(|x| x.count()).unwrap_or(-1);
            seen2.lock().unwrap().push(c);
        })));
        let mut s = m.connect().await;
        crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
        set_for_this_thread(None);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(st.count().unwrap(), 120);
        // sequentially it would be [0, 50, 100]: each batch written before the next is requested. Pipelined, batch 1 is not written yet when
        // batch 2 is requested (the writer thread gets it only after batch 2 has arrived), and the third request may precede its commit too.
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0], 0);
        assert_eq!(seen[1], 0, "batch 1 is still being prepared when batch 2 is asked for: {seen:?}");
        assert!(seen[2] <= 50, "{seen:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fetching_goes_on_while_the_writer_is_still_storing_an_earlier_batch() {
        use crate::ingest_pool::{set_for_this_thread, Pool};
        set_for_this_thread(Some(std::sync::Arc::new(Pool::new(4))));
        crate::writer::slow_writer_for_this_thread(300); // each batch takes the writer 300 ms
        let dir = std::env::temp_dir().join(format!("mailsync-overlap2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::open(dir.to_str().unwrap()).unwrap();
        let m = Mock::start(vec![inbox(120)]).await; // batches of 50, 50, 20
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
        let (seen2, dir2) = (seen.clone(), dir.clone());
        m.with(|s| s.on_body_fetch = Some(std::sync::Arc::new(move |_n| {
            seen2.lock().unwrap().push(Store::open(dir2.to_str().unwrap()).and_then(|x| x.count()).unwrap_or(-1));
        })));
        let mut s = m.connect().await;
        crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
        crate::writer::slow_writer_for_this_thread(0);
        set_for_this_thread(None);
        let seen = seen.lock().unwrap().clone();
        assert_eq!(st.count().unwrap(), 120);
        // with writes overlapping the next fetch, batch 3 is requested while batch 1 is still being stored: nothing is in the database yet.
        // If each write were waited for before the next fetch, the third request would see 50.
        assert_eq!(seen, vec![0, 0, 0], "{seen:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_tight_memory_budget_still_finishes_with_the_same_result_and_gives_everything_back() {
        use crate::ingest_pool::{set_for_this_thread, Pool};
        set_for_this_thread(Some(std::sync::Arc::new(Pool::new(3))));
        // room for one batch only: the pipeline must finish the batch it holds before it may ask for the next
        let one_batch_kb = ((1..=50u32).map(|i| weighty(i).len() as u64).sum::<u64>() / 1024) as u32 + 8; // the first batch (50 messages) fits, two never do
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(one_batch_kb as usize));
        crate::sync::set_budget_for_this_thread(Some((budget.clone(), one_batch_kb)));
        let (m, st) = (Mock::start(weighty_server(130)).await, store("budget"));
        let mut s = m.connect().await;
        let r = tokio::time::timeout(std::time::Duration::from_secs(20), crate::sync::sync_account(&st, &mut s, &acct())).await.expect("no deadlock").unwrap();
        crate::sync::set_budget_for_this_thread(None);
        set_for_this_thread(None);
        assert_eq!((r.fetched, r.added), (150, 130));
        assert_eq!(st.count().unwrap(), 130);
        assert_eq!(budget.available_permits(), one_batch_kb as usize, "every permit came back");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failure_in_the_middle_keeps_what_was_prepared_and_resumes_cleanly() {
        use crate::ingest_pool::{set_for_this_thread, Pool};
        set_for_this_thread(Some(std::sync::Arc::new(Pool::new(4))));
        let (m, st) = (Mock::start(vec![inbox(170)]).await, store("midfail"));
        m.with(|s| s.drop_after_body_fetches = Some(2)); // batches 1 and 2 arrive, then the socket dies on the third request
        let mut s = m.connect().await;
        let e = sync_account(&st, &mut s, &acct()).await.err().expect("must fail");
        assert!(is_connection_error(&*e), "{e}");
        assert_eq!(st.count().unwrap(), 100, "both fetched batches were written, the second one too (it was still in the pipeline when the error came)");
        assert_eq!(st.folder_state(&acct().id, "INBOX").unwrap().map(|x| x.1), Some(100));
        m.with(|s| { s.drop_after_body_fetches = None; s.body_fetch_log.clear(); });
        let mut s = m.connect().await;
        let r = sync_account(&st, &mut s, &acct()).await.unwrap();
        set_for_this_thread(None);
        assert_eq!((r.added, st.count().unwrap()), (70, 170));
        assert_eq!(m.with(|s| s.body_fetch_log.first().cloned()).unwrap().split(',').next().unwrap(), "101", "resumes after the last written UID");
    }

    /// Measure, do not assert: `cargo test -p mail-sync first_sync_speed -- --ignored --nocapture`
    #[tokio::test(flavor = "current_thread")]
    #[ignore]
    async fn first_sync_speed_one_thread_against_the_pool() {
        use crate::ingest_pool::{default_threads, set_for_this_thread, Pool};
        let mut results = vec![];
        for threads in [0usize, 2, 4, default_threads()] {
            set_for_this_thread(Some(std::sync::Arc::new(Pool::new(threads))));
            let (m, st) = (Mock::start(weighty_server(1500)).await, store("speed"));
            let mut s = m.connect().await;
            let t = std::time::Instant::now();
            crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
            let d = t.elapsed().as_secs_f64();
            results.push((threads, d));
            println!("{threads:>2} workers: {:>6.0} ms  ({:.0} msg/s)", d * 1000.0, 1500.0 / d);
        }
        // the same mail again through a second account: the store already has every message
        let (m, st) = (Mock::start(weighty_server(1500)).await, store("speed-dupes"));
        let mut s = m.connect().await;
        crate::sync::sync_account(&st, &mut s, &acct()).await.unwrap();
        let mut second = acct();
        second.id = "acct2".into();
        let mut s = m.connect().await;
        let t = std::time::Instant::now();
        crate::sync::sync_account(&st, &mut s, &second).await.unwrap();
        println!("the same 1500 messages through a second account ({} workers): {:.0} ms, {} prepared in all", default_threads(), t.elapsed().as_secs_f64() * 1000.0, st.prepared_count());
        set_for_this_thread(None);
        println!("speed-up with {} workers: {:.2}x", results.last().unwrap().0, results[0].1 / results.last().unwrap().1);
    }

    #[tokio::test]
    async fn second_sync_fetches_nothing_and_new_mail_is_incremental() {
        let (m, st) = (Mock::start(vec![inbox(3)]).await, store("b"));
        sync(&m, &st).await;
        m.with(|s| s.body_fetch_log.clear());
        let r = sync(&m, &st).await;
        assert_eq!((r.fetched, r.added), (0, 0));
        assert!(m.with(|s| s.body_fetch_log.clone()).is_empty(), "nothing should be downloaded again");

        m.deliver("INBOX", email(4));
        m.deliver("INBOX", email(5));
        let r = sync(&m, &st).await;
        assert_eq!((r.fetched, r.added), (2, 2));
        assert_eq!(m.with(|s| s.body_fetch_log.clone()), vec!["4,5".to_string()], "only the new UIDs are fetched");
        assert_eq!(st.count().unwrap(), 5);
    }

    #[tokio::test]
    async fn flag_changes_on_server_reach_the_store() {
        let (m, st) = (Mock::start(vec![inbox(3)]).await, store("c"));
        sync(&m, &st).await;
        m.folder("INBOX", |f| { f.msgs[0].flags = "\\Seen \\Flagged".into(); f.msgs[1].flags = "".into(); });
        let r = sync(&m, &st).await;
        assert_eq!(r.flag_updates, 2);
        assert_eq!(st.flags_of("acct", "INBOX", 1).unwrap(), Some(SEEN | FLAGGED));
        assert_eq!(st.flags_of("acct", "INBOX", 2).unwrap(), Some(0));
        assert_eq!(st.flags_of("acct", "INBOX", 3).unwrap(), Some(0));
    }

    #[tokio::test]
    async fn server_side_delete_keeps_the_local_copy() {
        let (m, st) = (Mock::start(vec![inbox(3)]).await, store("d"));
        sync(&m, &st).await;
        m.folder("INBOX", |f| f.msgs.retain(|x| x.uid != 2)); // expunged on the server
        let r = sync(&m, &st).await;
        assert_eq!(r.expunged, 1);
        assert_eq!(st.flags_of("acct", "INBOX", 2).unwrap(), None, "location forgotten");
        assert_eq!(st.count().unwrap(), 3, "message itself must survive: this is the archive");
        assert_eq!(st.local_only_count().unwrap(), 1);
    }

    #[tokio::test]
    async fn uidvalidity_change_resyncs_without_duplicates() {
        let (m, st) = (Mock::start(vec![inbox(3)]).await, store("e"));
        sync(&m, &st).await;
        // server rebuilt the mailbox: same mail, new UIDs, new UIDVALIDITY
        m.folder("INBOX", |f| { f.validity = 999; f.msgs.clear(); f.next_uid = 50; for i in 1..=3 { f.add(email(i), ""); } });
        let r = sync(&m, &st).await;
        assert_eq!(r.reset_folders, 1);
        assert_eq!((r.fetched, r.added, r.duplicates), (3, 0, 3), "same messages are recognised, not stored twice");
        assert_eq!(st.count().unwrap(), 3);
        assert_eq!(st.flags_of("acct", "INBOX", 50).unwrap(), Some(0));
        assert_eq!(st.flags_of("acct", "INBOX", 1).unwrap(), None, "old UIDs are meaningless now");
    }

    #[tokio::test]
    async fn large_folder_is_fetched_in_batches() {
        let (m, st) = (Mock::start(vec![inbox(120)]).await, store("f")); // BATCH_MSGS = 50
        let r = sync(&m, &st).await;
        assert_eq!((r.added, st.count().unwrap()), (120, 120));
        assert_eq!(m.with(|s| s.body_fetch_log.len()), 3, "50 + 50 + 20");
    }

    #[tokio::test]
    async fn dropped_connection_resumes_where_it_stopped() {
        let (m, st) = (Mock::start(vec![inbox(120)]).await, store("g"));
        m.with(|s| s.drop_after_body_fetches = Some(1)); // first batch succeeds, then the socket dies
        let mut s = m.connect().await;
        let e = sync_account(&st, &mut s, &acct()).await.err().expect("must fail");
        assert!(is_connection_error(&*e), "{e}");
        assert_eq!(st.count().unwrap(), 50, "the completed batch was committed");

        m.with(|s| { s.drop_after_body_fetches = None; s.body_fetch_log.clear(); });
        let r = sync(&m, &st).await;
        assert_eq!((r.added, st.count().unwrap()), (70, 120));
        assert_eq!(m.with(|s| s.body_fetch_log.first().cloned()).unwrap().split(',').next().unwrap(), "51", "resumes at UID 51");
    }

    #[tokio::test]
    async fn one_broken_folder_does_not_stop_the_rest() {
        let mut bad = Folder::new("Broken", 1);
        bad.examine_fails = true;
        let mut ns = Folder::new("Parent", 1);
        ns.noselect = true;
        let (m, st) = (Mock::start(vec![bad, inbox(2), ns]).await, store("h"));
        let r = sync(&m, &st).await;
        assert_eq!((r.added, r.folders), (2, 1));
        assert_eq!(r.failed_folders.len(), 1);
        assert_eq!(r.failed_folders[0].0, "Broken");
    }

    #[tokio::test]
    async fn deleted_flag_is_tracked() {
        let (m, st) = (Mock::start(vec![inbox(1)]).await, store("i"));
        sync(&m, &st).await;
        m.folder("INBOX", |f| f.msgs[0].flags = "\\Deleted".into());
        sync(&m, &st).await;
        assert_eq!(st.flags_of("acct", "INBOX", 1).unwrap(), Some(DELETED));
    }

    #[tokio::test]
    async fn idle_wakes_on_new_mail_emits_event_and_shuts_down_cleanly() {
        let (m, st) = (Mock::start(vec![inbox(2)]).await, store("j"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let cfg = Settings { full_sync_every: Duration::from_secs(3600), idle_max: Duration::from_secs(3600), ..Default::default() };
        let a = acct();
        let s = m.connect().await;

        let session = async {
            let mut synced = false;
            run_session(&st, &a, s, &cfg, &mut stop_rx, &tx, &mut synced).await.unwrap();
            assert!(synced);
        };
        let driver = async {
            // the first pass reports progress ("Syncing") and ends with one Synced
            let mut progress = 0;
            let ev = loop {
                let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
                if matches!(ev, Event::Syncing { .. }) { progress += 1; } else { break ev; }
            };
            assert!(progress >= 2, "a pass start and at least one folder report come before Synced: {progress}");
            assert!(matches!(ev, Event::Synced { ref stats, .. } if stats.added == 2), "{ev:?}");
            tokio::time::sleep(Duration::from_millis(200)).await; // let it enter IDLE
            m.deliver("INBOX", email(3));
            let mut got_new = false;
            while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                if let Event::NewMail { count, .. } = ev { assert_eq!(count, 1); got_new = true; break; }
            }
            assert!(got_new, "IDLE push must produce a NewMail event");
            stop_tx.send(true).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(session, driver) }).await.expect("session must end on shutdown");
        assert_eq!(st.count().unwrap(), 3);
    }

    #[tokio::test]
    async fn sync_now_wakes_the_idle_loop_and_offline_closes_the_session() {
        let (m, st) = (Mock::start(vec![inbox(2)]).await, store("nudge"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let cfg = Settings { full_sync_every: Duration::from_secs(3600), idle_max: Duration::from_secs(3600), ..Default::default() };
        let (a, s, ctl) = (acct(), m.connect().await, cfg.control.clone());
        let session = async {
            let mut synced = false;
            let end = run_session(&st, &a, s, &cfg, &mut stop_rx, &tx, &mut synced).await.unwrap();
            assert_eq!(end, crate::engine::Ending::Offline, "going offline ends the session without an error");
        };
        let driver = async {
            // first pass
            loop { if let Event::Synced { .. } = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap() { break; } }
            tokio::time::sleep(Duration::from_millis(200)).await; // in IDLE now: nothing would wake it for an hour
            ctl.sync_now();
            loop { match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("sync now must run a pass at once").unwrap() { Event::Synced { .. } => break, _ => {} } }
            tokio::time::sleep(Duration::from_millis(200)).await;
            ctl.set_offline(true);
        };
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(session, driver) }).await.expect("must end when switched offline");
    }

    async fn next_synced(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Event>) -> SyncStats {
        loop { if let Event::Synced { stats, .. } = rx.recv().await.unwrap() { return stats; } }
    }

    #[tokio::test]
    async fn sync_now_on_one_folder_reads_only_that_folder() {
        let mut other = Folder::new("Other", 200);
        other.add(email(50), "");
        let (m, st) = (Mock::start(vec![inbox(2), other]).await, store("onefolder"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let cfg = Settings { full_sync_every: Duration::from_secs(3600), idle_max: Duration::from_secs(3600), ..Default::default() };
        let (a, s, ctl) = (acct(), m.connect().await, cfg.control.clone());
        let session = async { let mut synced = false; run_session(&st, &a, s, &cfg, &mut stop_rx, &tx, &mut synced).await.unwrap(); };
        let driver = async {
            next_synced(&mut rx).await; // the first pass: 3 messages
            assert_eq!(st.count().unwrap(), 3);
            tokio::time::sleep(Duration::from_millis(200)).await; // idle now
            // new mail in both folders, put there without waking the IDLE
            m.folder("Other", |f| { f.add(email(51), ""); f.touch(); });
            m.folder("INBOX", |f| { f.add(email(52), ""); f.touch(); });
            m.with(|s| s.fetch_log.clear());
            ctl.sync_folder("Other");
            let stats = tokio::time::timeout(Duration::from_secs(5), next_synced(&mut rx)).await.expect("the folder is read at once");
            assert_eq!((stats.folders, stats.added), (0, 1), "one folder, one new message: {stats:?}");
            assert_eq!(st.count().unwrap(), 4, "Other's message arrived, the Inbox's did not");
            // the whole account asked for: the rest arrives
            tokio::time::sleep(Duration::from_millis(200)).await;
            ctl.sync_now();
            tokio::time::timeout(Duration::from_secs(5), next_synced(&mut rx)).await.expect("a full pass");
            assert_eq!(st.count().unwrap(), 5);
            // asking for a folder and for the account together: the account wins
            tokio::time::sleep(Duration::from_millis(200)).await;
            m.folder("INBOX", |f| { f.add(email(53), ""); f.touch(); });
            ctl.sync_folder("Other"); ctl.sync_now();
            tokio::time::timeout(Duration::from_secs(5), next_synced(&mut rx)).await.unwrap();
            assert_eq!(st.count().unwrap(), 6);
            stop_tx.send(true).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(session, driver) }).await.unwrap();
    }

    #[tokio::test]
    async fn an_offline_account_connects_to_nothing_until_it_is_switched_on() {
        let dir = std::env::temp_dir().join(format!("mailsync-offline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(dir.to_str().unwrap()).unwrap();
        let mut a = acct();
        a.port = 1; // nothing listens: any connection attempt is a Disconnected event
        let cfg = Settings { backoff_min: Duration::from_millis(50), backoff_max: Duration::from_millis(100), ..Default::default() };
        cfg.control.set_offline(true);
        let ctl = cfg.control.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let run = crate::engine::run_account(&store, &a, cfg, stop_rx, tx);
        let driver = async {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
            assert!(matches!(ev, Event::Paused { .. }), "{ev:?}");
            assert!(tokio::time::timeout(Duration::from_millis(400), rx.recv()).await.is_err(), "offline: no connection attempt, no event");
            ctl.set_offline(false);
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
            assert!(matches!(ev, Event::Disconnected { .. }), "back online it tries to connect: {ev:?}");
            stop.send(true).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(15), async { tokio::join!(run, driver) }).await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_password_is_tried_once_and_again_only_when_the_user_asks() {
        let (m, st) = (Mock::start(vec![inbox(2)]).await, store("refused"));
        m.with(|s| s.refuse_login = true);
        let cfg = Settings { backoff_min: Duration::from_millis(20), backoff_max: Duration::from_millis(40), ..Default::default() };
        let ctl = cfg.control.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let a = acct();
        let run = crate::engine::run_account_with(&a, cfg, stop_rx, tx, || async { m.try_connect().await.map(|s| (s, None)) }, &st);
        let driver = async {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
            assert!(matches!(ev, Event::Refused { .. }), "a refusal is reported as one: {ev:?}");
            tokio::time::sleep(Duration::from_millis(500)).await; // 25 backoff steps would have passed
            assert_eq!(m.with(|s| s.logins), 1, "one attempt, then it waits for the user");
            assert!(rx.try_recv().is_err(), "and says nothing more");
            // the user asks: one more attempt
            ctl.sync_now();
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
            assert!(matches!(ev, Event::Refused { .. }), "{ev:?}");
            assert_eq!(m.with(|s| s.logins), 2);
            // the password was fixed on the server: Sync Now signs in and syncs
            m.with(|s| s.refuse_login = false);
            ctl.sync_now();
            loop { if let Event::Synced { .. } = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("sync after the fix").unwrap() { break; } }
            stop.send(true).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(run, driver) }).await.unwrap();
    }

    #[test]
    fn only_a_credential_refusal_stops_the_retries() {
        use crate::engine::is_refusal;
        assert!(is_refusal("no response: NO [AUTHENTICATIONFAILED] Invalid credentials"));
        assert!(is_refusal("the server refused the sign-in token: NO invalid_grant"));
        assert!(!is_refusal("connection reset by peer"));
        assert!(!is_refusal("certificate has expired"), "a certificate problem is not a wrong password");
    }

    // ------------------------------------------------------------ actions that change the server (explicit user actions only)

    use crate::actions::{run_on_session, Action};

    #[tokio::test]
    async fn a_sync_never_writes_to_the_server() {
        let mut other = Folder::new("Other", 200);
        other.add(email(1), "");
        let (m, st) = (Mock::start(vec![inbox(4), other]).await, store("nowrite"));
        sync(&m, &st).await;
        sync(&m, &st).await;
        assert!(m.with(|s| s.write_log.clone()).is_empty(), "sync is read-only: {:?}", m.with(|s| s.write_log.clone()));
    }

    #[tokio::test]
    async fn mark_all_read_sets_seen_on_the_server_and_here_and_only_in_that_folder() {
        let mut other = Folder::new("Other", 200);
        other.add(email(9), "");
        let (m, st) = (Mock::start(vec![inbox(3), other]).await, store("markread"));
        sync(&m, &st).await;
        let mut s = m.connect().await;
        let said = run_on_session(&st, &mut s, "acct", "/", &Action::MarkAllRead { folder: "INBOX".into() }).await.unwrap();
        assert_eq!(said, "Marked 3 message(s) as read");
        assert!(m.folder("INBOX", |f| f.msgs.iter().all(|x| x.flags.contains("\\Seen"))));
        assert!(!m.folder("Other", |f| f.msgs[0].flags.contains("\\Seen")), "another folder is untouched");
        assert_eq!((1..=3).map(|u| st.flags_of("acct", "INBOX", u).unwrap().unwrap() & SEEN).collect::<Vec<_>>(), [SEEN; 3]);
        assert_eq!(st.flags_of("acct", "Other", 1).unwrap(), Some(0));
        assert_eq!(m.with(|g| g.write_log.len()), 1, "one STORE for the whole folder");
    }

    #[tokio::test]
    async fn emptying_a_folder_needs_the_number_the_user_was_shown() {
        let mut trash = Folder::new("Trash", 300);
        for i in 1..=3 { trash.add(email(20 + i), "\\Seen"); }
        let (m, st) = (Mock::start(vec![inbox(2), trash]).await, store("empty"));
        m.with(|s| s.delimiter = ".".into());
        sync(&m, &st).await;
        let mut s = m.connect().await;
        // the folder changed after the user was asked (a 4th message arrived): refused, nothing happens
        m.folder("Trash", |f| { f.add(email(99), ""); });
        let err = run_on_session(&st, &mut s, "acct", ".", &Action::Empty { folder: "Trash".into(), expected: 3 }).await.unwrap_err().to_string();
        assert!(err.contains("now holds 4") && err.contains("Nothing was deleted"), "{err}");
        assert_eq!(m.folder("Trash", |f| f.msgs.len()), 4);
        assert!(m.with(|g| g.write_log.is_empty()), "refused before any write");
        assert_eq!(st.count().unwrap(), 5, "and nothing was removed here");
        // with the right number it empties the server folder and removes the local copies of that folder's mail
        run_on_session(&st, &mut s, "acct", ".", &Action::Empty { folder: "Trash".into(), expected: 4 }).await.unwrap();
        assert_eq!(m.folder("Trash", |f| f.msgs.len()), 0);
        assert_eq!(m.folder("INBOX", |f| f.msgs.len()), 2, "the Inbox is untouched");
        assert_eq!(st.count().unwrap(), 2, "the three synced Trash messages are gone from this Mac too");
    }

    fn inbox_ids(st: &Store) -> Vec<i64> {
        use mail_core::sidebar::Scope;
        st.list_scope(&Scope::Remote { account: "acct".into(), folder: "INBOX".into(), tree: false }, 0, 50).unwrap().into_iter().map(|r| r.id).collect()
    }

    #[tokio::test]
    async fn a_read_mark_made_here_reaches_the_server_and_survives_a_sync_before_it() {
        let (m, st) = (Mock::start(vec![inbox(3)]).await, store("markread"));
        sync(&m, &st).await; // messages 1 and 3 unread, 2 read
        let ids = inbox_ids(&st);
        let unread = |m: &Mock| m.folder("INBOX", |f| f.msgs.iter().filter(|x| !x.flags.contains("\\Seen")).map(|x| x.uid).collect::<Vec<_>>());
        assert_eq!(unread(&m), [1, 3]);
        // the user reads one of the unread messages (marking an already read one changes nothing, so the first that changes is unread)
        let target = ids.iter().copied().find(|id| st.set_seen(*id, true).unwrap() == 1).expect("an unread message");
        assert_eq!(st.pending_flags("acct").unwrap().len(), 1);
        // a sync before the flush: the server still says unread, but the local mark stays
        let before = st.remote_flags("acct", "INBOX").unwrap();
        let r = sync(&m, &st).await;
        assert_eq!(st.remote_flags("acct", "INBOX").unwrap(), before, "the sync does not undo the user's change: {r:?}");
        assert_eq!(st.pending_flags("acct").unwrap().len(), 1);
        // the flush tells the server, with one STORE, and empties the queue
        let mut s = m.connect().await;
        m.with(|g| g.write_log.clear());
        assert_eq!(crate::actions::flush_on_session(&st, &mut s, "acct").await.unwrap(), 1);
        assert!(st.pending_flags("acct").unwrap().is_empty());
        let log = m.with(|g| g.write_log.clone());
        assert!(log.len() == 1 && log[0].contains("UID STORE") && log[0].contains("+FLAGS.SILENT (\\Seen)"), "{log:?}");
        assert_eq!(unread(&m).len(), 1, "one fewer unread on the server");
        // nothing queued: nothing is sent
        m.with(|g| g.write_log.clear());
        assert_eq!(crate::actions::flush_on_session(&st, &mut s, "acct").await.unwrap(), 0);
        assert!(m.with(|g| g.write_log.is_empty()));
        // and back to unread
        st.set_seen(target, false).unwrap();
        crate::actions::flush_on_session(&st, &mut s, "acct").await.unwrap();
        assert_eq!(unread(&m).len(), 2);
        assert!(m.with(|g| g.write_log.last().unwrap().contains("-FLAGS.SILENT (\\Seen)")));
    }

    #[tokio::test]
    async fn the_receipt_keyword_is_sent_and_a_keyword_set_elsewhere_is_seen_here() {
        let (m, st) = (Mock::start(vec![inbox(2)]).await, store("mdnkw"));
        sync(&m, &st).await;
        let id = inbox_ids(&st)[0];
        assert_eq!(st.set_flag_bit(id, mail_core::MDNSENT, "$MDNSent", true).unwrap(), 1);
        let mut s = m.connect().await;
        crate::actions::flush_on_session(&st, &mut s, "acct").await.unwrap();
        assert!(m.folder("INBOX", |f| f.msgs.iter().any(|x| x.flags.contains("$MDNSent"))), "the keyword is on the server");
        // another client sets it on the other message: the next sync shows it here
        m.folder("INBOX", |f| { let i = f.msgs.iter().position(|x| !x.flags.contains("$MDNSent")).unwrap(); f.msgs[i].flags = format!("{} $MDNSent", f.msgs[i].flags).trim().to_string(); f.touch(); });
        sync(&m, &st).await;
        let with: usize = st.remote_flags("acct", "INBOX").unwrap().values().filter(|f| **f & mail_core::MDNSENT != 0).count();
        assert_eq!(with, 2);
    }

    #[tokio::test]
    async fn star_forwarded_junk_and_tags_travel_both_ways() {
        let (m, st) = (Mock::start(vec![inbox(2)]).await, store("kw"));
        sync(&m, &st).await;
        let id = inbox_ids(&st)[0];
        st.set_flag_bit(id, mail_core::FLAGGED, "\\Flagged", true).unwrap();
        st.set_flag_bit(id, mail_core::FORWARDED, "$Forwarded", true).unwrap();
        st.set_junk(id, true).unwrap();
        st.set_keyword(id, "$label1", true).unwrap();
        let mut s = m.connect().await;
        crate::actions::flush_on_session(&st, &mut s, "acct").await.unwrap();
        let on_server = m.folder("INBOX", |f| f.msgs.iter().find(|x| x.flags.contains("$label1")).map(|x| x.flags.clone())).expect("the tag reached the server");
        for want in ["\\Flagged", "$Forwarded", "$Junk", "$label1"] { assert!(on_server.contains(want), "{want} in {on_server}"); }
        assert!(!on_server.contains("$NotJunk"));
        assert_eq!(st.keywords_of(id).unwrap(), ["$label1"]);
        // not junk again: $Junk goes, $NotJunk is set
        st.set_junk(id, false).unwrap();
        crate::actions::flush_on_session(&st, &mut s, "acct").await.unwrap();
        let on_server = m.folder("INBOX", |f| f.msgs.iter().find(|x| x.flags.contains("$label1")).map(|x| x.flags.clone())).unwrap();
        assert!(!on_server.contains("$Junk") && on_server.contains("$NotJunk"), "{on_server}");
        // another client changes tags: the next sync shows them here, and a tag removed there goes away here
        m.folder("INBOX", |f| { for x in f.msgs.iter_mut() { x.flags = x.flags.replace("$label1", "$label3"); } f.touch(); });
        sync(&m, &st).await;
        assert_eq!(st.keywords_of(id).unwrap(), ["$label3", "$notjunk"]);
        let f = st.remote_flags("acct", "INBOX").unwrap().values().copied().fold(0, |a, b| a | b);
        assert!(f & mail_core::FORWARDED != 0 && f & mail_core::JUNK == 0 && f & mail_core::FLAGGED != 0);
    }

    #[tokio::test]
    async fn a_keyword_the_server_does_not_keep_is_still_sent_the_user_is_told_and_the_next_sync_shows_the_truth() {
        // like a server seen in the wild: it lists `Junk` (no dollar sign), `$Label1`..., and forgets every other keyword while saying OK
        let (m, st) = (Mock::start(vec![inbox(2)]).await, store("notkept"));
        m.with(|s| s.permanent = Some(vec!["Junk".into(), "$Label1".into()]));
        sync(&m, &st).await;
        let id = inbox_ids(&st)[0];
        st.set_junk(id, true).unwrap();
        st.set_keyword(id, "$label1", true).unwrap();
        st.set_keyword(id, "$label4", true).unwrap();
        let mut s = m.connect().await;
        let f = crate::actions::flush_noted(&st, &mut s, "acct").await.unwrap();
        let mut not_kept = f.not_kept.clone(); not_kept.sort();
        assert_eq!(not_kept, ["$Junk", "$label4"], "named once each; $label1 matches $Label1 without regard to case");
        let log = m.with(|g| g.write_log.join(" | "));
        assert!(log.contains("($Junk)") && log.contains("($label4)"), "the standard keyword is sent as the spec says: {log}");
        assert!(st.pending_flags("acct").unwrap().is_empty());
        m.folder("INBOX", |f| f.touch());
        sync(&m, &st).await;
        let bits = st.remote_flags("acct", "INBOX").unwrap().values().fold(0, |a, b| a | b);
        assert_eq!(bits & mail_core::JUNK, 0, "the server forgot it, so it is not junk here either (understood)");
        assert!(!st.keywords_of(id).unwrap().contains(&"$label4".to_string()));
        // a junk mark another client set with the server's spelling is read as junk
        m.folder("INBOX", |f| { f.msgs[0].flags = "Junk".into(); f.touch(); });
        sync(&m, &st).await;
        assert!(st.remote_flags("acct", "INBOX").unwrap().values().any(|f| f & mail_core::JUNK != 0));
    }

    #[tokio::test]
    async fn a_created_junk_or_archive_folder_gets_its_role_from_the_server_when_it_can_say_so_and_here_when_it_cannot() {
        use crate::actions::{run_on_session, Action};
        for special in [true, false] {
            let (m, st) = (Mock::start(vec![inbox(1)]).await, store(&format!("mkrole{special}")));
            m.with(|s| s.create_special_use = special);
            sync(&m, &st).await;
            let mut s = m.connect().await;
            run_on_session(&st, &mut s, "acct", "/", &Action::CreateRole { name: "Junk".into(), role: "junk".into() }).await.unwrap();
            run_on_session(&st, &mut s, "acct", "/", &Action::CreateRole { name: "Archive".into(), role: "archive".into() }).await.unwrap();
            let log = m.with(|g| g.write_log.clone());
            assert_eq!(log.iter().any(|c| c.contains("(USE (")), special, "{log:?}");
            let roles = st.role_folders().unwrap();
            let has = |r: mail_core::sidebar::Role, n: &str| roles.get(&r).is_some_and(|v| v.iter().any(|(a, f)| a == "acct" && f == n));
            assert!(has(mail_core::sidebar::Role::Junk, "Junk") && has(mail_core::sidebar::Role::Archive, "Archive"), "special={special}: {roles:?}");
            // and a move to the new Junk folder is now planned
            let id = inbox_ids(&st)[0];
            let p = st.plan_move(&[id], None, &mail_core::msgmove::Dest::Role(mail_core::sidebar::Role::Junk)).unwrap();
            assert_eq!(p.moves.len(), 1);
            assert_eq!(p.moves[0].to, "Junk");
        }
    }

    #[tokio::test]
    async fn mark_as_junk_reaches_the_server_before_the_move_and_the_move_carries_it() {
        use crate::actions::{run_actions_on, Action};
        let (m, st) = (Mock::start(vec![inbox(3), Folder::new("Junk", 1)]).await, store("junkmove"));
        sync(&m, &st).await;
        let id = inbox_ids(&st)[0];
        let uid = st.remote_copies(id).unwrap()[0].2;
        st.set_junk(id, true).unwrap();
        let mv = |from: &str, to: &str| vec![Action::MoveMessages { from: from.into(), to: to.into(), uids: vec![uid] }];
        let mut s = m.connect().await;
        run_actions_on(&st, &mut s, "acct", "/", &mv("INBOX", "Junk")).await.unwrap();
        let in_junk = m.folder("Junk", |f| f.msgs.iter().map(|x| x.flags.clone()).collect::<Vec<_>>());
        assert!(in_junk.len() == 1 && in_junk[0].contains("$Junk") && !in_junk[0].contains("$NotJunk"), "{in_junk:?}");
        assert!(m.folder("INBOX", |f| f.msgs.len()) == 2);
        // not junk: the flags change, and it goes back to the inbox
        sync(&m, &st).await;
        let (jid, juid) = { let c = st.remote_copies(id).unwrap(); (id, c.iter().find(|c| c.1 == "Junk").unwrap().2) };
        st.set_junk(jid, false).unwrap();
        run_actions_on(&st, &mut s, "acct", "/", &[Action::MoveMessages { from: "Junk".into(), to: "INBOX".into(), uids: vec![juid] }]).await.unwrap();
        let back = m.folder("INBOX", |f| f.msgs.iter().filter(|x| x.flags.contains("$NotJunk")).map(|x| x.flags.clone()).collect::<Vec<_>>());
        assert!(back.len() == 1 && !back[0].contains("$Junk "), "{back:?}");
        assert!(!back[0].split_whitespace().any(|w| w == "$Junk"), "{back:?}");
        assert!(m.folder("Junk", |f| f.msgs.is_empty()));
    }

    #[tokio::test]
    async fn moving_and_deleting_messages_touch_exactly_the_chosen_uids_with_or_without_move_and_uidplus() {
        use crate::actions::{run_on_session, Action};
        for (mv, uidplus) in [(true, true), (false, true), (false, false)] {
            let mut work = Folder::new("Work", 1);
            work.add(email(50), "");
            let (m, st) = (Mock::start(vec![inbox(5), Folder::new("Trash", 1), work]).await, store(&format!("mv{mv}{uidplus}")));
            m.with(|s| { s.mv = mv; s.uidplus = uidplus; });
            sync(&m, &st).await;
            let mut s = m.connect().await;
            let before: Vec<u32> = m.folder("INBOX", |f| f.msgs.iter().map(|x| x.uid).collect());
            let said = run_on_session(&st, &mut s, "acct", "/", &Action::MoveMessages { from: "INBOX".into(), to: "Trash".into(), uids: vec![2, 4] }).await.unwrap();
            assert!(said.contains("Moved 2"), "{said}");
            let (inbox_left, trash): (Vec<u32>, usize) = (m.folder("INBOX", |f| f.msgs.iter().map(|x| x.uid).collect()), m.folder("Trash", |f| f.msgs.len()));
            assert_eq!((inbox_left.clone(), trash), (vec![1, 3, 5], 2), "mv={mv} uidplus={uidplus} before={before:?} {:?}", m.with(|g| g.write_log.clone()));
            let log = m.with(|g| g.write_log.clone());
            assert!(log.iter().any(|c| c.contains(if mv { "UID MOVE 2,4" } else { "UID COPY 2,4" })), "{log:?}");
            assert!(log.iter().all(|c| !c.contains("1:*") && !c.trim_end().ends_with("EXPUNGE") || !uidplus), "{log:?}");
            // here: the two are no longer in INBOX, but the messages are kept
            let ids = inbox_ids(&st);
            let there = st.remote_flags("acct", "INBOX").unwrap();
            assert!(!there.contains_key(&2) && !there.contains_key(&4) && there.len() == 3, "{there:?}");
            assert!(ids.len() >= 3 && st.raw(ids[0]).is_ok());
            // a purge: for good, only these
            let said = run_on_session(&st, &mut s, "acct", "/", &Action::PurgeMessages { folder: "INBOX".into(), uids: vec![5] }).await.unwrap();
            assert!(said.contains("1 message"), "{said}");
            let left: Vec<u32> = m.folder("INBOX", |f| f.msgs.iter().map(|x| x.uid).collect());
            assert_eq!(left, vec![1, 3], "mv={mv} uidplus={uidplus}");
            assert!(!st.remote_flags("acct", "INBOX").unwrap().contains_key(&5));
        }
    }

    #[tokio::test]
    async fn emptying_removes_exactly_the_listed_messages_when_the_server_can_and_says_so_when_it_cannot() {
        for uidplus in [true, false] {
            let mut trash = Folder::new("Trash", 300);
            for i in 1..=5 { trash.add(email(60 + i), ""); }
            trash.msgs.remove(2); // a hole in the UIDs: 1,2,4,5
            let (m, st) = (Mock::start(vec![inbox(1), trash]).await, store(if uidplus { "uidexp" } else { "plainexp" }));
            m.with(|s| s.uidplus = uidplus);
            let mut s = m.connect().await;
            run_on_session(&st, &mut s, "acct", ".", &Action::Empty { folder: "Trash".into(), expected: 4 }).await.unwrap();
            assert_eq!(m.folder("Trash", |f| f.msgs.len()), 0);
            let log = m.with(|g| g.write_log.clone());
            assert!(log.iter().any(|c| c.contains("UID STORE 1:2,4:5 +FLAGS.SILENT")), "the UIDs the server listed, as short ranges: {log:?}");
            let plain = log.iter().any(|c| c.ends_with(" EXPUNGE") && !c.contains("UID"));
            let by_uid = log.iter().any(|c| c.contains("UID EXPUNGE 1:2,4:5"));
            assert_eq!((by_uid, plain), (uidplus, !uidplus), "UIDPLUS={uidplus}: {log:?}");
        }
    }

    #[tokio::test]
    async fn deleting_a_folder_takes_the_folders_inside_it_too_deepest_first() {
        let mut work = Folder::new("Work", 300); work.add(email(71), "");
        let mut plans = Folder::new("Work/Plans", 301); plans.add(email(72), ""); plans.add(email(73), "");
        let mut deep = Folder::new("Work/Plans/2024", 302); deep.add(email(74), "");
        let mut near = Folder::new("Work2", 303); near.add(email(75), ""); // starts with "Work" but is not inside it
        let (m, st) = (Mock::start(vec![inbox(1), work, plans, deep, near]).await, store("deltree"));
        m.with(|s| s.delimiter = "/".into());
        sync(&m, &st).await;
        assert_eq!(st.count().unwrap(), 6);
        let mut s = m.connect().await;
        assert_eq!(crate::actions::count_tree(&mut s, "Work").await.unwrap(), 4, "1 + 2 + 1, not Work2");
        // the user was shown 3 (it changed since): nothing is deleted
        let err = run_on_session(&st, &mut s, "acct", "/", &Action::Delete { folder: "Work".into(), expected: 3 }).await.unwrap_err().to_string();
        assert!(err.contains("now holds 4") && err.contains("Nothing was deleted"), "{err}");
        assert_eq!(m.with(|g| g.folders.len()), 5);
        assert!(m.with(|g| g.write_log.is_empty()));
        run_on_session(&st, &mut s, "acct", "/", &Action::Delete { folder: "Work".into(), expected: 4 }).await.unwrap();
        let left: Vec<String> = m.with(|g| g.folders.iter().map(|f| f.name.clone()).collect());
        assert_eq!(left, ["INBOX", "Work2"]);
        let order: Vec<String> = m.with(|g| g.write_log.iter().map(|c| c.split_whitespace().nth(2).unwrap_or("").trim_matches('"').to_string()).collect());
        assert_eq!(order, ["Work/Plans/2024", "Work/Plans", "Work"], "children first");
        let listed: Vec<String> = st.listed_folders("acct").unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(listed, ["INBOX", "Work2"]);
        assert_eq!(st.count().unwrap(), 2, "the four messages of the three folders are gone from this Mac; Work2 and the Inbox stay");
    }

    #[tokio::test]
    async fn deleting_a_folder_removes_it_here_and_there_and_checks_the_count() {
        let mut gone = Folder::new("Gone", 300);
        gone.add(email(31), ""); gone.add(email(32), "");
        let (m, st) = (Mock::start(vec![inbox(2), gone]).await, store("delfolder"));
        sync(&m, &st).await;
        let mut s = m.connect().await;
        let err = run_on_session(&st, &mut s, "acct", "/", &Action::Delete { folder: "Gone".into(), expected: 1 }).await.unwrap_err().to_string();
        assert!(err.contains("now holds 2"), "{err}");
        assert!(m.with(|g| g.folders.iter().any(|f| f.name == "Gone")), "refused: the folder is still there");
        run_on_session(&st, &mut s, "acct", "/", &Action::Delete { folder: "Gone".into(), expected: 2 }).await.unwrap();
        assert!(!m.with(|g| g.folders.iter().any(|f| f.name == "Gone")));
        let listed: Vec<String> = st.listed_folders("acct").unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(listed, ["INBOX"], "the folder list is read again");
        assert_eq!(st.count().unwrap(), 2);
    }

    #[tokio::test]
    async fn renaming_and_creating_folders_keep_the_local_list_in_step() {
        let mut work = Folder::new("Work", 300); work.add(email(41), "");
        let mut plans = Folder::new("Work.Plans", 301); plans.add(email(42), "");
        let (m, st) = (Mock::start(vec![inbox(1), work, plans]).await, store("rename"));
        m.with(|s| s.delimiter = ".".into());
        sync(&m, &st).await;
        let mut s = m.connect().await;
        run_on_session(&st, &mut s, "acct", ".", &Action::Rename { from: "Work".into(), to: "Jobs".into() }).await.unwrap();
        let mut names: Vec<String> = st.listed_folders("acct").unwrap().into_iter().map(|f| f.name).collect();
        names.sort();
        assert_eq!(names, ["INBOX", "Jobs", "Jobs.Plans"]);
        assert!(st.flags_of("acct", "Jobs.Plans", 1).unwrap().is_some(), "the messages followed their folder");
        // the next sync does not download them again
        let r = sync(&m, &st).await;
        assert_eq!(r.added, 0, "{r:?}");
        run_on_session(&st, &mut s, "acct", ".", &Action::Create { name: "Jobs.New".into() }).await.unwrap();
        let names: Vec<String> = st.listed_folders("acct").unwrap().into_iter().map(|f| f.name).collect();
        assert!(names.contains(&"Jobs.New".to_string()));
        let err = run_on_session(&st, &mut s, "acct", ".", &Action::Create { name: "Jobs.New".into() }).await.unwrap_err().to_string();
        assert!(err.contains("exists") || err.contains("ALREADYEXISTS"), "the server's refusal is shown: {err}");
    }

    #[tokio::test]
    async fn a_pass_reads_the_storage_quota_when_the_server_has_one() {
        let (m, st) = (Mock::start(vec![inbox(2)]).await, store("quota"));
        sync(&m, &st).await;
        assert_eq!(st.quota("acct").unwrap(), None, "a server without QUOTA: nothing stored, nothing asked");
        m.with(|s| s.quota = Some((1_800_000, 2_000_000)));
        sync(&m, &st).await;
        assert_eq!(st.quota("acct").unwrap(), Some((1_800_000, 2_000_000)));
        m.with(|s| s.quota = Some((1_900_000, 2_000_000)));
        sync(&m, &st).await;
        assert_eq!(st.quota("acct").unwrap(), Some((1_900_000, 2_000_000)), "the latest figure replaces the old one");
        assert!(m.with(|g| g.write_log.is_empty()));
    }

    #[tokio::test]
    async fn the_engine_reports_the_quota_after_a_pass() {
        let (m, st) = (Mock::start(vec![inbox(1)]).await, store("quotaev"));
        m.with(|s| s.quota = Some((100, 1000)));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
        let cfg = Settings { full_sync_every: Duration::from_secs(3600), idle_max: Duration::from_secs(3600), ..Default::default() };
        let (a, s) = (acct(), m.connect().await);
        let session = async { let mut synced = false; run_session(&st, &a, s, &cfg, &mut stop_rx, &tx, &mut synced).await.unwrap(); };
        let driver = async {
            loop { if let Event::Quota { used_kb, limit_kb, .. } = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap() { assert_eq!((used_kb, limit_kb), (100, 1000)); break; } }
            stop_tx.send(true).unwrap();
        };
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(session, driver) }).await.unwrap();
    }

    // ------------------------------------------------------------ CONDSTORE: an unchanged folder costs no fetch

    async fn quiet_pass(m: &Mock, st: &Store, quiet: Option<Duration>) -> SyncStats {
        let mut s = m.connect().await;
        let r = crate::sync::sync_account_opts(st, &mut s, &acct(), &mut |_, _, _| {}, quiet).await.unwrap();
        let _ = s.logout().await;
        r
    }

    #[tokio::test]
    async fn without_condstore_a_quiet_pass_skips_unchanged_folders_for_a_limited_time_and_never_misses_mail_or_deletions() {
        let hour = Some(Duration::from_secs(3600));
        let mut other = Folder::new("Other", 200);
        for i in 1..=3 { other.add(email(40 + i), ""); }
        let (m, st) = (Mock::start(vec![inbox(4), other]).await, store("quiet"));
        let first = quiet_pass(&m, &st, hour).await;
        assert_eq!((first.added, first.skipped_unchanged), (7, 0), "nothing is known yet: everything is read");
        m.with(|s| s.fetch_log.clear());
        let quiet = quiet_pass(&m, &st, hour).await;
        assert_eq!((quiet.folders, quiet.skipped_unchanged, quiet.fetched), (2, 2, 0));
        assert!(m.with(|s| s.fetch_log.is_empty()), "no UID FETCH at all: {:?}", m.with(|s| s.fetch_log.clone()));
        // new mail: seen at once
        m.folder("Other", |f| { f.add(email(90), ""); });
        let r = quiet_pass(&m, &st, hour).await;
        assert_eq!((r.added, r.skipped_unchanged), (1, 1), "only the changed folder is read");
        // a deletion on the server: seen at once (EXISTS dropped)
        m.folder("INBOX", |f| { f.msgs.remove(0); });
        let r = quiet_pass(&m, &st, hour).await;
        assert_eq!((r.expunged, r.skipped_unchanged), (1, 1));
        // a flag change alone is what a quiet pass may miss, for at most the stated time ...
        m.folder("Other", |f| { f.msgs[0].flags = "\\Seen".into(); });
        let r = quiet_pass(&m, &st, hour).await;
        assert_eq!((r.flag_updates, r.skipped_unchanged), (0, 2), "not yet seen by a quiet pass");
        // ... never by a pass the user asked for ...
        let r = quiet_pass(&m, &st, None).await;
        assert_eq!((r.flag_updates, r.skipped_unchanged), (1, 0), "Sync Now reads everything");
        // ... and not once the last complete check is older than the limit
        m.folder("Other", |f| { f.msgs[1].flags = "\\Seen".into(); });
        let old = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - 7200;
        for f in ["INBOX", "Other"] { let (e, n, _) = st.folder_seen("acct", f).unwrap().unwrap(); st.set_folder_seen("acct", f, e, n, old).unwrap(); }
        let r = quiet_pass(&m, &st, hour).await;
        assert_eq!((r.flag_updates, r.skipped_unchanged), (1, 0), "checked two hours ago: read again");
        assert_eq!(quiet_pass(&m, &st, Some(Duration::ZERO)).await.skipped_unchanged, 0, "a zero limit never skips");
    }

    #[tokio::test]
    async fn with_condstore_an_unchanged_folder_is_not_fetched_again_and_every_change_is_still_seen() {
        let mut other = Folder::new("Other", 200);
        for i in 1..=3 { other.add(email(40 + i), ""); }
        let (m, st) = (Mock::start(vec![inbox(5), other]).await, store("condstore"));
        m.with(|s| s.condstore = true);
        let first = sync(&m, &st).await;
        assert_eq!((first.added, first.skipped_unchanged), (8, 0), "the first pass reads everything");
        m.with(|s| s.fetch_log.clear());
        // nothing changed: both folders are proved unchanged by their HIGHESTMODSEQ, no UID FETCH at all
        let quiet = sync(&m, &st).await;
        assert_eq!((quiet.folders, quiet.skipped_unchanged, quiet.fetched, quiet.flag_updates), (2, 2, 0, 0));
        assert!(m.with(|s| s.fetch_log.is_empty()), "nothing was asked for: {:?}", m.with(|s| s.fetch_log.clone()));
        // a flag changed on the server: only that folder is read, and the change arrives
        m.folder("Other", |f| { f.msgs[1].flags = "\\Seen".into(); f.touch(); });
        let flag = sync(&m, &st).await;
        assert_eq!((flag.skipped_unchanged, flag.flag_updates), (1, 1));
        assert_eq!(st.flags_of("acct", "Other", 2).unwrap(), Some(SEEN));
        // a deletion on the server (kept here) and new mail
        m.folder("INBOX", |f| { f.msgs.remove(0); f.touch(); });
        m.deliver("INBOX", email(99));
        let more = sync(&m, &st).await;
        assert_eq!((more.expunged, more.added), (1, 1), "{more:?}");
        // and after that it is quiet again
        let again = sync(&m, &st).await;
        assert_eq!(again.skipped_unchanged, 2, "{again:?}");
        assert!(m.with(|s| s.write_log.is_empty()));
    }

    #[tokio::test]
    async fn with_condstore_a_big_folder_costs_only_what_changed_and_deletions_are_still_found() {
        let (m, st) = (Mock::start(vec![inbox(60)]).await, store("changedsince"));
        m.with(|s| s.condstore = true);
        quiet_pass(&m, &st, None).await;
        m.with(|s| s.fetch_log.clear());
        // one flag changes, one message is deleted: nothing else is named by the server
        m.folder("INBOX", |f| {
            f.modseq += 1; let ms = f.modseq;
            let i = f.msgs.iter().position(|x| x.uid == 7).unwrap(); f.msgs[i].flags = "\\Seen".into(); f.msgs[i].modseq = ms;
            f.msgs.retain(|x| x.uid != 3); f.modseq += 1;
        });
        let s2 = quiet_pass(&m, &st, None).await;
        assert_eq!((s2.flag_updates, s2.expunged), (1, 1), "{s2:?}");
        let log = m.with(|s| s.fetch_log.clone());
        assert!(log.iter().any(|l| l.contains("CHANGEDSINCE")), "{log:?}");
        let flags = st.remote_flags("acct", "INBOX").unwrap();
        assert!(!flags.contains_key(&3) && flags[&7] & mail_core::SEEN != 0 && flags.len() == 59);
        // a deletion together with a new message (the count alone would not show it)
        m.folder("INBOX", |f| { f.msgs.retain(|x| x.uid != 5); f.modseq += 1; });
        m.deliver("INBOX", email(99));
        let s3 = quiet_pass(&m, &st, None).await;
        assert_eq!((s3.expunged, s3.added), (1, 1), "{s3:?}");
        assert!(!st.remote_flags("acct", "INBOX").unwrap().contains_key(&5));
        // the same final state as a pass that reads every flag (no CONDSTORE number to go by)
        let (m2, st2) = (Mock::start(vec![inbox(60)]).await, store("changedsince-plain"));
        quiet_pass(&m2, &st2, None).await;
        m2.folder("INBOX", |f| { let i = f.msgs.iter().position(|x| x.uid == 7).unwrap(); f.msgs[i].flags = "\\Seen".into(); f.msgs.retain(|x| x.uid != 3 && x.uid != 5); f.touch(); });
        m2.deliver("INBOX", email(99));
        quiet_pass(&m2, &st2, None).await;
        assert_eq!(st.remote_flags("acct", "INBOX").unwrap(), st2.remote_flags("acct", "INBOX").unwrap(), "CHANGEDSINCE gives exactly what the full read gives");
    }

    fn three() -> Vec<Folder> { let mut a = Folder::new("Archive", 1); a.add(email(70), "\\Seen"); let mut w = Folder::new("Work", 1); w.add(email(80), ""); vec![inbox(3), a, w] }

    #[tokio::test]
    async fn list_status_lets_a_pass_skip_opening_folders_that_did_not_change_and_finds_every_change() {
        let hour = Some(Duration::from_secs(3600));
        for condstore in [true, false] {
            let run = |ls: bool| async move {
                let (m, st) = (Mock::start(three()).await, store(&format!("ls{condstore}{ls}")));
                m.with(|s| { s.condstore = condstore; s.liststatus = ls; });
                quiet_pass(&m, &st, hour).await;
                let first = m.with(|s| std::mem::take(&mut s.opened));
                quiet_pass(&m, &st, hour).await;
                let quiet = m.with(|s| std::mem::take(&mut s.opened));
                // new mail in Work, a message deleted from Archive
                m.deliver("Work", email(81));
                m.folder("Archive", |f| { f.msgs.clear(); f.modseq += 1; f.touch(); });
                let stats = quiet_pass(&m, &st, hour).await;
                let changed = m.with(|s| std::mem::take(&mut s.opened));
                let mut flags: Vec<(String, Vec<(u32, u8)>)> = ["INBOX", "Archive", "Work"].iter().map(|f| { let mut v: Vec<(u32, u8)> = st.remote_flags("acct", f).unwrap().into_iter().collect(); v.sort(); (f.to_string(), v) }).collect();
                flags.sort();
                (first, quiet, changed, stats.added, stats.expunged, flags)
            };
            let (with, without) = (run(true).await, run(false).await);
            assert_eq!(with.0.len(), 3, "the first pass opens everything: {:?}", with.0);
            assert!(with.1.is_empty(), "LIST-STATUS (condstore={condstore}): nothing changed, nothing opened: {:?}", with.1);
            assert_eq!(without.1.len(), 3, "without LIST-STATUS every folder is opened to find out");
            let mut c = with.2.clone(); c.sort();
            assert_eq!(c, ["Archive", "Work"], "only the folders that changed are opened: {:?}", with.2);
            assert_eq!((with.3, with.4), (1, 1), "the new mail and the deletion are found");
            assert_eq!((with.3, with.4, &with.5), (without.3, without.4, &without.5), "the same result as opening every folder");
        }
    }

    #[tokio::test]
    async fn without_condstore_every_pass_reads_every_folder_as_before() {
        let (m, st) = (Mock::start(vec![inbox(3)]).await, store("nocondstore"));
        sync(&m, &st).await;
        m.with(|s| s.fetch_log.clear());
        let r = sync(&m, &st).await;
        assert_eq!(r.skipped_unchanged, 0);
        assert!(!m.with(|s| s.fetch_log.is_empty()), "no CONDSTORE number: the flags are read again");
    }

    #[tokio::test]
    async fn a_changed_uidvalidity_is_never_skipped() {
        let (m, st) = (Mock::start(vec![inbox(3)]).await, store("condval"));
        m.with(|s| s.condstore = true);
        sync(&m, &st).await;
        m.folder("INBOX", |f| { f.validity = 999; f.touch(); });
        let r = sync(&m, &st).await;
        assert_eq!((r.skipped_unchanged, r.reset_folders), (0, 1), "{r:?}");
    }

    #[tokio::test]
    async fn the_pipeline_does_not_prepare_a_message_the_store_already_has() {
        let (m, st) = (Mock::start(vec![inbox(20)]).await, store("dupes"));
        let first = sync(&m, &st).await;
        assert_eq!((first.added, first.duplicates, st.prepared_count()), (20, 0, 20));
        // the same mail arrives again through another account: stored once, located twice, and not parsed or compressed again
        let mut second = acct();
        second.id = "acct2".into();
        let mut s = m.connect().await;
        let r = sync_account(&st, &mut s, &second).await.unwrap();
        assert_eq!((r.added, r.duplicates, r.fetched), (0, 20, 20), "{r:?}");
        assert_eq!(st.prepared_count(), 20, "no message of the second pass was prepared");
        assert_eq!(st.count().unwrap(), 20, "one copy of each");
        for uid in 1..=20 { assert!(st.flags_of("acct2", "INBOX", uid).unwrap().is_some(), "uid {uid} is located for the second account"); }
        // every message still reads back exactly
        let (ok, bad) = st.verify_all(|_, _| {}).unwrap();
        assert_eq!((ok, bad.len()), (20, 0));
        // a mixed batch: 5 new messages among 20 known ones
        for n in 21..=25 { m.deliver("INBOX", email(n)); }
        let mut s = m.connect().await;
        let r = sync_account(&st, &mut s, &second).await.unwrap();
        assert_eq!((r.added, r.duplicates), (5, 0), "{r:?}");
        assert_eq!(st.prepared_count(), 25, "only the five new ones were prepared");
    }
}
