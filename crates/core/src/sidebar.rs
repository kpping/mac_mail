//! The sidebar model: what the folder tree shows and which messages each row selects. No UI code.
//! Membership of a server folder goes through the `remote` table (a message can be in several folders, and two accounts
//! both have INBOX); imported archives (Thunderbird, Apple Mail) are `msg.mailbox` paths split on `/`.
use crate::{Row, Store};
use rusqlite::{params_from_iter, types::Value};
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    All,
    /// Imported/local mailbox path and everything below it (`old` includes `old/2023-Q2`). Server-synced messages are excluded.
    Mailbox(String),
    /// One server folder of one account, and its sub-folders when `tree`.
    Remote { account: String, folder: String, tree: bool },
    /// Every folder of one account.
    Account(String),
    AllInboxes,
    Unread,
    Flagged,
    /// Every account's folder that plays this role (Drafts, Sent, Archive, Junk, Trash), decided by each account's SPECIAL-USE flags
    /// with the name fallback (see `resolve_roles`). `Sent` also holds the mail sent from mMail that is kept only here.
    Role(Role),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Role { Inbox, Drafts, Sent, Junk, Trash, Archive, AllMail, Outbox, Account, Group, Folder }

impl Role {
    /// The name stored for a user's choice, and read back.
    pub fn key(self) -> &'static str {
        match self { Role::Drafts => "drafts", Role::Sent => "sent", Role::Junk => "junk", Role::Trash => "trash", Role::Archive => "archive", _ => "folder" }
    }
    pub fn from_key(k: &str) -> Option<Role> {
        Some(match k { "drafts" => Role::Drafts, "sent" => Role::Sent, "junk" => Role::Junk, "trash" => Role::Trash, "archive" => Role::Archive, "folder" => Role::Folder, _ => return None })
    }
    /// What the user can choose for a folder, in the order the dialog lists them (`Folder` = an ordinary folder).
    pub const CHOICES: [Role; 6] = [Role::Drafts, Role::Sent, Role::Archive, Role::Junk, Role::Trash, Role::Folder];
}

/// The role a folder NAME suggests, with a priority: 0 = the canonical name, 1 = a common alias. Only a fallback for servers
/// that send no SPECIAL-USE attribute (Courier-style servers name them `Sent Items`, `Deleted Messages`), and for imported archives.
pub fn name_role(path: &str) -> Option<(Role, u8)> {
    let p = path.to_lowercase();
    let last = p.rsplit('/').next().unwrap_or(&p);
    Some(match last {
        "inbox" => (Role::Inbox, 0),
        "drafts" => (Role::Drafts, 0), "draft" => (Role::Drafts, 1),
        "sent" => (Role::Sent, 0), "sent messages" | "sent items" | "sent mail" => (Role::Sent, 1),
        "junk" => (Role::Junk, 0), "junk email" | "junk e-mail" | "spam" => (Role::Junk, 1),
        "trash" => (Role::Trash, 0), "deleted messages" | "deleted items" | "deleted" | "bin" => (Role::Trash, 1),
        "archive" => (Role::Archive, 0), "archives" => (Role::Archive, 1),
        "all mail" => (Role::AllMail, 0),
        "outbox" => (Role::Outbox, 0),
        _ => return None,
    })
}

/// Role from a folder path (last component, case-insensitive): imported archives, and the fallback above.
pub fn role_of(path: &str) -> Role { name_role(path).map(|r| r.0).unwrap_or(Role::Folder) }

pub(crate) fn role_rank(r: Role) -> u8 {
    match r { Role::Inbox => 0, Role::Drafts => 1, Role::Sent => 2, Role::Archive => 3, Role::Junk => 4, Role::Trash => 5, Role::AllMail => 6, _ => 9 }
}

