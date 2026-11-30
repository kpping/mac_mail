//! UI-independent mail core: MIME decoding + hybrid SQLite/file store with FTS5 search.
pub mod accounts_file;
pub mod compose;
pub mod emlx;
pub mod headers;
pub mod html_text;
pub mod ingest;
pub mod folderops;
pub mod msgmove;
pub mod props;
pub mod manage;
pub mod mdn;
pub mod mbox;
pub mod quotes;
pub mod render;
pub mod sidebar;
pub mod textnorm;
pub mod web;
pub use rusqlite;

use mail_parser::MessageParser;
use rusqlite::{params, Connection};
use std::{fs, path::PathBuf};

/// IMAP system flags, as a bitmask (kept per server location: each folder copy has its own flags).
pub const SEEN: u8 = 1;
pub const ANSWERED: u8 = 2;
pub const FLAGGED: u8 = 4;
pub const DELETED: u8 = 8;
pub const DRAFT: u8 = 16;
/// The keyword `$MDNSent`: a read receipt was answered (sent, or declined) for this message, by any client.
pub const MDNSENT: u8 = 32;
/// The keyword `$Forwarded`: the message was forwarded (by this or another client).
pub const FORWARDED: u8 = 64;
/// The keyword `$Junk`: marked as junk. (`$NotJunk` is kept as an ordinary keyword.)
pub const JUNK: u8 = 128;

/// A change the user makes to a message's flags (written to every server copy and queued for the server).
#[derive(Clone, Debug, PartialEq)]
pub enum Mark { Seen(bool), Flagged(bool), Answered(bool), Forwarded(bool), Junk(bool), Keyword(String, bool) }

/// Messages whose compressed size exceeds this go to a content-addressed file instead of SQLite.
const INLINE_MAX: usize = 64 * 1024;
/// Attachment bodies at least this big (as encoded in the message) are stored once, by content hash.
const PART_MIN: usize = 16 * 1024;
/// Cap on indexed body text per message (keeps the trigram index small).
const INDEX_MAX: usize = 64 * 1024;

pub struct Store {
    db: Connection,
    dir: PathBuf,
    blobs: PathBuf,
    prepared: std::sync::Arc<std::sync::atomic::AtomicU64>,
    parts: PathBuf,
}

#[derive(Debug, Clone)]
pub struct AccountTrust {
    pub pin_sha256: Option<Vec<u8>>,
    /// Best TLS level ever seen: 0 secure, 1 degraded, 2 insecure.
    pub baseline_level: i64,
    /// "rustls" or "openssl": the best backend ever needed.
    pub backend: String,
    pub allow_insecure: bool,
    /// Pinned certificate of the OUTGOING server, when it differs from the incoming one (None = SMTP uses `pin_sha256`).
    pub smtp_pin_sha256: Option<Vec<u8>>,
}

/// What "Edit Connection" changes. The account id (key of mail, folders and credentials) never changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionEdit {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Outgoing server; None = sending not configured.
    pub smtp: Option<SmtpSettings>,
    /// OAuth accounts only (public app registration id, not a secret). Ignored for password accounts.
    pub oauth_client_id: String,
}

fn valid_host(h: &str) -> bool {
    !h.is_empty() && h.len() <= 253 && h.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ':') && !h.starts_with('.') && !h.starts_with('-')
}

impl ConnectionEdit {
    /// Trim and check what the user typed. The message names the field.
    pub fn checked(mut self) -> Result<Self, String> {
        self.host = self.host.trim().to_ascii_lowercase();
        self.username = self.username.trim().to_string();
        self.oauth_client_id = self.oauth_client_id.trim().to_string();
        if !valid_host(&self.host) { return Err("Incoming server: enter a host name such as imap.example.com (letters, digits, dots, dashes)".into()); }
        if self.port == 0 { return Err("Incoming port: enter a number from 1 to 65535".into()); }
        if self.username.is_empty() || self.username.chars().any(|c| c.is_control()) { return Err("User name: enter the login name".into()); }
        if let Some(m) = &mut self.smtp {
            m.host = m.host.trim().to_ascii_lowercase();
            if !valid_host(&m.host) { return Err("Outgoing server: enter a host name such as smtp.example.com".into()); }
            if m.port == 0 { return Err("Outgoing port: enter a number from 1 to 65535".into()); }
            if m.security != "implicit" && m.security != "starttls" { return Err("Outgoing security: use implicit (TLS) or starttls".into()); }
            m.username = m.username.take().map(|u| u.trim().to_string()).filter(|u| !u.is_empty() && *u != self.username);
        }
        Ok(self)
    }
}

