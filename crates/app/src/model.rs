//! UI-independent state: which folder/search is showing, and the rows for it, fetched a page at a time.
//! Nothing here touches AppKit, so it is unit-testable.
use mail_core::{compose, render::Rendered, sidebar::{Group, Node, Role, Scope}, Row, Store};
use std::collections::HashSet;

const PAGE: usize = 200;
const SEARCH_LIMIT: usize = 1000;

/// One visible row of the sidebar: a group header or a folder, already indented and expanded/collapsed.
#[derive(Debug, Clone)]
pub struct SideRow {
    /// Stable id for expand state: the titles from the group down, joined by `/`.
    pub key: String,
    pub header: bool,
    pub level: usize,
    pub title: String,
    pub role: Role,
    pub count: i64,
    pub unread: i64,
    pub scope: Option<Scope>,
    pub expandable: bool,
    pub expanded: bool,
}

/// Nodes that start collapsed: every folder with children except accounts (their folders show at once) and containers
/// (`[Gmail]`: they hold no mail, so folded they would only hide the folders).
pub fn default_collapsed(groups: &[Group]) -> HashSet<String> {
    fn walk(n: &Node, key: &str, out: &mut HashSet<String>) {
        let k = format!("{key}/{}", n.title);
        if !n.children.is_empty() && n.role != Role::Account && n.scope.is_some() { out.insert(k.clone()); }
        for c in &n.children { walk(c, &k, out); }
    }
    let mut out = HashSet::new();
    for g in groups { for n in &g.nodes { walk(n, &g.title, &mut out); } }
    out
}

/// The fold key of every node (the same keys `default_collapsed` and `flatten` use).
pub fn node_keys(groups: &[Group]) -> HashSet<String> {
    fn walk(n: &Node, key: &str, out: &mut HashSet<String>) {
        let k = format!("{key}/{}", n.title);
        out.insert(k.clone());
        for c in &n.children { walk(c, &k, out); }
    }
    let mut out = HashSet::new();
    for g in groups { for n in &g.nodes { walk(n, &g.title, &mut out); } }
    out
}

/// The visible rows: collapsed nodes hide their children.
pub fn flatten(groups: &[Group], collapsed: &HashSet<String>) -> Vec<SideRow> {
    fn walk(n: &Node, key: &str, level: usize, collapsed: &HashSet<String>, out: &mut Vec<SideRow>) {
        let k = format!("{key}/{}", n.title);
        let expanded = !n.children.is_empty() && !collapsed.contains(&k);
        out.push(SideRow { key: k.clone(), header: false, level, title: n.title.clone(), role: n.role, count: n.count, unread: n.unread,
                           scope: n.scope.clone(), expandable: !n.children.is_empty(), expanded });
        if expanded { for c in &n.children { walk(c, &k, level + 1, collapsed, out); } }
    }
    let mut out = Vec::new();
    for g in groups {
        out.push(SideRow { key: g.title.clone(), header: true, level: 0, title: g.title.clone(), role: Role::Group, count: 0, unread: 0, scope: None, expandable: false, expanded: true });
        for n in &g.nodes { walk(n, &g.title, 0, collapsed, &mut out); }
    }
    out
}

/// The tooltip of a sidebar row: the whole name (the column may cut it) and what is in it. Headings have none.
pub fn side_tooltip(r: &SideRow) -> Option<String> {
    if r.header { return None; }
    let n = |v: i64| { let s = v.to_string(); let mut o = String::new(); for (i, c) in s.chars().enumerate() { if i > 0 && (s.len() - i) % 3 == 0 { o.push(','); } o.push(c); } o };
    let mut t = r.title.clone();
    if r.scope.is_some() {
        t += &format!(" · {} message{}", n(r.count), if r.count == 1 { "" } else { "s" });
        if r.unread > 0 { t += &format!(" · {} unread", n(r.unread)); }
    }
    Some(t)
}

/// An arrow key in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrow { Left, Right }

/// What an arrow key does to the selected sidebar row (the same as Finder's and Mail's trees):
/// Right unfolds a folded folder, or goes to the first folder inside an unfolded one; Left folds an unfolded folder, or goes to the folder above it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyMove { Expand(usize), Collapse(usize), Select(usize), Nothing }