#[derive(Debug, Clone)]
pub struct Node {
    pub title: String,
    /// None for pure grouping rows that select nothing.
    pub scope: Option<Scope>,
    pub role: Role,
    pub count: i64,
    pub unread: i64,
    pub children: Vec<Node>,
    /// The server's name for this folder (raw, with its delimiters); empty for everything that is not a server folder.
    pub raw: String,
    /// The user's choices for this folder (see `FolderPref`); the sidebar drops a node that is not shown.
    pub show: bool,
    pub sync: bool,
    /// Where the user placed it among its siblings (see `FolderPref::ord`).
    pub ord: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Group { pub title: String, pub nodes: Vec<Node> }

/// Short display name for an account: the username's domain (`me@brandone.example` -> `brandone`), else the host.
fn short_names(accts: &[crate::AccountRow]) -> Vec<String> {
    let base: Vec<String> = accts.iter().map(|a| {
        let dom = a.username.split_once('@').map(|x| x.1).unwrap_or(&a.host);
        let dom = dom.strip_prefix("mail.").or_else(|| dom.strip_prefix("imap.")).unwrap_or(dom);
        let labels: Vec<&str> = dom.split('.').collect();
        // `brandtwo.co.th`: skip a second-level suffix (co, com, or, ac, go, net, org) before a two-letter country code
        let n = labels.len();
        let sld = n >= 3 && labels[n - 1].len() == 2 && matches!(labels[n - 2], "co" | "com" | "or" | "ac" | "go" | "net" | "org" | "in");
        (if sld { labels[n - 3] } else if n >= 2 { labels[n - 2] } else { labels[0] }).to_string()
    }).collect();
    // two accounts on one domain: the part before the @ tells them apart and is shorter to read
    (0..accts.len()).map(|i| {
        if base.iter().filter(|b| **b == base[i]).count() > 1 { accts[i].username.split('@').next().unwrap_or(&base[i]).to_string() } else { base[i].clone() }
    }).collect()
}

fn escape_like(s: &str) -> String { s.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_") }

/// SQL: `col` is the folder named by `param` or lies below it. "Below" uses the account's own delimiter (`/` or `.`), so `Archive`
/// holds `Archive.2019` on a dot server but never `Archive2` or `Archive/x` there. An account never listed falls back to `/`.
fn tree_match(col: &str, param: &str, account_param: &str) -> String {
    let d = format!("COALESCE((SELECT f.delim FROM folder f WHERE f.account={account_param} AND f.delim!='' LIMIT 1),'/')");
    format!("({col}={param} OR substr({col},1,length({param})+length({d}))={param}||{d})")
}

const HAS_REMOTE: &str = "EXISTS(SELECT 1 FROM remote r WHERE r.msg_id=m.id";

/// WHERE clause (on alias `m`) and its parameters for a scope.
fn scope_sql(s: &Scope) -> (String, Vec<Value>) {
    match s {
        Scope::All => ("1".into(), vec![]),
        Scope::Mailbox(p) => (format!("(m.mailbox=?1 OR m.mailbox LIKE ?2 ESCAPE '\\') AND NOT {HAS_REMOTE})"), vec![p.clone().into(), format!("{}/%", escape_like(p)).into()]),
        Scope::Remote { account, folder, tree: false } => (format!("{HAS_REMOTE} AND r.account=?1 AND r.folder=?2)"), vec![account.clone().into(), folder.clone().into()]),
        Scope::Remote { account, folder, tree: true } => (format!("{HAS_REMOTE} AND r.account=?1 AND {})", tree_match("r.folder", "?2", "?1")), vec![account.clone().into(), folder.clone().into()]),
        Scope::Account(a) => (format!("{HAS_REMOTE} AND r.account=?1)"), vec![a.clone().into()]),
        Scope::AllInboxes => (format!("{HAS_REMOTE} AND r.folder='INBOX' COLLATE NOCASE)"), vec![]),
        Scope::Unread => (format!("{HAS_REMOTE} AND (r.flags & 1)=0)"), vec![]),
        Scope::Flagged => (format!("{HAS_REMOTE} AND (r.flags & 4)!=0)"), vec![]),
        Scope::Role(_) => ("0".into(), vec![]), // resolved against the folder list: see `Store::scope_sql`
    }
}

impl Store {
    /// WHERE clause for a scope; a role is resolved to the folders that play it.
    fn scope_sql(&self, s: &Scope) -> rusqlite::Result<(String, Vec<Value>)> {
        let Scope::Role(role) = s else { return Ok(scope_sql(s)) };
        let pairs = self.role_folders()?.remove(role).unwrap_or_default();
        let ors: Vec<String> = (0..pairs.len()).map(|i| format!("(r.account=?{} AND r.folder=?{})", 2 * i + 1, 2 * i + 2)).collect();
        // `m.id IN (subquery)` instead of `EXISTS(..) OR (..)`: an OR forced SQLite to scan and sort every message for each page (2 s cold on 55k messages)
        let mut parts: Vec<String> = Vec::new();
        if !ors.is_empty() { parts.push(format!("SELECT r.msg_id FROM remote r WHERE {}", ors.join(" OR "))); }
        if *role == Role::Sent { parts.push("SELECT m2.id FROM msg m2 WHERE m2.mailbox='Sent' AND NOT EXISTS(SELECT 1 FROM remote r2 WHERE r2.msg_id=m2.id)".into()); }
        let params = pairs.into_iter().flat_map(|(a, f)| [Value::from(a), Value::from(f)]).collect();
        if parts.is_empty() { return Ok(("0".into(), vec![])); }
        Ok((format!("m.id IN ({})", parts.join(" UNION ")), params))
    }

    /// Full-text search limited to one scope (an account, a folder with its subfolders, a role): best match first, at most `limit`.
    /// The scope is part of the query, so a hit outside it never uses up a place among the first `limit`.
    pub fn search_rows_in(&self, q: &str, scope: &Scope, limit: usize) -> rusqlite::Result<Vec<Row>> {
        let q = q.trim();
        if q.is_empty() { return Ok(vec![]); }
        let (w, mut p) = self.scope_sql(scope)?;
        let n = p.len();
        let long: Vec<String> = q.split_whitespace().filter(|t| t.chars().count() >= 3).map(|t| format!("\"{}\"", t.replace('"', "\"\""))).collect();
        let sql = if long.is_empty() {
            let like = q.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            p.push(format!("%{like}%").into());
            format!("SELECT {} FROM msg m WHERE ({w}) AND m.subject LIKE ?{} ESCAPE '\\' ORDER BY m.date DESC LIMIT ?{}", Self::ROW_COLS, n + 1, n + 2)
        } else {
            p.push(long.join(" AND ").into());
            format!("SELECT {} FROM msg_fts f JOIN msg m ON m.id=f.rowid WHERE msg_fts MATCH ?{} AND ({w}) ORDER BY rank LIMIT ?{}", Self::ROW_COLS, n + 1, n + 2)
        };
        p.push((limit as i64).into());
        let mut st = self.db.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(p), Self::row)?;
        rows.collect()
    }

    pub fn count_scope(&self, s: &Scope) -> rusqlite::Result<i64> {
        // These three only look at server copies: count them in `remote` (small) instead of walking every message and probing `remote`
        // for each (6 ms each on 55k messages against 0.3 ms). `distinct`: a message in two folders counts once, as the scope's list does.
        let fast = match s {
            Scope::Unread => Some("(flags & 1)=0"),
            Scope::Flagged => Some("(flags & 4)!=0"),
            Scope::AllInboxes => Some("folder='INBOX' COLLATE NOCASE"),
            _ => None,
        };
        if let Some(w) = fast { return self.db.query_row(&format!("SELECT count(DISTINCT msg_id) FROM remote WHERE {w}"), [], |r| r.get(0)); }
        let (w, p) = self.scope_sql(s)?;
        self.db.query_row(&format!("SELECT count(*) FROM msg m WHERE {w}"), params_from_iter(p), |r| r.get(0))
    }

    /// A page of the list for a scope, newest first.
    pub fn list_scope(&self, s: &Scope, offset: usize, limit: usize) -> rusqlite::Result<Vec<Row>> {
        let (w, mut p) = self.scope_sql(s)?;
        let n = p.len();
        p.push((limit as i64).into());
        p.push((offset as i64).into());
        let sql = format!("SELECT {} FROM msg m WHERE {w} ORDER BY m.date DESC, m.id DESC LIMIT ?{} OFFSET ?{}", Self::ROW_COLS, n + 1, n + 2);
        let mut st = self.db.prepare(&sql)?;
        let rows = st.query_map(params_from_iter(p), Self::row)?;
        rows.collect()
    }

    /// Where message `id` sits in the list for the scope (0 = newest); None when it is not in it.
    pub fn position_scope(&self, id: i64, s: &Scope) -> rusqlite::Result<Option<usize>> {
        let (w, p) = self.scope_sql(s)?;
        let me: Option<(i64, bool)> = {
            let mut q = p.clone();
            q.push(id.into());
            self.db.query_row(&format!("SELECT m.date, 1 FROM msg m WHERE {w} AND m.id=?{}", p.len() + 1), params_from_iter(q), |r| Ok((r.get(0)?, true))).ok()
        };
        let Some((date, _)) = me else { return Ok(None) };
        let mut q = p.clone();
        q.push(date.into());
        q.push(id.into());
        let k = p.len();
        let n: i64 = self.db.query_row(&format!("SELECT count(*) FROM msg m WHERE {w} AND (m.date > ?{} OR (m.date = ?{} AND m.id > ?{}))", k + 1, k + 1, k + 2), params_from_iter(q), |r| r.get(0))?;
        Ok(Some(n as usize))
    }

    /// The whole sidebar: Favorites, one group per kind of source, with counts. Cheap: three grouped queries.
    pub fn sidebar(&self) -> rusqlite::Result<Vec<Group>> {
        let accts = self.accounts()?;
        let names = short_names(&accts);

        // server folders: account -> folder -> (count, unread)
        let mut remote: BTreeMap<String, BTreeMap<String, (i64, i64)>> = BTreeMap::new();
        let mut st = self.db.prepare("SELECT account, folder, count(*), sum((flags & 1)=0) FROM remote GROUP BY account, folder")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)))? {
            let (a, f, c, u) = r?;
            remote.entry(a).or_default().insert(f, (c, u));
        }
        // local/imported mailboxes (no server copy)
        let mut local: BTreeMap<String, i64> = BTreeMap::new();
        let mut st = self.db.prepare(&format!("SELECT m.mailbox, count(*) FROM msg m WHERE NOT {HAS_REMOTE}) GROUP BY m.mailbox"))?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? { let (m, c) = r?; local.insert(m, c); }

        let inbox_unread = self.distinct_unread(true)?;
        let all_unread = self.distinct_unread(false)?;
        let leaf = |title: &str, scope: Scope, role: Role, count: i64, unread: i64| Node { title: title.into(), scope: Some(scope), role, count, unread, children: vec![], raw: String::new(), show: true, sync: true, ord: None };
        let mut fav = vec![
            leaf("All Inboxes", Scope::AllInboxes, Role::Inbox, self.count_scope(&Scope::AllInboxes)?, inbox_unread),
            leaf("Unread", Scope::Unread, Role::Folder, self.count_scope(&Scope::Unread)?, all_unread),
            leaf("Flagged", Scope::Flagged, Role::Folder, self.count_scope(&Scope::Flagged)?, 0),
        ];
        // one entry per special-folder role, across all accounts; only roles some account has (Sent also counts mail sent from here)
        let by_role = self.role_folders()?;
        for (title, role, show_unread) in [("Drafts", Role::Drafts, true), ("Sent", Role::Sent, false), ("Archive", Role::Archive, false), ("Junk", Role::Junk, true), ("Trash", Role::Trash, false)] {
            let pairs = by_role.get(&role).map(Vec::as_slice).unwrap_or(&[]);
            let (c, u) = self.pair_counts(pairs)?;
            let here = if role == Role::Sent { local.remove("Sent").unwrap_or(0) } else { 0 };
            if pairs.is_empty() && here == 0 { continue; }
            fav.push(leaf(title, Scope::Role(role), role, c + here, if show_unread { u } else { 0 }));
        }
        if let Some(c) = local.remove("Outbox") { fav.push(leaf("Outbox", Scope::Mailbox("Outbox".into()), Role::Outbox, c, 0)); }
        let mut groups = vec![Group { title: "Favorites".into(), nodes: fav }];

        // one node per account, folders as a tree built with the server's delimiter and roles
        let listed = self.all_folders()?;
        let all_prefs = self.all_prefs()?;
        let no_prefs = HashMap::new();
        let all_roles = self.all_roles()?;
        let no_roles = HashMap::new();
        let mut acc_nodes = Vec::new();
        for (a, auto) in accts.iter().zip(&names) {
            let name = if a.display_name.is_empty() { auto } else { &a.display_name };
            let counts = remote.get(&a.id).cloned().unwrap_or_default();
            let infos = listed.get(&a.id).map(Vec::as_slice).unwrap_or(&[]);
            let mut node = account_tree(infos, !infos.is_empty(), &counts, all_prefs.get(&a.id).unwrap_or(&no_prefs), all_roles.get(&a.id).unwrap_or(&no_roles), true, |p| Scope::Remote { account: a.id.clone(), folder: p.into(), tree: true });
            self.distinct_parents(&a.id, &mut node)?;
            node.title = name.clone();
            node.role = Role::Account;
            node.scope = Some(Scope::Account(a.id.clone()));
            (node.count, node.unread) = self.distinct_counts(&a.id, None)?;
            acc_nodes.push(node);
        }
        if !acc_nodes.is_empty() { groups.push(Group { title: "Accounts".into(), nodes: acc_nodes }); }

        // imported archives: tree of mailbox paths
        let rows: Vec<(String, i64, i64)> = local.iter().map(|(m, c)| (m.clone(), *c, 0)).collect();
        if !rows.is_empty() {
            let mut root = build_tree(&rows, |p| Scope::Mailbox(p.into()));
            for n in &mut root.children { if n.title == "AppleMail" { n.title = "Apple Mail".into(); } }
            groups.push(Group { title: "Imported".into(), nodes: root.children });
        }
        Ok(groups)
    }
}

/// What the user chose for one folder. Local only: nothing is sent to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderPref {
    /// Shown in the sidebar.
    pub show: bool,
    /// Read from the server on every sync pass.
    pub sync: bool,
    /// Position among the user's own folders of one parent (0 first); None = alphabetical, after the ordered ones.
    pub ord: Option<i64>,
}
impl Default for FolderPref { fn default() -> Self { FolderPref { show: true, sync: true, ord: None } } }

