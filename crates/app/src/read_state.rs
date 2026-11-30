//! Read and unread: marking a message read after it has been open for a moment, and by hand (Message menu, right-click on a row).
//! Both write the store and the server through `sync_bridge::mark_seen` (a thread of its own); the window only patches its cached rows
//! and redraws them at once. Child module of `ui`.
use super::*;
use crate::sync_bridge;
use dispatch2::{DispatchQueue, DispatchTime};

impl Controller {
    /// The selected message and whether it is unread.
    fn selected_unread(&self) -> Option<(i64, bool)> {
        let row = self.ivars().list.get()?.selectedRow();
        if row < 0 { return None; }
        self.row_at(row as usize).map(|r| (r.id, r.unread))
    }

    /// A message was selected: start the clock. A later selection makes this one's timer do nothing, so skimming with the arrow keys
    /// marks nothing. Self-tests and snapshots never mark by themselves (they call `mark_selected` when they mean to).
    pub(super) fn arm_mark_read(&self) {
        let iv = self.ivars();
        let gen = iv.read_gen.get().wrapping_add(1);
        iv.read_gen.set(gen);
        if iv.snapshot.is_some() || (iv.selftest && !iv.read_timer_test.get()) { return; }
        let Some(secs) = iv.settings.borrow().mark_read_after else { return };
        let Some((id, true)) = self.selected_unread() else { return };
        if secs <= 0.0 { return self.mark_ids(vec![id], true); }
        let Ok(when) = DispatchTime::try_from(std::time::Duration::from_secs_f64(secs)) else { return };
        let _ = DispatchQueue::main().after(when, move || {
            sync_bridge::with_controller(|c| c.mark_read_if_still_open(gen, id));
        });
    }

    /// The timer fired: mark the message only if it is still the one on screen.
    fn mark_read_if_still_open(&self, gen: u64, id: i64) {
        if self.ivars().read_gen.get() != gen { return; }
        if self.selected_unread() == Some((id, true)) { self.mark_ids(vec![id], true); }
    }

    /// Mark messages read or unread: the cached rows change now, the store and the servers follow on a thread.
    pub fn mark_ids(&self, ids: Vec<i64>, seen: bool) {
        let mut rows = Vec::new();
        for id in &ids { rows.extend(self.ivars().model.borrow_mut().set_unread(*id, !seen)); }
        if let Some(l) = self.ivars().list.get() {
            for r in &rows { l.reloadDataForRowIndexes_columnIndexes(&NSIndexSet::indexSetWithIndex(*r), &NSIndexSet::indexSetWithIndexesInRange(NSRange::new(0, l.numberOfColumns() as usize))); }
        }
        sync_bridge::mark_seen(self.store_dir().to_string(), ids, seen, move |c, r| {
            if let Err(e) = r { c.set_status(&format!("⚠︎ Could not save the read state: {e}")); }
            c.request_sidebar(); // the counts; the list keeps what is on screen (a message you are reading must not vanish from Unread)
        });
    }

    /// Message > Mark as Read / Mark as Unread: every selected message; when any of them is unread they all become read, else all unread.
    pub fn toggle_read_selected(&self) { self.toggle_read_of(self.selected_rows()); }

    /// Right-click on a list row: that row's message (or the selection, when the row is part of it).
    pub fn toggle_read_clicked(&self) { self.toggle_read_of(self.target_rows(true)); }

    fn toggle_read_of(&self, rows: Vec<mail_core::Row>) {
        if rows.is_empty() { return; }
        let read = rows.iter().any(|r| r.unread);
        self.mark_ids(rows.iter().map(|r| r.id).collect(), read);
    }

    /// For self-tests: switch the real timer on with this delay (it is off in tests otherwise), or off again.
    pub fn read_timer_for_test(&self, secs: Option<f64>) {
        self.ivars().read_timer_test.set(secs.is_some());
        self.ivars().settings.borrow_mut().mark_read_after = secs;
    }

    /// Title for the toggle: what choosing it would do to this message.
    pub fn read_toggle_title(unread: bool) -> &'static str { if unread { "Mark as Read" } else { "Mark as Unread" } }

    /// Just before the Message menu opens: the toggle says what it would do to the selected message, and is off with nothing selected.
    pub fn update_message_menu(&self, menu: &NSMenu) {
        let rows = self.selected_rows();
        for it in menu.itemArray().iter() {
            if it.action() == Some(sel!(toggleRead:)) {
                it.setTitle(&NSString::from_str(Self::read_toggle_title(rows.is_empty() || rows.iter().any(|r| r.unread))));
                it.setEnabled(!rows.is_empty());
            }
        }
        self.update_mark_items(menu);
        self.load_tags_for_menu();
    }

    /// The Message menu's toggle as it would show now: (title, enabled). For tests.
    pub fn message_menu_toggle(&self) -> Option<(String, bool)> {
        let main = NSApplication::sharedApplication(self.mtm()).mainMenu()?;
        let msg = main.itemArray().iter().filter_map(|i| i.submenu()).find(|m| m.title().to_string() == "Message")?;
        self.update_message_menu(&msg);
        msg.itemArray().iter().find(|i| i.action() == Some(sel!(toggleRead:))).map(|i| (i.title().to_string(), i.isEnabled()))
    }