pub fn arrow_move(rows: &[SideRow], sel: Option<usize>, key: Arrow) -> KeyMove {
    let Some(i) = sel.filter(|i| *i < rows.len()) else { return KeyMove::Nothing };
    let r = &rows[i];
    if r.header { return KeyMove::Nothing; }
    match key {
        Arrow::Right if r.expandable && !r.expanded => KeyMove::Expand(i),
        Arrow::Right if r.expandable => (i + 1..rows.len()).take_while(|j| rows[*j].level > r.level && !rows[*j].header)
            .find(|j| rows[*j].scope.is_some()).map(KeyMove::Select).unwrap_or(KeyMove::Nothing),
        Arrow::Left if r.expandable && r.expanded => KeyMove::Collapse(i),
        Arrow::Left => {
            // the nearest ancestor that can be selected: each step up must be a shallower level than the last
            let mut level = r.level;
            for j in (0..i).rev() {
                if rows[j].header { break; }
                if rows[j].level < level {
                    if rows[j].scope.is_some() { return KeyMove::Select(j); }
                    level = rows[j].level;
                }
            }
            KeyMove::Nothing
        }
        _ => KeyMove::Nothing,
    }
}

/// One entry of the right-click menu on an account. An empty `action` is a separator; a disabled item with action `""` is a label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuSpec { pub title: String, pub action: &'static str, pub enabled: bool }

/// The account menu: its status line, then what can be changed. A password account gets "Change Password...", an OAuth account
/// "Sign In Again...": the credential that belongs to its kind of login, never both.
pub fn account_menu(auth: &str, status: &str, offline: bool, can_up: bool, can_down: bool) -> Vec<MenuSpec> {
    let item = |t: &str, a: &'static str| MenuSpec { title: t.into(), action: a, enabled: true };
    let sep = || MenuSpec { title: String::new(), action: "", enabled: false };
    let mut v = vec![MenuSpec { title: status.into(), action: "", enabled: false }, sep(),
        item("Sync Now", "syncNow:").on(!offline), item(if offline { "Go Online" } else { "Go Offline" }, "toggleOffline:"), item("Search This Account", "searchHere:"), sep(),
        item("Rename…", "renameAccount:"), item("Use Automatic Name", "resetAccountName:"), sep(),
        item("Manage Folders…", "manageFolders:"), item("Edit Connection…", "editConnection:")];
    v.push(if auth == "oauth2" { item("Sign In Again…", "signInAgain:") } else { item("Change Password…", "changePassword:") });
    v.push(item("Test Connection", "testConnection:"));
    v.push(sep());
    v.push(item("New Folder…", "newFolder:").on(!offline));
    v.push(sep());
    v.push(item("Move Up", "moveAccountUp:").on(can_up));
    v.push(item("Move Down", "moveAccountDown:").on(can_down));
    v.push(item("Properties…", "showProperties:"));
    v
}

impl MenuSpec { fn on(mut self, on: bool) -> Self { self.enabled = on; self } }

/// The menu of a row that selects a folder or a view. `remote` = the role of a server folder (None for a combined view such as
/// All Inboxes, which has nothing to sync or change). Special folders (Inbox, Drafts, Sent, Archive, Junk, Trash) cannot be renamed
/// or deleted; only Trash and Junk can be emptied. Everything that changes the server is off while the account is offline.
pub fn folder_menu(title: &str, remote: Option<Role>, offline: bool) -> Vec<MenuSpec> {
    let item = |t: String, a: &'static str, on: bool| MenuSpec { title: t, action: a, enabled: on };
    let sep = || MenuSpec { title: String::new(), action: "", enabled: false };
    let mut v = Vec::new();
    if remote.is_some() { v.push(item("Sync Now".into(), "syncNow:", !offline)); }
    v.push(item(format!("Search in “{title}”"), "searchHere:", true));
    let Some(role) = remote else { return v };
    v.push(sep());
    v.push(item("Mark All as Read".into(), "markAllRead:", !offline));
    v.push(item("New Subfolder…".into(), "newFolder:", !offline));
    let special = matches!(role, Role::Inbox | Role::Drafts | Role::Sent | Role::Archive | Role::Junk | Role::Trash | Role::AllMail);
    if !special {
        v.push(item("Rename…".into(), "renameFolder:", !offline));
        v.push(item("Delete Folder…".into(), "deleteFolder:", !offline));
    }
    if matches!(role, Role::Trash | Role::Junk) {
        v.push(item(format!("Empty {}…", if role == Role::Trash { "Trash" } else { "Junk" }), "emptyFolder:", !offline));
    }
    v.push(sep());
    v.push(item("Properties…".into(), "showProperties:", true));
    // the Inbox is always the Inbox
    v.push(item("Mark as Special Use…".into(), "markSpecialUse:", role != Role::Inbox));
    v
}

/// What a background read of one view (a folder or a search) found.
#[derive(Debug, Clone)]
pub struct ViewData {
    pub scope: Scope,
    pub query: String,
    pub total: usize,
    /// Pages already read (page start, rows): the first one, and the one holding `pos` when that is further down.
    pub pages: Vec<(usize, Vec<Row>)>,
    /// All hits while searching.
    pub results: Vec<Row>,
    /// Where the message to keep selected is in this view.
    pub pos: Option<usize>,
}

