//! Acting on the selected messages: star, junk, tags, and read/unread for several at once. Child module of `ui`.
//! The cached rows change at once; the store and the servers follow through `sync_bridge::mark` (a thread of its own).
use super::*;
use crate::sync_bridge;
use mail_core::msgmove::{Dest, Op, Plan};
use mail_core::sidebar::{Node, Role, Scope};
use mail_core::{Mark, Row, FLAGGED, JUNK};
use objc2_app_kit::NSPopUpButton;

/// What the user chose when an account has no Junk or Archive folder.
#[derive(Clone, Debug, PartialEq)]
pub enum RoleAnswer { Existing(String), Create, JustFlag, Cancel }

/// The tags a message can carry: the keyword (what other clients use too: `$label1` is "Important" in Thunderbird) and its name.
pub const TAGS: [(&str, &str); 5] = [("$label1", "Important"), ("$label2", "Work"), ("$label3", "Personal"), ("$label4", "To Do"), ("$label5", "Later")];

impl Controller {
    /// Every selected row that is in the cache (rows of pages not loaded yet are skipped).
    pub fn selected_rows(&self) -> Vec<Row> {
        let Some(l) = self.ivars().list.get() else { return vec![] };
        let set = l.selectedRowIndexes();
        let mut out = Vec::new();
        let mut i = set.firstIndex();
        while i != NSNotFound as usize {
            if let Some(r) = self.row_at(i) { out.push(r); }
            i = set.indexGreaterThanIndex(i);
        }
        out
    }

    /// The messages an action applies to: the selection, or for a right-click on a row that is not part of it, that row alone.
    pub(super) fn target_rows(&self, clicked: bool) -> Vec<Row> {
        if clicked {
            if let Some(l) = self.ivars().list.get() {
                let c = l.clickedRow();
                if c >= 0 && !l.isRowSelected(c) { return self.row_at(c as usize).into_iter().collect(); }
            }
        }
        self.selected_rows()
    }

    /// Change a flag on these messages: the cached rows now, the store and the servers on a thread.
    pub fn mark_rows(&self, ids: Vec<i64>, m: Mark) { self.mark_rows_then(ids, m, None); }

    /// `then` runs on the window thread once the store has the change (before then, nothing can be moved away from under it).
    pub fn mark_rows_then(&self, ids: Vec<i64>, m: Mark, then: Option<Box<dyn FnOnce(&Controller) + Send>>) {
        let bit = match &m { Mark::Flagged(on) => Some((FLAGGED, *on)), Mark::Answered(on) => Some((mail_core::ANSWERED, *on)),
            Mark::Forwarded(on) => Some((mail_core::FORWARDED, *on)), Mark::Junk(on) => Some((JUNK, *on)), _ => None };
        if let Some((bit, on)) = bit {
            let mut rows = Vec::new();
            for id in &ids {
                rows.extend(self.ivars().model.borrow_mut().patch_row(*id, |r| {
                    if (r.flags & bit != 0) == on { return false; }
                    if on { r.flags |= bit } else { r.flags &= !bit }
                    true
                }));
            }
            self.redraw_rows(&rows);
        }
        sync_bridge::mark(self.store_dir().to_string(), ids, m, move |c, r| {
            if let Err(e) = r { c.set_status(&format!("⚠︎ Could not save the change: {e}")); }
            c.request_sidebar(); // junk and read state change the counts
            if let Some(t) = then { t(c); }
        });
    }

    pub(super) fn redraw_rows(&self, rows: &[usize]) {
        if let Some(l) = self.ivars().list.get() {
            for r in rows { l.reloadDataForRowIndexes_columnIndexes(&NSIndexSet::indexSetWithIndex(*r), &NSIndexSet::indexSetWithIndexesInRange(NSRange::new(0, l.numberOfColumns() as usize))); }
        }
    }

    /// Message > Flag / Unflag: flags them all, or when they all are flagged already, clears them.
    pub fn toggle_flag(&self, clicked: bool) {
        let rows = self.target_rows(clicked);
        if rows.is_empty() { return; }
        let on = rows.iter().any(|r| r.flags & FLAGGED == 0);
        self.mark_rows(rows.iter().map(|r| r.id).collect(), Mark::Flagged(on));
    }

