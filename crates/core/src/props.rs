//! What the Properties window says about a folder or an account. Read-only facts from the local store (counts, sizes) and from the
//! server's folder list; nothing here talks to a server.
use crate::sidebar::{resolve_roles_with, ListedFolder, Role};
use crate::Store;
use std::collections::HashMap;

/// Where a folder's role came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleSource { Inbox, Server, Name, Chosen, None }

#[derive(Debug, Clone, PartialEq)]
pub struct FolderProps {
    pub account: String,
    /// The server's own name for it.
    pub raw: String,
    pub delimiter: String,
    /// Attributes the server listed (lowercase, no backslash).
    pub attrs: Vec<String>,
    pub role: Role,
    pub source: RoleSource,
    pub messages: i64,
    pub unread: i64,
    /// Sum of the stored message sizes.
    pub bytes: i64,
    /// Folders listed below this one.
    pub subfolders: usize,
    /// The server's folder list is known (otherwise the facts below it are only what mail we hold says).
    pub listed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountProps {
    pub id: String, pub host: String, pub port: u16, pub username: String, pub folders: usize, pub messages: i64, pub unread: i64, pub bytes: i64,
    /// The server's storage quota as (used, limit) in KiB, when it has one.
    pub quota: Option<(u64, u64)>,
}

/// How full a quota is, in whole percent (rounded down; 100 at most when over).
pub fn quota_percent(used_kb: u64, limit_kb: u64) -> u8 { if limit_kb == 0 { 0 } else { (used_kb.saturating_mul(100) / limit_kb).min(100) as u8 } }

/// From this fullness on, the sidebar warns.
pub const QUOTA_WARN_PERCENT: u8 = 90;

/// 1,234 bytes -> "1.2 KB"
pub fn human_bytes(n: i64) -> String {
    let n = n.max(0) as f64;
    for (unit, size) in [("GB", 1e9), ("MB", 1e6), ("KB", 1e3)] {
        if n >= size { return format!("{:.1} {unit}", n / size); }
    }
    format!("{} bytes", n as i64)
}

fn grouped(n: i64) -> String {
    let s = n.abs().to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() { if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); } out.push(c); }
    if n < 0 { format!("-{out}") } else { out }
}

/// A server folder name as a person reads it (modified UTF-7 decoded): `Papierkorb`, `Entw\u{fc}rfe`.
pub fn readable_name(raw: &str) -> String { utf7_imap::decode_utf7_imap(raw.to_string()) }

/// The role as the user reads it (menus and dialogs).
pub fn role_title(r: Role) -> String { role_name(r).to_string() }

fn role_name(r: Role) -> &'static str {
    match r { Role::Inbox => "Inbox", Role::Drafts => "Drafts", Role::Sent => "Sent", Role::Junk => "Junk", Role::Trash => "Trash", Role::Archive => "Archive", Role::AllMail => "All Mail", _ => "Ordinary folder" }
}

impl FolderProps {
    /// Label and value, in display order.
    pub fn lines(&self) -> Vec<(String, String)> {
        let name = self.raw.split(self.delimiter.as_str()).filter(|_| !self.delimiter.is_empty()).map(|p| utf7_imap::decode_utf7_imap(p.to_string())).collect::<Vec<_>>();
        let shown = if name.is_empty() { utf7_imap::decode_utf7_imap(self.raw.clone()) } else { name.join(" › ") };
        let how = match self.source {
            RoleSource::Inbox => "the Inbox",
            RoleSource::Server => "the server says so",
            RoleSource::Name => "from its name",
            RoleSource::Chosen => "set by you",
            RoleSource::None => "",
        };
        let role = if how.is_empty() { role_name(self.role).to_string() } else { format!("{} ({how})", role_name(self.role)) };
        let mut v = vec![
            ("Name".to_string(), shown),
            ("Server name".into(), self.raw.clone()),
        ];
        if !self.delimiter.is_empty() { v.push(("Separator".into(), self.delimiter.clone())); }
        v.push(("Kind".into(), role));
        v.push(("Messages".into(), format!("{} ({} unread)", grouped(self.messages), grouped(self.unread))));
        v.push(("Size".into(), human_bytes(self.bytes)));
        if self.subfolders > 0 { v.push(("Folders inside".into(), grouped(self.subfolders as i64))); }
        if !self.attrs.is_empty() { v.push(("Server flags".into(), self.attrs.iter().map(|a| format!("\\{a}")).collect::<Vec<_>>().join(" "))); }
        if !self.listed { v.push(("Note".into(), "The server's folder list has not been read yet".into())); }
        v
    }
}