/// Read a view: how many messages, the first page, and where `keep` is. The window runs this on a loader thread; tests call it directly.
pub fn load_view(store: &Store, scope: &Scope, query: &str, keep: Option<i64>, within: Option<&Scope>) -> ViewData {
    let q = query.trim();
    if !q.is_empty() {
        let results = match within { Some(w) => store.search_rows_in(q, w, SEARCH_LIMIT), None => store.search_rows(q, SEARCH_LIMIT) }.unwrap_or_default();
        let pos = keep.and_then(|id| results.iter().position(|r| r.id == id));
        return ViewData { scope: scope.clone(), query: query.into(), total: results.len(), pages: vec![], results, pos };
    }
    let total = store.count_scope(scope).unwrap_or(0).max(0) as usize;
    let pos = keep.and_then(|id| store.position_scope(id, scope).ok().flatten());
    let mut pages = vec![(0, store.list_scope(scope, 0, PAGE).unwrap_or_default())];
    if let Some(p) = pos.filter(|p| *p >= PAGE) {
        let start = p / PAGE * PAGE;
        pages.push((start, store.list_scope(scope, start, PAGE).unwrap_or_default()));
    }
    ViewData { scope: scope.clone(), query: String::new(), total, pages, results: vec![], pos }
}

/// One page of a folder view.
pub fn load_page(store: &Store, scope: &Scope, start: usize) -> Vec<Row> { store.list_scope(scope, start, PAGE).unwrap_or_default() }

/// The window's picture of the message list. The window thread only reads this cache; filling it is `load_view` / `load_page` on a loader
/// thread. The functions marked "blocking" read the store themselves: unit tests and the inline self-test use them, the window never does
/// (a test scans the window sources for them).
pub struct Model {
    /// Only for small reads and writes of settings (accounts, names, the outbox). Never for messages.
    store: Store,
    /// What the user asked for: the sidebar selection and the search box.
    scope: Scope,
    query: String,
    /// The view the cache below belongs to (the last answer that arrived).
    shown_scope: Scope,
    shown_query: String,
    /// "Search in this folder": while set, a search covers only this scope (cleared when the user picks a folder).
    search_in: Option<Scope>,
    total: usize,
    pages: Vec<(usize, Vec<Row>)>,
    /// Pages of the shown view already requested.
    asked: HashSet<usize>,
    results: Vec<Row>,
}

const MAX_PAGES: usize = 8;

impl Model {
    /// An empty window model: nothing is read until the first view arrives.
    pub fn empty(store: Store) -> Self {
        Model { store, scope: Scope::AllInboxes, query: String::new(), shown_scope: Scope::AllInboxes, shown_query: String::new(), search_in: None, total: 0, pages: vec![], asked: HashSet::new(), results: vec![] }
    }

    pub fn account(&self, id: &str) -> Option<mail_core::AccountRow> { self.store.accounts().ok()?.into_iter().find(|a| a.id == id) }
    pub fn rename_account(&self, id: &str, name: &str) -> Result<String, String> { self.store.set_display_name(id, name) }
    pub fn edit_connection(&self, id: &str, e: mail_core::ConnectionEdit) -> Result<(), String> { self.store.set_connection(id, e) }
    pub fn scope(&self) -> &Scope { &self.scope }
    pub fn query(&self) -> &str { &self.query }
    pub fn search_in(&self) -> Option<&Scope> { self.search_in.as_ref() }
    pub fn set_search_in(&mut self, s: Option<Scope>) { self.search_in = s; }
    pub fn searching(&self) -> bool { !self.query.trim().is_empty() }
    pub fn row_count(&self) -> usize { self.total }

    /// The user asked for another folder and/or search. Nothing is read here.
    pub fn want(&mut self, scope: Option<Scope>, query: Option<&str>) {
        if let Some(s) = scope { self.scope = s; }
        if let Some(q) = query { self.query = q.to_string(); }
    }

    /// The scope and query the cached rows belong to (what a page request must ask for).
    pub fn shown(&self) -> (&Scope, &str) { (&self.shown_scope, &self.shown_query) }
    fn shown_searching(&self) -> bool { !self.shown_query.trim().is_empty() }

    /// A view arrived: it replaces the cache.
    pub fn install_view(&mut self, v: ViewData) {
        self.shown_scope = v.scope;
        self.shown_query = v.query;
        self.total = v.total;
        self.asked = v.pages.iter().map(|p| p.0).collect();
        self.pages = v.pages;
        self.results = v.results;
    }

    /// A page of the shown view arrived. When there are many, the oldest goes, but never the one holding `protect` (the selected row).
    pub fn install_page(&mut self, start: usize, rows: Vec<Row>, protect: Option<usize>) {
        if self.pages.iter().any(|p| p.0 == start) { return; }
        if self.pages.len() >= MAX_PAGES {
            let keep = protect.map(|r| r / PAGE * PAGE);
            if let Some(i) = self.pages.iter().position(|p| Some(p.0) != keep) { self.pages.remove(i); }
        }
        self.pages.push((start, rows));
    }