    /// Message > Mark as Junk / Not Junk: the `$Junk` keyword (the spec's signal; a server that does not keep it forgets it) and, because
    /// that works on every server, a move: to the account's Junk folder, or for Not Junk back to the Inbox. The flag is saved first, and
    /// the move sends it to the server before it moves the message.
    pub fn toggle_junk(&self, clicked: bool) {
        let rows = self.target_rows(clicked);
        if rows.is_empty() { return; }
        let on = rows.iter().any(|r| r.flags & JUNK == 0);
        let op = Op::Move(Dest::Role(if on { Role::Junk } else { Role::Inbox }));
        let ids = rows.iter().map(|r| r.id).collect();
        self.set_status(if on { "Marked as junk" } else { "Marked as not junk" });
        self.mark_rows_then(ids, Mark::Junk(on), Some(Box::new(move |c| c.start_op(rows, op))));
    }

    /// Message > Tags > one of the five: adds the tag, or removes it when the (first) selected message has it.
    pub fn toggle_tag(&self, n: usize) { self.ensure_tags(move |c| c.apply_tag(n)); }

    fn apply_tag(&self, n: usize) {
        let Some((key, _)) = TAGS.get(n) else { return };
        let rows = self.selected_rows();
        if rows.is_empty() { return; }
        let on = !self.ivars().tags.borrow().iter().any(|t| t == key);
        {
            let mut t = self.ivars().tags.borrow_mut();
            if on { t.push(key.to_string()) } else { t.retain(|x| x != key) }
        }
        self.mark_rows(rows.iter().map(|r| r.id).collect(), Mark::Keyword(key.to_string(), on));
    }

    /// The selection changed: the tags we know are not the new message's.
    pub(super) fn forget_tags(&self) { self.ivars().tags.borrow_mut().clear(); self.ivars().tags_for.set(0); }

    /// Run `then` when the tags of the message on screen are known: at once if they are, else after a loader thread read them
    /// (only when the Message menu opens or a tag is chosen, not for every message that is selected).
    pub(super) fn ensure_tags(&self, then: impl FnOnce(&Controller) + Send + 'static) {
        let iv = self.ivars();
        let Some(id) = self.selected_message_id() else { return };
        if iv.tags_for.get() == id || iv.snapshot.is_some() { return then(self); }
        let gen = iv.msg_gen.current();
        iv.loader.submit(self, crate::loader::Lane::Message, &iv.msg_gen, gen, move |st| st.keywords_of(id).unwrap_or_default(), move |c, tags| {
            if let (Some(t), true) = (tags, c.selected_message_id() == Some(id)) {
                *c.ivars().tags.borrow_mut() = t;
                c.ivars().tags_for.set(id);
                then(c);
            }
        });
    }

    /// The Message menu is opening: if the tags of the message on screen are not known yet, read them, then redraw the menu.
    pub(super) fn load_tags_for_menu(&self) {
        if self.selected_message_id().is_some_and(|id| self.ivars().tags_for.get() != id) { self.ensure_tags(|c| c.refresh_message_menu()); }
    }

    /// Redraw the Message menu's flag items (the tags arrived while it is open).
    fn refresh_message_menu(&self) {
        if let Some(main) = NSApplication::sharedApplication(self.mtm()).mainMenu() {
            if let Some(msg) = main.itemArray().iter().filter_map(|i| i.submenu()).find(|m| m.title().to_string() == "Message") { self.update_mark_items(&msg); }
        }
    }

    /// For tests: what the Tags menu would show as checked.
    pub fn tags_shown(&self) -> Vec<String> { self.ivars().tags.borrow().clone() }