/// A sidebar name typed by the user: trimmed, at most 60 characters, no control characters. Empty is allowed (= automatic).
pub fn clean_display_name(raw: &str) -> Result<String, String> {
    let n = raw.trim();
    if n.chars().any(|c| c.is_control()) { return Err("the name contains a control character".into()); }
    if n.chars().count() > 60 { return Err("the name is longer than 60 characters".into()); }
    Ok(n.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AccountRow {
    pub id: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub smtp: Option<SmtpSettings>,
    /// Address and display name used in From (defaults to the username when empty).
    pub from_addr: String,
    pub from_name: String,
    /// "password" (also when empty) or "oauth2".
    pub auth: String,
    /// For oauth2: "microsoft" or "google" (see `mail_sync::oauth`), and the app registration's client id (public, not a secret).
    pub oauth_provider: String,
    pub oauth_client_id: String,
    /// Name shown in the sidebar, set by the user ("Rename..."). Empty = the automatic short name.
    pub display_name: String,
}

/// Where and how to send. The password is the account's Keychain password.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpSettings {
    pub host: String,
    pub port: u16,
    /// "implicit" (TLS from the first byte, usually 465) or "starttls" (usually 587).
    pub security: String,
    /// None = same as the account username.
    pub username: Option<String>,
}

/// One line of the message list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub id: i64,
    pub from: String,
    pub subject: String,
    pub date: i64,
    pub size: i64,
    /// True if some server copy is not marked \\Seen. Archive-only mail counts as read.
    pub unread: bool,
    /// Flag bits of the message's server copies together (`FLAGGED`, `ANSWERED`, `FORWARDED`, `JUNK`; the others are 0).
    pub flags: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderInfo {
    pub name: String,
    pub count: i64,
    pub unread: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxItem {
    pub msg_id: i64,
    pub account: String,
    pub rcpts: Vec<String>,
    /// Failed attempts so far.
    pub attempts: i64,
    pub state: String,
    pub last_error: Option<String>,
    pub next_try: i64,
}

/// Seconds to wait before the next attempt after `failures` failed tries; None = give up (needs the user).
pub fn retry_delay(failures: i64) -> Option<i64> {
    match failures { 1 => Some(60), 2 => Some(300), 3 => Some(900), 4 => Some(3600), 5 => Some(4 * 3600), _ => None }
}

pub struct Hit {
    pub id: i64,
    pub subject: String,
}

#[derive(Default, Debug, Clone, Copy)]
pub struct ImportStats {
    pub seen: u64,
    pub added: u64,
    pub duplicates: u64,
    pub unparsable: u64,
}

impl Store {
    /// `dir` holds `mail.db` and `blobs/`.
    pub fn open(dir: &str) -> rusqlite::Result<Self> {
        let dir = PathBuf::from(dir);
        let _ = fs::create_dir_all(dir.join("blobs"));
        let _ = fs::create_dir_all(dir.join("parts"));
        let db = Connection::open(dir.join("mail.db"))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-8000; PRAGMA busy_timeout=5000;
             CREATE TABLE IF NOT EXISTS msg(
               id INTEGER PRIMARY KEY,
               hash BLOB NOT NULL UNIQUE,      -- blake3 of raw message: dedup key
               message_id TEXT, from_addr TEXT, subject TEXT,
               date INTEGER, mailbox TEXT, size INTEGER,
               raw BLOB);                      -- zstd, NULL when stored as a file
             CREATE INDEX IF NOT EXISTS msg_date ON msg(date);
             CREATE INDEX IF NOT EXISTS msg_mailbox_date ON msg(mailbox, date);
             CREATE INDEX IF NOT EXISTS msg_mid ON msg(message_id);
             -- large attachment bodies, stored once by content hash (files under parts/)
             CREATE TABLE IF NOT EXISTS part(hash BLOB PRIMARY KEY, size INTEGER NOT NULL) WITHOUT ROWID;
             -- splice points: put part `hash` back at byte `off` of the stored skeleton to rebuild the original message
             CREATE TABLE IF NOT EXISTS msg_part(
               msg_id INTEGER NOT NULL, off INTEGER NOT NULL, hash BLOB NOT NULL,
               PRIMARY KEY(msg_id, off)) WITHOUT ROWID;
             -- where each message lives on a server (one message can be in several folders)
             CREATE TABLE IF NOT EXISTS remote(
               account TEXT NOT NULL, folder TEXT NOT NULL, uid INTEGER NOT NULL, msg_id INTEGER NOT NULL,
               PRIMARY KEY(account, folder, uid));
             -- messages waiting to be sent. The message itself lives in `msg` (folder 'Outbox', then 'Sent').
             CREATE TABLE IF NOT EXISTS outbox(
               msg_id INTEGER PRIMARY KEY, account TEXT NOT NULL, rcpts TEXT NOT NULL,
               state TEXT NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT,
               next_try INTEGER NOT NULL, created INTEGER NOT NULL);
             -- account settings (NOT secrets: passwords live in the macOS Keychain)
             CREATE TABLE IF NOT EXISTS account(
               id TEXT PRIMARY KEY, host TEXT NOT NULL, port INTEGER NOT NULL, username TEXT NOT NULL,
               smtp_host TEXT, smtp_port INTEGER, smtp_security TEXT, smtp_username TEXT,
               from_addr TEXT NOT NULL DEFAULT '', from_name TEXT NOT NULL DEFAULT '');
             -- per-account TLS memory: pinned certificate + best security level seen (for downgrade alerts)
             CREATE TABLE IF NOT EXISTS account_trust(
               account TEXT PRIMARY KEY, pin_sha256 BLOB, baseline_level INTEGER NOT NULL,
               backend TEXT NOT NULL, allow_insecure INTEGER NOT NULL DEFAULT 0);
             CREATE INDEX IF NOT EXISTS remote_msg ON remote(msg_id);
             -- what the server's LIST said about each folder (raw name, hierarchy delimiter, attributes without the backslash, lowercase, space separated)
             CREATE TABLE IF NOT EXISTS folder(
               account TEXT NOT NULL, name TEXT NOT NULL, delim TEXT NOT NULL DEFAULT '', attrs TEXT NOT NULL DEFAULT '',
               PRIMARY KEY(account, name));
             -- the user's own choices per folder (local only, survive every LIST refresh): shown in the sidebar, kept in sync, position among its siblings
             CREATE TABLE IF NOT EXISTS folder_pref(
               account TEXT NOT NULL, name TEXT NOT NULL, show INTEGER NOT NULL DEFAULT 1, sync INTEGER NOT NULL DEFAULT 1, ord INTEGER,
               PRIMARY KEY(account, name));
             -- the role the user gave a folder (Mark as special use), local only: overrides SPECIAL-USE and the name fallback
             CREATE TABLE IF NOT EXISTS folder_role(
               account TEXT NOT NULL, name TEXT NOT NULL, role TEXT NOT NULL,
               PRIMARY KEY(account, name));
             -- where the user put each account in the sidebar (accounts without a row follow, by id)
             CREATE TABLE IF NOT EXISTS account_ord(account TEXT PRIMARY KEY, ord INTEGER NOT NULL);
             -- how full the account's mailbox is on the server (QUOTA, in KiB), as of the last sync pass
             CREATE TABLE IF NOT EXISTS quota(account TEXT PRIMARY KEY, used_kb INTEGER NOT NULL, limit_kb INTEGER NOT NULL);
             -- flag changes the user made here that the server has not been told yet (flag is the IMAP flag text: Seen with its backslash, or a keyword such as $MDNSent;
             -- on_ = 1 set, 0 clear). Sent by mail_sync::actions::flush_flags; the sync does not overwrite these flags meanwhile.
             CREATE TABLE IF NOT EXISTS pending_flag(
               account TEXT NOT NULL, folder TEXT NOT NULL, uid INTEGER NOT NULL, flag TEXT NOT NULL, on_ INTEGER NOT NULL,
               PRIMARY KEY(account, folder, uid, flag)) WITHOUT ROWID;
             -- keywords other than the ones kept as flag bits ($label1.. tags, $NotJunk, anything a server or another client sets), per server copy
             CREATE TABLE IF NOT EXISTS keyword(
               account TEXT NOT NULL, folder TEXT NOT NULL, uid INTEGER NOT NULL, name TEXT NOT NULL,
               PRIMARY KEY(account, folder, uid, name)) WITHOUT ROWID;
             -- an account without a Junk or Archive folder, where the user chose not to be asked again (Mark as Junk then only flags)
             CREATE TABLE IF NOT EXISTS role_skip(account TEXT NOT NULL, role TEXT NOT NULL, PRIMARY KEY(account, role)) WITHOUT ROWID;
             -- accounts the user switched offline (Go Offline); they stay offline across restarts
             CREATE TABLE IF NOT EXISTS account_offline(account TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS folder_state(
               account TEXT NOT NULL, folder TEXT NOT NULL, uidvalidity INTEGER NOT NULL, last_uid INTEGER NOT NULL,
               PRIMARY KEY(account, folder));
             -- contentless FTS: text is not duplicated; trigram makes Thai/CJK substring search work.
             CREATE VIRTUAL TABLE IF NOT EXISTS msg_fts USING fts5(
               subject, body, content='', contentless_delete=1, tokenize='trigram');",
        )?;
        // Migration: older stores had no flags column on `remote`.
        let has_flags = db.prepare("SELECT 1 FROM pragma_table_info('remote') WHERE name='flags'")?.exists([])?;
        if !has_flags {
            db.execute_batch("ALTER TABLE remote ADD COLUMN flags INTEGER NOT NULL DEFAULT 0")?;
        }
        for (col, def) in [("smtp_host", "TEXT"), ("smtp_port", "INTEGER"), ("smtp_security", "TEXT"), ("smtp_username", "TEXT"),
                           ("from_addr", "TEXT NOT NULL DEFAULT ''"), ("from_name", "TEXT NOT NULL DEFAULT ''"),
                           ("auth", "TEXT NOT NULL DEFAULT 'password'"), ("oauth_provider", "TEXT NOT NULL DEFAULT ''"), ("oauth_client_id", "TEXT NOT NULL DEFAULT ''"),
                           ("display_name", "TEXT NOT NULL DEFAULT ''")] {
            let has = db.prepare("SELECT 1 FROM pragma_table_info('account') WHERE name=?")?.exists([col])?;
            if !has { db.execute_batch(&format!("ALTER TABLE account ADD COLUMN {col} {def}"))?; }
        }
        let has = db.prepare("SELECT 1 FROM pragma_table_info('account_trust') WHERE name='smtp_pin_sha256'")?.exists([])?;
        if !has { db.execute_batch("ALTER TABLE account_trust ADD COLUMN smtp_pin_sha256 BLOB")?; }
        // the server's HIGHESTMODSEQ (CONDSTORE) when the folder was last read completely; older stores get the column here
        let _ = db.execute("ALTER TABLE folder_state ADD COLUMN modseq INTEGER", []);
        for col in ["seen_exists", "seen_next", "checked_at"] { let _ = db.execute(&format!("ALTER TABLE folder_state ADD COLUMN {col} INTEGER"), []); }
        Ok(Self { db, blobs: dir.join("blobs"), parts: dir.join("parts"), dir, prepared: Default::default() })
    }

    fn blob_path(&self, hash: &str) -> PathBuf {
        self.blobs.join(&hash[..2]).join(format!("{}.zst", &hash[2..]))
    }

    fn part_path(&self, hash: &blake3::Hash) -> PathBuf {
        let h = hash.to_hex();
        self.parts.join(&h[..2]).join(format!("{}.zst", &h[2..]))
    }

    /// Stream-import an mbox file (read-only on the source). Commits in batches; an error rolls back only the last batch.
    pub fn import_mbox(&self, path: &str, mailbox: &str, mut progress: impl FnMut(&ImportStats)) -> std::io::Result<ImportStats> {
        let f = fs::File::open(path)?;
        let mut rd = mbox::MboxReader::new(f);
        let mut st = ImportStats::default();
        let mut open = false;
        let r: std::io::Result<()> = (|| {
            while let Some(raw) = rd.next_message()? {
                if !open { self.db.execute_batch("BEGIN").map_err(std::io::Error::other)?; open = true; }
                st.seen += 1;
                match self.ingest(&raw, mailbox) {
                    Ok((_, true)) => st.added += 1,
                    Ok((_, false)) => st.duplicates += 1,
                    Err(_) => st.unparsable += 1,
                }
                if st.seen % 2000 == 0 {
                    self.db.execute_batch("COMMIT").map_err(std::io::Error::other)?;
                    open = false;
                    progress(&st);
                }
            }
            Ok(())
        })();
        if open {
            let end = if r.is_ok() { "COMMIT" } else { "ROLLBACK" };
            self.db.execute_batch(end).map_err(std::io::Error::other)?;
        }
        r.map(|_| st)
    }

    /// Every word must match (in any order, anywhere in the subject or body). Matching is by substring (trigram), so Thai and
    /// CJK need no spaces. Words under 3 characters cannot use the index: they are ignored when other words are present,
    /// and a query made only of such words falls back to a subject-only substring match.
    pub fn search(&self, q: &str) -> rusqlite::Result<Vec<Hit>> {
        let q = q.trim();
        if q.is_empty() { return Ok(vec![]); }
        let long: Vec<String> = q.split_whitespace().filter(|t| t.chars().count() >= 3).map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect();
        if long.is_empty() {
            let mut st = self.db.prepare("SELECT id, subject FROM msg WHERE subject LIKE ?1 ESCAPE '\\' LIMIT 100")?;
            let like = q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            let rows = st.query_map([format!("%{like}%")], |r| Ok(Hit { id: r.get(0)?, subject: r.get(1)? }))?;
            return rows.collect();
        }
        let mut st = self.db.prepare(
            "SELECT m.id, m.subject FROM msg_fts f JOIN msg m ON m.id=f.rowid
             WHERE msg_fts MATCH ?1 ORDER BY rank LIMIT 100")?;
        let rows = st.query_map([long.join(" AND ")], |r| Ok(Hit { id: r.get(0)?, subject: r.get(1)? }))?;
        rows.collect()
    }

    /// SQLite page cache for THIS connection. The default (8 MB) was measured: smaller saved no memory and made search 2.5x slower; bulk imports
    /// run faster with more (e.g. 32768), at the price of memory while they run.
    pub fn set_cache_kib(&self, kib: i64) -> rusqlite::Result<()> { self.db.execute_batch(&format!("PRAGMA cache_size=-{kib}")) }

    /// Subjects stored with U+FFFD (a sender split an encoded word inside a character) are decoded again, robustly,
    /// in the subject column and in the search index. Only derived data changes; the stored message is untouched.
    pub fn repair_subjects(&self) -> Result<usize, String> {
        let ids: Vec<(i64, String)> = {
            let mut st = self.db.prepare("SELECT id, subject FROM msg WHERE instr(subject, char(65533)) > 0").map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
            rows.collect::<Result<_, _>>().map_err(|e| e.to_string())?
        };
        let mut fixed = 0;
        for chunk in ids.chunks(200) {
            let r: Result<(), String> = (|| {
                self.db.execute_batch("BEGIN").map_err(|e| e.to_string())?;
                for (id, old) in chunk {
                    let Ok(raw) = self.raw(*id) else { continue };
                    let new = headers::repair(&raw, "subject", old);
                    if &new == old { continue; }
                    let m = MessageParser::default().parse(&raw);
                    let mut body = m.as_ref().and_then(|m| m.body_text(0)).map(|b| b.into_owned()).unwrap_or_default();
                    if body.len() > INDEX_MAX { let mut n = INDEX_MAX; while !body.is_char_boundary(n) { n -= 1; } body.truncate(n); }
                    self.db.execute("UPDATE msg SET subject=? WHERE id=?", params![new, id]).map_err(|e| e.to_string())?;
                    self.db.execute("DELETE FROM msg_fts WHERE rowid=?", [id]).map_err(|e| e.to_string())?;
                    self.db.execute("INSERT INTO msg_fts(rowid,subject,body) VALUES(?,?,?)", params![id, new, body]).map_err(|e| e.to_string())?;
                    fixed += 1;
                }
                self.db.execute_batch("COMMIT").map_err(|e| e.to_string())
            })();
            if r.is_err() { let _ = self.db.execute_batch("ROLLBACK"); return r.map(|_| fixed); }
        }
        Ok(fixed)
    }

    /// Insert or update the receiving settings. Sending settings and the From identity are kept as they are.
    pub fn add_account(&self, a: &AccountRow) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT INTO account(id,host,port,username,from_addr,from_name,auth,oauth_provider,oauth_client_id) VALUES(?,?,?,?,?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET host=excluded.host, port=excluded.port, username=excluded.username,
               auth=excluded.auth, oauth_provider=excluded.oauth_provider, oauth_client_id=excluded.oauth_client_id",
            params![a.id, a.host, a.port, a.username, a.from_addr, a.from_name,
                    if a.auth.is_empty() { "password" } else { a.auth.as_str() }, a.oauth_provider, a.oauth_client_id])?;
        Ok(())
    }

    /// Rename an account in the sidebar. Empty (after trimming) goes back to the automatic name. Returns the name that was stored.
    /// Settings import (`add_account`) never touches this, so a re-import does not undo a rename.
    pub fn set_display_name(&self, id: &str, name: &str) -> Result<String, String> {
        let name = clean_display_name(name)?;
        let n = self.db.execute("UPDATE account SET display_name=? WHERE id=?", params![name, id]).map_err(|e| e.to_string())?;
        if n == 0 { return Err(format!("no account '{id}'")); }
        Ok(name)
    }

    /// Apply an edited connection. A certificate pin belongs to one server: when the incoming (outgoing) host or port changes, its pin is
    /// dropped, and the remembered TLS level and any "allow insecure" override start over, so nothing the user accepted for the OLD server
    /// carries over to the new one. Returns an error for a bad value or an unknown account; nothing is changed then.
    pub fn set_connection(&self, id: &str, e: ConnectionEdit) -> Result<(), String> {
        let e = e.checked()?;
        let old = self.accounts().map_err(|x| x.to_string())?.into_iter().find(|r| r.id == id).ok_or_else(|| format!("no account '{id}'"))?;
        let in_changed = old.host != e.host || old.port != e.port;
        let out_changed = old.smtp.as_ref().map(|m| (&m.host, m.port)) != e.smtp.as_ref().map(|m| (&m.host, m.port));
        self.in_transaction::<_, rusqlite::Error>(|| {
            self.db.execute("UPDATE account SET host=?, port=?, username=?, oauth_client_id=CASE WHEN auth='oauth2' THEN ? ELSE oauth_client_id END WHERE id=?",
                params![e.host, e.port, e.username, e.oauth_client_id, id])?;
            match &e.smtp {
                Some(m) => { self.db.execute("UPDATE account SET smtp_host=?, smtp_port=?, smtp_security=?, smtp_username=? WHERE id=?", params![m.host, m.port, m.security, m.username, id])?; }
                None => { self.db.execute("UPDATE account SET smtp_host=NULL, smtp_port=NULL, smtp_security=NULL, smtp_username=NULL WHERE id=?", [id])?; }
            }
            if in_changed { self.db.execute("UPDATE account_trust SET pin_sha256=NULL WHERE account=?", [id])?; }
            if out_changed { self.db.execute("UPDATE account_trust SET smtp_pin_sha256=NULL WHERE account=?", [id])?; }
            if in_changed || out_changed { self.db.execute("UPDATE account_trust SET baseline_level=0, allow_insecure=0 WHERE account=?", [id])?; }
            Ok(())
        }).map_err(|x| x.to_string())
    }

    pub fn set_smtp(&self, id: &str, smtp: &SmtpSettings, from_addr: &str, from_name: &str) -> rusqlite::Result<usize> {
        self.db.execute(
            "UPDATE account SET smtp_host=?, smtp_port=?, smtp_security=?, smtp_username=?, from_addr=?, from_name=? WHERE id=?",
            params![smtp.host, smtp.port, smtp.security, smtp.username, from_addr, from_name, id])
    }

    /// Remember that the user switched an account offline (or back on), so a restart keeps it.
    pub fn set_account_offline(&self, id: &str, offline: bool) -> rusqlite::Result<()> {
        if offline { self.db.execute("INSERT OR IGNORE INTO account_offline(account) VALUES (?1)", [id])?; }
        else { self.db.execute("DELETE FROM account_offline WHERE account=?1", [id])?; }
        Ok(())
    }
    /// The accounts the user left offline.
    pub fn offline_accounts(&self) -> rusqlite::Result<Vec<String>> {
        let mut st = self.db.prepare("SELECT account FROM account_offline ORDER BY account")?;
        let v = st.query_map([], |r| r.get(0))?.collect();
        v
    }

    /// The user marked a message read (or unread) here: every server copy gets the new state at once, and the change is queued for the
    /// server. Returns how many copies changed (0 = already so, or no server copy: archive-only mail counts as read anyway).
    pub fn set_seen(&self, msg_id: i64, seen: bool) -> rusqlite::Result<usize> {
        self.set_flag_bit(msg_id, SEEN, "\\Seen", seen)
    }

    /// Apply a `Mark` to a message. Returns how many server copies changed (keyword changes count every copy).
    pub fn apply_mark(&self, msg_id: i64, m: &Mark) -> rusqlite::Result<usize> {
        match m {
            Mark::Seen(on) => self.set_seen(msg_id, *on),
            Mark::Flagged(on) => self.set_flag_bit(msg_id, FLAGGED, "\\Flagged", *on),
            Mark::Answered(on) => self.set_flag_bit(msg_id, ANSWERED, "\\Answered", *on),
            Mark::Forwarded(on) => self.set_flag_bit(msg_id, FORWARDED, "$Forwarded", *on),
            Mark::Junk(on) => self.set_junk(msg_id, *on),
            Mark::Keyword(k, on) => self.set_keyword(msg_id, k, *on),
        }
    }

    /// Set or clear one flag bit on every server copy of the message and queue the same change for the server.
    pub fn set_flag_bit(&self, msg_id: i64, bit: u8, flag: &str, on: bool) -> rusqlite::Result<usize> {
        // IMMEDIATE: a deferred one that reads first and then writes fails at once with "database is locked" when another writer got in between
        let tx = rusqlite::Transaction::new_unchecked(&self.db, rusqlite::TransactionBehavior::Immediate)?;
        let copies: Vec<(String, String, u32, u8)> = {
            let mut st = tx.prepare("SELECT account, folder, uid, flags FROM remote WHERE msg_id=?1")?;
            let v = st.query_map([msg_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        let mut n = 0;
        for (account, folder, uid, flags) in copies {
            if (flags & bit != 0) == on { continue; }
            let new = if on { flags | bit } else { flags & !bit };
            tx.execute("UPDATE remote SET flags=?1 WHERE account=?2 AND folder=?3 AND uid=?4", params![new, account, folder, uid])?;
            tx.execute("INSERT OR REPLACE INTO pending_flag(account, folder, uid, flag, on_) VALUES (?1,?2,?3,?4,?5)", params![account, folder, uid, flag, on as i64])?;
            n += 1;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Add or remove a keyword (a tag such as `$label1`, or `$NotJunk`) on every server copy and queue it for the server.
    pub fn set_keyword(&self, msg_id: i64, name: &str, on: bool) -> rusqlite::Result<usize> {
        // IMMEDIATE: a deferred one that reads first and then writes fails at once with "database is locked" when another writer got in between
        let tx = rusqlite::Transaction::new_unchecked(&self.db, rusqlite::TransactionBehavior::Immediate)?;
        let copies: Vec<(String, String, u32)> = {
            let mut st = tx.prepare("SELECT account, folder, uid FROM remote WHERE msg_id=?1")?;
            let v = st.query_map([msg_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        let kept = if name.starts_with('$') { name.to_lowercase() } else { name.to_string() }; // keywords are case-insensitive; the sync keeps them like this
        for (account, folder, uid) in &copies {
            if on { tx.execute("INSERT OR IGNORE INTO keyword(account, folder, uid, name) VALUES (?1,?2,?3,?4)", params![account, folder, uid, kept])?; }
            else { tx.execute("DELETE FROM keyword WHERE account=?1 AND folder=?2 AND uid=?3 AND name=?4", params![account, folder, uid, kept])?; }
            tx.execute("INSERT OR REPLACE INTO pending_flag(account, folder, uid, flag, on_) VALUES (?1,?2,?3,?4,?5)", params![account, folder, uid, name, on as i64])?;
        }
        tx.commit()?;
        Ok(copies.len())
    }

    /// Mark a message as junk (`$Junk`, and no `$NotJunk`) or as not junk (`$NotJunk`, and no `$Junk`), the way Thunderbird does.
    pub fn set_junk(&self, msg_id: i64, junk: bool) -> rusqlite::Result<usize> {
        let n = self.set_flag_bit(msg_id, JUNK, "$Junk", junk)?;
        self.set_keyword(msg_id, "$NotJunk", !junk)?;
        Ok(n)
    }

    /// The keywords of a message (all its server copies together), sorted.
    pub fn keywords_of(&self, msg_id: i64) -> rusqlite::Result<Vec<String>> {
        let mut st = self.db.prepare("SELECT DISTINCT k.name FROM keyword k JOIN remote r ON r.account=k.account AND r.folder=k.folder AND r.uid=k.uid WHERE r.msg_id=?1 ORDER BY k.name")?;
        let v = st.query_map([msg_id], |r| r.get(0))?.collect();
        v
    }

    /// uid -> keywords (sorted) for what we believe is in this server folder.
    pub fn folder_keywords(&self, account: &str, folder: &str) -> rusqlite::Result<std::collections::HashMap<u32, Vec<String>>> {
        let mut st = self.db.prepare("SELECT uid, name FROM keyword WHERE account=?1 AND folder=?2 ORDER BY uid, name")?;
        let mut m: std::collections::HashMap<u32, Vec<String>> = Default::default();
        for r in st.query_map(params![account, folder], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, String>(1)?)))? { let (u, n) = r?; m.entry(u).or_default().push(n); }
        Ok(m)
    }

    /// Replace the keywords of server copies with what the server says (sync only).
    pub fn replace_keywords(&self, account: &str, folder: &str, changes: &[(u32, Vec<String>)]) -> rusqlite::Result<()> {
        let mut del = self.db.prepare("DELETE FROM keyword WHERE account=?1 AND folder=?2 AND uid=?3")?;
        let mut ins = self.db.prepare("INSERT OR IGNORE INTO keyword(account, folder, uid, name) VALUES (?1,?2,?3,?4)")?;
        for (uid, names) in changes {
            del.execute(params![account, folder, uid])?;
            for n in names { ins.execute(params![account, folder, uid, n])?; }
        }
        Ok(())
    }

    /// Every server copy of a message: (account, folder, uid, flags).
    pub fn remote_copies(&self, msg_id: i64) -> rusqlite::Result<Vec<(String, String, u32, u8)>> {
        let mut st = self.db.prepare("SELECT account, folder, uid, flags FROM remote WHERE msg_id=?1 ORDER BY account, folder, uid")?;
        let v = st.query_map([msg_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect();
        v
    }

    /// The changes not yet sent for this account: (folder, uid, flag, on).
    pub fn pending_flags(&self, account: &str) -> rusqlite::Result<Vec<(String, u32, String, bool)>> {
        let mut st = self.db.prepare("SELECT folder, uid, flag, on_ FROM pending_flag WHERE account=?1 ORDER BY folder, uid")?;
        let v = st.query_map([account], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, i64>(3)? != 0)))?.collect();
        v
    }
    /// Accounts that have changes waiting for the server.
    pub fn accounts_with_pending_flags(&self) -> rusqlite::Result<Vec<String>> {
        let mut st = self.db.prepare("SELECT DISTINCT account FROM pending_flag ORDER BY account")?;
        let v = st.query_map([], |r| r.get(0))?.collect();
        v
    }
    /// UIDs of this folder with a change waiting: the sync keeps its local flags for them instead of the server's older ones.
    pub fn pending_uids(&self, account: &str, folder: &str) -> rusqlite::Result<std::collections::HashSet<u32>> {
        let mut st = self.db.prepare("SELECT DISTINCT uid FROM pending_flag WHERE account=?1 AND folder=?2")?;
        let v = st.query_map(params![account, folder], |r| r.get(0))?.collect();
        v
    }
    /// The server has taken these changes. A row is removed only if it still says what was sent (the user may have changed their mind meanwhile).
    pub fn clear_pending_flags(&self, account: &str, folder: &str, flag: &str, on: bool, uids: &[u32]) -> rusqlite::Result<()> {
        let mut st = self.db.prepare("DELETE FROM pending_flag WHERE account=?1 AND folder=?2 AND uid=?3 AND flag=?4 AND on_=?5")?;
        for u in uids { st.execute(params![account, folder, u, flag, on as i64])?; }
        Ok(())
    }

    /// Move an account one place up or down in the sidebar. Returns false when it is already at that end (or unknown).
    pub fn move_account(&self, id: &str, up: bool) -> rusqlite::Result<bool> {
        let mut ids: Vec<String> = self.accounts()?.into_iter().map(|a| a.id).collect();
        let Some(i) = ids.iter().position(|x| x == id) else { return Ok(false) };
        let j = if up { i.checked_sub(1) } else { (i + 1 < ids.len()).then_some(i + 1) };
        let Some(j) = j else { return Ok(false) };
        ids.swap(i, j);
        let tx = self.db.unchecked_transaction()?;
        for (n, a) in ids.iter().enumerate() { tx.execute("INSERT INTO account_ord(account, ord) VALUES (?1, ?2) ON CONFLICT(account) DO UPDATE SET ord=excluded.ord", (a, n as i64))?; }
        tx.commit()?;
        Ok(true)
    }

    pub fn accounts(&self) -> rusqlite::Result<Vec<AccountRow>> {
        let mut st = self.db.prepare(
            "SELECT a.id,a.host,a.port,a.username,a.smtp_host,a.smtp_port,a.smtp_security,a.smtp_username,a.from_addr,a.from_name,a.auth,a.oauth_provider,a.oauth_client_id,a.display_name
             FROM account a LEFT JOIN account_ord o ON o.account=a.id ORDER BY coalesce(o.ord, 1000000), a.id")?;
        let rows = st.query_map([], |r| {
            let smtp = match (r.get::<_, Option<String>>(4)?, r.get::<_, Option<u16>>(5)?, r.get::<_, Option<String>>(6)?) {
                (Some(host), Some(port), Some(security)) => Some(SmtpSettings { host, port, security, username: r.get(7)? }),
                _ => None,
            };
            Ok(AccountRow { id: r.get(0)?, host: r.get(1)?, port: r.get(2)?, username: r.get(3)?, smtp, from_addr: r.get(8)?, from_name: r.get(9)?,
                              auth: r.get(10)?, oauth_provider: r.get(11)?, oauth_client_id: r.get(12)?, display_name: r.get(13)? })
        })?;
        rows.collect()
    }

    /// Forget the account's settings and server locations. Downloaded messages are kept (they are the archive).
    pub fn remove_account(&self, id: &str) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM account_ord WHERE account=?", [id])?;
        for t in ["account", "account_trust"] { self.db.execute(&format!("DELETE FROM {t} WHERE {}=?", if t == "account" { "id" } else { "account" }), [id])?; }
        for t in ["remote", "folder_state"] { self.db.execute(&format!("DELETE FROM {t} WHERE account=?"), [id])?; }
        Ok(())
    }

    // ---------------------------------------------------------------- outbox

    /// Store a composed message and queue it for sending. Returns its message id.
    pub fn enqueue(&self, raw: &[u8], account: &str, rcpts: &[String], now: i64) -> Result<i64, String> {
        if rcpts.is_empty() { return Err("no recipients".into()); }
        struct E(String);
        impl From<rusqlite::Error> for E { fn from(e: rusqlite::Error) -> Self { E(e.to_string()) } }
        self.in_transaction::<_, E>(|| {
            let (id, _) = self.ingest(raw, "Outbox").map_err(E)?;
            self.db.execute(
                "INSERT OR REPLACE INTO outbox(msg_id,account,rcpts,state,attempts,next_try,created) VALUES(?,?,?, 'queued', 0, ?, ?)",
                params![id, account, rcpts.join("\n"), now, now])?;
            Ok(id)
        }).map_err(|e| e.0)
    }

    fn item(r: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxItem> {
        Ok(OutboxItem { msg_id: r.get(0)?, account: r.get(1)?, rcpts: r.get::<_, String>(2)?.lines().map(String::from).collect(),
                        attempts: r.get(3)?, state: r.get(4)?, last_error: r.get(5)?, next_try: r.get(6)? })
    }
    const OUTBOX_COLS: &'static str = "msg_id, account, rcpts, attempts, state, last_error, next_try";

    /// Take the next message that is due and mark it 'sending'. Nothing else can claim it meanwhile.
    pub fn outbox_claim(&self, now: i64) -> rusqlite::Result<Option<OutboxItem>> {
        self.in_transaction::<_, rusqlite::Error>(|| {
            let it = self.db.prepare(&format!("SELECT {} FROM outbox WHERE state='queued' AND next_try<=? ORDER BY next_try, msg_id LIMIT 1", Self::OUTBOX_COLS))?
                .query_map([now], Self::item)?.next().transpose()?;
            if let Some(i) = &it { self.db.execute("UPDATE outbox SET state='sending' WHERE msg_id=?", [i.msg_id])?; }
            Ok(it)
        })
    }

    /// The server accepted it: it leaves the outbox and moves to the Sent folder.
    pub fn outbox_sent(&self, msg_id: i64) -> rusqlite::Result<()> {
        self.in_transaction::<_, rusqlite::Error>(|| {
            self.db.execute("UPDATE outbox SET state='sent', last_error=NULL WHERE msg_id=?", [msg_id])?;
            self.db.execute("UPDATE msg SET mailbox='Sent' WHERE id=?", [msg_id])?;
            Ok(())
        })?;
        self.mark_answered_by(msg_id)
    }

    /// A reply was sent: the message it answers (its In-Reply-To) gets `\\Answered` on every server copy, queued for the server like any
    /// flag the user sets. A read receipt (multipart/report) answers nothing.
    fn mark_answered_by(&self, sent_id: i64) -> rusqlite::Result<()> {
        let Ok(raw) = self.raw(sent_id) else { return Ok(()) };
        let Some(m) = MessageParser::default().parse(&raw) else { return Ok(()) };
        if m.header_raw("Content-Type").is_some_and(|c| c.to_ascii_lowercase().contains("multipart/report")) { return Ok(()); }
        let Some(mid) = m.in_reply_to().as_text().map(|s| s.trim_matches(|c| c == '<' || c == '>').to_string()).filter(|s| !s.is_empty()) else { return Ok(()) };
        let ids: Vec<i64> = {
            let mut st = self.db.prepare("SELECT id FROM msg WHERE message_id=?1 AND id<>?2")?;
            let v = st.query_map(params![mid, sent_id], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
            v
        };
        for id in ids { self.set_flag_bit(id, ANSWERED, "\\Answered", true)?; }
        Ok(())
    }

    /// Temporary failure: try again later, or give up (state 'failed') once `retry_delay` runs out.
    pub fn outbox_failed_temporarily(&self, msg_id: i64, error: &str, now: i64) -> rusqlite::Result<Option<i64>> {
        let failures: i64 = self.db.query_row("SELECT attempts FROM outbox WHERE msg_id=?", [msg_id], |r| r.get::<_, i64>(0))? + 1;
        match retry_delay(failures) {
            Some(d) => {
                self.db.execute("UPDATE outbox SET state='queued', attempts=?, last_error=?, next_try=? WHERE msg_id=?", params![failures, error, now + d, msg_id])?;
                Ok(Some(now + d))
            }
            None => { self.outbox_failed_permanently(msg_id, error)?; Ok(None) }
        }
    }

    pub fn outbox_failed_permanently(&self, msg_id: i64, error: &str) -> rusqlite::Result<()> {
        self.db.execute("UPDATE outbox SET state='failed', attempts=attempts+1, last_error=? WHERE msg_id=?", params![error, msg_id])?;
        Ok(())
    }

    /// The user asked to try a failed message again.
    pub fn outbox_retry_now(&self, msg_id: i64, now: i64) -> rusqlite::Result<()> {
        self.db.execute("UPDATE outbox SET state='queued', attempts=0, next_try=? WHERE msg_id=? AND state='failed'", params![now, msg_id])?;
        Ok(())
    }

    /// After a crash or quit mid-send: 'sending' rows go back to the queue. (A message the server accepted just
    /// before the crash may then be sent twice: at-least-once delivery is the safe side of that trade.)
    pub fn outbox_recover(&self) -> rusqlite::Result<usize> {
        self.db.execute("UPDATE outbox SET state='queued' WHERE state='sending'", [])
    }

    /// When the engine should wake next for a queued message (None = nothing waiting).
    pub fn outbox_next_wake(&self) -> rusqlite::Result<Option<i64>> {
        self.db.query_row("SELECT min(next_try) FROM outbox WHERE state='queued'", [], |r| r.get(0))
    }

    /// Everything not yet sent, oldest first (queued, sending, failed).
    pub fn outbox_list(&self) -> rusqlite::Result<Vec<OutboxItem>> {
        let mut st = self.db.prepare(&format!("SELECT {} FROM outbox WHERE state != 'sent' ORDER BY created, msg_id", Self::OUTBOX_COLS))?;
        let rows = st.query_map([], Self::item)?;
        rows.collect()
    }

    pub fn trust(&self, account: &str) -> rusqlite::Result<Option<AccountTrust>> {
        let mut st = self.db.prepare("SELECT pin_sha256,baseline_level,backend,allow_insecure,smtp_pin_sha256 FROM account_trust WHERE account=?")?;
        let mut rows = st.query([account])?;
        Ok(match rows.next()? {
            Some(r) => Some(AccountTrust { pin_sha256: r.get(0)?, baseline_level: r.get(1)?, backend: r.get(2)?, allow_insecure: r.get::<_, i64>(3)? != 0, smtp_pin_sha256: r.get(4)? }),
            None => None,
        })
    }

    pub fn set_trust(&self, account: &str, t: &AccountTrust) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT INTO account_trust(account,pin_sha256,baseline_level,backend,allow_insecure,smtp_pin_sha256) VALUES(?,?,?,?,?,?)
             ON CONFLICT(account) DO UPDATE SET pin_sha256=excluded.pin_sha256, baseline_level=excluded.baseline_level,
               backend=excluded.backend, allow_insecure=excluded.allow_insecure, smtp_pin_sha256=excluded.smtp_pin_sha256",
            params![account, t.pin_sha256, t.baseline_level, t.backend, t.allow_insecure as i64, t.smtp_pin_sha256])?;
        Ok(())
    }

    /// (uidvalidity, last_uid) of a folder we have synced before.
    pub fn folder_state(&self, account: &str, folder: &str) -> rusqlite::Result<Option<(u32, u32)>> {
        let mut st = self.db.prepare("SELECT uidvalidity,last_uid FROM folder_state WHERE account=? AND folder=?")?;
        let mut rows = st.query(params![account, folder])?;
        Ok(match rows.next()? { Some(r) => Some((r.get(0)?, r.get(1)?)), None => None })
    }

    /// The server's HIGHESTMODSEQ of the folder when we last read it completely (CONDSTORE servers only).
    pub fn folder_modseq(&self, account: &str, folder: &str) -> rusqlite::Result<Option<u64>> {
        let mut st = self.db.prepare("SELECT modseq FROM folder_state WHERE account=? AND folder=?")?;
        let mut rows = st.query(params![account, folder])?;
        Ok(match rows.next()? { Some(r) => r.get::<_, Option<i64>>(0)?.map(|m| m as u64), None => None })
    }
    pub fn set_folder_modseq(&self, account: &str, folder: &str, modseq: u64) -> rusqlite::Result<()> {
        self.db.execute("UPDATE folder_state SET modseq=? WHERE account=? AND folder=?", params![modseq as i64, account, folder])?;
        Ok(())
    }

    /// What the server showed (EXISTS, UIDNEXT) when this folder was last checked completely, and when (unix seconds). For servers
    /// without CONDSTORE: unchanged numbers plus a recent check let a quiet periodic pass leave the folder alone.
    pub fn folder_seen(&self, account: &str, folder: &str) -> rusqlite::Result<Option<(u32, u32, i64)>> {
        let mut st = self.db.prepare("SELECT seen_exists, seen_next, checked_at FROM folder_state WHERE account=? AND folder=?")?;
        let mut rows = st.query(params![account, folder])?;
        Ok(match rows.next()? {
            Some(r) => match (r.get::<_, Option<i64>>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?) {
                (Some(e), Some(n), Some(t)) => Some((e as u32, n as u32, t)),
                _ => None,
            },
            None => None,
        })
    }
    pub fn set_folder_seen(&self, account: &str, folder: &str, exists: u32, uid_next: u32, checked_at: i64) -> rusqlite::Result<()> {
        self.db.execute("UPDATE folder_state SET seen_exists=?, seen_next=?, checked_at=? WHERE account=? AND folder=?", params![exists, uid_next, checked_at, account, folder])?;
        Ok(())
    }

    pub fn set_folder_state(&self, account: &str, folder: &str, uidvalidity: u32, last_uid: u32) -> rusqlite::Result<()> {
        self.db.execute(
            "INSERT INTO folder_state(account,folder,uidvalidity,last_uid) VALUES(?,?,?,?)
             ON CONFLICT(account,folder) DO UPDATE SET uidvalidity=excluded.uidvalidity, last_uid=excluded.last_uid",
            params![account, folder, uidvalidity, last_uid])?;
        Ok(())
    }

    /// UIDVALIDITY changed: old UIDs are meaningless. Forget locations, keep the messages themselves.
    pub fn reset_folder(&self, account: &str, folder: &str) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM remote WHERE account=? AND folder=?", params![account, folder])?;
        self.db.execute("DELETE FROM folder_state WHERE account=? AND folder=?", params![account, folder])?;
        Ok(())
    }

    pub fn record_remote(&self, account: &str, folder: &str, uid: u32, msg_id: i64, flags: u8) -> rusqlite::Result<()> {
        self.db.execute("INSERT OR REPLACE INTO remote(account,folder,uid,msg_id,flags) VALUES(?,?,?,?,?)",
            params![account, folder, uid, msg_id, flags])?;
        Ok(())
    }

    /// uid -> flags for everything we believe is in this server folder.
    pub fn remote_flags(&self, account: &str, folder: &str) -> rusqlite::Result<std::collections::HashMap<u32, u8>> {
        let mut st = self.db.prepare("SELECT uid, flags FROM remote WHERE account=? AND folder=?")?;
        let rows = st.query_map(params![account, folder], |r| Ok((r.get::<_, u32>(0)?, r.get::<_, u8>(1)?)))?;
        rows.collect()
    }

    pub fn update_flags(&self, account: &str, folder: &str, changes: &[(u32, u8)]) -> rusqlite::Result<()> {
        let mut st = self.db.prepare("UPDATE remote SET flags=? WHERE account=? AND folder=? AND uid=?")?;
        for (uid, f) in changes { st.execute(params![f, account, folder, uid])?; }
        Ok(())
    }

    /// The server no longer has these UIDs. We forget where they were but KEEP the messages:
    /// a message deleted on the server (e.g. after archiving) must not vanish from the local archive.
    pub fn remove_remote(&self, account: &str, folder: &str, uids: &[u32]) -> rusqlite::Result<()> {
        let mut st = self.db.prepare("DELETE FROM remote WHERE account=? AND folder=? AND uid=?")?;
        let mut kw = self.db.prepare("DELETE FROM keyword WHERE account=? AND folder=? AND uid=?")?;
        for u in uids { st.execute(params![account, folder, u])?; kw.execute(params![account, folder, u])?; }
        Ok(())
    }

    /// Messages that exist only locally (no server copy).
    pub fn local_only_count(&self) -> rusqlite::Result<i64> {
        self.db.query_row("SELECT count(*) FROM msg WHERE id NOT IN (SELECT msg_id FROM remote)", [], |r| r.get(0))
    }

    pub fn flags_of(&self, account: &str, folder: &str, uid: u32) -> rusqlite::Result<Option<u8>> {
        let mut st = self.db.prepare("SELECT flags FROM remote WHERE account=? AND folder=? AND uid=?")?;
        let mut rows = st.query(params![account, folder, uid])?;
        Ok(match rows.next()? { Some(r) => Some(r.get(0)?), None => None })
    }

    /// Run `f` in a transaction; roll back if it fails, so an error never leaves the connection mid-transaction.
    pub fn in_transaction<T, E: From<rusqlite::Error>>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        self.db.execute_batch("BEGIN")?;
        match f() {
            Ok(v) => { self.db.execute_batch("COMMIT")?; Ok(v) }
            Err(e) => { let _ = self.db.execute_batch("ROLLBACK"); Err(e) }
        }
    }

    /// The original message bytes, exactly as received (signatures stay verifiable).
    pub fn raw(&self, id: i64) -> Result<Vec<u8>, String> {
        let (hash, inline): (Vec<u8>, Option<Vec<u8>>) = self.db
            .query_row("SELECT hash, raw FROM msg WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?;
        let z = match inline {
            Some(z) => z,
            None => {
                let h: [u8; 32] = hash.try_into().map_err(|_| "bad hash")?;
                fs::read(self.blob_path(&blake3::Hash::from_bytes(h).to_hex())).map_err(|e| e.to_string())?
            }
        };
        let skeleton = zstd::decode_all(&z[..]).map_err(|e| e.to_string())?;
        let mut st = self.db.prepare("SELECT off, hash FROM msg_part WHERE msg_id=? ORDER BY off").map_err(|e| e.to_string())?;
        let parts: Vec<(i64, Vec<u8>)> = st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?.collect::<Result<_, _>>().map_err(|e| e.to_string())?;
        if parts.is_empty() { return Ok(skeleton); }
        let mut out = Vec::with_capacity(skeleton.len() * 2);
        let mut p = 0;
        for (off, h) in parts {
            let off = off as usize;
            out.extend_from_slice(skeleton.get(p..off).ok_or("corrupt splice offset")?);
            let h: [u8; 32] = h.try_into().map_err(|_| "bad part hash")?;
            let body = fs::read(self.part_path(&blake3::Hash::from_bytes(h))).map_err(|e| format!("missing part: {e}"))?;
            out.extend_from_slice(&zstd::decode_all(&body[..]).map_err(|e| e.to_string())?);
            p = off;
        }
        out.extend_from_slice(&skeleton[p..]);
        Ok(out)
    }

    /// Integrity check: rebuild every message and compare with its recorded hash. Returns (ok, bad_ids).
    pub fn verify_all(&self, mut progress: impl FnMut(i64, i64)) -> rusqlite::Result<(u64, Vec<i64>)> {
        let max = self.max_id()?;
        let (mut ok, mut bad) = (0u64, Vec::new());
        for id in 1..=max {
            let want: Option<Vec<u8>> = self.db.query_row("SELECT hash FROM msg WHERE id=?", [id], |r| r.get(0)).ok();
            let Some(want) = want else { continue };
            match self.raw(id) {
                Ok(raw) if blake3::hash(&raw).as_bytes().as_slice() == want.as_slice() => ok += 1,
                _ => bad.push(id),
            }
            if id % 5000 == 0 { progress(id, max); }
        }
        Ok((ok, bad))
    }

    /// The folder this store lives in.
    pub fn dir(&self) -> &std::path::Path { &self.dir }

    pub fn max_id(&self) -> rusqlite::Result<i64> {
        self.db.query_row("SELECT coalesce(max(id),0) FROM msg", [], |r| r.get(0))
    }

    /// Random subjects, for benchmarking and tests.
    pub fn sample_subjects(&self, n: usize) -> rusqlite::Result<Vec<String>> {
        let mut st = self.db.prepare("SELECT subject FROM msg WHERE length(subject) > 0 ORDER BY random() LIMIT ?")?;
        let rows = st.query_map([n as i64], |r| r.get(0))?;
        rows.collect()
    }

    /// Folders with message and unread counts, by name.
    pub fn folders(&self) -> rusqlite::Result<Vec<FolderInfo>> {
        let mut st = self.db.prepare(
            "SELECT m.mailbox, count(*),
                    sum(EXISTS(SELECT 1 FROM remote r WHERE r.msg_id=m.id AND (r.flags & 1)=0))
             FROM msg m GROUP BY m.mailbox ORDER BY m.mailbox COLLATE NOCASE")?;
        let rows = st.query_map([], |r| Ok(FolderInfo { name: r.get(0)?, count: r.get(1)?, unread: r.get(2)? }))?;
        rows.collect()
    }

    const ROW_COLS: &'static str = "m.id, m.from_addr, m.subject, m.date, m.size,
        EXISTS(SELECT 1 FROM remote r WHERE r.msg_id=m.id AND (r.flags & 1)=0),
        COALESCE((SELECT max(r.flags & 4) | max(r.flags & 2) | max(r.flags & 64) | max(r.flags & 128) FROM remote r WHERE r.msg_id=m.id), 0)";

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
        Ok(Row { id: r.get(0)?, from: r.get(1)?, subject: r.get(2)?, date: r.get(3)?, size: r.get(4)?, unread: r.get::<_, i64>(5)? != 0, flags: r.get::<_, i64>(6)? as u8 })
    }

    /// Number of messages in a folder (None = everything).
    pub fn count_in(&self, mailbox: Option<&str>) -> rusqlite::Result<i64> {
        match mailbox {
            Some(m) => self.db.query_row("SELECT count(*) FROM msg WHERE mailbox=?", [m], |r| r.get(0)),
            None => self.db.query_row("SELECT count(*) FROM msg", [], |r| r.get(0)),
        }
    }

    /// A page of the message list, newest first. This is what a virtualized table calls for the rows on screen.
    pub fn list(&self, mailbox: Option<&str>, offset: usize, limit: usize) -> rusqlite::Result<Vec<Row>> {
        let sql = format!("SELECT {} FROM msg m {} ORDER BY m.date DESC, m.id DESC LIMIT ?1 OFFSET ?2",
            Self::ROW_COLS, if mailbox.is_some() { "WHERE m.mailbox=?3" } else { "" });
        let mut st = self.db.prepare(&sql)?;
        let rows = match mailbox {
            Some(m) => st.query_map(params![limit as i64, offset as i64, m], Self::row)?.collect(),
            None => st.query_map(params![limit as i64, offset as i64], Self::row)?.collect(),
        };
        rows
    }

    /// Where message `id` sits in the list for `mailbox` (0 = newest). Lets the UI keep a selection stable
    /// when new mail shifts everything down. None if it is not in that folder.
    pub fn position(&self, id: i64, mailbox: Option<&str>) -> rusqlite::Result<Option<usize>> {
        let me: Option<(i64, String)> = self.db.query_row("SELECT date, mailbox FROM msg WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?))).ok();
        let Some((date, mb)) = me else { return Ok(None) };
        if mailbox.is_some_and(|m| m != mb) { return Ok(None); }
        let n: i64 = match mailbox {
            Some(m) => self.db.query_row("SELECT count(*) FROM msg WHERE mailbox=?1 AND (date > ?2 OR (date = ?2 AND id > ?3))", params![m, date, id], |r| r.get(0))?,
            None => self.db.query_row("SELECT count(*) FROM msg WHERE (date > ?1 OR (date = ?1 AND id > ?2))", params![date, id], |r| r.get(0))?,
        };
        Ok(Some(n as usize))
    }

    /// Full-text search results as list rows (best match first), at most `limit`.
    pub fn search_rows(&self, q: &str, limit: usize) -> rusqlite::Result<Vec<Row>> {
        let ids: Vec<i64> = self.search(q)?.into_iter().take(limit).map(|h| h.id).collect();
        let mut out = Vec::with_capacity(ids.len());
        let mut st = self.db.prepare(&format!("SELECT {} FROM msg m WHERE m.id=?", Self::ROW_COLS))?;
        for id in ids {
            if let Some(r) = st.query_map([id], Self::row)?.next() { out.push(r?); }
        }
        Ok(out)
    }

    pub fn count(&self) -> rusqlite::Result<i64> {
        self.db.query_row("SELECT count(*) FROM msg", [], |r| r.get(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(n: &str) -> String {
        let p = std::env::temp_dir().join(format!("mailcore-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        p.to_string_lossy().into_owned()
    }

    fn edit(host: &str, port: u16, smtp: Option<(&str, u16, &str)>) -> ConnectionEdit {
        ConnectionEdit { host: host.into(), port, username: "me@x.example".into(), oauth_client_id: String::new(),
            smtp: smtp.map(|(h, p, s)| SmtpSettings { host: h.into(), port: p, security: s.into(), username: None }) }
    }

    #[test]
    fn marking_read_changes_every_copy_queues_the_server_change_and_can_be_undone() {
        let st = Store::open(&tmp("seen")).unwrap();
        let id = st.ingest(b"Message-ID: <a@x>\r\nSubject: s\r\n\r\nbody\r\n", "INBOX").unwrap().0;
        st.record_remote("a", "INBOX", 5, id, 0).unwrap();
        st.record_remote("a", "All", 9, id, 0).unwrap();
        st.record_remote("b", "INBOX", 1, id, SEEN).unwrap(); // already read in this copy
        assert_eq!(st.set_seen(id, true).unwrap(), 2, "two copies changed, the third already was");
        assert!(st.remote_flags("a", "INBOX").unwrap()[&5] & SEEN != 0 && st.remote_flags("a", "All").unwrap()[&9] & SEEN != 0);
        assert_eq!(st.pending_flags("a").unwrap().len(), 2);
        assert!(st.pending_flags("b").unwrap().is_empty(), "nothing to tell a server that already has it");
        assert_eq!(st.set_seen(id, true).unwrap(), 0, "marking again is a no-op");
        assert_eq!(st.accounts_with_pending_flags().unwrap(), ["a"]);
        assert_eq!(st.pending_uids("a", "INBOX").unwrap().into_iter().collect::<Vec<_>>(), [5]);
        // changing the mind replaces the queued change, it does not add a second one
        assert_eq!(st.set_seen(id, false).unwrap(), 3);
        let p = st.pending_flags("a").unwrap();
        assert!(p.len() == 2 && p.iter().all(|x| !x.3), "{p:?}");
        // a row is cleared only if it still says what was sent
        st.clear_pending_flags("a", "INBOX", "\\Seen", true, &[5]).unwrap();
        assert_eq!(st.pending_flags("a").unwrap().len(), 2, "the user changed their mind: the clear of the old change does nothing");
        st.clear_pending_flags("a", "INBOX", "\\Seen", false, &[5]).unwrap();
        assert_eq!(st.pending_flags("a").unwrap().len(), 1);
    }

    #[test]
    fn an_account_the_user_switched_offline_is_remembered() {
        let dir = tmp("offline");
        { let st = Store::open(&dir).unwrap(); st.set_account_offline("b", true).unwrap(); st.set_account_offline("a", true).unwrap(); st.set_account_offline("a", true).unwrap(); st.set_account_offline("b", false).unwrap(); }
        assert_eq!(Store::open(&dir).unwrap().offline_accounts().unwrap(), ["a"], "survives a reopen; switching on forgets it; twice is the same as once");
    }

    #[test]
    fn editing_a_connection_validates_keeps_the_id_and_drops_pins_of_a_changed_server() {
        let st = Store::open(&tmp("conn")).unwrap();
        st.add_account(&AccountRow { id: "me@x.example@imap.x.example".into(), host: "imap.x.example".into(), port: 993, username: "me@x.example".into(), ..Default::default() }).unwrap();
        let id = "me@x.example@imap.x.example";
        let pins = AccountTrust { pin_sha256: Some(vec![1; 32]), baseline_level: 2, backend: "rustls".into(), allow_insecure: true, smtp_pin_sha256: Some(vec![2; 32]) };
        st.set_trust(id, &pins).unwrap();

        // bad values change nothing
        for bad in [edit("", 993, None), edit("bad host", 993, None), edit("imap.x.example", 0, None), edit("imap.x.example", 993, Some(("smtp.x.example", 465, "plain")))] {
            assert!(st.set_connection(id, bad).is_err());
        }
        assert!(st.set_connection("nobody", edit("h.example", 993, None)).is_err());
        assert_eq!(st.accounts().unwrap()[0].host, "imap.x.example");
        let t = st.trust(id).unwrap().unwrap();
        assert!(t.pin_sha256.is_some() && t.smtp_pin_sha256.is_some() && t.baseline_level == 2 && t.allow_insecure, "a rejected edit leaves the trust record alone");

        // the outgoing server is added (it was none): that is a change of the outgoing server only
        st.set_connection(id, edit(" IMAP.X.example ", 993, Some(("smtp.x.example", 587, "starttls")))).unwrap();
        let r = &st.accounts().unwrap()[0];
        assert_eq!((r.id.as_str(), r.host.as_str(), r.smtp.as_ref().map(|m| (m.port, m.security.as_str()))), (id, "imap.x.example", Some((587, "starttls"))));
        assert!(st.trust(id).unwrap().unwrap().pin_sha256.is_some());
        let t = st.trust(id).unwrap().unwrap();
        assert!(t.smtp_pin_sha256.is_none() && t.baseline_level == 0 && !t.allow_insecure, "the outgoing server changed: its pin, the level and the override are gone: {t:?}");
        assert!(t.pin_sha256.is_some(), "the incoming server did not change: its pin stays");

        // the incoming server changes: its pin goes too; the account id is unchanged so mail and credentials stay attached
        st.set_trust(id, &pins).unwrap();
        st.set_connection(id, edit("mail.y.example", 143, Some(("smtp.x.example", 587, "starttls")))).unwrap();
        let r = &st.accounts().unwrap()[0];
        assert_eq!((r.id.as_str(), r.host.as_str(), r.port), (id, "mail.y.example", 143));
        let t = st.trust(id).unwrap().unwrap();
        assert!(t.pin_sha256.is_none() && t.smtp_pin_sha256.is_some(), "{t:?}");

        // removing the outgoing server; oauth client id only for oauth accounts
        let mut e = edit("mail.y.example", 143, None);
        e.oauth_client_id = "cid".into();
        st.set_connection(id, e).unwrap();
        let r = &st.accounts().unwrap()[0];
        assert!(r.smtp.is_none() && r.oauth_client_id.is_empty(), "a password account keeps no client id");
    }

    #[test]
    fn multilingual_roundtrip_dedup_and_search() {
        let st = Store::open(&tmp("t1")).unwrap();
        let mut mb = Vec::new();
        mb.extend_from_slice("From - x\nFrom: a@x.com\nSubject: =?UTF-8?B?4Liq4Lin4Lix4Liq4LiU4Li14LiE4Lij4Lix4Lia?=\nContent-Type: text/plain; charset=utf-8\n\nประชุมพรุ่งนี้ 🎉\n\n".as_bytes());
        mb.extend_from_slice("From - x\nFrom: b@x.com\nSubject: t\nContent-Type: text/plain; charset=utf-8\n\n明日の会議は10時です\n\n".as_bytes());
        mb.extend_from_slice("From - x\nFrom: c@x.com\nSubject: =?UTF-8?B?5Lit5paH5rWL6K+V?=\nContent-Type: text/plain; charset=utf-8\n\n你好，世界\n\n".as_bytes());
        mb.extend_from_slice(b"From - x\nFrom: d@x.com\nSubject: sj\nContent-Type: text/plain; charset=Shift_JIS\nContent-Transfer-Encoding: 8bit\n\n");
        mb.extend_from_slice(&[0x93, 0xfa, 0x96, 0x7b, 0x8c, 0xea, b'\n', b'\n']);
        // duplicate of the first message
        mb.extend_from_slice("From - x\nFrom: a@x.com\nSubject: =?UTF-8?B?4Liq4Lin4Lix4Liq4LiU4Li14LiE4Lij4Lix4Lia?=\nContent-Type: text/plain; charset=utf-8\n\nประชุมพรุ่งนี้ 🎉\n\n".as_bytes());
        let f = std::env::temp_dir().join(format!("mailcore-mbox-{}", std::process::id()));
        fs::write(&f, &mb).unwrap();

        let s = st.import_mbox(f.to_str().unwrap(), "test", |_| {}).unwrap();
        assert_eq!((s.seen, s.added, s.duplicates), (5, 4, 1));
        assert_eq!(st.count().unwrap(), 4);

        assert_eq!(st.search("ประชุม").unwrap().len(), 1);   // Thai body
        assert_eq!(st.search("会議は").unwrap().len(), 1);     // Japanese
        assert_eq!(st.search("世界").unwrap().len(), 0);       // <3 chars: subject-only LIKE fallback
        assert_eq!(st.search("你好，世界").unwrap().len(), 1);  // Chinese, trigram path
        assert_eq!(st.search("🎉").unwrap().len(), 0);        // 1 char: fallback, subject only
        assert_eq!(st.search("日本語").unwrap().len(), 1);      // decoded from Shift_JIS
    }

    // ---- attachment dedup -------------------------------------------------

    fn b64(data: &[u8], nl: &str) -> String {
        const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for (i, c) in data.chunks(3).enumerate() {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for k in 0..4 {
                out.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
            }
            if (i + 1) % 19 == 0 { out.push_str(nl); }
        }
        out.push_str(nl);
        out
    }

    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2654435761).max(1);
        (0..n).map(|_| { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x as u8 }).collect()
    }

    fn with_attachment(subject: &str, body: &str, att: &[u8], nl: &str) -> Vec<u8> {
        format!("From: a@x.com{nl}Subject: {subject}{nl}MIME-Version: 1.0{nl}Content-Type: multipart/mixed; boundary=\"B\"{nl}{nl}--B{nl}Content-Type: text/plain; charset=utf-8{nl}{nl}{body}{nl}--B{nl}Content-Type: application/pdf; name=\"f.pdf\"{nl}Content-Transfer-Encoding: base64{nl}Content-Disposition: attachment; filename=\"f.pdf\"{nl}{nl}{}--B--{nl}",
            b64(att, nl)).into_bytes()
    }

    fn count_files(dir: &std::path::Path) -> usize {
        fs::read_dir(dir).map(|rd| rd.filter_map(|e| e.ok()).map(|e| {
            let p = e.path();
            if p.is_dir() { count_files(&p) } else { 1 }
        }).sum()).unwrap_or(0)
    }

    #[test]
    fn same_attachment_is_stored_once_and_messages_rebuild_exactly() {
        let dir = tmp("dedup1");
        let st = Store::open(&dir).unwrap();
        let att = noise(60_000, 7);
        let m1 = with_attachment("one", "hello", &att, "\r\n");
        let m2 = with_attachment("two", "สวัสดี 🎉", &att, "\r\n");
        let m3 = with_attachment("three", "different file", &noise(60_000, 9), "\r\n");
        let ids: Vec<i64> = [&m1, &m2, &m3].iter().map(|m| st.ingest(m, "t").unwrap().0).collect();
        assert_eq!(st.raw(ids[0]).unwrap(), m1);
        assert_eq!(st.raw(ids[1]).unwrap(), m2);
        assert_eq!(st.raw(ids[2]).unwrap(), m3);
        assert_eq!(count_files(&std::path::Path::new(&dir).join("parts")), 2, "two distinct attachments, not three");
        let rows: i64 = st.db.query_row("SELECT count(*) FROM msg_part", [], |r| r.get(0)).unwrap();
        assert_eq!(rows, 3);
        assert_eq!(st.verify_all(|_, _| {}).unwrap(), (3, vec![]));
        assert_eq!(st.search("สวัสดี").unwrap().len(), 1, "search still works on externalized messages");
    }

    /// Every file under `root`, as paths relative to `root`.
    fn all_files(root: &std::path::Path, out: &mut Vec<String>) {
        fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
            if let Ok(rd) = fs::read_dir(dir) { for e in rd.filter_map(|e| e.ok()) { let p = e.path(); if p.is_dir() { walk(root, &p, out) } else { out.push(p.strip_prefix(root).unwrap().display().to_string()) } } }
        }
        walk(root, root, out);
    }

    #[test]
    fn preparing_on_many_threads_stores_exactly_what_ingest_stores() {
        let att = noise(60_000, 1); // one attachment shared by 40 messages: several threads write the same part file at once
        let mut msgs: Vec<Vec<u8>> = (0..40).map(|i| with_attachment(&format!("m{i}"), &format!("body {i} ไทย"), &att, "\r\n")).collect();
        msgs.extend((0..10).map(|i| with_attachment(&format!("u{i}"), "unique", &noise(30_000, 100 + i), "\n")));
        msgs.push(msgs[3].clone()); // an exact duplicate inside the batch
        let hex: String = noise(120_000, 5).iter().map(|b| format!("{b:02x}")).collect(); // too big to stay in SQLite after compression
        msgs.push(format!("From: a@x.com\r\nSubject: big plain\r\n\r\n{hex}\r\n").into_bytes());
        msgs.push(b"From: a@x.com\r\nSubject: tiny\r\n\r\nhi\r\n".to_vec());

        // reference: ingest one by one
        let (da, db) = (tmp("par-a"), tmp("par-b"));
        let a = Store::open(&da).unwrap();
        let want: Vec<(i64, bool)> = msgs.iter().map(|m| a.ingest(m, "box").unwrap()).collect();

        // the same messages prepared by 6 threads (in no particular order), written in order on this thread
        let b = Store::open(&db).unwrap();
        let files = b.files();
        let prepared: Vec<std::sync::Mutex<Option<Result<ingest::Prepared, String>>>> = msgs.iter().map(|_| std::sync::Mutex::new(None)).collect();
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..6 {
                sc.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if i >= msgs.len() { break; }
                    *prepared[i].lock().unwrap() = Some(files.prepare(&msgs[i]));
                });
            }
        });
        let got: Vec<(i64, bool)> = prepared.into_iter().map(|p| b.commit_prepared(p.into_inner().unwrap().unwrap().unwrap(), "box").unwrap()).collect();

        assert_eq!(got, want, "same ids, same 'newly added' answers (the duplicate is not added twice)");
        for (m, (id, _)) in msgs.iter().zip(&got) { assert_eq!(&b.raw(*id).unwrap(), m, "byte-exact"); }
        assert_eq!(b.verify_all(|_, _| {}).unwrap().1, Vec::<i64>::new());
        let (mut fa, mut fb) = (vec![], vec![]);
        all_files(std::path::Path::new(&da), &mut fa);
        all_files(std::path::Path::new(&db), &mut fb);
        fa.retain(|f| f.starts_with("parts") || f.starts_with("blobs"));
        fb.retain(|f| f.starts_with("parts") || f.starts_with("blobs"));
        fa.sort(); fb.sort();
        assert_eq!(fa, fb, "the same part and blob files, and no temp files left behind");
        assert!(!fb.iter().any(|f| f.contains(".tmp")));
        assert!(fb.iter().any(|f| f.starts_with("blobs")), "the big message went to a file: {fb:?}");
        assert_eq!(b.count().unwrap(), a.count().unwrap());
        let rows = |st: &Store, t: &str| st.db.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get::<_, i64>(0)).unwrap();
        for t in ["part", "msg_part", "msg"] { assert_eq!(rows(&b, t), rows(&a, t), "table {t}"); }
        // absolute numbers (the reference shares the write half): 1 shared + 10 unique attachments; 50 messages carry one; 52 distinct messages
        assert_eq!((rows(&b, "part"), rows(&b, "msg_part"), rows(&b, "msg")), (11, 50, 52));
        assert_eq!(b.search("ไทย").unwrap().len(), 40, "the text is indexed");
    }

    #[test]
    fn small_attachment_stays_inline() {
        let dir = tmp("dedup2");
        let st = Store::open(&dir).unwrap();
        let m = with_attachment("s", "x", &noise(2_000, 3), "\r\n");
        let (id, _) = st.ingest(&m, "t").unwrap();
        assert_eq!(count_files(&std::path::Path::new(&dir).join("parts")), 0);
        assert_eq!(st.raw(id).unwrap(), m);
    }

    #[test]
    fn lf_only_and_odd_messages_still_roundtrip() {
        let dir = tmp("dedup3");
        let st = Store::open(&dir).unwrap();
        let big = noise(50_000, 5);
        let lf = with_attachment("lf", "body", &big, "\n");
        let mut no_final_newline = with_attachment("nonl", "body", &big, "\r\n");
        while no_final_newline.ends_with(b"\r\n") { no_final_newline.truncate(no_final_newline.len() - 2); }
        let junk = format!("From: j@x.com\r\nSubject: j\r\nContent-Type: multipart/mixed; boundary=\"Q\"\r\n\r\n--Q\r\nContent-Type: image/png\r\nContent-Transfer-Encoding: base64\r\n\r\n{}", "A".repeat(40_000)).into_bytes();
        for m in [&lf, &no_final_newline, &junk] {
            let (id, _) = st.ingest(m, "t").unwrap();
            assert_eq!(&st.raw(id).unwrap(), m);
        }
        assert_eq!(st.verify_all(|_, _| {}).unwrap().1, Vec::<i64>::new());
    }

    #[test]
    fn attached_email_with_its_own_big_attachment_does_not_overlap() {
        let dir = tmp("dedup4");
        let st = Store::open(&dir).unwrap();
        let inner = String::from_utf8(with_attachment("inner", "in", &noise(40_000, 11), "\r\n")).unwrap();
        let outer = format!("From: o@x.com\r\nSubject: outer\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"O\"\r\n\r\n--O\r\nContent-Type: text/plain\r\n\r\nsee attached\r\n--O\r\nContent-Type: message/rfc822\r\n\r\n{inner}\r\n--O--\r\n").into_bytes();
        let (id, _) = st.ingest(&outer, "t").unwrap();
        assert_eq!(st.raw(id).unwrap(), outer);
    }

    // ---- listing for the UI --------------------------------------------------

    fn mail(n: u32, date: &str) -> Vec<u8> {
        format!("From: p{n}@x.com\r\nSubject: subject {n}\r\nDate: {date}\r\nMessage-ID: <{n}@x>\r\n\r\nbody {n}\r\n").into_bytes()
    }

    #[test]
    fn list_is_newest_first_paged_and_filtered_by_folder() {
        let st = Store::open(&tmp("list1")).unwrap();
        for (n, d, f) in [(1, "Mon, 01 Jan 2024 10:00:00 +0000", "A"), (2, "Tue, 02 Jan 2024 10:00:00 +0000", "A"),
                          (3, "Wed, 03 Jan 2024 10:00:00 +0000", "B"), (4, "Thu, 04 Jan 2024 10:00:00 +0000", "A")] {
            st.ingest(&mail(n, d), f).unwrap();
        }
        let all: Vec<String> = st.list(None, 0, 10).unwrap().into_iter().map(|r| r.subject).collect();
        assert_eq!(all, ["subject 4", "subject 3", "subject 2", "subject 1"]);
        let page2: Vec<String> = st.list(None, 2, 2).unwrap().into_iter().map(|r| r.subject).collect();
        assert_eq!(page2, ["subject 2", "subject 1"]);
        let a: Vec<String> = st.list(Some("A"), 0, 10).unwrap().into_iter().map(|r| r.subject).collect();
        assert_eq!(a, ["subject 4", "subject 2", "subject 1"]);
        assert_eq!((st.count_in(None).unwrap(), st.count_in(Some("A")).unwrap(), st.count_in(Some("zzz")).unwrap()), (4, 3, 0));
        assert!(st.list(None, 100, 10).unwrap().is_empty(), "paging past the end is just empty");
    }

    #[test]
    fn flag_changes_from_several_threads_at_once_never_fail_with_database_is_locked() {
        let dir = std::env::temp_dir().join(format!("mmail-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let d = dir.to_str().unwrap().to_string();
        let ids: Vec<i64> = {
            let st = Store::open(&d).unwrap();
            (0..4).map(|n| {
                let (id, _) = st.ingest(format!("From: a@x.example\r\nSubject: m{n}\r\nMessage-ID: <race{n}@x>\r\nDate: Mon, 01 Jan 2029 10:00:00 +0000\r\n\r\nhi\r\n").as_bytes(), "INBOX").unwrap();
                st.record_remote("a", "INBOX", n + 1, id, 0).unwrap();
                id
            }).collect()
        };
        let hs: Vec<_> = ids.iter().map(|id| { let (d, id) = (d.clone(), *id); std::thread::spawn(move || {
            let st = Store::open(&d).unwrap();
            for k in 0..60 { st.set_seen(id, k % 2 == 0).unwrap(); st.set_keyword(id, "$label1", k % 2 == 0).unwrap(); st.set_flag_bit(id, FLAGGED, "\\Flagged", k % 3 == 0).unwrap(); }
        }) }).collect();
        for h in hs { h.join().unwrap(); }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sending_a_reply_marks_the_original_answered_and_a_read_receipt_does_not() {
        let dir = std::env::temp_dir().join(format!("mmail-ans-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let st = Store::open(dir.to_str().unwrap()).unwrap();
        let (orig, _) = st.ingest(b"From: ann@x.example\r\nTo: me@x.example\r\nSubject: hi\r\nMessage-ID: <o1@x.example>\r\nDate: Mon, 01 Jan 2029 10:00:00 +0000\r\n\r\nhello\r\n", "INBOX").unwrap();
        st.record_remote("a", "INBOX", 7, orig, SEEN).unwrap();
        let reply = b"From: me@x.example\r\nTo: ann@x.example\r\nSubject: Re: hi\r\nMessage-ID: <r1@x.example>\r\nIn-Reply-To: <o1@x.example>\r\nDate: Mon, 01 Jan 2029 11:00:00 +0000\r\n\r\nyes\r\n";
        let receipt = b"From: me@x.example\r\nTo: ann@x.example\r\nSubject: Read: hi\r\nMessage-ID: <r2@x.example>\r\nIn-Reply-To: <o1@x.example>\r\nContent-Type: multipart/report; report-type=disposition-notification; boundary=b\r\n\r\n--b--\r\n";
        let rc = st.enqueue(receipt, "a", &["ann@x.example".to_string()], 1).unwrap();
        st.outbox_sent(rc).unwrap();
        assert_eq!(st.flags_of("a", "INBOX", 7).unwrap().unwrap() & ANSWERED, 0, "a read receipt does not answer the message");
        let id = st.enqueue(reply, "a", &["ann@x.example".to_string()], 1).unwrap();
        assert_eq!(st.flags_of("a", "INBOX", 7).unwrap().unwrap() & ANSWERED, 0, "queued is not sent");
        st.outbox_sent(id).unwrap();
        assert_ne!(st.flags_of("a", "INBOX", 7).unwrap().unwrap() & ANSWERED, 0);
        assert_eq!(st.pending_flags("a").unwrap(), [("INBOX".to_string(), 7, "\\Answered".to_string(), true)]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folders_report_counts_and_unread_from_server_flags() {
        let st = Store::open(&tmp("list2")).unwrap();
        let (a, _) = st.ingest(&mail(1, "Mon, 01 Jan 2024 10:00:00 +0000"), "INBOX").unwrap();
        let (b, _) = st.ingest(&mail(2, "Tue, 02 Jan 2024 10:00:00 +0000"), "INBOX").unwrap();
        st.ingest(&mail(3, "Wed, 03 Jan 2024 10:00:00 +0000"), "archive/2023").unwrap(); // archive-only
        st.record_remote("acct", "INBOX", 1, a, 0).unwrap();      // unseen on the server
        st.record_remote("acct", "INBOX", 2, b, SEEN).unwrap();   // seen
        let f = st.folders().unwrap();
        assert_eq!(f, vec![
            FolderInfo { name: "archive/2023".into(), count: 1, unread: 0 },
            FolderInfo { name: "INBOX".into(), count: 2, unread: 1 },
        ]);
        let rows = st.list(Some("INBOX"), 0, 10).unwrap();
        assert_eq!(rows.iter().map(|r| (r.subject.as_str(), r.unread)).collect::<Vec<_>>(), [("subject 2", false), ("subject 1", true)]);
        // read on another device: unread clears after the next flag sync
        st.update_flags("acct", "INBOX", &[(1, SEEN)]).unwrap();
        assert_eq!(st.folders().unwrap()[1].unread, 0);
    }

    #[test]
    fn search_rows_return_full_rows_and_handle_odd_input() {
        let st = Store::open(&tmp("list3")).unwrap();
        st.ingest("From: a@x.com\r\nSubject: ประชุมทีม\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nพรุ่งนี้ 10 โมง\r\n".as_bytes(), "t").unwrap();
        st.ingest(&mail(2, "Tue, 02 Jan 2024 10:00:00 +0000"), "t").unwrap();
        let r = st.search_rows("ประชุม", 50).unwrap();
        assert_eq!((r.len(), r[0].subject.as_str(), r[0].from.as_str()), (1, "ประชุมทีม", "a@x.com"));
        for q in ["\"", "'; DROP TABLE msg; --", "a\"b", "*", "  ", "NEAR(", ""] {
            st.search_rows(q, 50).unwrap_or_else(|e| panic!("query {q:?} must not error: {e}"));
        }
        assert_eq!(st.count().unwrap(), 2);
    }

    #[test]
    fn position_matches_list_order_and_follows_new_mail() {
        let st = Store::open(&tmp("pos")).unwrap();
        let ids: Vec<i64> = (1..=5).map(|n| st.ingest(&mail(n, &format!("Mon, 0{n} Jan 2024 10:00:00 +0000")), if n % 2 == 0 { "B" } else { "A" }).unwrap().0).collect();
        for (i, row) in st.list(None, 0, 10).unwrap().iter().enumerate() {
            assert_eq!(st.position(row.id, None).unwrap(), Some(i), "all-mail position of {}", row.subject);
        }
        for (i, row) in st.list(Some("A"), 0, 10).unwrap().iter().enumerate() {
            assert_eq!(st.position(row.id, Some("A")).unwrap(), Some(i));
        }
        assert_eq!(st.position(ids[1], Some("A")).unwrap(), None, "not in that folder");
        let before = st.position(ids[0], None).unwrap().unwrap();
        st.ingest(&mail(9, "Tue, 09 Jan 2024 10:00:00 +0000"), "A").unwrap(); // newer mail arrives
        assert_eq!(st.position(ids[0], None).unwrap().unwrap(), before + 1, "selection moves down by one");
        assert_eq!(st.position(999_999, None).unwrap(), None);
    }

    // ---- outbox ----------------------------------------------------------------

    fn queue_one(st: &Store, n: u32, now: i64) -> i64 {
        let raw = format!("From: me@x.com\r\nTo: you@x.com\r\nSubject: out {n}\r\nMessage-ID: <out{n}@x>\r\n\r\nhello {n}\r\n");
        st.enqueue(raw.as_bytes(), "acct", &["you@x.com".to_string(), "other@x.com".to_string()], now).unwrap()
    }

    #[test]
    fn queued_message_is_stored_claimed_once_and_moves_to_sent() {
        let st = Store::open(&tmp("ob1")).unwrap();
        let id = queue_one(&st, 1, 1000);
        assert_eq!(st.folders().unwrap().iter().map(|f| (f.name.as_str(), f.count)).collect::<Vec<_>>(), [("Outbox", 1)]);
        assert!(st.raw(id).unwrap().starts_with(b"From: me@x.com"), "the exact composed bytes are kept");

        let item = st.outbox_claim(1000).unwrap().expect("due");
        assert_eq!((item.msg_id, item.rcpts.clone(), item.account.as_str()), (id, vec!["you@x.com".into(), "other@x.com".into()], "acct"));
        assert!(st.outbox_claim(1000).unwrap().is_none(), "already claimed: a second sender must not get it");
        assert_eq!(st.outbox_list().unwrap()[0].state, "sending");

        st.outbox_sent(id).unwrap();
        assert!(st.outbox_list().unwrap().is_empty());
        assert_eq!(st.folders().unwrap().iter().map(|f| (f.name.as_str(), f.count)).collect::<Vec<_>>(), [("Sent", 1)]);
    }

    #[test]
    fn future_messages_wait_and_the_next_wake_is_reported() {
        let st = Store::open(&tmp("ob2")).unwrap();
        assert_eq!(st.outbox_next_wake().unwrap(), None);
        let id = queue_one(&st, 1, 1000);
        st.outbox_claim(1000).unwrap();
        assert_eq!(st.outbox_failed_temporarily(id, "451 try later", 1000).unwrap(), Some(1060));
        assert!(st.outbox_claim(1059).unwrap().is_none(), "not due yet");
        assert_eq!(st.outbox_next_wake().unwrap(), Some(1060));
        let again = st.outbox_claim(1060).unwrap().expect("due now");
        assert_eq!((again.msg_id, again.attempts, again.last_error.as_deref()), (id, 1, Some("451 try later")));
    }

    #[test]
    fn retries_back_off_then_give_up_and_can_be_retried_by_the_user() {
        assert_eq!([1, 2, 3, 4, 5, 6].map(retry_delay), [Some(60), Some(300), Some(900), Some(3600), Some(14400), None]);
        let st = Store::open(&tmp("ob3")).unwrap();
        let id = queue_one(&st, 1, 0);
        let mut now = 0;
        for _ in 0..5 {
            let it = st.outbox_claim(now).unwrap().expect("due");
            now = st.outbox_failed_temporarily(it.msg_id, "timeout", now).unwrap().expect("scheduled");
        }
        st.outbox_claim(now).unwrap().expect("sixth try");
        assert_eq!(st.outbox_failed_temporarily(id, "timeout", now).unwrap(), None, "gives up after the schedule runs out");
        let it = &st.outbox_list().unwrap()[0];
        assert_eq!((it.state.as_str(), it.last_error.as_deref()), ("failed", Some("timeout")));
        assert!(st.outbox_claim(i64::MAX).unwrap().is_none(), "failed messages are not retried automatically");
        assert_eq!(st.folders().unwrap()[0].name, "Outbox", "and never reach Sent");

        st.outbox_retry_now(id, now).unwrap();
        assert_eq!(st.outbox_claim(now).unwrap().unwrap().attempts, 0);
    }

    #[test]
    fn permanent_failure_is_not_retried_and_a_crash_requeues_sending_rows() {
        let st = Store::open(&tmp("ob4")).unwrap();
        let (a, b) = (queue_one(&st, 1, 0), queue_one(&st, 2, 0));
        let it = st.outbox_claim(0).unwrap().unwrap();
        assert_eq!(it.msg_id, a);
        st.outbox_failed_permanently(a, "550 no such user").unwrap();
        assert!(st.outbox_list().unwrap().iter().any(|i| i.msg_id == a && i.state == "failed"));

        let it = st.outbox_claim(0).unwrap().unwrap();
        assert_eq!(it.msg_id, b);
        // the app dies here; on next start:
        assert_eq!(st.outbox_recover().unwrap(), 1);
        assert_eq!(st.outbox_claim(0).unwrap().unwrap().msg_id, b, "the interrupted message is sent again");
    }

    #[test]
    fn empty_recipient_list_is_refused() {
        let st = Store::open(&tmp("ob5")).unwrap();
        assert!(st.enqueue(b"From: a@b.c\r\n\r\nx", "acct", &[], 0).is_err());
        assert_eq!(st.count().unwrap(), 0, "nothing stored");
    }

    #[test]
    fn multi_word_search_matches_each_word_in_any_order() {
        let st = Store::open(&tmp("srch")).unwrap();
        st.ingest("From: a@x.com\r\nSubject: Q431 รายงานสรุป W ประจำวันที่ 29/12/2023\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nขอแสดงความนับถือ Support Lead\r\n".as_bytes(), "t").unwrap();
        st.ingest(b"From: b@x.com\r\nSubject: unrelated\r\n\r\nQ431 only here\r\n", "t").unwrap();
        let n = |q: &str| st.search(q).unwrap().len();
        assert_eq!(n("Q431 รายงานสรุป 29/12/2023"), 1, "the words are not adjacent in the subject");
        assert_eq!(n("29/12/2023 Q431"), 1, "order does not matter");
        assert_eq!(n("ประจำวัน 29/12"), 1, "each word is a substring, no spaces needed in Thai");
        assert_eq!(n("Q431 Support"), 1, "words may be split between subject and body");
        assert_eq!(n("Q431"), 2);
        assert_eq!(n("Q431 nonexistentword"), 0, "every word must match");
        assert_eq!(n("Q431 W"), n("Q431"), "a 1-2 character word cannot use the index and is ignored when other words exist");
        assert_eq!(n("  Q431   รายงานสรุป  "), 1, "extra spaces are fine");
        assert_eq!(n(""), 0);
        assert_eq!(n("   "), 0);
        for q in ["\"", "a\"b c\"d", "NEAR(a b)", "x AND OR NOT", "*", "';--", "%", "_"] { st.search(q).unwrap_or_else(|e| panic!("{q:?}: {e}")); }
        assert_eq!(st.count().unwrap(), 2);
    }

    #[test]
    fn short_only_queries_match_subjects_literally() {
        let st = Store::open(&tmp("srch2")).unwrap();
        st.ingest("From: a@x.com\r\nSubject: 100% sure\r\n\r\nx\r\n".as_bytes(), "t").unwrap();
        st.ingest("From: a@x.com\r\nSubject: 1000 items\r\n\r\nx\r\n".as_bytes(), "t").unwrap();
        assert_eq!(st.search("0%").unwrap().len(), 1, "% is literal, not a wildcard");
        assert_eq!(st.search("00").unwrap().len(), 2);
    }

    #[test]
    fn broken_stored_subjects_are_repaired_in_the_column_and_the_search_index() {
        let st = Store::open(&tmp("subjfix")).unwrap();
        let thai = "รายงานประจำวัน";
        let b = thai.as_bytes();
        let enc = |d: &[u8]| { const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"; let mut o = String::new(); for c in d.chunks(3) { let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32; for k in 0..4 { o.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); } } o };
        let raw = format!("From: a@x.com\r\nSubject: =?UTF-8?B?{}?=\r\n =?UTF-8?B?{}?=\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nbody\r\n", enc(&b[..11]), enc(&b[11..]));
        // new mail is decoded correctly at ingest
        let (id, _) = st.ingest(raw.as_bytes(), "t").unwrap();
        assert_eq!(st.list(None, 0, 1).unwrap()[0].subject, thai);
        // simulate the old, damaged state (what 846 stored messages have)
        st.db.execute("UPDATE msg SET subject=? WHERE id=?", params!["ใบสั่ง\u{FFFD}\u{FFFD}ซ่อม", id]).unwrap();
        st.db.execute("DELETE FROM msg_fts WHERE rowid=?", [id]).unwrap();
        st.db.execute("INSERT INTO msg_fts(rowid,subject,body) VALUES(?,?,?)", params![id, "ใบสั่ง\u{FFFD}\u{FFFD}ซ่อม", "body"]).unwrap();
        assert!(st.search("ประจำวัน").unwrap().is_empty(), "the damaged index cannot find the word");
        assert_eq!(st.repair_subjects().unwrap(), 1);
        assert_eq!(st.list(None, 0, 1).unwrap()[0].subject, thai);
        assert_eq!(st.search("ประจำวัน").unwrap().len(), 1, "and now it can");
        assert_eq!(st.repair_subjects().unwrap(), 0, "nothing left to repair: running it again changes nothing");
        assert!(st.raw(id).unwrap() == raw.as_bytes(), "the stored message itself was never touched");
    }
}