    /// The row at `i` if it is in the cache. Never reads the store.
    pub fn cached_row(&self, i: usize) -> Option<Row> {
        if i >= self.total { return None; }
        if self.shown_searching() { return self.results.get(i).cloned(); }
        let start = i / PAGE * PAGE;
        self.pages.iter().find(|p| p.0 == start).and_then(|p| p.1.get(i - start)).cloned()
    }

    /// The user marked this message read or unread: change the cached rows at once (the store is written on a thread of its own).
    /// Returns the row numbers that changed, so the window can redraw just those.
    pub fn set_unread(&mut self, id: i64, unread: bool) -> Vec<usize> { self.patch_row(id, |r| { let hit = r.unread != unread; r.unread = unread; hit }) }

    /// Change the cached rows of message `id` with `f` (it returns true when it changed the row). Returns the row numbers that changed.
    pub fn patch_row(&mut self, id: i64, f: impl Fn(&mut mail_core::Row) -> bool) -> Vec<usize> {
        let mut hit = Vec::new();
        if self.shown_searching() {
            for (i, r) in self.results.iter_mut().enumerate() { if r.id == id && f(r) { hit.push(i); } }
        } else {
            for (start, rows) in self.pages.iter_mut() {
                for (k, r) in rows.iter_mut().enumerate() { if r.id == id && f(r) { hit.push(*start + k); } }
            }
        }
        hit
    }

    /// The page that must be read to show row `i` (and is not cached or already asked for). Marks it as asked.
    pub fn page_needed(&mut self, i: usize) -> Option<usize> {
        if i >= self.total || self.shown_searching() { return None; }
        let start = i / PAGE * PAGE;
        (!self.pages.iter().any(|p| p.0 == start) && self.asked.insert(start)).then_some(start)
    }

    /// A page that was asked for but whose answer is not wanted any more (a new view arrived first) can be asked again.
    pub fn forget_ask(&mut self, start: usize) { self.asked.remove(&start); }

    // ---- blocking: unit tests and the inline self-test only

    pub fn new(store: Store) -> Self { let mut m = Self::empty(store); m.refresh(); m }
    pub fn groups(&self) -> Vec<Group> { self.store.sidebar().unwrap_or_default() }
    /// Messages in a scope.
    pub fn count_of(&self, s: &Scope) -> i64 { self.store.count_scope(s).unwrap_or(0) }
    pub fn select_scope(&mut self, scope: Scope) { self.scope = scope; self.refresh(); }
    pub fn set_query(&mut self, q: &str) { self.query = q.to_string(); self.refresh(); }
    /// Re-read counts and drop cached pages.
    pub fn refresh(&mut self) {
        let v = load_view(&self.store, &self.scope, &self.query, None, self.search_in.as_ref());
        self.install_view(v);
    }
    /// The row at `i`, reading its page when it is not cached.
    pub fn row(&mut self, i: usize) -> Option<Row> {
        if i >= self.total { return None; }
        if let Some(r) = self.cached_row(i) { return Some(r); }
        let start = i / PAGE * PAGE;
        let rows = load_page(&self.store, &self.shown_scope, start);
        self.install_page(start, rows, None);
        self.cached_row(i)
    }
    /// Where message `id` is in the current view (folder or search results), if it is there.
    pub fn position(&mut self, id: i64) -> Option<usize> {
        if self.shown_searching() { return self.results.iter().position(|r| r.id == id); }
        self.store.position_scope(id, &self.shown_scope).ok().flatten()
    }

    /// Who we write as: the first account that has an outgoing server. Settings only: no Keychain access here.
    pub fn identity(&self) -> Option<(String, compose::Mailbox)> {
        let a = self.store.accounts().ok()?.into_iter().find(|a| a.smtp.is_some())?;
        let addr = if a.from_addr.is_empty() { a.username.clone() } else { a.from_addr.clone() };
        Some((a.id, compose::Mailbox { name: (!a.from_name.is_empty()).then_some(a.from_name), addr }))
    }

    /// Build the message and put it in the outbox. The message is safely stored before this returns.
    pub fn queue(&self, draft: &compose::Draft, account: &str, now: i64) -> Result<i64, String> {
        let built = compose::build(draft, now).map_err(|e| e.to_string())?;
        self.store.enqueue(&built.raw, account, &built.recipients, now)
    }

    /// Raw bytes of the newest queued message (test and diagnostics).
    pub fn newest_outbox_raw(&self) -> Option<Vec<u8>> {
        let item = self.store.outbox_list().ok()?.pop()?;
        self.store.raw(item.msg_id).ok()
    }