    /// The list's right-click menu: built for the clicked row.
    pub fn fill_list_menu(&self, menu: &NSMenu) {
        menu.removeAllItems();
        menu.setAutoenablesItems(false);
        let rows = self.target_rows(true);
        if rows.is_empty() { return; }
        let mtm = self.mtm();
        let target: &AnyObject = self.as_ref();
        let read = rows.iter().any(|r| r.unread);
        let all = |bit: u8| rows.iter().all(|r| r.flags & bit != 0);
        for (title, action) in [
            (Self::read_toggle_title(read), sel!(toggleReadClicked:)),
            (if all(mail_core::FLAGGED) { "Unflag" } else { "Flag" }, sel!(toggleFlagClicked:)),
            (if all(mail_core::JUNK) { "Not Junk" } else { "Mark as Junk" }, sel!(toggleJunkClicked:)),
            ("Archive", sel!(archiveMessagesClicked:)),
            ("Delete", sel!(deleteMessagesClicked:)),
        ] {
            let it = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &NSString::from_str(title), Some(action), &NSString::from_str("")) };
            unsafe { it.setTarget(Some(target)); }
            menu.addItem(&it);
        }
    }

    /// The text of the list menu's first item for this row (for tests).
    pub fn list_menu_title(&self, row: usize) -> Option<String> { self.row_at(row).map(|r| Self::read_toggle_title(r.unread).to_string()) }
}

// ------------------------------------------------------------ read receipts (Disposition-Notification-To)

/// A receipt the sender of the selected message asked for, and the account that would send it.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer { pub msg_id: i64, pub account: String, pub request: mail_core::mdn::Request }

impl Controller {
    /// A message was selected. If it was unread, has a server copy, nobody answered its receipt request yet (`$MDNSent`) and it does ask
    /// for one, show "Send Read Receipt…" / "Don't Send". Nothing is ever sent by itself. Called before the read mark, which would change `unread`.
    pub(super) fn offer_receipt(&self) {
        let iv = self.ivars();
        *iv.receipt.borrow_mut() = None;
        self.show_receipt_buttons(false);
        if iv.snapshot.is_some() { return; }
        let Some((id, unread)) = self.selected_unread() else { return };
        if !unread { return; } // read before (here or elsewhere): a receipt is for the moment it is first opened
        let gen = iv.msg_gen.current();
        iv.loader.submit(self, crate::loader::Lane::Message, &iv.msg_gen, gen, move |st| -> Option<Offer> {
            let copies = st.remote_copies(id).ok()?;
            if copies.is_empty() || copies.iter().any(|c| c.3 & mail_core::MDNSENT != 0) { return None; }
            let rows = st.accounts().ok()?;
            let mine: Vec<String> = rows.iter().filter(|a| copies.iter().any(|c| c.0 == a.id))
                .flat_map(|a| [a.from_addr.clone(), a.username.clone()]).filter(|s| s.contains('@')).collect();
            let request = mail_core::mdn::request(&st.raw(id).ok()?, &mine)?;
            Some(Offer { msg_id: id, account: copies[0].0.clone(), request })
        }, move |c, offer| {
            let Some(Some(o)) = offer else { return };
            if c.selected_message_id() != Some(o.msg_id) { return; }
            *c.ivars().receipt.borrow_mut() = Some(o);
            c.show_receipt_buttons(true);
        });
    }

    pub(super) fn show_receipt_buttons(&self, on: bool) {
        if let Some((a, b)) = self.ivars().receipt_btns.get() { a.setHidden(!on); b.setHidden(!on); }
        self.layout_buttons();
    }

    /// The receipt request on screen, if any (for tests).
    pub fn receipt_offer(&self) -> Option<Offer> { self.ivars().receipt.borrow().clone() }
    pub fn receipt_buttons_visible(&self) -> bool { self.ivars().receipt_btns.get().is_some_and(|b| !b.0.isHidden() && !b.1.isHidden()) }
    pub fn answer_receipt_for_test(&self, send: bool) { self.answer_receipt(send); }
    /// A self-test answers the confirmation: Some(true) = Send, Some(false) = Cancel.
    pub fn receipt_answer_for_test(&self, a: Option<bool>) { self.ivars().receipt_answer_test.set(a); }

    /// "Send Read Receipt…" (asks first) or "Don't Send". Either one marks the receipt as answered, so it is not asked again anywhere.
    pub(super) fn answer_receipt(&self, send: bool) {
        let Some(offer) = self.ivars().receipt.borrow().clone() else { return };
        if send && !self.confirm_receipt(&offer) { return; }
        *self.ivars().receipt.borrow_mut() = None;
        self.show_receipt_buttons(false);
        let said = if send { "Read receipt queued: it goes out with your mail" } else { "No receipt will be sent" };
        sync_bridge::answer_receipt(self.store_dir().to_string(), offer.msg_id, offer.account, offer.request, send, move |c, r| match r {
            Ok(()) => c.set_status(said),
            Err(e) => c.set_status(&format!("⚠︎ Could not answer the receipt request: {e}")),
        });
    }

    /// The question before anything goes out in the person's name. Cancel is the default button. Never yes in a self-test unless it says so.
    fn confirm_receipt(&self, o: &Offer) -> bool {
        if self.ivars().selftest { return self.ivars().receipt_answer_test.get().unwrap_or(false); }
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str("Send a read receipt?"));
        let mut text = format!("{} asked to be told when you open “{}”.\n\nThe receipt goes to {} and tells them you displayed the message, and when.",
            o.request.from, o.request.subject, o.request.to.addr);
        if let Some(w) = &o.request.warning { text.push_str(&format!("\n\n⚠︎ {w}")); }
        alert.setInformativeText(&NSString::from_str(&text));
        alert.addButtonWithTitle(&NSString::from_str("Don’t Send"));
        alert.addButtonWithTitle(&NSString::from_str("Send Receipt"));
        alert.runModal() == 1001
    }
}