    /// Just before the Message menu opens: titles and check marks follow the selection.
    pub(super) fn update_mark_items(&self, menu: &NSMenu) {
        let rows = self.selected_rows();
        let (flagged, junk) = (!rows.is_empty() && rows.iter().all(|r| r.flags & FLAGGED != 0), !rows.is_empty() && rows.iter().all(|r| r.flags & JUNK != 0));
        let tags = self.ivars().tags.borrow().clone();
        for it in menu.itemArray().iter() {
            match it.action() {
                Some(a) if a == sel!(toggleFlag:) => { it.setTitle(&NSString::from_str(if flagged { "Unflag" } else { "Flag" })); it.setEnabled(!rows.is_empty()); }
                Some(a) if a == sel!(toggleJunk:) => { it.setTitle(&NSString::from_str(if junk { "Not Junk" } else { "Mark as Junk" })); it.setEnabled(!rows.is_empty()); }
                _ => {}
            }
            if let Some(sub) = it.submenu() {
                if sub.title().to_string() == "Tags" {
                    it.setEnabled(!rows.is_empty());
                    for t in sub.itemArray().iter() {
                        let key = TAGS.get(t.tag() as usize).map(|x| x.0).unwrap_or("");
                        t.setState(if tags.iter().any(|x| x == key) { 1 } else { 0 });
                        t.setEnabled(!rows.is_empty());
                    }
                }
            }
        }
    }

    /// The Message menu's items as they would show now: (title, enabled, checked) of Flag, Junk, and the tags. For tests.
    pub fn mark_menu_state(&self) -> Option<(String, String, Vec<bool>)> {
        let main = NSApplication::sharedApplication(self.mtm()).mainMenu()?;
        let msg = main.itemArray().iter().filter_map(|i| i.submenu()).find(|m| m.title().to_string() == "Message")?;
        self.update_message_menu(&msg);
        let title = |s: objc2::runtime::Sel| msg.itemArray().iter().find(|i| i.action() == Some(s)).map(|i| i.title().to_string());
        let tags = msg.itemArray().iter().filter_map(|i| i.submenu()).find(|m| m.title().to_string() == "Tags")?;
        Some((title(sel!(toggleFlag:))?, title(sel!(toggleJunk:))?, tags.itemArray().iter().map(|t| t.state() == 1).collect()))
    }

    // ------------------------------------------------------------ move and delete

    /// The server folder on screen, when the view is one: the copy of a message in it is the one that moves.
    fn view_folder(&self) -> Option<(String, String)> {
        match self.ivars().model.borrow().scope() { Scope::Remote { account, folder, .. } => Some((account.clone(), folder.clone())), _ => None }
    }

    /// Message > Delete: into the Trash; messages already in the Trash (or an account without one) are deleted for good after a question.
    pub fn delete_selected(&self, clicked: bool) { self.start_op(self.target_rows(clicked), Op::Delete); }
    /// Message > Archive.
    pub fn archive_selected(&self, clicked: bool) { self.start_op(self.target_rows(clicked), Op::Move(Dest::Role(Role::Archive))); }
    /// Message > Move to > a folder.
    pub fn move_selected_to(&self, account: &str, folder: &str, clicked: bool) {
        self.start_op(self.target_rows(clicked), Op::Move(Dest::Folder { account: account.into(), folder: folder.into() }));
    }

    fn start_op(&self, rows: Vec<Row>, op: Op) {
        if rows.is_empty() { return; }
        let ids = rows.iter().map(|r| r.id).collect();
        let again = (rows, op.clone());
        sync_bridge::plan_messages(self.store_dir().to_string(), ids, self.view_folder(), op, move |c, plan| c.plan_ready(plan, again.0, again.1));
    }

    fn plan_ready(&self, plan: Result<Plan, String>, rows: Vec<Row>, op: Op) {
        let plan = match plan { Ok(p) => p, Err(e) => return self.set_status(&format!("⚠︎ {e}")) };
        *self.ivars().last_plan.borrow_mut() = Some(plan.clone());
        if let Some((account, role)) = plan.missing.first().cloned() { return self.ask_missing_role(account, role, rows, op); }
        if plan.is_empty() { return self.set_status(&plan.skipped.first().cloned().unwrap_or_else(|| "Nothing to move".into())); }
        if plan.purge_count() > 0 && !self.confirm_purge(plan.purge_count()) { return self.set_status("Nothing was deleted"); }
        self.ivars().plan_started.set(true);
        self.set_status(if plan.purge_count() > 0 { "Deleting…" } else { "Moving…" });
        let skipped = plan.skipped.clone();
        sync_bridge::run_plan(self.store_dir().to_string(), plan, move |c, r| {
            match r {
                Ok(said) => c.set_status(&if skipped.is_empty() { said } else { format!("{said} ({})", skipped.join("; ")) }),
                Err(e) => c.set_status(&format!("⚠︎ {e}")),
            }
            c.refresh_all();
        });
    }