impl AccountProps {
    pub fn lines(&self) -> Vec<(String, String)> {
        let mut v = vec![
            ("Account".into(), self.username.clone()),
            ("Server".into(), format!("{}:{}", self.host, self.port)),
            ("Folders".into(), grouped(self.folders as i64)),
            ("Messages".into(), format!("{} ({} unread)", grouped(self.messages), grouped(self.unread))),
            ("Size".into(), human_bytes(self.bytes)),
        ];
        if let Some((used, limit)) = self.quota {
            v.push(("Server storage".into(), format!("{} of {} ({}%)", human_bytes(used as i64 * 1024), human_bytes(limit as i64 * 1024), quota_percent(used, limit))));
        }
        v
    }
}

impl Store {
    /// The facts about one folder of an account (its raw server name).
    pub fn folder_props(&self, account: &str, raw: &str) -> rusqlite::Result<FolderProps> {
        let listed = self.listed_folders(account)?;
        let known = !listed.is_empty();
        let chosen: HashMap<String, Role> = self.all_roles()?.remove(account).unwrap_or_default();
        let me = listed.iter().find(|f| f.name == raw).cloned().unwrap_or_else(|| ListedFolder::new(raw, None, Vec::<String>::new()));
        let mut all = listed.clone();
        if !all.iter().any(|f| f.name == raw) { all.push(me.clone()); }
        let role = resolve_roles_with(&all, &chosen).get(raw).copied().unwrap_or(Role::Folder);
        let source = if raw.eq_ignore_ascii_case("INBOX") { RoleSource::Inbox }
            else if chosen.contains_key(raw) { if role == Role::Folder { RoleSource::None } else { RoleSource::Chosen } }
            else if role == Role::Folder { RoleSource::None }
            else if me.special_use() == Some(role) { RoleSource::Server }
            else { RoleSource::Name };
        let (messages, unread): (i64, i64) = self.db.query_row(
            "SELECT count(DISTINCT msg_id), count(DISTINCT CASE WHEN (flags & 1)=0 THEN msg_id END) FROM remote WHERE account=?1 AND folder=?2", (account, raw), |r| Ok((r.get(0)?, r.get(1)?)))?;
        let bytes: i64 = self.db.query_row(
            "SELECT coalesce(sum(size),0) FROM msg WHERE id IN (SELECT msg_id FROM remote WHERE account=?1 AND folder=?2)", (account, raw), |r| r.get(0))?;
        let below = if me.delimiter.is_empty() { None } else { Some(format!("{raw}{}", me.delimiter)) };
        let subfolders = below.map(|p| listed.iter().filter(|f| f.name.starts_with(&p)).count()).unwrap_or(0);
        Ok(FolderProps { account: account.into(), raw: raw.into(), delimiter: me.delimiter.clone(), attrs: me.attrs.clone(), role, source, messages, unread, bytes, subfolders, listed: known })
    }

    /// The hierarchy delimiter the account's server uses ("" when unknown or flat).
    pub fn account_delimiter(&self, account: &str) -> rusqlite::Result<String> {
        Ok(self.listed_folders(account)?.into_iter().find_map(|f| (!f.delimiter.is_empty()).then_some(f.delimiter)).unwrap_or_default())
    }

