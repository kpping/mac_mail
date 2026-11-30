//! Per-account UI: sync status marks, and the right-click menu (rename, edit connection, change password, sign in again, test).
//! Child module of `ui`, so it can use the controller's private state. The decisions (what the menu offers, what a connection edit
//! accepts, what a name may be) live in `model`/`mail_core` and are unit-tested; this file only builds AppKit views around them.
use super::*;
use crate::model::{account_menu, folder_menu, MenuSpec};
use crate::sync_bridge;
use mail_core::{ConnectionEdit, SmtpSettings};
use mail_sync::{engine::Event, secrets::{oauth_client_secret_key, FileSecrets, Secret, SecretStore}};
use std::time::Instant;

impl Controller {
    // ------------------------------------------------------------ sync status

    pub fn sync_event(&self, ev: &Event) {
        let changed = self.ivars().sync.borrow_mut().apply(ev, Instant::now());
        if changed.is_some() { self.refresh_sync_ui(); }
    }

    pub fn sync_not_loaded(&self, skipped: &[(String, String)]) {
        { let mut b = self.ivars().sync.borrow_mut(); for (id, why) in skipped { b.not_loaded(id, why); } }
        self.refresh_sync_ui();
    }

    /// Engine restart: forget what the old run said.
    pub fn sync_reset(&self) {
        *self.ivars().sync.borrow_mut() = crate::syncboard::Board::default();
        self.refresh_sync_ui();
    }

    /// Window subtitle = the summary; the account rows get their mark. Only account rows are redrawn.
    fn refresh_sync_ui(&self) {
        let summary = self.ivars().sync.borrow().summary();
        if !summary.is_empty() { self.set_status(&summary); }
        let Some(t) = self.ivars().sidebar.get() else { return };
        let idx = NSMutableIndexSet::new();
        for (i, r) in self.ivars().side.borrow().iter().enumerate() { if account_id(r).is_some() { idx.addIndex(i); } }
        let was = self.ivars().restoring.replace(true);
        t.reloadDataForRowIndexes_columnIndexes(&idx, &NSIndexSet::indexSetWithIndex(0));
        self.ivars().restoring.set(was);
    }