    /// The question before anything is removed for good: the count, and that it cannot be undone. Cancel is the default button.
    /// A self-test never says yes unless it was told to.
    fn confirm_purge(&self, n: usize) -> bool {
        if self.ivars().selftest { return self.ivars().purge_answer_test.get().unwrap_or(false); }
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(&format!("Delete {n} message{} permanently?", if n == 1 { "" } else { "s" })));
        alert.setInformativeText(&NSString::from_str("They are already in the Trash, or the account has no Trash folder. They will be removed from the mail server and from this Mac. This cannot be undone."));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        alert.addButtonWithTitle(&NSString::from_str("Delete Permanently"));
        alert.runModal() == 1001
    }

    /// For self-tests: the plan the last move or delete made, and the answer to the permanent-delete question.
    pub fn last_plan(&self) -> Option<Plan> { self.ivars().last_plan.borrow().clone() }
    pub fn ivars_clear_plan(&self) { *self.ivars().last_plan.borrow_mut() = None; self.ivars().plan_started.set(false); }
    /// True once a plan was handed on to be carried out (after any question was answered yes).
    pub fn plan_started(&self) -> bool { self.ivars().plan_started.get() }
    pub fn purge_answer_for_test(&self, a: Option<bool>) { self.ivars().purge_answer_test.set(a); }

    /// The folders a message can move to, as the sidebar shows them: (account id, raw folder name, title, depth), and an account's name
    /// as a header (account id, "", name, 0) when there is more than one account.
    pub fn move_targets(&self) -> Vec<(String, String, String, usize)> {
        fn walk(nodes: &[Node], account: &str, depth: usize, out: &mut Vec<(String, String, String, usize)>) {
            for n in nodes {
                match &n.scope {
                    Some(Scope::Remote { account: a, folder, .. }) if !n.raw.is_empty() => { out.push((a.clone(), folder.clone(), n.title.clone(), depth)); walk(&n.children, a, depth + 1, out); }
                    Some(Scope::Account(a)) => { out.push((a.clone(), String::new(), n.title.clone(), 0)); walk(&n.children, a, 1, out); }
                    _ => walk(&n.children, account, depth, out),
                }
            }
        }
        let mut out = Vec::new();
        for g in self.ivars().groups.borrow().iter() { walk(&g.nodes, "", 0, &mut out); }
        if out.iter().filter(|t| t.1.is_empty()).count() < 2 { out.retain(|t| !t.1.is_empty()); } // one account: no header
        out
    }

    /// The Move to submenu, built when it opens.
    pub(super) fn fill_move_menu(&self, menu: &NSMenu) {
        menu.removeAllItems();
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let targets = self.move_targets();
        if targets.is_empty() {
            let it = NSMenuItem::new(mtm);
            it.setTitle(&NSString::from_str("No folders yet"));
            it.setEnabled(false);
            menu.addItem(&it);
        }
        menu.setAutoenablesItems(false);
        for (account, folder, title, depth) in targets {
            let it = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &NSString::from_str(&format!("{}{}", "   ".repeat(depth), title)), if folder.is_empty() { None } else { Some(sel!(moveTo:)) }, &NSString::from_str("")) };
            if folder.is_empty() { it.setEnabled(false); } else {
                unsafe { it.setTarget(Some(target)); }
                let key = NSString::from_str(&format!("{account}\u{1f}{folder}"));
                unsafe { it.setRepresentedObject(Some(&key)); }
            }
            menu.addItem(&it);
        }
    }

    /// A folder was chosen in the Move to menu (the account and raw name are in the item).
    pub(super) fn move_to_chosen(&self, item: &NSMenuItem, clicked: bool) {
        let Some(key) = item.representedObject().and_then(|o| o.downcast_ref::<NSString>().map(|s| s.to_string())) else { return };
        if let Some((a, f)) = key.split_once('\u{1f}') { self.move_selected_to(a, f, clicked); }
    }

    // ------------------------------------------------------------ an account with no Junk or Archive folder

    /// The account has no folder for this role: ask what to do. Nothing is created on the server without the user's yes.
    fn ask_missing_role(&self, account: String, role: Role, rows: Vec<Row>, op: Op) {
        let what = mail_core::props::role_title(role);
        let answer = if self.ivars().selftest { self.ivars().role_answer_test.borrow().clone().unwrap_or(RoleAnswer::Cancel) } else { self.role_dialog(&account, role) };
        let dir = self.store_dir().to_string();
        let retry = move |c: &Controller, r: Result<(), String>| match r { Ok(()) => c.start_op(rows, op), Err(e) => c.set_status(&format!("⚠︎ {e}")) };
        match answer {
            RoleAnswer::Cancel => self.set_status(&format!("Not moved: the account has no {what} folder")),
            RoleAnswer::Existing(folder) => sync_bridge::use_folder_as_role(dir, account, folder, role, retry),
            RoleAnswer::JustFlag => sync_bridge::skip_role(dir, account, role, retry),
            RoleAnswer::Create => {
                self.set_status(&format!("Creating the {what} folder…"));
                sync_bridge::create_role_folder(dir, account, role, move |c, r| retry(c, r.map(|said| c.set_status(&said))));
            }
        }
    }

    /// For self-tests: the answer the question gets (Cancel when none is set).
    pub fn role_answer_for_test(&self, a: Option<RoleAnswer>) { *self.ivars().role_answer_test.borrow_mut() = a; }

    fn role_dialog(&self, account: &str, role: Role) -> RoleAnswer {
        let what = mail_core::props::role_title(role);
        let leaf = if role == Role::Junk { "Junk" } else { "Archive" };
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&format!("This account has no {what} folder")));
        alert.setInformativeText(&NSString::from_str(&format!("{}\n\nUse a folder you already have, or create “{leaf}” on the server{}.", account.rsplit('@').next().unwrap_or(account),
            if role == Role::Junk { ", or only mark the message and not move it" } else { "" })));
        alert.addButtonWithTitle(&NSString::from_str("Use an Existing Folder…"));
        alert.addButtonWithTitle(&NSString::from_str(&format!("Create “{leaf}”")));
        if role == Role::Junk { alert.addButtonWithTitle(&NSString::from_str("Just Mark It")); }
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        match alert.runModal() {
            1000 => {
                let folders: Vec<(String, String)> = self.move_targets().into_iter().filter(|t| t.0 == account && !t.1.is_empty())
                    .map(|t| (t.1.clone(), format!("{}{}", "   ".repeat(t.3.saturating_sub(1)), t.2))).collect();
                if folders.is_empty() { return RoleAnswer::Cancel; }
                let pick = NSAlert::new(mtm);
                pick.setMessageText(&NSString::from_str(&format!("Which folder is the {what} folder?")));
                pick.setInformativeText(&NSString::from_str("This is only a choice in mMail. Nothing is changed on the server."));
                pick.addButtonWithTitle(&NSString::from_str("Use It"));
                pick.addButtonWithTitle(&NSString::from_str("Cancel"));
                let pop = NSPopUpButton::initWithFrame_pullsDown(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(300.0, 26.0)), false);
                for (_, title) in &folders { pop.addItemWithTitle(&NSString::from_str(title)); }
                pick.setAccessoryView(Some(&pop));
                pick.layout();
                if pick.runModal() != 1000 { return RoleAnswer::Cancel; }
                folders.get(pop.indexOfSelectedItem().max(0) as usize).map(|f| RoleAnswer::Existing(f.0.clone())).unwrap_or(RoleAnswer::Cancel)
            }
            1001 => RoleAnswer::Create,
            1002 if role == Role::Junk => RoleAnswer::JustFlag,
            _ => RoleAnswer::Cancel,
        }
    }
}