    pub fn outbox_len(&self) -> usize { self.store.outbox_list().map(|v| v.len()).unwrap_or(0) }

    pub fn reply_draft(&self, id: i64, all: bool) -> Option<compose::Draft> {
        let (_, me) = self.identity()?;
        Some(compose::reply_draft(&self.open(id)?, &me, all))
    }

    /// One embedded image (PNG/JPEG/GIF, size-limited) from a message.
    pub fn image(&self, id: i64, cid: &str) -> Option<(String, Vec<u8>)> {
        mail_core::render::inline_image(&self.store.raw(id).ok()?, cid)
    }

    /// The stored bytes of a message (one read; the heavy work happens off the main thread).
    pub fn raw(&self, id: i64) -> Option<Vec<u8>> { self.store.raw(id).ok() }

    /// The text of a message, ready to show.
    pub fn open(&self, id: i64) -> Option<Rendered> {
        mail_core::render::render(&self.store.raw(id).ok()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window must never read the message store itself: it asks `view_loader` and draws the cache. This scans the window's own source
    /// files for the blocking calls of `Model` and for opening the store, so a slip fails here instead of freezing the window.
    #[test]
    fn the_window_sources_never_call_the_blocking_model_functions() {
        let files = [("ui.rs", include_str!("ui.rs")), ("account_ui.rs", include_str!("account_ui.rs")), ("view_loader.rs", include_str!("view_loader.rs")), ("syncboard.rs", include_str!("syncboard.rs")), ("folder_actions.rs", include_str!("folder_actions.rs")), ("read_state.rs", include_str!("read_state.rs")), ("message_actions.rs", include_str!("message_actions.rs"))];
        let forbidden = [
            "model.borrow_mut().row(", "model.borrow().row(", ".select_scope(", ".set_query(", ".count_of(", ".groups()", ".reply_draft(", "model.borrow().image(", "model.borrow().raw(",
            "model.borrow().open(", "model.borrow_mut().position(", "model.borrow().position(", "model.borrow_mut().refresh(", "Model::new(", "Store::open(",
        ];
        let mut found = vec![];
        for (name, src) in files {
            for (n, line) in src.lines().enumerate() {
                let code = line.split("//").next().unwrap_or("");
                // a loader job runs on a loader thread: `st.` is its own store, not the window's
                for f in forbidden { if code.contains(f) { found.push(format!("{name}:{}: {}", n + 1, line.trim())); } }
            }
        }
        assert!(found.is_empty(), "the window thread must not read the store; use the loader (view_loader.rs):\n{}", found.join("\n"));
    }

    #[test]
    fn containers_start_unfolded_and_other_parents_folded() {
        let node = |title: &str, scope: Option<Scope>, role: Role, children: Vec<Node>| Node { title: title.into(), scope, role, count: 0, unread: 0, children, raw: String::new(), show: true, sync: true, ord: None };
        let sc = Some(Scope::All);
        let tree = node("acct", Some(Scope::All), Role::Account, vec![
            node("[Gmail]", None, Role::Folder, vec![node("Sent Mail", sc.clone(), Role::Sent, vec![])]),
            node("Archive", sc.clone(), Role::Archive, vec![node("2019", sc.clone(), Role::Folder, vec![])]),
        ]);
        let groups = vec![Group { title: "Accounts".into(), nodes: vec![tree] }];
        let c = default_collapsed(&groups);
        assert!(!c.contains("Accounts/acct"), "accounts show their folders at once");
        assert!(!c.contains("Accounts/acct/[Gmail]"), "a container holds no mail: unfolded");
        assert!(c.contains("Accounts/acct/Archive"), "a folder with sub-folders starts folded");
    }

    fn store(n: &str, count: u32) -> Store {
        let p = std::env::temp_dir().join(format!("mailapp-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        let st = Store::open(p.to_str().unwrap()).unwrap();
        for i in 0..count {
            let folder = if i % 3 == 0 { "A" } else { "B" };
            let m = format!("From: p{i}@x.com\r\nSubject: subject {i}\r\nDate: Mon, 01 Jan 2024 {:02}:{:02}:00 +0000\r\nMessage-ID: <{i}@x>\r\n\r\nbody {i} tok{i}tok\r\n", i / 60 % 24, i % 60);
            st.ingest(m.as_bytes(), folder).unwrap();
        }
        st
    }

    #[test]
    fn rows_come_back_in_order_across_page_boundaries() {
        let mut m = everything(store("m1", 450));
        assert_eq!(m.row_count(), 450);
        let subjects: Vec<String> = (0..450).map(|i| m.row(i).unwrap().subject).collect();
        let mut expect: Vec<String> = (0..450).map(|i| format!("subject {i}")).collect();
        expect.reverse(); // newest first
        assert_eq!(subjects, expect);
        assert!(m.row(450).is_none());
    }

    #[test]
    fn random_access_loads_only_the_page_it_needs() {
        let mut m = everything(store("m2", 450));
        let starts = |m: &Model| m.pages.iter().map(|p| (p.0, p.1.len())).collect::<Vec<_>>();
        assert_eq!(starts(&m), [(0, PAGE)], "the first page came with the view");
        assert_eq!(m.row(449).unwrap().subject, "subject 0");
        assert_eq!(starts(&m), [(0, PAGE), (400, 50)], "only the last (partial) page was added; page 200 was never read");
        assert_eq!(m.row(0).unwrap().subject, "subject 449");
    }

    #[test]
    fn the_cache_is_bounded_and_never_reads_the_store() {
        let mut m = everything(store("m8", 450));
        for k in 0..20 { m.install_page(1000 + k * PAGE, vec![], Some(1000)); }
        assert!(m.pages.len() <= MAX_PAGES, "{} pages", m.pages.len());
        assert!(m.pages.iter().any(|p| p.0 == 1000), "the page holding the selected row is never dropped");
        // cached_row and page_needed are the window's only calls: a row outside the cache is None, and its page is asked for once
        let mut empty = Model::empty(store("m9", 450));
        empty.install_view(ViewData { scope: Scope::All, query: String::new(), total: 450, pages: vec![], results: vec![], pos: None });
        assert!(empty.cached_row(10).is_none());
        assert_eq!(empty.page_needed(10), Some(0));
        assert_eq!(empty.page_needed(11), None, "already asked");
        assert_eq!(empty.page_needed(450), None, "past the end");
        empty.forget_ask(0);
        assert_eq!(empty.page_needed(10), Some(0), "asked again after the answer was dropped");
    }

    /// A model showing every message (the app itself starts on All Inboxes).
    fn everything(st: Store) -> Model { let mut m = Model::new(st); m.select_scope(Scope::All); m }

    #[test]
    fn the_app_starts_on_all_inboxes() {
        let m = Model::new(store("m0", 3));
        assert_eq!(m.scope(), &Scope::AllInboxes);
    }

    #[test]
    fn folder_selection_and_search_switch_the_list() {
        let mut m = everything(store("m3", 30));
        assert_eq!((m.count_of(&Scope::Mailbox("A".into())), m.count_of(&Scope::Mailbox("B".into()))), (10, 20));
        m.select_scope(Scope::Mailbox("A".into()));
        assert_eq!(m.row_count(), 10);
        m.select_scope(Scope::All);
        assert_eq!(m.row_count(), 30);
        m.set_query("tok7tok");
        assert!(m.searching());
        assert_eq!((m.row_count(), m.row(0).unwrap().subject.as_str()), (1, "subject 7"));
        m.set_query("subject tok7tok");
        assert_eq!(m.row_count(), 1, "several words: all must match");
        m.set_query("   ");
        assert!(!m.searching());
        assert_eq!(m.row_count(), 30, "blank query returns to the folder list");
    }

    #[test]
    fn open_renders_the_stored_message() {
        let mut m = everything(store("m4", 5));
        let r = m.row(0).unwrap();
        let shown = m.open(r.id).unwrap();
        assert_eq!((shown.subject.as_str(), shown.from.as_str()), ("subject 4", "p4@x.com"));
        assert!(shown.body.contains("body 4"));
        assert!(m.open(999_999).is_none(), "unknown id is None, not a panic");
    }

    #[test]
    fn refresh_picks_up_new_mail() {
        let st = store("m5", 3);
        let mut m = everything(st);
        assert_eq!(m.row_count(), 3);
        m.store.ingest(b"From: n@x.com\r\nSubject: fresh\r\nDate: Tue, 02 Jan 2024 00:00:00 +0000\r\n\r\nhi\r\n", "A").unwrap();
        assert_eq!(m.row_count(), 3, "stale until refreshed (the UI refreshes on sync events)");
        m.refresh();
        assert_eq!((m.row_count(), m.row(0).unwrap().subject.as_str()), (4, "fresh"));
    }

    #[test]
    fn identity_needs_an_account_with_an_outgoing_server_and_queueing_lands_in_the_outbox() {
        let st = store("m6", 2);
        let m = everything(st);
        assert!(m.identity().is_none(), "no account yet: cannot write");
        m.store.add_account(&mail_core::AccountRow { id: "acct".into(), host: "imap.x".into(), port: 993, username: "me@x.com".into(), ..Default::default() }).unwrap();
        assert!(m.identity().is_none(), "receiving only: still cannot send");
        m.store.set_smtp("acct", &mail_core::SmtpSettings { host: "smtp.x".into(), port: 465, security: "implicit".into(), username: None }, "", "Me").unwrap();
        let (id, me) = m.identity().unwrap();
        assert_eq!((id.as_str(), me.addr.as_str(), me.name.as_deref()), ("acct", "me@x.com", Some("Me")), "From defaults to the username");

        let mut d = compose::Draft::new(me);
        d.to = vec![compose::Mailbox::new("you@y.org")];
        d.subject = "ถึงคุณ".into();
        d.body = "ข้อความ".into();
        let msg = m.queue(&d, "acct", 1000).unwrap();
        assert_eq!(m.store.outbox_list().unwrap()[0].msg_id, msg);
        d.to[0].addr = "not valid".into();
        assert!(m.queue(&d, "acct", 1000).is_err());
        assert_eq!(m.store.outbox_list().unwrap().len(), 1, "an invalid draft queues nothing");
    }

    #[test]
    fn account_menu_offers_the_credential_of_its_login_kind() {
        let titles = |auth: &str| account_menu(auth, "Up to date", false, true, true).into_iter().map(|m| m.title).collect::<Vec<_>>();
        let pw = titles("password");
        let oa = titles("oauth2");
        assert!(pw.contains(&"Change Password…".to_string()) && !pw.contains(&"Sign In Again…".to_string()));
        assert!(oa.contains(&"Sign In Again…".to_string()) && !oa.contains(&"Change Password…".to_string()));
        for t in [&pw, &oa] { assert!(t.contains(&"Rename…".to_string()) && t.contains(&"Manage Folders…".to_string()) && t.contains(&"Edit Connection…".to_string()) && t.contains(&"Test Connection".to_string())); }
        assert_eq!(titles("")[0], "Up to date", "the status line comes first");
        let m = account_menu("password", "x", false, true, true);
        assert!(!m[0].enabled && m[1].action.is_empty(), "status is a disabled label, then a separator");
        assert!(m.iter().filter(|i| !i.action.is_empty()).all(|i| i.enabled));
        let off = account_menu("password", "x", true, true, true);
        let find = |m: &[MenuSpec], a: &str| m.iter().find(|i| i.action == a).cloned().unwrap();
        assert_eq!(find(&m, "toggleOffline:").title, "Go Offline");
        assert_eq!(find(&off, "toggleOffline:").title, "Go Online");
        assert!(find(&m, "syncNow:").enabled && !find(&off, "syncNow:").enabled, "an offline account cannot sync now");
        assert!(find(&m, "searchHere:").enabled);
        let first = account_menu("password", "x", false, false, true);
        assert_eq!((find(&first, "moveAccountUp:").enabled, find(&first, "moveAccountDown:").enabled), (false, true), "the first account cannot go up");
        let last = account_menu("password", "x", false, true, false);
        assert_eq!((find(&last, "moveAccountUp:").enabled, find(&last, "moveAccountDown:").enabled), (true, false));
    }

    #[test]
    fn a_folder_menu_offers_what_the_folder_may_have() {
        let acts = |m: &[MenuSpec]| m.iter().filter(|i| !i.action.is_empty()).map(|i| i.action).collect::<Vec<_>>();
        let ordinary = folder_menu("Invoices", Some(Role::Folder), false);
        assert_eq!(acts(&ordinary), ["syncNow:", "searchHere:", "markAllRead:", "newFolder:", "renameFolder:", "deleteFolder:", "showProperties:", "markSpecialUse:"]);
        assert_eq!(ordinary[1].title, "Search in “Invoices”");
        for role in [Role::Inbox, Role::Drafts, Role::Sent, Role::Archive] {
            let a = acts(&folder_menu("x", Some(role), false));
            assert!(!a.contains(&"renameFolder:") && !a.contains(&"deleteFolder:") && !a.contains(&"emptyFolder:"), "{role:?}: a special folder is never renamed, deleted or emptied: {a:?}");
        }
        let trash = folder_menu("Trash", Some(Role::Trash), false);
        assert!(acts(&trash).contains(&"emptyFolder:") && !acts(&trash).contains(&"deleteFolder:"));
        assert_eq!(trash.iter().find(|i| i.action == "emptyFolder:").unwrap().title, "Empty Trash…");
        assert_eq!(folder_menu("Spam", Some(Role::Junk), false).iter().find(|i| i.action == "emptyFolder:").unwrap().title, "Empty Junk…");
        assert!(!acts(&ordinary).contains(&"emptyFolder:"), "an ordinary folder is not emptied from here");
        assert_eq!(acts(&folder_menu("All Inboxes", None, false)), ["searchHere:"], "a combined view has nothing to sync or change");
        let off = folder_menu("x", Some(Role::Folder), true);
        let writes = ["syncNow:", "markAllRead:", "newFolder:", "renameFolder:", "deleteFolder:"];
        assert!(off.iter().filter(|i| writes.contains(&i.action)).all(|i| !i.enabled), "offline: nothing that needs the server");
        assert!(off.iter().filter(|i| ["searchHere:", "showProperties:"].contains(&i.action)).all(|i| i.enabled));
        assert!(!folder_menu("INBOX", Some(Role::Inbox), false).iter().find(|i| i.action == "markSpecialUse:").unwrap().enabled, "the Inbox cannot be marked as anything else");
    }

    #[test]
    fn collapsed_nodes_hide_children_and_accounts_start_open() {
        let leaf = |t: &str, role| Node { title: t.into(), scope: Some(Scope::All), role, count: 1, unread: 0, children: vec![], raw: String::new(), show: true, sync: true, ord: None };
        let parent = |t: &str, role, kids| Node { title: t.into(), scope: Some(Scope::All), role, count: 2, unread: 0, children: kids, raw: String::new(), show: true, sync: true, ord: None };
        let groups = vec![
            Group { title: "Accounts".into(), nodes: vec![parent("one", Role::Account, vec![leaf("INBOX", Role::Inbox), parent("Work", Role::Folder, vec![leaf("x", Role::Folder)])])] },
            Group { title: "Archive".into(), nodes: vec![parent("old", Role::Folder, vec![leaf("2023", Role::Folder)])] },
        ];
        let c = default_collapsed(&groups);
        let rows = flatten(&groups, &c);
        let titles: Vec<_> = rows.iter().map(|r| (r.title.as_str(), r.level, r.header)).collect();
        assert_eq!(titles, [("Accounts", 0, true), ("one", 0, false), ("INBOX", 1, false), ("Work", 1, false), ("Archive", 0, true), ("old", 0, false)]);
        let mut open = c.clone();
        open.remove("Archive/old");
        assert_eq!(flatten(&groups, &open).len(), 7, "expanding old shows its child");
        assert!(rows.iter().find(|r| r.title == "Work").unwrap().expandable);
    }

    fn row(title: &str, level: usize, expandable: bool, expanded: bool, scope: bool) -> SideRow {
        SideRow { key: title.into(), header: false, level, title: title.into(), role: Role::Folder, count: 0, unread: 0, scope: scope.then_some(Scope::All), expandable, expanded }
    }

    #[test]
    fn arrow_keys_fold_unfold_and_walk_the_tree() {
        let head = SideRow { header: true, scope: None, ..row("Accounts", 0, false, true, false) };
        let rows = vec![head, row("acct", 0, true, true, true), row("INBOX", 1, false, false, true), row("[Gmail]", 1, true, true, false), row("Sent", 2, false, false, true),
                        row("Work", 1, true, false, true), row("Other", 0, false, false, true)];
        use {Arrow::*, KeyMove::*};
        assert_eq!(arrow_move(&rows, Some(5), Right), Expand(5), "a folded folder unfolds");
        assert_eq!(arrow_move(&rows, Some(1), Right), Select(2), "an unfolded one goes to its first folder");
        assert_eq!(arrow_move(&rows, Some(3), Right), Select(4), "a container is skipped for the first folder that can be selected");
        assert_eq!(arrow_move(&rows, Some(1), Left), Collapse(1), "an unfolded folder folds");
        assert_eq!(arrow_move(&rows, Some(2), Left), Select(1), "a leaf goes up to its folder");
        assert_eq!(arrow_move(&rows, Some(4), Left), Select(1), "a container in between cannot be selected: up to the next one that can");
        assert_eq!(arrow_move(&rows, Some(5), Left), Select(1), "a folded folder goes up to its parent");
        assert_eq!(arrow_move(&rows, Some(6), Left), Nothing, "a top-level row has nothing above it but the group heading");
        assert_eq!(arrow_move(&rows, Some(2), Right), Nothing, "a leaf has nothing inside");
        assert_eq!(arrow_move(&rows, Some(0), Right), Nothing, "a heading does nothing");
        assert_eq!(arrow_move(&rows, None, Left), Nothing);
        assert_eq!(arrow_move(&rows, Some(99), Left), Nothing);
    }

    #[test]
    fn a_sidebar_tooltip_has_the_whole_name_and_the_totals() {
        let mut r = row("A very long folder name indeed", 1, false, false, true);
        r.count = 1234; r.unread = 5;
        assert_eq!(side_tooltip(&r).unwrap(), "A very long folder name indeed · 1,234 messages · 5 unread");
        r.count = 1; r.unread = 0;
        assert_eq!(side_tooltip(&r).unwrap(), "A very long folder name indeed · 1 message");
        let container = row("[Gmail]", 1, true, true, false);
        assert_eq!(side_tooltip(&container).unwrap(), "[Gmail]", "a container holds no messages itself");
        assert!(side_tooltip(&SideRow { header: true, ..row("Accounts", 0, false, true, false) }).is_none());
    }
}