    /// The mark after an account's name ("" when all is well).
    pub fn sync_mark(&self, r: &SideRow) -> &'static str {
        account_id(r).map(|id| self.ivars().sync.borrow().glyph(&id)).unwrap_or("")
    }

    // ------------------------------------------------------------ the menu

    /// Fill `menu` for the clicked sidebar row: an account row gets the account menu, anything else an empty menu (so none shows).
    pub fn fill_side_menu(&self, row: isize, menu: &NSMenu) {
        menu.removeAllItems();
        menu.setAutoenablesItems(false);
        *self.ivars().menu_account.borrow_mut() = None;
        *self.ivars().menu_scope.borrow_mut() = None;
        let r = usize::try_from(row).ok().and_then(|i| self.ivars().side.borrow().get(i).cloned());
        let Some(id) = r.as_ref().and_then(account_id) else {
            // a folder or a view: local actions only
            let Some(r) = r.filter(|r| !r.header && r.scope.is_some()) else { return };
            let scope = r.scope.clone().unwrap();
            let account = match &scope { Scope::Remote { account, .. } => Some(account.clone()), _ => None };
            let off = account.as_deref().map(sync_bridge::is_offline).unwrap_or(false);
            *self.ivars().menu_account.borrow_mut() = account.clone();
            *self.ivars().menu_scope.borrow_mut() = Some((scope, r.title.clone()));
            for m in folder_menu(&r.title, account.as_ref().map(|_| r.role), off) { menu.addItem(&self.menu_item(&m)); }
            return;
        };
        let auth = self.ivars().model.borrow().account(&id).map(|a| a.auth).unwrap_or_default();
        let status = self.ivars().sync.borrow().detail(&id, Instant::now());
        let title = r.as_ref().map(|r| r.title.clone()).unwrap_or_default();
        *self.ivars().menu_scope.borrow_mut() = Some((Scope::Account(id.clone()), title));
        let off = sync_bridge::is_offline(&id);
        let (pos, n) = {
            let side = self.ivars().side.borrow();
            let ids: Vec<String> = side.iter().filter_map(account_id).collect();
            (ids.iter().position(|x| *x == id).unwrap_or(0), ids.len())
        };
        *self.ivars().menu_account.borrow_mut() = Some(id);
        for m in account_menu(&auth, &status, off, pos > 0, pos + 1 < n) { menu.addItem(&self.menu_item(&m)); }
    }

    fn menu_item(&self, m: &MenuSpec) -> Retained<NSMenuItem> {
        let mtm = self.mtm();
        if m.title.is_empty() && m.action.is_empty() { return NSMenuItem::separatorItem(mtm); }
        let sel = match m.action {
            "renameAccount:" => Some(sel!(renameAccount:)),
            "resetAccountName:" => Some(sel!(resetAccountName:)),
            "manageFolders:" => Some(sel!(manageFolders:)),
            "syncNow:" => Some(sel!(syncNow:)),
            "toggleOffline:" => Some(sel!(toggleOffline:)),
            "searchHere:" => Some(sel!(searchHere:)),
            "moveAccountUp:" => Some(sel!(moveAccountUp:)),
            "moveAccountDown:" => Some(sel!(moveAccountDown:)),
            "showProperties:" => Some(sel!(showProperties:)),
            "markAllRead:" => Some(sel!(markAllRead:)),
            "newFolder:" => Some(sel!(newFolder:)),
            "renameFolder:" => Some(sel!(renameFolder:)),
            "deleteFolder:" => Some(sel!(deleteFolder:)),
            "emptyFolder:" => Some(sel!(emptyFolder:)),
            "markSpecialUse:" => Some(sel!(markSpecialUse:)),
            "editConnection:" => Some(sel!(editConnection:)),
            "changePassword:" => Some(sel!(changePassword:)),
            "signInAgain:" => Some(sel!(signInAgain:)),
            "testConnection:" => Some(sel!(testConnection:)),
            _ => None,
        };
        let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &NSString::from_str(&m.title), sel, &NSString::from_str("")) };
        if sel.is_some() { let target: &AnyObject = self.as_ref(); unsafe { item.setTarget(Some(target)); } }
        item.setEnabled(m.enabled);
        item
    }

    fn menu_account_id(&self) -> Option<String> { self.ivars().menu_account.borrow().clone() }

    // ------------------------------------------------------------ actions

    /// "Sync Now" on an account: a full pass at once. On one of its folders: only that folder is read.
    pub fn do_sync_now(&self) {
        let Some(id) = self.menu_account_id() else { return };
        let folder = match self.ivars().menu_scope.borrow().as_ref().map(|s| s.0.clone()) { Some(Scope::Remote { folder, .. }) => Some(folder), _ => None };
        match folder {
            Some(f) => sync_bridge::sync_folder(&id, &f),
            None => sync_bridge::sync_now(&id),
        }
        self.set_status("Syncing…");
    }

    pub fn do_toggle_offline(&self) {
        let Some(id) = self.menu_account_id() else { return };
        let off = !sync_bridge::is_offline(&id);
        sync_bridge::set_offline(&id, off);
        sync_bridge::remember_offline(&id, off);
        self.set_status(if off { "Going offline: the connection closes when the current work ends" } else { "Going online…" });
    }

    /// Move the account one place up or down in the sidebar (a small local write, on a thread of its own).
    pub fn do_move_account(&self, up: bool) {
        let Some(id) = self.menu_account_id() else { return };
        sync_bridge::move_account(self.store_dir().to_string(), id, up);
    }

    /// "Properties…": read the facts in the background, then show them.
    pub fn do_properties(&self) { self.fetch_props(false); }
    /// "Mark as Special Use…": the same facts say what the folder is now; then ask what it should be.
    pub fn do_mark_special(&self) { self.fetch_props(true); }

    fn fetch_props(&self, mark: bool) {
        let Some((scope, _)) = self.ivars().menu_scope.borrow().clone() else { return };
        let iv = self.ivars();
        let gen = iv.manage_gen.next();
        iv.loader.submit(self, crate::loader::Lane::View, &iv.manage_gen, gen, move |st| match &scope {
            Scope::Account(id) => st.account_props(id).ok().flatten().map(Props::Account),
            Scope::Remote { account, folder, .. } => st.folder_props(account, folder).ok().map(Props::Folder),
            _ => None,
        }, move |c, p| { if let Some(Some(p)) = p { c.props_arrived(p, mark); } });
    }

    fn props_arrived(&self, p: Props, mark: bool) {
        let lines = match &p { Props::Account(a) => a.lines(), Props::Folder(f) => f.lines() };
        let text = lines.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n");
        *self.ivars().last_properties.borrow_mut() = text.clone();
        if self.ivars().selftest { return; }
        match (&p, mark) {
            (Props::Folder(f), true) => if let Some(choice) = self.ask_role(f) { self.save_role(&f.account, &f.raw, choice); },
            (_, _) => {
                let alert = NSAlert::new(self.mtm());
                alert.setMessageText(&NSString::from_str(&match &p { Props::Account(a) => a.username.clone(), Props::Folder(f) => mail_core::props::readable_name(f.raw.rsplit(f.delimiter.as_str()).next().unwrap_or(&f.raw)) }));
                alert.setInformativeText(&NSString::from_str(&text));
                alert.addButtonWithTitle(&NSString::from_str("OK"));
                alert.runModal();
            }
        }
    }

    /// Ask what role a folder should play. `Some(None)` = automatic again, `Some(Some(role))` = that role, None = cancelled.
    fn ask_role(&self, f: &mail_core::props::FolderProps) -> Option<Option<Role>> {
        use mail_core::props::RoleSource;
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&format!("Mark “{}” as", mail_core::props::readable_name(&f.raw))));
        alert.setInformativeText(&NSString::from_str("This is only a choice in mMail. Nothing is changed on the server. A special folder is also part of the matching combined entry (All Sent, All Trash, ...)."));
        alert.addButtonWithTitle(&NSString::from_str("Save"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        let pop = NSPopUpButton::initWithFrame_pullsDown(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(300.0, 26.0)), false);
        pop.addItemWithTitle(&NSString::from_str("Automatic (what the server and its name say)"));
        for r in Role::CHOICES { pop.addItemWithTitle(&NSString::from_str(&mail_core::props::role_title(r))); }
        pop.selectItemAtIndex(if f.source == RoleSource::Chosen { 1 + Role::CHOICES.iter().position(|r| *r == f.role).unwrap_or(0) as isize } else { 0 });
        alert.setAccessoryView(Some(&pop));
        alert.layout();
        if alert.runModal() != 1000 { return None; }
        let i = pop.indexOfSelectedItem();
        Some(if i <= 0 { None } else { Role::CHOICES.get(i as usize - 1).copied() })
    }

    /// Save a folder's role (a small local write, on a thread of its own), then refresh the sidebar.
    pub fn save_role(&self, account: &str, name: &str, role: Option<Role>) {
        sync_bridge::save_role(self.store_dir().to_string(), account.to_string(), name.to_string(), role);
    }

    /// "Search in …": pick that folder or account, make the search field search only there, and put the cursor in it.
    pub fn do_search_here(&self) {
        let Some((scope, title)) = self.ivars().menu_scope.borrow().clone() else { return };
        self.search_in(scope, &title);
    }

    pub fn search_in(&self, scope: Scope, title: &str) {
        let iv = self.ivars();
        iv.model.borrow_mut().set_search_in(Some(scope.clone()));
        self.set_view(Some(scope.clone()), Some(String::new()), None, false);
        // select its row without it counting as the user picking a folder (that would end the scoped search)
        if let Some(t) = iv.sidebar.get() {
            if let Some(i) = iv.side.borrow().iter().position(|r| r.scope.as_ref() == Some(&scope) && !r.header) {
                let was = iv.restoring.replace(true);
                t.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(i), false);
                iv.restoring.set(was);
            }
        }
        if let Some(sf) = iv.search.get() {
            sf.setStringValue(&NSString::from_str(""));
            sf.setPlaceholderString(Some(&NSString::from_str(&format!("Search in {title}"))));
            if let Some(w) = iv.window.get() { w.makeFirstResponder(Some(sf)); }
        }
    }

    /// The user picked a folder: a scoped search ends and the search field is for everything again.
    pub fn end_scoped_search(&self) {
        let iv = self.ivars();
        if iv.model.borrow().search_in().is_none() { return; }
        iv.model.borrow_mut().set_search_in(None);
        if let Some(sf) = iv.search.get() { sf.setPlaceholderString(Some(&NSString::from_str("Search mail"))); }
    }

    pub fn do_rename(&self, reset: bool) {
        let Some(id) = self.menu_account_id() else { return };
        let name = if reset { Some(String::new()) } else {
            let current = self.ivars().side.borrow().iter().find(|r| account_id(r).as_deref() == Some(&id)).map(|r| r.title.clone()).unwrap_or_default();
            self.ask_fields("Rename account", "This name appears in the sidebar. Leave it empty to use the automatic name.", "Rename", &[("Name", &current, false)]).map(|v| v[0].clone())
        };
        let Some(name) = name else { return };
        match self.ivars().model.borrow().rename_account(&id, &name) {
            Ok(_) => self.refresh_all(),
            Err(e) => self.show_result("Rename", Err(e)),
        }
    }

    /// Read the account's folder page in the background; `then` gets it on the window thread. Nothing is read here.
    pub fn fetch_manage(&self, id: &str, then: impl FnOnce(&Controller, Result<mail_core::manage::Manage, String>) + Send + 'static) {
        let iv = self.ivars();
        let id2 = id.to_string();
        let gen = iv.manage_gen.next();
        iv.loader.submit(self, crate::loader::Lane::View, &iv.manage_gen, gen, move |st| st.manage_folders(&id2).map_err(|e| e.to_string()), move |c, m| {
            let r = match m {
                None => return,
                Some(Err(e)) => Err(e),
                Some(Ok(m)) if m.rows.is_empty() => Err("This account has no folder list yet. It appears after the first sync.".to_string()),
                Some(Ok(m)) => Ok(m),
            };
            then(c, r);
        });
    }

    /// The Manage Folders window for the page just read (built, not shown).
    pub fn manage_window(&self, id: &str, m: mail_core::manage::Manage) -> Retained<crate::manage_ui::ManageController> {
        let title = self.ivars().side.borrow().iter().find(|r| account_id(r).as_deref() == Some(id)).map(|r| r.title.clone()).unwrap_or_else(|| id.to_string());
        crate::manage_ui::ManageController::new(self.mtm(), m, &self.ivars().store_dir, &title)
    }

    pub fn do_manage_folders(&self) {
        let Some(id) = self.menu_account_id() else { return };
        if self.ivars().selftest { return; } // the self-test drives the window object itself (no modal loop)
        let id2 = id.clone();
        self.fetch_manage(&id, move |c, r| match r {
            Ok(m) => if c.manage_window(&id2, m).run() { c.set_status("Folder choices saved. A folder switched on or off is read or skipped from the next sync pass."); },
            Err(e) => c.show_result("Manage Folders", Err(e)),
        });
    }

    pub fn do_edit_connection(&self) {
        let Some(id) = self.menu_account_id() else { return };
        let Some(a) = self.ivars().model.borrow().account(&id) else { return };
        let oauth = a.auth == "oauth2";
        let (sh, sp, ss) = a.smtp.as_ref().map(|m| (m.host.clone(), m.port.to_string(), m.security.clone())).unwrap_or((String::new(), "465".into(), "implicit".into()));
        let mut vals = vec![a.host.clone(), a.port.to_string(), a.username.clone(), sh, sp, ss, a.oauth_client_id.clone()];
        loop {
            let labels = ["Incoming server (IMAP)", "Incoming port", "User name", "Outgoing server (empty = none)", "Outgoing port", "Outgoing security: implicit or starttls", "Client ID (OAuth)"];
            let n = if oauth { 7 } else { 6 };
            let fields: Vec<(&str, &str, bool)> = (0..n).map(|i| (labels[i], vals[i].as_str(), false)).collect();
            let Some(new) = self.ask_fields("Edit connection", "Changing a server removes the certificate pin you accepted for it. Mail already downloaded stays. Sync restarts after you save.", "Save", &fields) else { return };
            for (i, v) in new.into_iter().enumerate() { vals[i] = v; }
            match build_edit(&vals) {
                Err(e) => self.show_result("Edit connection", Err(e)),
                Ok(edit) => match self.ivars().model.borrow().edit_connection(&id, edit) {
                    Ok(()) => { self.refresh_all(); sync_bridge::reload(); return; }
                    Err(e) => self.show_result("Edit connection", Err(e)),
                },
            }
        }
    }

    pub fn do_change_password(&self) {
        let Some(id) = self.menu_account_id() else { return };
        let Some(v) = self.ask_fields("Change password", "The new password is stored in mMail's encrypted credential file. Sync restarts after you save.", "Save", &[("New password", "", true), ("Repeat", "", true)]) else { return };
        if v[0].is_empty() || v[0] != v[1] { return self.show_result("Change password", Err("The two entries are empty or differ. Nothing was changed.".into())); }
        let store = FileSecrets::standard();
        let r = store.set(&id, &Secret::new(v[0].clone())).map_err(|e| e.to_string())
            .and_then(|_| match store.get(&id) { Ok(Some(b)) if b.expose() == v[0] => Ok(()), _ => Err("the password could not be read back after saving".to_string()) });
        match r {
            Ok(()) => { self.set_status("Password saved"); sync_bridge::reload(); }
            Err(e) => self.show_result("Change password", Err(e)),
        }
    }

    pub fn do_sign_in_again(&self) {
        let Some(id) = self.menu_account_id() else { return };
        let Some(a) = self.ivars().model.borrow().account(&id) else { return };
        let Some(p) = mail_sync::oauth::provider(&a.oauth_provider) else { return self.show_result("Sign in", Err(format!("unknown sign-in provider '{}'", a.oauth_provider))) };
        let secret = FileSecrets::standard().get(&oauth_client_secret_key(&id)).ok().flatten();
        self.set_status("Opening the sign-in page in your browser…");
        sync_bridge::begin_sign_in(id, p, a.oauth_client_id, secret, a.username);
    }

    /// Yahoo-style sign-in: the browser ends on a page that cannot load; the user pastes its address here.
    pub fn ask_pasted_address(&self, id: String, si: mail_sync::oauth::SignIn) {
        let info = "Sign in in the browser. It then tries to open an address that fails to load: that is expected. Copy the FULL address from the address bar and paste it here. It carries a one-time code, so it is hidden.";
        match self.ask_fields("Finish sign-in", info, "Continue", &[("Address", "", true)]) {
            Some(v) if !v[0].trim().is_empty() => { self.set_status("Signing in…"); sync_bridge::finish_sign_in(id, si, Some(v[0].trim().to_string())); }
            _ => self.set_status("Sign-in cancelled"),
        }
    }

    pub fn do_test_connection(&self) {
        let Some(id) = self.menu_account_id() else { return };
        self.set_status("Testing the connection…");
        sync_bridge::test_connection(self.ivars().store_dir.clone(), id);
    }

    // ------------------------------------------------------------ dialogs

    /// An alert with labelled text fields. Returns the values, or None on Cancel. Secure fields hide what is typed.
    pub fn ask_fields(&self, title: &str, info: &str, ok: &str, fields: &[(&str, &str, bool)]) -> Option<Vec<String>> {
        if self.ivars().selftest { return None; }
        let mtm = self.mtm();
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(info));
        alert.addButtonWithTitle(&NSString::from_str(ok));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        let (rowh, w) = (30.0, 440.0);
        let h = rowh * fields.len() as f64;
        let view = NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(w, h)));
        let mut tfs: Vec<Retained<NSTextField>> = Vec::new();
        for (i, (label, initial, secure)) in fields.iter().enumerate() {
            let y = h - rowh * (i as f64 + 1.0) + 3.0;
            let l = NSTextField::labelWithString(&NSString::from_str(label), mtm);
            l.setFrame(NSRect::new(NSPoint::new(0.0, y), NSSize::new(190.0, 20.0)));
            l.setAlignment(NSTextAlignment::Right);
            view.addSubview(&l);
            let frame = NSRect::new(NSPoint::new(198.0, y - 2.0), NSSize::new(w - 198.0, 24.0));
            let f: Retained<NSTextField> = if *secure { NSSecureTextField::initWithFrame(mtm.alloc(), frame).into_super() } else { NSTextField::initWithFrame(mtm.alloc(), frame) };
            f.setStringValue(&NSString::from_str(initial));
            view.addSubview(&f);
            tfs.push(f);
        }
        alert.setAccessoryView(Some(&view));
        alert.layout();
        if let Some(first) = tfs.first() { alert.window().setInitialFirstResponder(Some(first)); }
        if alert.runModal() != 1000 { return None; }
        Some(tfs.iter().map(|f| f.stringValue().to_string()).collect())
    }

    /// A finished action's outcome as a dialog (never during the self-test).
    pub fn show_result(&self, title: &str, r: Result<String, String>) {
        let (msg, ok) = match &r { Ok(m) => (m.clone(), true), Err(e) => (e.clone(), false) };
        self.set_status(&if ok { format!("{title}: done") } else { format!("⚠︎ {title}: {msg}") });
        if self.ivars().selftest { return; }
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(&if ok { title.to_string() } else { format!("{title} failed") }));
        alert.setInformativeText(&NSString::from_str(&msg));
        if !ok { alert.setAlertStyle(NSAlertStyle::Warning); }
        alert.runModal();
    }
}