/// One folder as the server's LIST described it. `name` is the raw (modified UTF-7) name, `delimiter` is empty for a flat namespace,
/// `attrs` are lowercase without the backslash (`sent`, `noselect`, `haschildren`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFolder { pub name: String, pub delimiter: String, pub attrs: Vec<String> }

impl ListedFolder {
    pub fn new<S: AsRef<str>>(name: &str, delimiter: Option<&str>, attrs: impl IntoIterator<Item = S>) -> Self {
        let mut attrs: Vec<String> = attrs.into_iter().map(|a| a.as_ref().trim_start_matches('\\').to_lowercase()).filter(|a| !a.is_empty()).collect();
        attrs.sort();
        attrs.dedup();
        ListedFolder { name: name.into(), delimiter: delimiter.unwrap_or("").into(), attrs }
    }
    pub fn has(&self, attr: &str) -> bool { self.attrs.iter().any(|a| a == attr) }
    /// Can hold messages: not `\Noselect`, not `\NonExistent`.
    pub fn selectable(&self) -> bool { !self.has("noselect") && !self.has("nonexistent") }
    /// The role the SERVER gave this folder (RFC 6154), if any.
    pub fn special_use(&self) -> Option<Role> {
        [("all", Role::AllMail), ("archive", Role::Archive), ("drafts", Role::Drafts), ("sent", Role::Sent), ("junk", Role::Junk), ("trash", Role::Trash)]
            .into_iter().find(|(a, _)| self.has(a)).map(|(_, r)| r)
    }
    fn top_level(&self) -> bool { self.delimiter.is_empty() || !self.name.contains(&self.delimiter) }
}

/// Which folder plays which role in one account. INBOX by its RFC-defined name; then what the server says (SPECIAL-USE);
/// then, for roles the server named nowhere, a TOP-LEVEL folder with a customary name (`Trash` before `Deleted Messages`).
/// One folder per role, so `Sent Items` and `Sent Messages` do not both become "Sent"; the other stays an ordinary folder.
pub fn resolve_roles(folders: &[ListedFolder]) -> HashMap<String, Role> { resolve_roles_with(folders, &HashMap::new()) }

/// `resolve_roles` with the user's own choices first: a folder marked with a role has it (and no other folder of the account then
/// gets that role); a folder marked `Folder` is an ordinary folder whatever the server or its name says. INBOX cannot be changed.
pub fn resolve_roles_with(folders: &[ListedFolder], chosen: &HashMap<String, Role>) -> HashMap<String, Role> {
    let mut sorted: Vec<&ListedFolder> = folders.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out: HashMap<String, Role> = HashMap::new();
    let mut taken: Vec<Role> = Vec::new();
    for f in &sorted {
        if f.name.eq_ignore_ascii_case("INBOX") { continue; }
        if let Some(r) = chosen.get(&f.name).copied().filter(|r| Role::CHOICES.contains(r)) {
            out.insert(f.name.clone(), r);
            if r != Role::Folder { taken.push(r); }
        }
    }
    for f in &sorted {
        if f.name.eq_ignore_ascii_case("INBOX") && !taken.contains(&Role::Inbox) { out.insert(f.name.clone(), Role::Inbox); taken.push(Role::Inbox); }
    }
    for f in &sorted {
        if let Some(r) = f.special_use().filter(|r| f.selectable() && !taken.contains(r) && !out.contains_key(&f.name)) { out.insert(f.name.clone(), r); taken.push(r); }
    }
    let mut cands: Vec<(u8, &ListedFolder, Role)> = sorted.iter()
        .filter(|f| f.selectable() && f.top_level() && !out.contains_key(&f.name))
        .filter_map(|f| name_role(&f.name).filter(|(r, _)| *r != Role::Inbox).map(|(r, p)| (p, *f, r))).collect();
    cands.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name.cmp(&b.1.name)));
    for (_, f, r) in cands {
        if !taken.contains(&r) { out.insert(f.name.clone(), r); taken.push(r); }
    }
    out
}

/// One account's folders as a tree built with the server's own delimiter. `listed` = the account's LIST result is known: then a path
/// that no LIST line names (the parent of `Archive.2019` when the server lists only the child) is a container, not a mailbox.
/// Folders that only exist through messages we hold (no longer listed) still show. Counts here are per folder; the caller makes
/// parents distinct. The returned root is a placeholder holding the top level.
pub(crate) fn account_tree(infos: &[ListedFolder], listed: bool, counts: &BTreeMap<String, (i64, i64)>, prefs: &HashMap<String, FolderPref>, chosen: &HashMap<String, Role>, hide: bool, scope: impl Fn(&str) -> Scope) -> Node {
    let (all, delim) = with_remote_only(infos, counts.keys());
    let flat = listed && infos.iter().all(|f| f.delimiter.is_empty());
    let roles = resolve_roles_with(&all, chosen);
    let mut root = Node { title: String::new(), scope: None, role: Role::Group, count: 0, unread: 0, children: vec![], raw: String::new(), show: true, sync: true, ord: None };
    for f in &all {
        let parts: Vec<&str> = if flat { vec![f.name.as_str()] } else { f.name.split(delim.as_str()).collect() };
        let mut cur = &mut root;
        let mut raw = String::new();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 { raw.push_str(&delim); }
            raw.push_str(part);
            let last = i + 1 == parts.len();
            let at = match cur.children.iter().position(|n| n.raw == raw) {
                Some(k) => k,
                None => {
                    // an implicit parent: selectable (as a sub-tree) only while we have no LIST to say otherwise
                    let sc = if listed { None } else { Some(scope(&raw)) };
                    cur.children.push(Node { title: utf7_imap::decode_utf7_imap(part.to_string()), scope: sc, role: Role::Folder, count: 0, unread: 0, children: vec![], raw: raw.clone(), show: true, sync: true, ord: None });
                    cur.children.len() - 1
                }
            };
            cur = &mut cur.children[at];
            if last {
                cur.scope = if f.selectable() { Some(scope(&raw)) } else { None };
                cur.role = roles.get(&f.name).copied().unwrap_or(Role::Folder);
                let (c, u) = counts.get(&f.name).copied().unwrap_or((0, 0));
                cur.count = c;
                cur.unread = u;
                let p = prefs.get(&f.name).copied().unwrap_or_default();
                let inbox = cur.role == Role::Inbox; // the inbox is always shown and synced
                (cur.show, cur.sync, cur.ord) = (p.show || inbox, p.sync || inbox, p.ord);
            }
        }
    }
    sort_nodes(&mut root.children);
    if hide { prune_hidden(&mut root.children); }
    root
}

/// Drop folders the user turned off. A hidden folder that still has shown sub-folders stays as a container (greyed, selects nothing).
fn prune_hidden(v: &mut Vec<Node>) {
    for n in v.iter_mut() { prune_hidden(&mut n.children); }
    v.retain_mut(|n| {
        if n.show { return true; }
        if n.children.is_empty() { return false; }
        n.scope = None;
        true
    });
}

