//! The "Manage Folders" page of one account: which folders show in the sidebar, which are read on every sync, and the order of the
//! user's own folders. Pure data and rules, no UI; all choices are local (nothing is sent to the server).
//!
//! Rules: the inbox is always shown and synced. A container (a folder that cannot hold messages) has nothing to sync. Special
//! folders (Inbox, Drafts, Sent, Archive, Junk, Trash) keep their fixed place; only the user's own folders can be moved, and only
//! among their siblings. Switching a folder on or off applies to its sub-folders too (they can be switched back one by one).
use crate::sidebar::{account_tree, role_rank, FolderPref, Node, Role, Scope};
use crate::Store;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManageRow {
    /// The server's name for the folder (raw): the key of its saved choices.
    pub raw: String,
    pub title: String,
    pub level: usize,
    pub role: Role,
    /// Can hold messages; a container cannot, so there is nothing to sync.
    pub selectable: bool,
    pub show: bool,
    pub sync: bool,
    /// One of the user's own folders: it may be moved among its siblings.
    pub movable: bool,
    pub ord: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manage {
    pub account: String,
    /// Depth first, in the order the sidebar shows them.
    pub rows: Vec<ManageRow>,
}

impl Manage {
    pub fn from_tree(account: &str, root: &Node) -> Self {
        fn walk(n: &Node, level: usize, out: &mut Vec<ManageRow>) {
            out.push(ManageRow {
                raw: n.raw.clone(), title: n.title.clone(), level, role: n.role, selectable: n.scope.is_some(),
                show: n.show, sync: n.sync, movable: role_rank(n.role) == 9, ord: n.ord,
            });
            for c in &n.children { walk(c, level + 1, out); }
        }
        let mut rows = Vec::new();
        for n in &root.children { walk(n, 0, &mut rows); }
        Manage { account: account.into(), rows }
    }

    /// First row after the row `i` and everything below it.
    pub fn end_of(&self, i: usize) -> usize { self.end(i) }
    fn end(&self, i: usize) -> usize {
        let l = self.rows[i].level;
        (i + 1..self.rows.len()).find(|&k| self.rows[k].level <= l).unwrap_or(self.rows.len())
    }
    fn prev_sibling(&self, i: usize) -> Option<usize> {
        let l = self.rows[i].level;
        for k in (0..i).rev() {
            if self.rows[k].level < l { return None; }
            if self.rows[k].level == l { return Some(k); }
        }
        None
    }
    fn next_sibling(&self, i: usize) -> Option<usize> {
        let e = self.end(i);
        (e < self.rows.len() && self.rows[e].level == self.rows[i].level).then_some(e)
    }

    pub fn can_move(&self, i: usize, up: bool) -> bool {
        if i >= self.rows.len() || !self.rows[i].movable { return false; }
        let other = if up { self.prev_sibling(i) } else { self.next_sibling(i) };
        other.is_some_and(|j| self.rows[j].movable)
    }

    /// Move the folder (with its sub-folders) one place up or down among its siblings. Returns its new row index, or None when it cannot move.
    pub fn move_row(&mut self, i: usize, up: bool) -> Option<usize> {
        if !self.can_move(i, up) { return None; }
        let at = if up {
            let j = self.prev_sibling(i)?;
            let end = self.end(i);
            self.rows[j..end].rotate_left(i - j);
            j
        } else {
            let n = self.next_sibling(i)?;
            let (end_i, end_n) = (self.end(i), self.end(n));
            self.rows[i..end_n].rotate_left(end_i - i);
            i + (end_n - n)
        };
        self.number_siblings(at);
        Some(at)
    }

    /// Can row `i` be dropped just above `before` (a row index; `None` = after its last sibling)? Both must be the user's own folders
    /// with the same parent: a special folder keeps its place and nothing moves into another folder.
    pub fn can_drop(&self, i: usize, before: Option<usize>) -> bool {
        if i >= self.rows.len() || !self.rows[i].movable { return false; }
        let same_parent = |a: usize, b: usize| {
            let (lo, hi, l) = (a.min(b), a.max(b), self.rows[a].level);
            self.rows[b].level == l && self.rows[lo + 1..=hi].iter().all(|r| r.level >= l)
        };
        match before {
            Some(b) => b < self.rows.len() && b != i && self.rows[b].movable && same_parent(i, b),
            None => true,
        }
    }

    /// Drag and drop: put row `i` (with its sub-folders) just above `before`, or after its last sibling when `None`.
    /// Returns its new row index, or None when the drop is not allowed or nothing changes.
    pub fn move_before(&mut self, i: usize, before: Option<usize>) -> Option<usize> {
        if !self.can_drop(i, before) { return None; }
        let me = self.rows[i].raw.clone();
        let anchor = before.map(|b| self.rows[b].raw.clone());
        let at = |m: &Manage, raw: &str| m.rows.iter().position(|r| r.raw == raw);
        let mut cur = i;
        let start = cur;
        for _ in 0..self.rows.len() {
            match &anchor {
                Some(a) => {
                    let b = at(self, a)?;
                    if self.next_sibling(cur) == Some(b) { break; }
                    cur = self.move_row(cur, b < cur)?;
                }
                None => match self.move_row(cur, false) { Some(n) => cur = n, None => break },
            }
        }
        let now = at(self, &me)?;
        (now != start).then_some(now)
    }

    /// Give the user's own folders among the siblings of row `i` explicit positions, in their current order.
    fn number_siblings(&mut self, i: usize) {
        let mut first = i;
        while let Some(p) = self.prev_sibling(first) { first = p; }
        let (mut k, mut n) = (Some(first), 0);
        while let Some(j) = k {
            if self.rows[j].movable { self.rows[j].ord = Some(n); n += 1; }
            k = self.next_sibling(j);
        }
    }

    pub fn toggle_show(&mut self, i: usize) {
        if i >= self.rows.len() { return; }
        let v = !self.rows[i].show;
        for k in i..self.end(i) { self.rows[k].show = v; }
        self.keep_inbox();
    }

    pub fn toggle_sync(&mut self, i: usize) {
        if i >= self.rows.len() || !self.rows[i].selectable { return; }
        let v = !self.rows[i].sync;
        for k in i..self.end(i) { if self.rows[k].selectable { self.rows[k].sync = v; } }
        self.keep_inbox();
    }

    fn keep_inbox(&mut self) {
        for r in self.rows.iter_mut().filter(|r| r.role == Role::Inbox) { r.show = true; r.sync = true; }
    }

    /// Can the show / sync box of this row be changed?
    pub fn can_toggle_show(&self, i: usize) -> bool { self.rows.get(i).is_some_and(|r| r.role != Role::Inbox) }
    pub fn can_toggle_sync(&self, i: usize) -> bool { self.rows.get(i).is_some_and(|r| r.role != Role::Inbox && r.selectable) }

    /// Back to alphabetical order for the user's own folders everywhere.
    pub fn reset_order(&mut self) {
        fn group(rows: &[ManageRow]) -> Vec<ManageRow> {
            if rows.is_empty() { return vec![]; }
            let l = rows[0].level;
            let starts: Vec<usize> = (0..rows.len()).filter(|&k| rows[k].level == l).collect();
            let mut blocks: Vec<(bool, String, Vec<ManageRow>)> = Vec::new();
            for (n, &s) in starts.iter().enumerate() {
                let e = starts.get(n + 1).copied().unwrap_or(rows.len());
                let mut head = rows[s].clone();
                head.ord = None;
                let mut block = vec![head.clone()];
                block.extend(group(&rows[s + 1..e]));
                blocks.push((head.movable, head.title.to_lowercase(), block));
            }
            // special folders keep their order and stay in front; the user's own folders are sorted by name
            let (mut fixed, mut own): (Vec<_>, Vec<_>) = blocks.into_iter().partition(|b| !b.0);
            own.sort_by(|a, b| a.1.cmp(&b.1));
            fixed.into_iter().chain(own).flat_map(|b| b.2).collect()
        }
        self.rows = group(&self.rows);
    }

    /// What to store for the account: every folder's choices (the store keeps only those that differ from the defaults).
    pub fn prefs(&self) -> HashMap<String, FolderPref> {
        self.rows.iter().map(|r| (r.raw.clone(), FolderPref { show: r.show, sync: r.sync, ord: r.ord })).collect()
    }
}

impl Store {
    /// The page for one account, built from what the server listed and what the user chose so far (hidden folders included).
    pub fn manage_folders(&self, account: &str) -> rusqlite::Result<Manage> {
        let infos = self.listed_folders(account)?;
        let mut counts: BTreeMap<String, (i64, i64)> = BTreeMap::new();
        let mut st = self.db.prepare("SELECT folder, count(*), sum((flags & 1)=0) FROM remote WHERE account=?1 GROUP BY folder")?;
        for r in st.query_map([account], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))? {
            let (f, c, u) = r?;
            counts.insert(f, (c, u));
        }
        let prefs = self.folder_prefs(account)?;
        let chosen = self.all_roles()?.remove(account).unwrap_or_default();
        let tree = account_tree(&infos, !infos.is_empty(), &counts, &prefs, &chosen, false, |p| Scope::Remote { account: account.into(), folder: p.into(), tree: true });
        Ok(Manage::from_tree(account, &tree))
    }

    /// Keep what the user chose on the page.
    pub fn save_manage(&self, m: &Manage) -> rusqlite::Result<()> {
        self.set_folder_prefs(&m.account, &m.prefs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::ListedFolder;
    use crate::{AccountRow, SEEN};

    fn store() -> Store { Store::open(&format!("{}/mg-{}-{:?}", std::env::temp_dir().display(), std::process::id(), std::thread::current().id())).unwrap() }
    fn lf(name: &str, attrs: &[&str]) -> ListedFolder { ListedFolder::new(name, Some("/"), attrs.iter().copied()) }
    /// An account with INBOX, Drafts, Sent (special), a container `Work` with `Alpha` and `Beta`, and the user's folders Zebra, Apple, Mango.
    fn setup() -> Store {
        let st = store();
        st.add_account(&AccountRow { id: "a".into(), host: "mail.x.com".into(), port: 993, username: "me@x.com".into(), ..Default::default() }).unwrap();
        st.set_listed_folders("a", &[
            lf("INBOX", &[]), lf("Drafts", &["\\Drafts"]), lf("Sent", &["\\Sent"]), lf("Zebra", &[]), lf("Apple", &[]), lf("Mango", &[]),
            lf("Work", &["\\Noselect"]), lf("Work/Alpha", &[]), lf("Work/Beta", &[]),
        ]).unwrap();
        st
    }
    fn names(m: &Manage) -> Vec<String> { m.rows.iter().map(|r| format!("{}{}", " ".repeat(r.level), r.title)).collect() }
    fn row<'a>(m: &'a Manage, raw: &str) -> &'a ManageRow { m.rows.iter().find(|r| r.raw == raw).unwrap() }
    fn idx(m: &Manage, raw: &str) -> usize { m.rows.iter().position(|r| r.raw == raw).unwrap() }
    fn sidebar_titles(st: &Store) -> Vec<String> {
        fn walk(n: &Node, d: usize, out: &mut Vec<String>) { out.push(format!("{}{}", " ".repeat(d), n.title)); for c in &n.children { walk(c, d + 1, out); } }
        let g = st.sidebar().unwrap();
        let acc = &g.iter().find(|g| g.title == "Accounts").unwrap().nodes[0];
        let mut out = vec![]; for c in &acc.children { walk(c, 0, &mut out); } out
    }

    #[test]
    fn a_new_page_lists_every_folder_in_sidebar_order_with_the_defaults() {
        let m = setup().manage_folders("a").unwrap();
        assert_eq!(names(&m), ["INBOX", "Drafts", "Sent", "Apple", "Mango", "Work", " Alpha", " Beta", "Zebra"]);
        assert!(m.rows.iter().all(|r| r.show && r.sync || !r.selectable), "everything shown, everything with mail synced");
        assert!(!row(&m, "Work").selectable && !row(&m, "Work").sync || !row(&m, "Work").selectable);
        assert!(m.rows.iter().all(|r| r.ord.is_none()));
        assert_eq!(row(&m, "Sent").movable, false);
        assert_eq!(row(&m, "Apple").movable, true);
    }

    #[test]
    fn switching_a_folder_applies_to_its_subfolders_and_never_to_the_inbox() {
        let mut m = setup().manage_folders("a").unwrap();
        let w = idx(&m, "Work");
        m.toggle_show(w);
        assert!(!row(&m, "Work").show && !row(&m, "Work/Alpha").show && !row(&m, "Work/Beta").show);
        let a = idx(&m, "Work/Alpha");
        m.toggle_show(a);
        assert!(row(&m, "Work/Alpha").show && !row(&m, "Work/Beta").show && !row(&m, "Work").show, "a sub-folder can be switched back on its own");
        let i = idx(&m, "INBOX");
        assert!(!m.can_toggle_show(i) && !m.can_toggle_sync(i));
        m.toggle_show(i); m.toggle_sync(i);
        assert!(row(&m, "INBOX").show && row(&m, "INBOX").sync, "the inbox cannot be switched off");
        // a container has nothing to sync: its box is off and clicking it does nothing
        assert!(!m.can_toggle_sync(idx(&m, "Work")));
        m.toggle_sync(idx(&m, "Work"));
        assert!(row(&m, "Work/Alpha").sync && row(&m, "Work/Beta").sync);
        // sync cascades over the sub-folders of a folder that can hold mail
        let st = store();
        st.add_account(&AccountRow { id: "c".into(), host: "mail.z.com".into(), port: 993, username: "me@z.com".into(), ..Default::default() }).unwrap();
        st.set_listed_folders("c", &[lf("INBOX", &[]), lf("Parent", &[]), lf("Parent/Kid", &[]), lf("Parent/Kid/Deep", &[]), lf("Other", &[])]).unwrap();
        let mut m = st.manage_folders("c").unwrap();
        m.toggle_sync(idx(&m, "Parent"));
        assert!(!row(&m, "Parent").sync && !row(&m, "Parent/Kid").sync && !row(&m, "Parent/Kid/Deep").sync);
        assert!(row(&m, "Other").sync && row(&m, "INBOX").sync, "only that branch");
        m.toggle_sync(idx(&m, "Parent/Kid"));
        assert!(!row(&m, "Parent").sync && row(&m, "Parent/Kid").sync && row(&m, "Parent/Kid/Deep").sync, "a branch can be switched back on its own");
    }

    #[test]
    fn moving_swaps_among_siblings_with_subfolders_and_never_passes_a_special_folder() {
        let mut m = setup().manage_folders("a").unwrap();
        assert!(!m.can_move(idx(&m, "Apple"), true), "a special folder sits above: Apple stays below it");
        assert!(!m.can_move(idx(&m, "Sent"), false), "special folders do not move");
        assert!(!m.can_move(idx(&m, "Zebra"), false), "last of its siblings");
        let at = m.move_row(idx(&m, "Mango"), true).unwrap();
        assert_eq!(names(&m), ["INBOX", "Drafts", "Sent", "Mango", "Apple", "Work", " Alpha", " Beta", "Zebra"]);
        assert_eq!(at, 3);
        // a folder moves together with what is below it
        let at = m.move_row(idx(&m, "Work"), false).unwrap();
        assert_eq!(names(&m), ["INBOX", "Drafts", "Sent", "Mango", "Apple", "Zebra", "Work", " Alpha", " Beta"]);
        assert_eq!(m.rows[at].raw, "Work");
        // sub-folders move among themselves only
        assert!(m.can_move(idx(&m, "Work/Beta"), true) && !m.can_move(idx(&m, "Work/Beta"), false));
        m.move_row(idx(&m, "Work/Beta"), true).unwrap();
        assert_eq!(names(&m)[6..], ["Work", " Beta", " Alpha"]);
        // positions are numbered per sibling group
        assert_eq!((row(&m, "Mango").ord, row(&m, "Apple").ord, row(&m, "Zebra").ord, row(&m, "Work").ord), (Some(0), Some(1), Some(2), Some(3)));
        assert_eq!((row(&m, "Work/Beta").ord, row(&m, "Work/Alpha").ord), (Some(0), Some(1)));
        assert_eq!(row(&m, "Sent").ord, None);
    }

    #[test]
    fn saved_choices_drive_the_sidebar_and_a_new_folder_goes_after_the_ordered_ones() {
        let st = setup();
        let mut m = st.manage_folders("a").unwrap();
        m.move_row(idx(&m, "Mango"), true);                   // Mango, Apple, Work, Zebra
        m.toggle_show(idx(&m, "Zebra"));                      // hidden
        st.save_manage(&m).unwrap();
        assert_eq!(sidebar_titles(&st), ["INBOX", "Drafts", "Sent", "Mango", "Apple", "Work", " Alpha", " Beta"]);
        // the server now also lists Banana: not placed by the user, so after the ordered ones
        let mut l = st.listed_folders("a").unwrap();
        l.push(lf("Banana", &[]));
        st.set_listed_folders("a", &l).unwrap();
        assert_eq!(sidebar_titles(&st), ["INBOX", "Drafts", "Sent", "Mango", "Apple", "Work", " Alpha", " Beta", "Banana"]);
        // the page still lists the hidden folder, unticked
        let m2 = st.manage_folders("a").unwrap();
        assert!(!row(&m2, "Zebra").show);
        assert_eq!(m2.rows.iter().find(|r| r.raw == "Mango").unwrap().ord, Some(0));
    }

    #[test]
    fn a_hidden_parent_with_a_shown_child_stays_as_a_container() {
        let st = setup();
        let mut m = st.manage_folders("a").unwrap();
        m.toggle_show(idx(&m, "Work"));
        m.toggle_show(idx(&m, "Work/Alpha"));
        st.save_manage(&m).unwrap();
        let g = st.sidebar().unwrap();
        let acc = &g.iter().find(|g| g.title == "Accounts").unwrap().nodes[0];
        let work = acc.children.iter().find(|c| c.title == "Work").unwrap();
        assert_eq!(work.children.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["Alpha"]);
        assert!(work.scope.is_none(), "a hidden folder shown only for its children selects nothing");
        // hide Alpha too: the whole branch disappears
        m.toggle_show(idx(&m, "Work/Alpha"));
        st.save_manage(&m).unwrap();
        assert!(!sidebar_titles(&st).iter().any(|t| t.trim() == "Work"));
    }

    #[test]
    fn reset_order_returns_to_alphabetical() {
        let st = setup();
        let mut m = st.manage_folders("a").unwrap();
        m.move_row(idx(&m, "Mango"), true);
        m.move_row(idx(&m, "Work/Beta"), true);
        m.reset_order();
        assert_eq!(names(&m), ["INBOX", "Drafts", "Sent", "Apple", "Mango", "Work", " Alpha", " Beta", "Zebra"]);
        assert!(m.rows.iter().all(|r| r.ord.is_none()));
        st.save_manage(&m).unwrap();
        assert!(st.folder_prefs("a").unwrap().is_empty(), "nothing left that differs from the defaults");
    }

    #[test]
    fn only_choices_that_differ_from_the_defaults_are_stored_and_the_inbox_ignores_a_hide() {
        let st = setup();
        let mut m = st.manage_folders("a").unwrap();
        m.toggle_sync(idx(&m, "Mango"));
        st.save_manage(&m).unwrap();
        let p = st.folder_prefs("a").unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p["Mango"], FolderPref { show: true, sync: false, ord: None });
        // a stored "hide" on the inbox (an old or hand-made row) does not apply
        let mut p = std::collections::HashMap::new();
        p.insert("INBOX".to_string(), FolderPref { show: false, sync: false, ord: None });
        st.set_folder_prefs("a", &p).unwrap();
        assert_eq!(sidebar_titles(&st)[0], "INBOX");
        let m = st.manage_folders("a").unwrap();
        assert!(row(&m, "INBOX").show && row(&m, "INBOX").sync);
    }

    #[test]
    fn choices_belong_to_one_account_and_survive_a_changed_list() {
        let st = setup();
        st.add_account(&AccountRow { id: "b".into(), host: "mail.y.com".into(), port: 993, username: "me@y.com".into(), ..Default::default() }).unwrap();
        st.set_listed_folders("b", &[lf("INBOX", &[]), lf("Mango", &[])]).unwrap();
        let mut m = st.manage_folders("a").unwrap();
        m.toggle_show(idx(&m, "Mango"));
        st.save_manage(&m).unwrap();
        assert!(row(&st.manage_folders("b").unwrap(), "Mango").show, "another account's Mango is unaffected");
        st.set_listed_folders("a", &[lf("INBOX", &[]), lf("Mango", &[])]).unwrap();   // the server dropped most folders
        assert!(!row(&st.manage_folders("a").unwrap(), "Mango").show, "the choice is still there");
        let msg = st.ingest(b"From: a@x.com\r\nSubject: s\r\nMessage-ID: <m@x>\r\n\r\nb\r\n", "Mango").unwrap().0;
        st.record_remote("a", "Mango", 1, msg, SEEN).unwrap();
        assert!(st.count_scope(&Scope::Remote { account: "a".into(), folder: "Mango".into(), tree: true }).unwrap() == 1, "hiding a folder does not hide its mail from searches and All Mail");
    }

    fn plain(rows: &[(&str, usize, bool)]) -> Manage {
        Manage { account: "a".into(), rows: rows.iter().map(|(n, level, movable)| ManageRow { raw: n.to_string(), title: n.to_string(), level: *level, role: if *movable { Role::Folder } else { Role::Inbox },
            selectable: true, show: true, sync: true, movable: *movable, ord: None }).collect() }
    }
    fn raws(m: &Manage) -> Vec<&str> { m.rows.iter().map(|r| r.raw.as_str()).collect() }

    #[test]
    fn dropping_a_folder_above_another_moves_it_with_its_children() {
        let mut m = plain(&[("INBOX", 0, false), ("A", 0, true), ("A.x", 1, true), ("B", 0, true), ("C", 0, true), ("C.y", 1, true)]);
        // C above A
        assert_eq!(m.move_before(4, Some(1)), Some(1));
        assert_eq!(raws(&m), ["INBOX", "C", "C.y", "A", "A.x", "B"]);
        // A (with A.x) to the end
        assert_eq!(m.move_before(3, None), Some(4));
        assert_eq!(raws(&m), ["INBOX", "C", "C.y", "B", "A", "A.x"]);
        // B above C: both directions work
        assert_eq!(m.move_before(3, Some(1)), Some(1));
        assert_eq!(raws(&m), ["INBOX", "B", "C", "C.y", "A", "A.x"]);
        // the order is now explicit for those folders
        let ords: Vec<Option<i64>> = m.rows.iter().filter(|r| r.level == 0 && r.movable).map(|r| r.ord).collect();
        assert_eq!(ords, [Some(0), Some(1), Some(2)]);
    }

    #[test]
    fn a_drop_that_would_break_a_rule_changes_nothing() {
        let m0 = plain(&[("INBOX", 0, false), ("Sent", 0, false), ("A", 0, true), ("A.x", 1, true), ("A.y", 1, true), ("B", 0, true)]);
        for (i, before) in [(0, Some(2)),         // a special folder never moves
                            (2, Some(0)),         // nothing goes above a special folder
                            (2, Some(4)),         // not into another folder's children
                            (3, Some(5)),         // a child does not leave its parent
                            (2, Some(2)),         // onto itself
                            (2, Some(99))] {
            let mut m = m0.clone();
            assert_eq!(m.move_before(i, before), None, "{i} -> {before:?}");
            assert_eq!(m, m0);
        }
        let mut m = m0.clone();
        assert_eq!(m.move_before(5, Some(2)), Some(2), "a legal drop still works");
        let mut m = m0.clone();
        assert_eq!(m.move_before(3, Some(4)), None, "dropping a child above the sibling it already precedes is no change");
        assert_eq!(m.move_before(4, Some(3)), Some(3), "swapping the two children");
        assert_eq!(raws(&m), ["INBOX", "Sent", "A", "A.y", "A.x", "B"]);
    }
}