    /// The folder new top-level folders must go inside, when the server keeps ALL personal folders below INBOX (Courier, some Dovecot
    /// setups: `INBOX.Sent`, `INBOX.Work`): a folder created next to INBOX would be refused there. None for servers that do not.
    /// (The server's NAMESPACE answer says this too, but the IMAP library in use cannot read that response; the LIST says the same.)
    pub fn account_top_parent(&self, account: &str) -> rusqlite::Result<Option<String>> {
        let listed = self.listed_folders(account)?;
        let delim = listed.iter().find_map(|f| (!f.delimiter.is_empty()).then(|| f.delimiter.clone())).unwrap_or_default();
        Ok(top_parent(&listed.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), &delim))
    }

    /// Remember how full the account's mailbox is (KiB).
    pub fn set_quota(&self, account: &str, used_kb: u64, limit_kb: u64) -> rusqlite::Result<()> {
        self.db.execute("INSERT INTO quota(account, used_kb, limit_kb) VALUES (?1, ?2, ?3) ON CONFLICT(account) DO UPDATE SET used_kb=excluded.used_kb, limit_kb=excluded.limit_kb", (account, used_kb as i64, limit_kb as i64))?;
        Ok(())
    }
    /// (used, limit) in KiB, if the server told us.
    pub fn quota(&self, account: &str) -> rusqlite::Result<Option<(u64, u64)>> {
        let mut st = self.db.prepare("SELECT used_kb, limit_kb FROM quota WHERE account=?1")?;
        let mut rows = st.query([account])?;
        Ok(match rows.next()? { Some(r) => Some((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)), None => None })
    }

    pub fn account_props(&self, id: &str) -> rusqlite::Result<Option<AccountProps>> {
        let Some(a) = self.accounts()?.into_iter().find(|a| a.id == id) else { return Ok(None) };
        let (messages, unread) = self.distinct_counts(id, None)?;
        let bytes: i64 = self.db.query_row("SELECT coalesce(sum(size),0) FROM msg WHERE id IN (SELECT msg_id FROM remote WHERE account=?1)", [id], |r| r.get(0))?;
        let folders = self.listed_folders(id)?.len();
        Ok(Some(AccountProps { id: a.id, host: a.host, port: a.port, username: a.username, folders, messages, unread, bytes, quota: self.quota(id)? }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::{Scope, FolderPref};
    use crate::AccountRow;

    fn store(n: &str) -> Store {
        let p = std::env::temp_dir().join(format!("mailcore-props-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        Store::open(p.to_str().unwrap()).unwrap()
    }
    fn msg(st: &Store, n: u32, acct: &str, folder: &str, flags: u8) -> i64 {
        let raw = format!("From: a@x.com\r\nTo: me@x.com\r\nSubject: s{n}\r\nDate: Mon, 01 Jan 2024 10:{:02}:00 +0000\r\nMessage-ID: <p{n}@x>\r\n\r\nbody {n}\r\n", n % 60);
        let id = st.ingest(raw.as_bytes(), folder).unwrap().0;
        st.record_remote(acct, folder, n, id, flags).unwrap();
        id
    }
    fn setup(n: &str) -> Store {
        let st = store(n);
        st.add_account(&AccountRow { id: "a".into(), host: "imap.x.example".into(), port: 993, username: "me@x.example".into(), ..Default::default() }).unwrap();
        st.set_listed_folders("a", &[
            ListedFolder::new("INBOX", Some("."), Vec::<String>::new()),
            ListedFolder::new("Gesendet", Some("."), ["\\Sent"]),
            ListedFolder::new("Papierkorb", Some("."), Vec::<String>::new()),
            ListedFolder::new("Work", Some("."), ["\\HasChildren"]),
            ListedFolder::new("Work.Plans", Some("."), Vec::<String>::new()),
        ]).unwrap();
        st
    }

    #[test]
    fn a_folder_says_where_its_role_comes_from_and_what_it_holds() {
        let st = setup("a");
        msg(&st, 1, "a", "Gesendet", 1);
        msg(&st, 2, "a", "Gesendet", 0);
        let p = st.folder_props("a", "Gesendet").unwrap();
        assert_eq!((p.role, p.source, p.messages, p.unread), (Role::Sent, RoleSource::Server, 2, 1));
        assert!(p.bytes > 0 && p.listed);
        assert_eq!(st.folder_props("a", "INBOX").unwrap().source, RoleSource::Inbox);
        let w = st.folder_props("a", "Work").unwrap();
        assert_eq!((w.role, w.source, w.subfolders, w.delimiter.as_str()), (Role::Folder, RoleSource::None, 1, "."));
        let lines = w.lines();
        assert!(lines.contains(&("Folders inside".to_string(), "1".to_string())) && lines.contains(&("Kind".to_string(), "Ordinary folder".to_string())), "{lines:?}");
        assert!(lines.iter().any(|l| l.0 == "Server flags" && l.1 == "\\haschildren"));
    }

    #[test]
    fn marking_a_folder_changes_the_role_everywhere_and_automatic_undoes_it() {
        let st = setup("b");
        // by name, "Papierkorb" is nothing; the user says it is the Trash
        assert_eq!(st.folder_props("a", "Papierkorb").unwrap().role, Role::Folder);
        st.set_folder_role("a", "Papierkorb", Some(Role::Trash)).unwrap();
        let p = st.folder_props("a", "Papierkorb").unwrap();
        assert_eq!((p.role, p.source), (Role::Trash, RoleSource::Chosen));
        assert_eq!(st.role_folders().unwrap().get(&Role::Trash), Some(&vec![("a".to_string(), "Papierkorb".to_string())]), "the unified Trash uses it");
        // the sidebar shows it as Trash too
        let g = st.sidebar().unwrap();
        let acct = &g.iter().find(|g| g.title == "Accounts").unwrap().nodes[0];
        assert_eq!(acct.children.iter().find(|n| n.raw == "Papierkorb").unwrap().role, Role::Trash);
        // a second folder given the same role takes it over: one folder per role
        st.set_folder_role("a", "Work", Some(Role::Trash)).unwrap();
        assert_eq!(st.folder_props("a", "Papierkorb").unwrap().role, Role::Folder);
        assert_eq!(st.folder_props("a", "Work").unwrap().role, Role::Trash);
        // "ordinary folder" beats the server's own SPECIAL-USE
        st.set_folder_role("a", "Gesendet", Some(Role::Folder)).unwrap();
        assert_eq!((st.folder_props("a", "Gesendet").unwrap().role, st.folder_props("a", "Gesendet").unwrap().source), (Role::Folder, RoleSource::None));
        assert!(st.role_folders().unwrap().get(&Role::Sent).is_none());
        // automatic: back to what the server says
        st.set_folder_role("a", "Gesendet", None).unwrap();
        assert_eq!(st.folder_props("a", "Gesendet").unwrap().role, Role::Sent);
        // the inbox cannot be changed; a role that is not a choice is refused
        assert!(st.set_folder_role("a", "INBOX", Some(Role::Trash)).is_err());
        assert!(st.set_folder_role("a", "Work", Some(Role::Inbox)).is_err());
        // the choice survives a new folder list and a change of the Manage page choices
        st.set_listed_folders("a", &st.listed_folders("a").unwrap()).unwrap();
        st.set_folder_prefs("a", &HashMap::from([("Work".to_string(), FolderPref { show: false, ..Default::default() })])).unwrap();
        assert_eq!(st.folder_props("a", "Work").unwrap().role, Role::Trash);
        let _ = Scope::All;
    }

    #[test]
    fn account_facts_and_sizes_read_well() {
        let st = setup("c");
        msg(&st, 1, "a", "INBOX", 0);
        msg(&st, 2, "a", "Work", 1);
        let a = st.account_props("a").unwrap().unwrap();
        assert_eq!((a.folders, a.messages, a.unread), (5, 2, 1));
        let l = a.lines();
        assert_eq!(l[0], ("Account".into(), "me@x.example".into()));
        assert_eq!(l[1].1, "imap.x.example:993");
        assert!(st.account_props("nope").unwrap().is_none());
        assert!(a.quota.is_none() && !l.iter().any(|x| x.0 == "Server storage"), "no quota known: no line");
        st.set_quota("a", 1_500_000, 2_000_000).unwrap();
        st.set_quota("a", 1_900_000, 2_000_000).unwrap();
        let q = st.account_props("a").unwrap().unwrap();
        assert_eq!(q.quota, Some((1_900_000, 2_000_000)));
        assert!(q.lines().iter().any(|x| x.0 == "Server storage" && x.1 == "1.9 GB of 2.0 GB (95%)"), "{:?}", q.lines());
        assert_eq!([quota_percent(0, 0), quota_percent(89, 100), quota_percent(90, 100), quota_percent(500, 100)], [0, 89, 90, 100]);
        assert_eq!([human_bytes(12), human_bytes(1234), human_bytes(5_600_000), human_bytes(3_200_000_000)], ["12 bytes", "1.2 KB", "5.6 MB", "3.2 GB"]);
    }
}

/// "INBOX" when every folder but INBOX itself lies below `INBOX<delim>` (at least one does), else None.
pub fn top_parent(names: &[&str], delim: &str) -> Option<String> {
    if delim.is_empty() { return None; }
    let below = format!("{}{delim}", "INBOX");
    let others: Vec<&&str> = names.iter().filter(|n| !n.eq_ignore_ascii_case("INBOX")).collect();
    (!others.is_empty() && others.iter().all(|n| n.len() > below.len() && n[..below.len()].eq_ignore_ascii_case(&below))).then(|| "INBOX".to_string())
}

#[cfg(test)]
mod top_parent_tests {
    use super::top_parent;
    #[test]
    fn new_top_level_folders_go_inside_inbox_only_on_servers_that_keep_everything_there() {
        assert_eq!(top_parent(&["INBOX", "INBOX.Sent", "INBOX.Work.Plans"], "."), Some("INBOX".into()));
        assert_eq!(top_parent(&["INBOX", "Sent", "INBOX.Work"], "."), None, "a folder beside INBOX: the server allows them");
        assert_eq!(top_parent(&["INBOX"], "."), None);
        assert_eq!(top_parent(&["INBOX", "INBOX/Sent"], ""), None, "a flat server has no folders inside folders");
        assert_eq!(top_parent(&["INBOX", "INBOXES"], "."), None);
    }
}