/// The account's listed folders plus folders we only know from mail we hold (no longer listed), and the delimiter in use.
fn with_remote_only(infos: &[ListedFolder], mail_in: impl IntoIterator<Item = impl AsRef<str>>) -> (Vec<ListedFolder>, String) {
    let delim = infos.iter().map(|f| f.delimiter.as_str()).find(|d| !d.is_empty()).unwrap_or("/").to_string();
    let mut all: Vec<ListedFolder> = infos.to_vec();
    for name in mail_in {
        let name = name.as_ref();
        if !all.iter().any(|f| f.name == name) { all.push(ListedFolder { name: name.into(), delimiter: delim.clone(), attrs: vec![] }); }
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    (all, delim)
}

impl Store {
    /// For each role, the (account, folder) pairs that play it. One folder per role and account (`resolve_roles`).
    pub fn role_folders(&self) -> rusqlite::Result<HashMap<Role, Vec<(String, String)>>> {
        let listed = self.all_folders()?;
        let mut mail: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut st = self.db.prepare("SELECT DISTINCT account, folder FROM remote")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? { let (a, f) = r?; mail.entry(a).or_default().push(f); }
        let mut accounts: Vec<&String> = listed.keys().chain(mail.keys()).collect();
        accounts.sort();
        accounts.dedup();
        let mut out: HashMap<Role, Vec<(String, String)>> = HashMap::new();
        let chosen = self.all_roles()?;
        let no_roles = HashMap::new();
        for a in accounts {
            let infos = listed.get(a).map(Vec::as_slice).unwrap_or(&[]);
            let (all, _) = with_remote_only(infos, mail.get(a).into_iter().flatten());
            let mut roles: Vec<(String, Role)> = resolve_roles_with(&all, chosen.get(a).unwrap_or(&no_roles)).into_iter().collect();
            roles.sort();
            for (name, role) in roles { out.entry(role).or_default().push((a.clone(), name)); }
        }
        Ok(out)
    }

    /// Distinct messages (and unread ones) in the given folders of the accounts, counted from `remote` only.
    fn pair_counts(&self, pairs: &[(String, String)]) -> rusqlite::Result<(i64, i64)> {
        if pairs.is_empty() { return Ok((0, 0)); }
        let ors: Vec<String> = (0..pairs.len()).map(|i| format!("(account=?{} AND folder=?{})", 2 * i + 1, 2 * i + 2)).collect();
        let params: Vec<Value> = pairs.iter().flat_map(|(a, f)| [Value::from(a.clone()), Value::from(f.clone())]).collect();
        self.db.query_row(&format!("SELECT count(DISTINCT msg_id), count(DISTINCT CASE WHEN (flags & 1)=0 THEN msg_id END) FROM remote WHERE {}", ors.join(" OR ")),
            params_from_iter(params), |r| Ok((r.get(0)?, r.get(1)?)))
    }
}

impl Store {
    /// Replace the stored LIST result of one account.
    pub fn set_listed_folders(&self, account: &str, folders: &[ListedFolder]) -> rusqlite::Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("DELETE FROM folder WHERE account=?1", [account])?;
        {
            let mut ins = tx.prepare("INSERT OR REPLACE INTO folder(account, name, delim, attrs) VALUES (?1, ?2, ?3, ?4)")?;
            for f in folders { ins.execute((account, &f.name, &f.delimiter, f.attrs.join(" ")))?; }
        }
        tx.commit()
    }

    /// The stored LIST result of one account, by name.
    pub fn listed_folders(&self, account: &str) -> rusqlite::Result<Vec<ListedFolder>> {
        Ok(self.all_folders()?.remove(account).unwrap_or_default())
    }

    fn all_folders(&self) -> rusqlite::Result<BTreeMap<String, Vec<ListedFolder>>> {
        let mut out: BTreeMap<String, Vec<ListedFolder>> = BTreeMap::new();
        let mut st = self.db.prepare("SELECT account, name, delim, attrs FROM folder ORDER BY account, name")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))? {
            let (a, name, delim, attrs) = r?;
            out.entry(a).or_default().push(ListedFolder { name, delimiter: delim, attrs: attrs.split_whitespace().map(String::from).collect() });
        }
        Ok(out)
    }

    /// The roles the user gave folders ("Mark as special use"), by account and raw folder name.
    pub fn all_roles(&self) -> rusqlite::Result<BTreeMap<String, HashMap<String, Role>>> {
        let mut out: BTreeMap<String, HashMap<String, Role>> = BTreeMap::new();
        let mut st = self.db.prepare("SELECT account, name, role FROM folder_role")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))? {
            let (a, n, k) = r?;
            if let Some(role) = Role::from_key(&k) { out.entry(a).or_default().insert(n, role); }
        }
        Ok(out)
    }

    /// Give a folder a role (`Some`), or go back to what the server and its name say (`None`). One folder per role: any other folder of
    /// the account the user had given the same role loses it. Local only; nothing is sent to the server.
    pub fn set_folder_role(&self, account: &str, name: &str, role: Option<Role>) -> Result<(), String> {
        if name.eq_ignore_ascii_case("INBOX") { return Err("The Inbox cannot be changed".into()); }
        if let Some(r) = role { if !Role::CHOICES.contains(&r) { return Err("That is not a role a folder can be given".into()); } }
        let tx = self.db.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM folder_role WHERE account=?1 AND name=?2", (account, name)).map_err(|e| e.to_string())?;
        if let Some(r) = role {
            tx.execute("DELETE FROM role_skip WHERE account=?1 AND role=?2", (account, r.key())).map_err(|e| e.to_string())?; // it has one now
            if r != Role::Folder { tx.execute("DELETE FROM folder_role WHERE account=?1 AND role=?2", (account, r.key())).map_err(|e| e.to_string())?; }
            tx.execute("INSERT INTO folder_role(account, name, role) VALUES (?1, ?2, ?3)", (account, name, r.key())).map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())
    }

    /// The user said: do not ask again about a missing folder of this role in this account (it ends when a folder gets the role).
    pub fn skip_role(&self, account: &str, role: Role) -> rusqlite::Result<()> {
        self.db.execute("INSERT OR IGNORE INTO role_skip(account, role) VALUES (?1, ?2)", (account, role.key())).map(|_| ())
    }
    /// Ask again (the user changed their mind; also lets tests start clean).
    pub fn unskip_role(&self, account: &str, role: Role) -> rusqlite::Result<()> {
        self.db.execute("DELETE FROM role_skip WHERE account=?1 AND role=?2", (account, role.key())).map(|_| ())
    }
    pub fn role_skipped(&self, account: &str, role: Role) -> rusqlite::Result<bool> {
        self.db.query_row("SELECT EXISTS(SELECT 1 FROM role_skip WHERE account=?1 AND role=?2)", (account, role.key()), |r| r.get(0))
    }

    /// The user's per-folder choices of one account, by raw folder name. Folders without a row use the defaults.
    pub fn folder_prefs(&self, account: &str) -> rusqlite::Result<HashMap<String, FolderPref>> {
        Ok(self.all_prefs()?.remove(account).unwrap_or_default())
    }

    fn all_prefs(&self) -> rusqlite::Result<BTreeMap<String, HashMap<String, FolderPref>>> {
        let mut out: BTreeMap<String, HashMap<String, FolderPref>> = BTreeMap::new();
        let mut st = self.db.prepare("SELECT account, name, show, sync, ord FROM folder_pref")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)? != 0, r.get::<_, i64>(3)? != 0, r.get::<_, Option<i64>>(4)?)))? {
            let (a, n, show, sync, ord) = r?;
            out.entry(a).or_default().insert(n, FolderPref { show, sync, ord });
        }
        Ok(out)
    }

    /// Replace the user's choices of one account. Only folders that differ from the defaults are stored.
    pub fn set_folder_prefs(&self, account: &str, prefs: &HashMap<String, FolderPref>) -> rusqlite::Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("DELETE FROM folder_pref WHERE account=?1", [account])?;
        {
            let mut ins = tx.prepare("INSERT INTO folder_pref(account, name, show, sync, ord) VALUES (?1, ?2, ?3, ?4, ?5)")?;
            for (name, p) in prefs.iter().filter(|(_, p)| **p != FolderPref::default()) { ins.execute((account, name, p.show as i64, p.sync as i64, p.ord))?; }
        }
        tx.commit()
    }

    /// Distinct messages (and how many are unread) in an account, or in one folder and below it. A message that sits in several
    /// folders (Gmail labels) counts once. Reads only that account's `remote` rows.
    pub fn distinct_counts(&self, account: &str, folder: Option<&str>) -> rusqlite::Result<(i64, i64)> {
        let w = match folder { Some(_) => format!("AND {}", tree_match("folder", "?2", "?1")), None => String::new() };
        let sql = format!("SELECT count(DISTINCT msg_id), count(DISTINCT CASE WHEN (flags & 1)=0 THEN msg_id END) FROM remote WHERE account=?1 {w}");
        match folder {
            Some(f) => self.db.query_row(&sql, (account, f), |r| Ok((r.get(0)?, r.get(1)?))),
            None => self.db.query_row(&sql, [account], |r| Ok((r.get(0)?, r.get(1)?))),
        }
    }

    /// Distinct unread messages over all accounts, or only those in an INBOX.
    fn distinct_unread(&self, inbox_only: bool) -> rusqlite::Result<i64> {
        let w = if inbox_only { "AND folder='INBOX' COLLATE NOCASE" } else { "" };
        self.db.query_row(&format!("SELECT count(DISTINCT msg_id) FROM remote WHERE (flags & 1)=0 {w}"), [], |r| r.get(0))
    }

    /// Parents (and containers) show distinct counts of their whole sub-tree, not the sum of their children.
    fn distinct_parents(&self, account: &str, n: &mut Node) -> rusqlite::Result<()> {
        for c in &mut n.children {
            self.distinct_parents(account, c)?;
            if !c.children.is_empty() && !c.raw.is_empty() {
                (c.count, c.unread) = self.distinct_counts(account, Some(&c.raw))?;
            }
        }
        Ok(())
    }
}

/// Folder paths (split on `/`) to a tree; parents combine their children's counts. The returned root is a placeholder holding the top level.
fn build_tree(rows: &[(String, i64, i64)], scope: impl Fn(&str) -> Scope) -> Node {
    let mut root = Node { title: String::new(), scope: None, role: Role::Group, count: 0, unread: 0, children: vec![], raw: String::new(), show: true, sync: true, ord: None };
    for (path, c, u) in rows {
        let mut cur = &mut root;
        let mut prefix = String::new();
        for part in path.split('/') {
            if !prefix.is_empty() { prefix.push('/'); }
            prefix.push_str(part);
            let i = match cur.children.iter().position(|n| n.title == part) {
                Some(i) => i,
                None => { cur.children.push(Node { title: part.into(), scope: Some(scope(&prefix)), role: role_of(&prefix), count: 0, unread: 0, children: vec![], raw: String::new(), show: true, sync: true, ord: None }); cur.children.len() - 1 }
            };
            cur = &mut cur.children[i];
            cur.count += c;
            cur.unread += u;
        }
    }
    sort_nodes(&mut root.children);
    root
}

