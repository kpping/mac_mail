//! The folder actions that change the server (mark all read, new folder, rename, delete, empty). Child module of `ui`.
//! Each one starts from an explicit menu choice; a destructive one asks first and names the number of messages the SERVER holds
//! (read just before, read-only). The work itself runs on a thread of its own (`sync_bridge::folder_action`); nothing here waits.
use super::*;
use crate::sync_bridge;
use mail_sync::actions::{child_name, leaf_of, parent_of, Action};

/// What the right-clicked row stands for: the account, and the raw folder name when it is a folder.
struct Target { account: String, folder: Option<String> }

impl Controller {
    fn target(&self) -> Option<Target> {
        match self.ivars().menu_scope.borrow().clone()?.0 {
            Scope::Account(id) => Some(Target { account: id, folder: None }),
            Scope::Remote { account, folder, .. } => Some(Target { account, folder: Some(folder) }),
            _ => None,
        }
    }

    /// A yes/no question for something permanent. Cancel is the default button. Never answers yes during a self-test.
    fn confirm_permanent(&self, title: &str, text: &str, button: &str) -> bool {
        if self.ivars().selftest { return false; }
        let alert = NSAlert::new(self.mtm());
        alert.setAlertStyle(NSAlertStyle::Critical);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(text));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        alert.addButtonWithTitle(&NSString::from_str(button));
        alert.runModal() == 1001
    }

    fn start(&self, account: &str, action: Action, status: &str) {
        self.set_status(status);
        // a self-test only records what would be done: it never connects anywhere
        if self.ivars().selftest { *self.ivars().last_properties.borrow_mut() = format!("{account}: {action:?}"); return; }
        sync_bridge::folder_action(self.store_dir().to_string(), account.to_string(), action);
    }

    /// An action finished (on the window thread): say how it went and show the new state.
    pub fn folder_action_done(&self, action: &Action, result: Result<String, String>) {
        match &result {
            Ok(said) => self.set_status(said),
            Err(e) => { self.set_status(&format!("⚠︎ {e}")); self.show_result("Folder action", Err(e.clone())); }
        }
        // the folder on screen is gone or renamed: show something that exists
        if result.is_ok() {
            let gone = match action { Action::Delete { folder, .. } | Action::Rename { from: folder, .. } => Some(folder.clone()), _ => None };
            if let Some(g) = gone {
                let here = matches!(self.ivars().model.borrow().scope(), Scope::Remote { folder, .. } if *folder == g || folder.starts_with(&g));
                if here { self.set_view(Some(Scope::AllInboxes), None, None, false); }
            }
        }
        self.refresh_all();
    }

    pub fn do_mark_all_read(&self) {
        let Some(Target { account, folder: Some(folder) }) = self.target() else { return };
        self.start(&account, Action::MarkAllRead { folder }, "Marking all as read…");
    }

    /// New folder at the top level (account menu) or inside the clicked folder.
    pub fn do_new_folder(&self) {
        let Some(Target { account, folder: parent }) = self.target() else { return };
        let acct = account.clone();
        self.read_namespace(&account, move |c, delim, top| {
            let parent = parent.or(top); // a server that keeps everything below INBOX takes new top-level folders only there
            let info = match &parent { Some(p) => format!("It is created inside “{}”.", mail_core::props::readable_name(p)), None => "It is created at the top level of the account.".into() };
            let Some(v) = c.ask_fields("New folder", &info, "Create", &[("Name", "", false)]) else { return };
            match child_name(parent.as_deref(), &delim, &v[0]) {
                Ok(name) => c.start(&acct, Action::Create { name }, "Creating the folder…"),
                Err(e) => c.show_result("New folder", Err(e)),
            }
        });
    }

    pub fn do_rename_folder(&self) {
        let Some(Target { account, folder: Some(raw) }) = self.target() else { return };
        self.read_delimiter(&account.clone(), move |c, delim| {
            let Some(v) = c.ask_fields("Rename folder", "The folders inside it move with it. Only the name on the server changes.", "Rename", &[("New name", &leaf_of(&raw, &delim), false)]) else { return };
            match child_name(parent_of(&raw, &delim), &delim, &v[0]) {
                Ok(to) if to == raw => {}
                Ok(to) => c.start(&account, Action::Rename { from: raw.clone(), to }, "Renaming the folder…"),
                Err(e) => c.show_result("Rename folder", Err(e)),
            }
        });
    }

    pub fn do_delete_folder(&self) {
        let Some(Target { account, folder: Some(raw) }) = self.target() else { return };
        let (acct, folder) = (account.clone(), raw.clone());
        self.read_props(&account, &raw, move |c, p| {
            let nice = mail_core::props::readable_name(&folder);
            let inside = p.subfolders;
            c.set_status("Asking the server how many messages it holds…");
            let (acct2, folder2) = (acct.clone(), folder.clone());
            sync_bridge::count_on_server(c.store_dir().to_string(), acct, folder, true, move |c, n| match n {
                Err(e) => c.show_result("Delete folder", Err(e)),
                Ok(n) => {
                    let msgs = format!("{n} message{}", if n == 1 { "" } else { "s" });
                    let what = if inside > 0 { format!("The server holds {msgs} in it and in the {inside} folder{} inside it. All of them are deleted", if inside == 1 { "" } else { "s" }) } else { format!("The server holds {msgs} in it. They are deleted") };
                    let text = format!("{what} from the server and from this Mac, permanently. This cannot be undone.");
                    if c.confirm_permanent(&format!("Delete the folder “{nice}”?"), &text, "Delete Folder") {
                        c.start(&acct2, Action::Delete { folder: folder2, expected: n }, "Deleting the folder…");
                    } else { c.set_status(""); }
                }
            });
        });
    }

    pub fn do_empty_folder(&self) {
        let Some(Target { account, folder: Some(folder) }) = self.target() else { return };
        let title = self.ivars().menu_scope.borrow().as_ref().map(|s| s.1.clone()).unwrap_or_default();
        self.set_status("Asking the server how many messages it holds…");
        let (acct, folder2) = (account.clone(), folder.clone());
        sync_bridge::count_on_server(self.store_dir().to_string(), account, folder, false, move |c, n| match n {
            Err(e) => c.show_result("Empty folder", Err(e)),
            Ok(0) => c.set_status(&format!("“{title}” is already empty")),
            Ok(n) => {
                let text = format!("The server holds {n} message{} in it. They are deleted from the server and from this Mac, permanently. This cannot be undone.", if n == 1 { "" } else { "s" });
                if c.confirm_permanent(&format!("Permanently delete everything in “{title}”?"), &text, &format!("Delete {n} Message{}", if n == 1 { "" } else { "s" })) {
                    c.start(&acct, Action::Empty { folder: folder2, expected: n }, "Emptying the folder…");
                } else { c.set_status(""); }
            }
        });
    }

    /// The account's hierarchy delimiter, read in the background; `then` runs on the window thread.
    fn read_delimiter(&self, account: &str, then: impl FnOnce(&Controller, String) + Send + 'static) {
        let iv = self.ivars();
        let (account, gen) = (account.to_string(), iv.manage_gen.next());
        iv.loader.submit(self, crate::loader::Lane::View, &iv.manage_gen, gen, move |st| st.account_delimiter(&account).unwrap_or_default(), move |c, d| { if let Some(d) = d { then(c, d); } });
    }

    /// The delimiter and the folder new top-level folders go inside (None on most servers).
    fn read_namespace(&self, account: &str, then: impl FnOnce(&Controller, String, Option<String>) + Send + 'static) {
        let iv = self.ivars();
        let (account, gen) = (account.to_string(), iv.manage_gen.next());
        iv.loader.submit(self, crate::loader::Lane::View, &iv.manage_gen, gen,
            move |st| (st.account_delimiter(&account).unwrap_or_default(), st.account_top_parent(&account).ok().flatten()),
            move |c, r| { if let Some((d, t)) = r { then(c, d, t); } });
    }

    fn read_props(&self, account: &str, raw: &str, then: impl FnOnce(&Controller, mail_core::props::FolderProps) + Send + 'static) {
        let iv = self.ivars();
        let (account, raw, gen) = (account.to_string(), raw.to_string(), iv.manage_gen.next());
        iv.loader.submit(self, crate::loader::Lane::View, &iv.manage_gen, gen, move |st| st.folder_props(&account, &raw).ok(), move |c, p| { if let Some(Some(p)) = p { then(c, p); } });
    }
}