enum Props { Account(mail_core::props::AccountProps), Folder(mail_core::props::FolderProps) }

/// The account id of a sidebar row that is an account (not a folder or a group).
fn account_id(r: &SideRow) -> Option<String> {
    match (&r.scope, r.role) { (Some(Scope::Account(id)), Role::Account) => Some(id.clone()), _ => None }
}

/// The fields of the Edit Connection dialog -> a connection edit (ports as numbers; the rest is checked by `ConnectionEdit::checked`).
fn build_edit(v: &[String]) -> Result<ConnectionEdit, String> {
    let port = |s: &str, what: &str| s.trim().parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(|| format!("{what}: enter a number from 1 to 65535"));
    let smtp = if v[3].trim().is_empty() { None } else {
        Some(SmtpSettings { host: v[3].clone(), port: port(&v[4], "Outgoing port")?, security: v[5].trim().to_ascii_lowercase(), username: None })
    };
    ConnectionEdit { host: v[0].clone(), port: port(&v[1], "Incoming port")?, username: v[2].clone(), smtp, oauth_client_id: v.get(6).cloned().unwrap_or_default() }.checked()
}

#[cfg(test)]
mod tests {
    use super::build_edit;

    #[test]
    fn dialog_fields_become_a_checked_edit_and_bad_ports_say_which_field() {
        let v = |a: [&str; 7]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let e = build_edit(&v([" IMAP.X.example ", "993", "me@x.example", "smtp.x.example", "587", " StartTLS ", ""])).unwrap();
        assert_eq!((e.host.as_str(), e.port, e.smtp.as_ref().map(|m| (m.port, m.security.as_str()))), ("imap.x.example", 993, Some((587, "starttls"))));
        assert!(build_edit(&v(["imap.x.example", "993", "me", "", "", "", ""])).unwrap().smtp.is_none(), "an empty outgoing server means none");
        assert!(build_edit(&v(["imap.x.example", "99x", "me", "", "", "", ""])).unwrap_err().starts_with("Incoming port"));
        assert!(build_edit(&v(["imap.x.example", "993", "me", "s.example", "70000", "implicit", ""])).unwrap_err().starts_with("Outgoing port"));
        assert!(build_edit(&v(["imap.x.example", "993", "me", "s.example", "465", "ssl", ""])).unwrap_err().starts_with("Outgoing security"));
    }
}