/// The key folder names are sorted by: case-insensitive, numbers by value (`Q2` before `Q10`), and Thai in dictionary order. In Thai the
/// vowels เ แ โ ไ ใ are written BEFORE the consonant they follow in speech, and a dictionary sorts by that consonant (`เก` among the `ก`,
/// not after `ฮ`), which plain code-point order gets wrong.
pub fn name_key(title: &str) -> String {
    let chars: Vec<char> = title.to_lowercase().chars().collect();
    let mut out = String::with_capacity(title.len() + 8);
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if ('\u{0E40}'..='\u{0E44}').contains(&c) && chars.get(i + 1).is_some_and(|n| ('\u{0E01}'..='\u{0E2E}').contains(n)) {
            out.push(chars[i + 1]);
            out.push(c);
            i += 2;
        } else if c.is_ascii_digit() {
            let run: String = chars[i..].iter().take_while(|d| d.is_ascii_digit()).collect();
            out.push_str(&format!("{:0>12}", run));
            i += run.len();
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

fn sort_nodes(v: &mut Vec<Node>) {
    // special folders in their fixed order; then the user's own folders: the ones the user placed (by position), then the rest alphabetically
    v.sort_by(|a, b| role_rank(a.role).cmp(&role_rank(b.role))
        .then(a.ord.is_none().cmp(&b.ord.is_none()))
        .then(a.ord.cmp(&b.ord))
        .then(name_key(&a.title).cmp(&name_key(&b.title))));
    for n in v { sort_nodes(&mut n.children); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AccountRow, SEEN, FLAGGED};

    fn msg(st: &Store, n: u32, mailbox: &str) -> i64 {
        let raw = format!("From: a{n}@x.com\r\nTo: me@x.com\r\nSubject: s{n}\r\nDate: Mon, 01 Jan 2024 10:{:02}:00 +0000\r\nMessage-ID: <m{n}@x>\r\n\r\nbody {n}\r\n", n % 60);
        st.ingest(raw.as_bytes(), mailbox).unwrap().0
    }
    fn account(st: &Store, id: &str, host: &str, user: &str) {
        st.add_account(&AccountRow { id: id.into(), host: host.into(), port: 993, username: user.into(), ..Default::default() }).unwrap();
    }
    fn store() -> Store { Store::open(&format!("{}/sb-{}-{:?}", std::env::temp_dir().display(), std::process::id(), std::thread::current().id())).unwrap() }

    #[test]
    fn roles_from_folder_names() {
        assert_eq!(role_of("INBOX"), Role::Inbox);
        assert_eq!(role_of("Sent Items"), Role::Sent);
        assert_eq!(role_of("[Gmail]/Spam"), Role::Junk);
        assert_eq!(role_of("Deleted Messages"), Role::Trash);
        assert_eq!(role_of("old/2023-Q2"), Role::Folder);
        assert_eq!(role_of("AppleMail/Acct2/Inbox"), Role::Inbox);
    }

    #[test]
    fn two_accounts_each_have_their_own_inbox() {
        let st = store();
        account(&st, "a1", "mail.one.com", "me@one.com");
        account(&st, "a2", "mail.two.com", "me@two.com");
        let (m1, m2, m3) = (msg(&st, 1, "INBOX"), msg(&st, 2, "INBOX"), msg(&st, 3, "Archive"));
        st.record_remote("a1", "INBOX", 1, m1, 0).unwrap();          // unread
        st.record_remote("a2", "INBOX", 1, m2, SEEN).unwrap();
        st.record_remote("a2", "Archive", 1, m3, SEEN | FLAGGED).unwrap();
        let one = Scope::Remote { account: "a1".into(), folder: "INBOX".into(), tree: false };
        let two = Scope::Remote { account: "a2".into(), folder: "INBOX".into(), tree: false };
        assert_eq!(st.count_scope(&one).unwrap(), 1);
        assert_eq!(st.list_scope(&two, 0, 10).unwrap()[0].id, m2);
        assert_eq!(st.count_scope(&Scope::AllInboxes).unwrap(), 2);
        assert_eq!(st.count_scope(&Scope::Unread).unwrap(), 1);
        assert_eq!(st.count_scope(&Scope::Flagged).unwrap(), 1);
        assert_eq!(st.count_scope(&Scope::Account("a2".into())).unwrap(), 2);
        let g = st.sidebar().unwrap();
        let acc = &g.iter().find(|g| g.title == "Accounts").unwrap().nodes;
        assert_eq!(acc.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["one", "two"]);
        assert_eq!((acc[0].count, acc[0].unread), (1, 1));
        assert_eq!(acc[1].children.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["INBOX", "Archive"]); // roles order: inbox first
    }

    #[test]
    fn a_message_in_two_labels_shows_in_both() {
        let st = store();
        account(&st, "g", "imap.gmail.com", "me@gmail.com");
        let m = msg(&st, 1, "INBOX");
        st.record_remote("g", "INBOX", 1, m, SEEN).unwrap();
        st.record_remote("g", "Work", 5, m, SEEN).unwrap();
        for f in ["INBOX", "Work"] {
            assert_eq!(st.count_scope(&Scope::Remote { account: "g".into(), folder: f.into(), tree: false }).unwrap(), 1);
        }
        assert_eq!(st.count_scope(&Scope::Account("g".into())).unwrap(), 1, "one message, not two");
    }

    #[test]
    fn imported_tree_parents_combine_children() {
        let st = store();
        msg(&st, 1, "old/2023-Q1"); msg(&st, 2, "old/2023-Q2"); msg(&st, 3, "old"); msg(&st, 4, "oldx");
        msg(&st, 5, "AppleMail/Acct2/Inbox");
        let g = st.sidebar().unwrap();
        let arch = &g.iter().find(|g| g.title == "Imported").unwrap().nodes;
        let old = arch.iter().find(|n| n.title == "old").unwrap();
        assert_eq!((old.count, old.children.len()), (3, 2));
        assert_eq!(st.count_scope(old.scope.as_ref().unwrap()).unwrap(), 3, "prefix includes children, not `oldx`");
        assert!(arch.iter().any(|n| n.title == "Apple Mail"));
        assert_eq!(arch.iter().find(|n| n.title == "Apple Mail").unwrap().children[0].children[0].role, Role::Inbox);
    }

    #[test]
    fn synced_mail_is_not_double_listed_in_the_archive() {
        let st = store();
        account(&st, "a", "mail.x.com", "me@x.com");
        let m = msg(&st, 1, "INBOX");
        st.record_remote("a", "INBOX", 1, m, 0).unwrap();
        msg(&st, 2, "old");
        let g = st.sidebar().unwrap();
        let arch = &g.iter().find(|g| g.title == "Imported").unwrap().nodes;
        assert_eq!(arch.iter().map(|n| n.title.as_str()).collect::<Vec<_>>(), ["old"]);
        assert_eq!(st.count_scope(&Scope::Mailbox("INBOX".into())).unwrap(), 0);
    }

    #[test]
    fn position_matches_list_order() {
        let st = store();
        let ids: Vec<i64> = (1..=5).map(|n| msg(&st, n, "box")).collect();
        let s = Scope::Mailbox("box".into());
        let rows = st.list_scope(&s, 0, 10).unwrap();
        for (i, r) in rows.iter().enumerate() { assert_eq!(st.position_scope(r.id, &s).unwrap(), Some(i)); }
        assert_eq!(st.position_scope(ids[0], &Scope::Mailbox("other".into())).unwrap(), None);
        assert_eq!(st.list_scope(&s, 2, 2).unwrap().len(), 2);
    }

    #[test]
    fn a_renamed_account_shows_its_own_name_and_survives_a_reimport() {
        let st = store();
        let row = AccountRow { id: "me@x.example".into(), host: "imap.x.example".into(), port: 993, username: "me@x.example".into(), ..Default::default() };
        st.add_account(&row).unwrap();
        let title = |st: &Store| st.sidebar().unwrap().iter().find(|g| g.title == "Accounts").unwrap().nodes[0].title.clone();
        assert_eq!(title(&st), "x");
        assert_eq!(st.set_display_name("me@x.example", "  Work  ").unwrap(), "Work");
        assert_eq!(title(&st), "Work");
        st.add_account(&row).unwrap(); // settings import again: the rename stays
        assert_eq!(title(&st), "Work");
        assert_eq!(st.set_display_name("me@x.example", "   ").unwrap(), "");
        assert_eq!(title(&st), "x", "empty goes back to the automatic name");
        assert!(st.set_display_name("me@x.example", "a\nb").is_err());
        assert!(st.set_display_name("me@x.example", &"x".repeat(61)).is_err());
        assert!(st.set_display_name("nobody", "n").is_err());
        assert_eq!(st.set_display_name("me@x.example", &"ก".repeat(60)).unwrap().chars().count(), 60, "Thai names count by characters");
    }

    #[test]
    fn accounts_on_one_domain_get_distinct_names() {
        let a = |u: &str| AccountRow { id: u.into(), host: "mail.host1.example".into(), username: u.into(), ..Default::default() };
        let n = short_names(&[a("acct-1@host1.example"), a("acct-2@host1.example")]);
        assert_eq!(n, ["acct-1", "acct-2"]);
        assert_eq!(short_names(&[a("user@brandone.example")]), ["brandone"]);
        assert_eq!(short_names(&[a("user@brandtwo.co.th")]), ["brandtwo"], "country-code second level");
    }

    // ---- server folder list: delimiter, SPECIAL-USE roles, containers, distinct counts

    fn lf(name: &str, delim: &str, attrs: &[&str]) -> ListedFolder { ListedFolder::new(name, Some(delim), attrs.iter().copied()) }
    fn acct_node(st: &Store, id: &str) -> Node {
        let g = st.sidebar().unwrap();
        let name = st.accounts().unwrap().iter().position(|a| a.id == id).unwrap();
        g.into_iter().find(|g| g.title == "Accounts").unwrap().nodes.into_iter().nth(name).unwrap()
    }
    fn titles(n: &Node) -> Vec<&str> { n.children.iter().map(|c| c.title.as_str()).collect() }

    #[test]
    fn the_list_result_is_stored_per_account_and_replaced_as_a_whole() {
        let st = store();
        account(&st, "a", "mail.x.com", "me@x.com");
        st.set_listed_folders("a", &[lf("INBOX", "/", &["\\HasNoChildren"]), lf("Sent", "/", &["\\Sent"])]).unwrap();
        let got = st.listed_folders("a").unwrap();
        assert_eq!(got.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), ["INBOX", "Sent"]);
        assert_eq!(got[1].attrs, ["sent"], "lowercase, no backslash");
        assert_eq!(got[1].delimiter, "/");
        st.set_listed_folders("a", &[lf("INBOX", "/", &[])]).unwrap();
        assert_eq!(st.listed_folders("a").unwrap().len(), 1, "a folder the server no longer lists is dropped");
        assert!(st.listed_folders("other").unwrap().is_empty());
    }

    #[test]
    fn empty_folders_and_noselect_containers_are_shown() {
        let st = store();
        account(&st, "g", "imap.gmail.com", "me@gmail.com");
        st.set_listed_folders("g", &[
            lf("INBOX", "/", &[]), lf("[Gmail]", "/", &["\\Noselect", "\\HasChildren"]),
            lf("[Gmail]/All Mail", "/", &["\\All"]), lf("[Gmail]/Sent Mail", "/", &["\\Sent"]), lf("[Gmail]/Spam", "/", &["\\Junk"]),
            lf("[Gmail]/Gone", "/", &["\\NonExistent"]),
        ]).unwrap();
        let n = acct_node(&st, "g");
        assert_eq!(titles(&n), ["INBOX", "[Gmail]"], "nothing was synced and the folders still show");
        let gm = &n.children[1];
        assert!(gm.scope.is_none(), "a \\Noselect container selects nothing");
        assert_eq!(titles(gm), ["Sent Mail", "Spam", "All Mail", "Gone"]);
        let by = |t: &str| gm.children.iter().find(|c| c.title == t).unwrap();
        assert_eq!((by("Sent Mail").role, by("Spam").role, by("All Mail").role), (Role::Sent, Role::Junk, Role::AllMail));
        assert!(by("Sent Mail").scope.is_some());
        assert!(by("Gone").scope.is_none(), "\\NonExistent cannot hold messages either");
    }

    #[test]
    fn the_servers_own_delimiter_builds_the_hierarchy() {
        let st = store();
        account(&st, "d", "mail.x.com", "me@x.com");
        st.set_listed_folders("d", &[lf("INBOX", ".", &[]), lf("Archive", ".", &["\\HasChildren"]), lf("Archive.2019", ".", &[]), lf("Archive.2020", ".", &[]), lf("Archive2", ".", &[])]).unwrap();
        let (m1, m2, m3) = (msg(&st, 1, "x"), msg(&st, 2, "x"), msg(&st, 3, "x"));
        st.record_remote("d", "Archive.2019", 1, m1, SEEN).unwrap();
        st.record_remote("d", "Archive2", 1, m2, SEEN).unwrap();
        st.record_remote("d", "Archive", 1, m3, SEEN).unwrap();
        let n = acct_node(&st, "d");
        let arch = n.children.iter().find(|c| c.title == "Archive").unwrap();
        assert_eq!(titles(arch), ["2019", "2020"], "children of Archive, not flat names with dots");
        assert_eq!(titles(&n), ["INBOX", "Archive", "Archive2"]);
        assert_eq!(arch.count, 2, "Archive itself and Archive.2019, not the sibling Archive2");
        assert_eq!(st.count_scope(arch.scope.as_ref().unwrap()).unwrap(), 2);
        assert_eq!(arch.children[0].scope, Some(Scope::Remote { account: "d".into(), folder: "Archive.2019".into(), tree: true }));
    }

    #[test]
    fn a_slash_server_does_not_split_on_dots() {
        let st = store();
        account(&st, "s", "mail.x.com", "me@x.com");
        st.set_listed_folders("s", &[lf("INBOX", "/", &[]), lf("v1.2 notes", "/", &[]), lf("Work", "/", &[]), lf("Work/a", "/", &[])]).unwrap();
        let n = acct_node(&st, "s");
        assert_eq!(titles(&n), ["INBOX", "v1.2 notes", "Work"]);
        assert_eq!(titles(n.children.iter().find(|c| c.title == "Work").unwrap()), ["a"]);
    }

    #[test]
    fn a_parent_the_server_does_not_list_is_a_container() {
        let st = store();
        account(&st, "p", "mail.x.com", "me@x.com");
        st.set_listed_folders("p", &[lf("INBOX", "/", &[]), lf("Projects/Alpha", "/", &[])]).unwrap();
        let n = acct_node(&st, "p");
        let proj = n.children.iter().find(|c| c.title == "Projects").unwrap();
        assert!(proj.scope.is_none());
        assert!(proj.children[0].scope.is_some());
    }

    #[test]
    fn server_roles_win_and_names_are_only_a_fallback() {
        let f = [
            lf("INBOX", "/", &[]),
            lf("Gesendet", "/", &["\\Sent"]),   // the server says this is Sent
            lf("Sent", "/", &[]),                // so a plain folder that happens to be named Sent is not
            lf("Papierkorb", "/", &["\\Trash"]),
            lf("Drafts", "/", &[]),              // no server role for drafts: the customary name is used
            lf("Work/Trash", "/", &[]),          // nested: never a role by name
        ];
        let r = resolve_roles(&f);
        assert_eq!(r.get("INBOX"), Some(&Role::Inbox));
        assert_eq!(r.get("Gesendet"), Some(&Role::Sent));
        assert_eq!(r.get("Sent"), None);
        assert_eq!(r.get("Papierkorb"), Some(&Role::Trash));
        assert_eq!(r.get("Drafts"), Some(&Role::Drafts));
        assert_eq!(r.get("Work/Trash"), None);
        // and also when no other folder holds the role (so nothing else could be the reason)
        assert_eq!(resolve_roles(&[lf("INBOX", "/", &[]), lf("Work/Trash", "/", &[]), lf("Work/Sent", "/", &[])]).get("Work/Trash"), None);
        assert_eq!(resolve_roles(&[lf("Work/Sent", "/", &[])]).len(), 0);
    }

    #[test]
    fn one_folder_per_role_and_the_canonical_name_wins() {
        // a server that sends no attributes and has both spellings
        let f = [lf("Sent Items", "/", &[]), lf("Sent Messages", "/", &[]), lf("Trash", "/", &[]), lf("Deleted Messages", "/", &[]), lf("Archive", "/", &[])];
        let r = resolve_roles(&f);
        assert_eq!(r.values().filter(|x| **x == Role::Sent).count(), 1);
        assert_eq!(r.get("Sent Items"), Some(&Role::Sent), "tie between aliases: the first by name");
        assert_eq!(r.get("Trash"), Some(&Role::Trash), "the canonical name beats an alias");
        assert_eq!(r.get("Deleted Messages"), None);
        assert_eq!(r.get("Archive"), Some(&Role::Archive));
        // a Noselect folder never takes a role
        let r = resolve_roles(&[lf("Trash", "/", &["\\Noselect"]), lf("Deleted", "/", &[])]);
        assert_eq!(r.get("Deleted"), Some(&Role::Trash));
    }

    #[test]
    fn special_folders_come_first_in_a_fixed_order_then_the_others_alphabetically() {
        let st = store();
        account(&st, "o", "mail.x.com", "me@x.com");
        st.set_listed_folders("o", &[
            lf("Zebra", "/", &[]), lf("Trash", "/", &["\\Trash"]), lf("apple", "/", &[]), lf("Junk", "/", &["\\Junk"]), lf("Archive", "/", &[]),
            lf("Sent", "/", &["\\Sent"]), lf("Mango", "/", &[]), lf("Drafts", "/", &["\\Drafts"]), lf("INBOX", "/", &[]),
        ]).unwrap();
        assert_eq!(titles(&acct_node(&st, "o")), ["INBOX", "Drafts", "Sent", "Archive", "Junk", "Trash", "apple", "Mango", "Zebra"]);
    }

    #[test]
    fn folder_names_are_decoded_for_display_but_scopes_keep_the_servers_name() {
        let st = store();
        account(&st, "t", "mail.x.com", "me@x.com");
        let raw = utf7_imap::encode_utf7_imap("เก็บถาวร".to_string());
        assert!(raw.starts_with('&'));
        st.set_listed_folders("t", &[lf("INBOX", "/", &[]), lf(&raw, "/", &[])]).unwrap();
        let n = acct_node(&st, "t");
        let th = n.children.iter().find(|c| c.title == "เก็บถาวร").expect("decoded title");
        assert_eq!(th.scope, Some(Scope::Remote { account: "t".into(), folder: raw, tree: true }));
    }

    #[test]
    fn counts_are_distinct_messages_not_folder_copies() {
        let st = store();
        account(&st, "g", "imap.gmail.com", "me@gmail.com");
        st.set_listed_folders("g", &[lf("INBOX", "/", &[]), lf("[Gmail]", "/", &["\\Noselect"]), lf("[Gmail]/All Mail", "/", &["\\All"]), lf("[Gmail]/Important", "/", &[])]).unwrap();
        let m = msg(&st, 1, "INBOX");
        st.record_remote("g", "INBOX", 1, m, 0).unwrap();                 // unread, in the inbox...
        st.record_remote("g", "[Gmail]/All Mail", 9, m, 0).unwrap();      // ...in All Mail...
        st.record_remote("g", "[Gmail]/Important", 4, m, 0).unwrap();     // ...and in Important: one message
        let n = acct_node(&st, "g");
        assert_eq!((n.count, n.unread), (1, 1), "the account counts the message once");
        let gm = n.children.iter().find(|c| c.title == "[Gmail]").unwrap();
        assert_eq!((gm.count, gm.unread), (1, 1));
        let g = st.sidebar().unwrap();
        let fav = &g[0].nodes;
        assert_eq!(fav.iter().find(|n| n.title == "Unread").unwrap().unread, 1, "the Unread badge matches the Unread list");
        assert_eq!(st.count_scope(&Scope::Unread).unwrap(), 1);
    }

    #[test]
    fn mail_in_a_folder_the_server_no_longer_lists_still_shows() {
        let st = store();
        account(&st, "k", "mail.x.com", "me@x.com");
        st.set_listed_folders("k", &[lf("INBOX", "/", &[])]).unwrap();
        let m = msg(&st, 1, "Gone");
        st.record_remote("k", "Gone", 1, m, SEEN).unwrap();
        assert_eq!(titles(&acct_node(&st, "k")), ["INBOX", "Gone"]);
    }

    // ---- unified entries: one per special-folder role across all accounts

    fn fav<'a>(g: &'a [Group], title: &str) -> Option<&'a Node> { g[0].nodes.iter().find(|n| n.title == title) }
    fn unified_setup() -> Store {
        let st = store();
        for (id, host) in [("a", "mail.a.com"), ("b", "mail.b.com"), ("g", "imap.gmail.com")] { account(&st, id, host, &format!("me@{host}")); }
        // a: the server names its Sent and Trash (German); a plain folder called Sent is not Sent
        st.set_listed_folders("a", &[lf("INBOX", "/", &[]), lf("Gesendet", "/", &["\\Sent"]), lf("Sent", "/", &[]), lf("Papierkorb", "/", &["\\Trash"]), lf("Entwuerfe", "/", &["\\Drafts"])]).unwrap();
        // b: no attributes at all: customary names
        st.set_listed_folders("b", &[lf("INBOX", "/", &[]), lf("Sent Items", "/", &[]), lf("Sent Messages", "/", &[]), lf("Trash", "/", &[]), lf("Deleted Messages", "/", &[]), lf("Junk", "/", &[]), lf("Archive", "/", &[])]).unwrap();
        // g: Gmail
        st.set_listed_folders("g", &[lf("INBOX", "/", &[]), lf("[Gmail]", "/", &["\\Noselect"]), lf("[Gmail]/Sent Mail", "/", &["\\Sent"]), lf("[Gmail]/Trash", "/", &["\\Trash"]),
                                    lf("[Gmail]/Spam", "/", &["\\Junk"]), lf("[Gmail]/Drafts", "/", &["\\Drafts"]), lf("[Gmail]/All Mail", "/", &["\\All"])]).unwrap();
        st
    }
    fn put(st: &Store, n: u32, acct: &str, folder: &str, flags: u8) -> i64 {
        let id = msg(st, n, folder);
        st.record_remote(acct, folder, n, id, flags).unwrap();
        id
    }

    #[test]
    fn each_role_lists_every_accounts_folder_for_it_and_nothing_else() {
        let st = unified_setup();
        let sent = [put(&st, 1, "a", "Gesendet", SEEN), put(&st, 2, "b", "Sent Items", SEEN), put(&st, 3, "g", "[Gmail]/Sent Mail", SEEN)];
        put(&st, 4, "a", "Sent", SEEN);                 // a plain folder named Sent on a server that says where Sent is
        put(&st, 5, "b", "Sent Messages", SEEN);        // the second spelling on b: an ordinary folder
        let trash = [put(&st, 6, "a", "Papierkorb", 0), put(&st, 7, "b", "Trash", 0), put(&st, 8, "g", "[Gmail]/Trash", SEEN)];
        put(&st, 9, "b", "Deleted Messages", 0);
        put(&st, 10, "g", "[Gmail]/All Mail", SEEN);    // Gmail's All Mail is not in any role entry
        let ids = |role| { let mut v: Vec<i64> = st.list_scope(&Scope::Role(role), 0, 100).unwrap().iter().map(|r| r.id).collect(); v.sort(); v };
        let mut want = sent.to_vec(); want.sort();
        assert_eq!(ids(Role::Sent), want);
        let mut want = trash.to_vec(); want.sort();
        assert_eq!(ids(Role::Trash), want);
        assert_eq!(st.count_scope(&Scope::Role(Role::Sent)).unwrap(), 3);
        let g = st.sidebar().unwrap();
        assert_eq!(fav(&g, "Sent").unwrap().count, 3, "the badge number comes from the same folders as the list");
        assert_eq!(fav(&g, "Trash").unwrap().count, 3);
        assert_eq!(fav(&g, "Sent").unwrap().scope, Some(Scope::Role(Role::Sent)));
    }

    #[test]
    fn the_favorites_are_the_smart_entries_then_one_per_role_and_there_is_no_all_mail() {
        let st = unified_setup();
        put(&st, 1, "b", "Archive", SEEN);
        let g = st.sidebar().unwrap();
        let titles: Vec<&str> = g[0].nodes.iter().map(|n| n.title.as_str()).collect();
        assert_eq!(titles, ["All Inboxes", "Unread", "Flagged", "Drafts", "Sent", "Archive", "Junk", "Trash"]);
        assert!(fav(&g, "All Mail").is_none());
    }

    #[test]
    fn an_entry_exists_only_for_a_role_some_account_has() {
        let st = store();
        account(&st, "a", "mail.a.com", "me@a.com");
        st.set_listed_folders("a", &[lf("INBOX", "/", &[]), lf("Drafts", "/", &["\\Drafts"])]).unwrap();
        let g = st.sidebar().unwrap();
        let titles: Vec<&str> = g[0].nodes.iter().map(|n| n.title.as_str()).collect();
        assert_eq!(titles, ["All Inboxes", "Unread", "Flagged", "Drafts"], "no Sent, Archive, Junk or Trash anywhere: no such entries");
    }

    #[test]
    fn mail_sent_from_here_is_in_the_unified_sent_once_and_not_in_the_imported_group() {
        let st = unified_setup();
        let server = put(&st, 1, "a", "Gesendet", SEEN);
        let mine = msg(&st, 2, "Sent");                       // sent from mMail: kept only here
        let ids: Vec<i64> = st.list_scope(&Scope::Role(Role::Sent), 0, 10).unwrap().iter().map(|r| r.id).collect();
        assert!(ids.contains(&server) && ids.contains(&mine) && ids.len() == 2);
        let g = st.sidebar().unwrap();
        assert_eq!(fav(&g, "Sent").unwrap().count, 2);
        assert!(g.iter().find(|g| g.title == "Imported").map_or(true, |g| g.nodes.iter().all(|n| n.title != "Sent")), "not listed twice");
        // once the same message also has a copy in a server Sent folder it is still one row
        st.record_remote("b", "Sent Items", 9, mine, SEEN).unwrap();
        assert_eq!(st.count_scope(&Scope::Role(Role::Sent)).unwrap(), 2);
        assert_eq!(st.list_scope(&Scope::Role(Role::Sent), 0, 10).unwrap().len(), 2);
        // a local Sent with no server Sent folder anywhere still gets its entry
        let dir = format!("{}/sb-local-{}-{:?}", std::env::temp_dir().display(), std::process::id(), std::thread::current().id());
        let _ = std::fs::remove_dir_all(&dir);
        let st2 = Store::open(&dir).unwrap();
        msg(&st2, 1, "Sent");
        assert_eq!(fav(&st2.sidebar().unwrap(), "Sent").unwrap().count, 1);
    }

    #[test]
    fn only_drafts_and_junk_show_unread_and_a_message_in_two_folders_of_one_role_counts_once() {
        let st = unified_setup();
        put(&st, 1, "a", "Entwuerfe", 0);
        put(&st, 2, "g", "[Gmail]/Spam", 0);
        put(&st, 3, "a", "Papierkorb", 0);
        let m = msg(&st, 4, "x");
        st.record_remote("a", "Papierkorb", 40, m, 0).unwrap();
        st.record_remote("b", "Trash", 41, m, 0).unwrap();     // the same message, trashed in two accounts
        let g = st.sidebar().unwrap();
        assert_eq!(fav(&g, "Drafts").unwrap().unread, 1);
        assert_eq!(fav(&g, "Junk").unwrap().unread, 1);
        assert_eq!(fav(&g, "Trash").unwrap().unread, 0, "no unread badge on Trash");
        assert_eq!(fav(&g, "Trash").unwrap().count, 2, "three rows, two messages");
        assert_eq!(st.count_scope(&Scope::Role(Role::Trash)).unwrap(), 2);
    }

    #[test]
    fn hidden_and_unsynced_folders_stay_in_the_unified_entries() {
        let st = unified_setup();
        let id = put(&st, 1, "a", "Papierkorb", 0);
        let mut p = HashMap::new();
        p.insert("Papierkorb".to_string(), FolderPref { show: false, sync: false, ord: None });
        st.set_folder_prefs("a", &p).unwrap();
        assert!(st.list_scope(&Scope::Role(Role::Trash), 0, 10).unwrap().iter().any(|r| r.id == id));
        assert_eq!(fav(&st.sidebar().unwrap(), "Trash").unwrap().count, 1);
    }

    #[test]
    fn paging_and_position_work_for_a_role() {
        let st = unified_setup();
        let ids: Vec<i64> = (1..=6).map(|n| put(&st, n, if n % 2 == 0 { "a" } else { "g" }, if n % 2 == 0 { "Papierkorb" } else { "[Gmail]/Trash" }, SEEN)).collect();
        let s = Scope::Role(Role::Trash);
        let all = st.list_scope(&s, 0, 100).unwrap();
        assert_eq!(all.len(), 6);
        for (i, r) in all.iter().enumerate() { assert_eq!(st.position_scope(r.id, &s).unwrap(), Some(i)); }
        assert_eq!(st.list_scope(&s, 2, 2).unwrap().len(), 2);
        assert_eq!(st.position_scope(ids[0], &Scope::Role(Role::Sent)).unwrap(), None);
    }

    #[test]
    fn a_role_page_never_scans_the_whole_message_table() {
        // An `EXISTS(..) OR (..)` form made SQLite scan and sort every message for each page (2 s cold on 55k messages, freezing the window).
        // The plan must find the few messages through the `remote` table and the mailbox index instead.
        let st = unified_setup();
        put(&st, 1, "a", "Gesendet", SEEN);
        msg(&st, 2, "Sent");
        for role in [Role::Sent, Role::Trash, Role::Drafts, Role::Junk, Role::Archive] {
            let (w, p) = st.scope_sql(&Scope::Role(role)).unwrap();
            let sql = format!("EXPLAIN QUERY PLAN SELECT {} FROM msg m WHERE {w} ORDER BY m.date DESC, m.id DESC LIMIT 200 OFFSET 0", Store::ROW_COLS);
            let mut q = st.db.prepare(&sql).unwrap();
            let plan: Vec<String> = q.query_map(params_from_iter(p), |r| r.get::<_, String>(3)).unwrap().map(|r| r.unwrap()).collect();
            let plan = plan.join("\n");
            assert!(!plan.contains("SCAN m ") && !plan.ends_with("SCAN m") && !plan.contains("SCAN m\n"), "{role:?} scans the message table:\n{plan}");
        }
    }

    #[test]
    fn a_scoped_search_finds_only_inside_its_scope_and_never_loses_hits_to_other_folders() {
        let st = store();
        account(&st, "a1", "mail.one.com", "me@one.com");
        account(&st, "a2", "mail.two.com", "me@two.com");
        let mk = |n: u32, subject: &str| {
            let raw = format!("From: a@x.com\r\nTo: me@x.com\r\nSubject: {subject}\r\nDate: Mon, 01 Jan 2024 10:{:02}:00 +0000\r\nMessage-ID: <q{n}@x>\r\n\r\nbody {n}\r\n", n % 60);
            st.ingest(raw.as_bytes(), "INBOX").unwrap().0
        };
        // 150 hits in a2 (more than any global top-100) and one in a1
        let mut a2 = vec![];
        for n in 0..150 { let id = mk(n, "invoice marmalade"); st.record_remote("a2", "INBOX", n + 1, id, SEEN).unwrap(); a2.push(id); }
        let one = mk(500, "invoice marmalade");
        st.record_remote("a1", "INBOX", 1, one, SEEN).unwrap();
        let in_a1 = st.search_rows_in("invoice marmalade", &Scope::Account("a1".into()), 1000).unwrap();
        assert_eq!(in_a1.iter().map(|r| r.id).collect::<Vec<_>>(), [one], "the one hit of account 1, although 150 others match better elsewhere");
        let in_a2 = st.search_rows_in("invoice marmalade", &Scope::Account("a2".into()), 1000).unwrap();
        assert_eq!(in_a2.len(), 150);
        assert!(in_a2.iter().all(|r| a2.contains(&r.id)));
        assert_eq!(st.search_rows_in("invoice marmalade", &Scope::Account("a2".into()), 10).unwrap().len(), 10, "the limit applies");
        assert_eq!(st.search_rows_in("marmalade", &Scope::Remote { account: "a1".into(), folder: "Nowhere".into(), tree: false }, 10).unwrap().len(), 0);
        // a short word (under 3 letters) searches the subject, still inside the scope
        let short = mk(600, "zq");
        st.record_remote("a1", "INBOX", 2, short, SEEN).unwrap();
        assert_eq!(st.search_rows_in("zq", &Scope::Account("a1".into()), 10).unwrap().len(), 1);
        assert_eq!(st.search_rows_in("zq", &Scope::Account("a2".into()), 10).unwrap().len(), 0);
        assert!(st.search_rows_in("  ", &Scope::All, 10).unwrap().is_empty());
    }

    #[test]
    fn accounts_can_be_moved_and_the_sidebar_and_the_account_list_follow() {
        let st = store();
        for (id, h) in [("a1", "mail.one.com"), ("a2", "mail.two.com"), ("a3", "mail.three.com")] { account(&st, id, h, &format!("me@{h}")); }
        let order = |st: &Store| st.accounts().unwrap().into_iter().map(|a| a.id).collect::<Vec<_>>();
        let shown = |st: &Store| st.sidebar().unwrap().into_iter().find(|g| g.title == "Accounts").unwrap().nodes.into_iter().map(|n| n.title).collect::<Vec<_>>();
        assert_eq!(order(&st), ["a1", "a2", "a3"], "by id until the user chooses");
        assert!(!st.move_account("a1", true).unwrap(), "already first");
        assert!(!st.move_account("a3", false).unwrap(), "already last");
        assert!(!st.move_account("nope", true).unwrap());
        assert!(st.move_account("a3", true).unwrap());
        assert_eq!(order(&st), ["a1", "a3", "a2"]);
        assert_eq!(shown(&st), ["one", "three", "two"]);
        assert!(st.move_account("a3", true).unwrap());
        assert_eq!(order(&st), ["a3", "a1", "a2"]);
        // a new account goes last; removing one leaves the others in place
        account(&st, "a4", "mail.four.com", "me@mail.four.com");
        assert_eq!(order(&st), ["a3", "a1", "a2", "a4"]);
        st.remove_account("a1").unwrap();
        assert_eq!(order(&st), ["a3", "a2", "a4"]);
    }

    #[test]
    fn the_fast_counts_equal_what_the_list_of_that_scope_holds() {
        let st = store();
        account(&st, "a1", "mail.one.com", "me@one.com");
        account(&st, "a2", "mail.two.com", "me@two.com");
        let m: Vec<i64> = (1..=6).map(|n| msg(&st, n, "INBOX")).collect();
        st.record_remote("a1", "INBOX", 1, m[0], 0).unwrap();
        st.record_remote("a1", "INBOX", 2, m[1], SEEN | FLAGGED).unwrap();
        st.record_remote("a2", "INBOX", 1, m[2], FLAGGED).unwrap();
        st.record_remote("a2", "inbox", 2, m[3], 0).unwrap();               // another spelling of the inbox
        st.record_remote("a1", "Labels/x", 1, m[0], 0).unwrap();            // the first message is also in a second folder
        st.record_remote("a2", "Archive", 5, m[4], FLAGGED).unwrap();       // not in an inbox
        // m[5] has no server copy at all
        for sc in [Scope::Unread, Scope::Flagged, Scope::AllInboxes] {
            let (count, listed) = (st.count_scope(&sc).unwrap(), st.list_scope(&sc, 0, 100).unwrap().len() as i64);
            assert_eq!(count, listed, "{sc:?}: the number and the list must agree");
        }
        assert_eq!((st.count_scope(&Scope::Unread).unwrap(), st.count_scope(&Scope::Flagged).unwrap(), st.count_scope(&Scope::AllInboxes).unwrap()), (4, 3, 4));
    }

    #[test]
    fn folder_names_sort_the_way_people_read_them() {
        let mut v = vec!["ใบเสนอราคา", "เก็บถาวร", "ขาย", "กลุ่ม", "ไทย", "ค่าใช้จ่าย", "Zebra", "apple", "Q10", "Q2", "แผน"];
        v.sort_by_key(|t| name_key(t));
        assert_eq!(v, ["apple", "Q2", "Q10", "Zebra", "กลุ่ม", "เก็บถาวร", "ขาย", "ค่าใช้จ่าย", "ไทย", "ใบเสนอราคา", "แผน"],
                   "Latin first (case-blind, numbers by value), then Thai by consonant: เก after กล (ก), ไทย among the ท, ใบ among the บ, แผ among the ผ");
        assert!(name_key("เก") < name_key("ข"), "a leading vowel does not push เก past ฮ");
        assert_eq!(name_key("Abc"), name_key("aBC"));
        assert_eq!(name_key("เ"), "เ", "a vowel alone, or before a non-consonant, stays");
    }
}
