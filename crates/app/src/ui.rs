//! The AppKit window: folders | message list | reading pane, plus a search field.
//! Cell-based NSTableViews: AppKit asks for only the rows on screen, and we read each from the store on demand.
use crate::model::Model;
use crate::prep::{self, Data, Kind, Prepared};
use crate::settings::{Boost, Settings};
use std::rc::Rc;
use mail_core::quotes::PieceKind;
use crate::links::{self, LinkAction};
use mail_core::{compose::{self, Draft, Mailbox}, html_text::Style, sidebar::{Group, Role, Scope}};
use crate::model::{default_collapsed, flatten, SideRow};
use objc2::{
    AnyThread,
    define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, ProtocolObject},
    sel, DefinedClass, MainThreadMarker, MainThreadOnly,
};
use objc2_app_kit::*;
use objc2_foundation::*;
use objc2_web_kit::*;
use std::cell::{Cell, OnceCell, RefCell};

/// The reading pane tabs. Text and Source exist; Rich and Web are planned and shown disabled.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab { Text = 0, Rich = 1, Web = 2 }

const TAB_LABELS: [&str; 3] = ["Text", "Rich", "Web"];
const TAB_KEY: &str = "readingTab";

/// Long recipient lists (mailing lists, newsletters) must not push the message out of view.
/// Characters allowed for a header list before it is cut.
const LIST_MAX: usize = 100;

/// A recipient as the header shows it: `Name <addr>`, or just the address.
fn recipient(b: &mail_core::compose::Mailbox) -> String {
    match &b.name {
        Some(n) if !n.is_empty() => {
            // a name with a list separator or other address specials is quoted, so `"Doe, John" <..>` stays one recipient
            if n.chars().any(|c| matches!(c, ',' | ';' | '"' | '<' | '>' | '(' | ')' | '@' | ':' | '\\')) {
                format!("\"{}\" <{}>", n.replace('\\', "\\\\").replace('"', "\\\""), b.addr)
            } else { format!("{n} <{}>", b.addr) }
        }
        _ => b.addr.clone(),
    }
}

/// One header list: the text before the fold link, and the link's own text. A list that fits has no link. A long one is cut
/// between recipients (never inside an address) and ends `… (+N more)`; expanded, it is complete and ends `(show less)`.
fn recipient_line(list: &[mail_core::compose::Mailbox], fallback: &str, expanded: bool) -> (String, Option<String>) {
    if list.is_empty() {
        // no structured list (should not happen): cut the plain string by characters
        if fallback.chars().count() <= LIST_MAX { return (fallback.to_string(), None); }
        return (format!("{}… ", fallback.chars().take(LIST_MAX).collect::<String>()), None);
    }
    let all: Vec<String> = list.iter().map(recipient).collect();
    let joined = all.join(", ");
    if joined.chars().count() <= LIST_MAX { return (joined, None); }
    if expanded { return (format!("{joined} "), Some("(show less)".to_string())); }
    let (mut used, mut keep) = (0usize, 0usize);
    for a in &all {
        let add = a.chars().count() + if keep > 0 { 2 } else { 0 };
        if keep > 0 && used + add > LIST_MAX { break; }
        used += add; keep += 1;
    }
    (format!("{}… ", all[..keep].join(", ")), Some(format!("(+{} more)", all.len() - keep)))
}

/// An open compose window and what it needs to turn into a message.
struct Compose {
    window: Retained<NSWindow>,
    to: Retained<NSTextField>,
    cc: Retained<NSTextField>,
    subject: Retained<NSTextField>,
    body: Retained<NSTextView>,
    account: String,
    from: Mailbox,
    in_reply_to: Option<String>,
    references: Vec<String>,
}

pub struct Ivars {
    /// What each account's sync is doing (see `syncboard`); the account marks, the subtitle and the account menu read it.
    sync: RefCell<crate::syncboard::Board>,
    /// The account the right-click menu was last built for; the menu actions work on it.
    menu_account: RefCell<Option<String>>,
    /// What the row the menu was built for selects (scope, title): for "Search in …".
    menu_scope: RefCell<Option<(Scope, String)>>,
    /// The text the last Properties window showed (tests read it; no window opens during a self-test).
    last_properties: RefCell<String>,
    /// Counts selections: a mark-read timer that fires for an older one does nothing.
    read_gen: Cell<u64>,
    /// A self-test asked for the real mark-read timer (it is off in tests otherwise).
    read_timer_test: Cell<bool>,
    /// The tags (keywords) of the message on screen, for the Tags menu.
    tags: RefCell<Vec<String>>,
    /// The message those tags belong to (0 = not read yet).
    tags_for: Cell<i64>,
    last_plan: RefCell<Option<mail_core::msgmove::Plan>>,
    purge_answer_test: Cell<Option<bool>>,
    plan_started: Cell<bool>,
    role_answer_test: RefCell<Option<message_actions::RoleAnswer>>,
    compose: RefCell<Option<Compose>>,
    model: RefCell<Model>,
    groups: RefCell<Vec<Group>>,
    side: RefCell<Vec<SideRow>>,
    collapsed: RefCell<std::collections::HashSet<String>>,
    sidebar: OnceCell<Retained<NSTableView>>,
    list: OnceCell<Retained<NSTableView>>,
    text: OnceCell<Retained<NSTextView>>,
    search: OnceCell<Retained<NSSearchField>>,
    window: OnceCell<Retained<NSWindow>>,
    /// The status footer: sync status on the left, what the list shows on the right.
    footer: OnceCell<(Retained<NSTextField>, Retained<NSTextField>)>,
    date_fmt: Retained<NSDateFormatter>,
    selftest: bool,
    snapshot: Option<String>,
    /// True while we reselect programmatically after a refresh: selection events must not reload the reading pane.
    restoring: std::cell::Cell<bool>,
    tab: std::cell::Cell<usize>,
    segments: OnceCell<Retained<NSSegmentedControl>>,
    text_scroll: OnceCell<Retained<NSScrollView>>,
    rich_scroll: OnceCell<Retained<NSScrollView>>,
    /// The Rich text container is wider than the pane (a table scrolls sideways); reset when the next message is shown.
    rich_wide: std::cell::Cell<bool>,
    rich: OnceCell<Retained<NSTextView>>,
    images_btn: OnceCell<Retained<NSButton>>,
    look_btn: OnceCell<Retained<NSButton>>,
    /// Web tab: true = Clean look (default), false = the sender's own styling. Kept while the app runs.
    web_clean: std::cell::Cell<bool>,
    /// Which earlier-message cards are open (all closed by default). Reset when another message is selected.
    open_blocks: RefCell<Vec<bool>>,
    /// Text tab: which of the message's collapsed links are open (by index in `Rendered::text_links`); reset for the next message.
    open_links: RefCell<Vec<bool>>,
    /// Text tab: where each link is in the view now: (UTF-16 start, length, index, open, the URL), for the link attributes.
    text_links16: RefCell<Vec<(usize, usize, usize, bool, String)>>,
    /// From, To, Cc: is the long list shown in full?
    open_fields: RefCell<[bool; 3]>,
    /// Where the fold links are in the header block: (field, start, length) in UTF-16 units from the start of the view.
    field_links: RefCell<Vec<(usize, usize, usize)>>,
    /// How many earlier-message cards the current Text/Rich view has.
    hidden_history: std::cell::Cell<usize>,
    show_images: std::cell::Cell<bool>,
    copy_btn: OnceCell<Retained<NSButton>>,
    /// "Send Read Receipt…" and "Don't Send" for a message that asked for a receipt, and what they would answer.
    receipt_btns: OnceCell<(Retained<NSButton>, Retained<NSButton>)>,
    receipt: RefCell<Option<read_state::Offer>>,
    /// A self-test answers the confirmation itself (the real one is a dialog nothing may click in tests).
    receipt_answer_test: Cell<Option<bool>>,
    copy_tables: RefCell<Vec<mail_core::html_text::TableData>>,
    web_host: OnceCell<Retained<NSView>>,
    web_view: RefCell<Option<Retained<WKWebView>>>,
    rule_list: RefCell<Option<Retained<WKContentRuleList>>>,
    /// 0 = not started, 1 = compiling, 2 = ready, 3 = failed (the Web tab then refuses to show anything)
    rule_state: std::cell::Cell<u8>,
    web_loaded: std::cell::Cell<u32>,
    /// What link clicks decided ("open:...", "compose:...", "refuse:..."); lets tests check without a dialog.
    link_log: RefCell<Vec<String>>,
    rich_images: std::cell::Cell<usize>,
    pub store_dir: String,
    settings: RefCell<Settings>,
    /// Cmd +/-/0: points added to every text size in this window.
    zoom: std::cell::Cell<f64>,
    /// What the background worker computed for the selected message (one entry per tab already visited).
    prep: RefCell<Vec<Rc<Prepared>>>,
    pending: RefCell<Vec<(i64, Kind)>>,
    /// Tests and snapshots compute inline so they can check right away; normal runs use the background queue.
    sync_prep: std::cell::Cell<bool>,
    /// Background reads for the window (see `loader`): the window thread never queries the message store itself.
    loader: crate::loader::Loader,
    view_gen: crate::loader::Gen,
    side_gen: crate::loader::Gen,
    msg_gen: crate::loader::Gen,
    manage_gen: crate::loader::Gen,
    /// Sidebar folders already seen, so a folder that appears later gets the default fold state once and keeps what the user does.
    seen_keys: RefCell<std::collections::HashSet<String>>,
    /// Inline images read so far (message id, cid) -> (type, bytes); None = the message has no such image.
    images: RefCell<std::collections::HashMap<(i64, String), Option<(String, Vec<u8>)>>>,
}

#[path = "account_ui.rs"]
mod account_ui;
#[path = "folder_actions.rs"]
mod folder_actions;
#[path = "message_actions.rs"]
mod message_actions;
pub use message_actions::{RoleAnswer, TAGS};
#[path = "read_state.rs"]
mod read_state;
#[path = "view_loader.rs"]
mod view_loader;
#[path = "table_grid.rs"]
mod table_grid;

define_class!(
    /// A text cell that draws its line in the vertical middle of the row. The stock cell draws it at the top of its frame, which looks high.
    #[unsafe(super(NSTextFieldCell))]
    #[thread_kind = MainThreadOnly]
    #[name = "MMailCenteredCell"]
    pub struct CenteredCell;

    impl CenteredCell {
        #[unsafe(method(drawInteriorWithFrame:inView:))]
        fn draw_interior(&self, frame: NSRect, view: &NSView) {
            let line = self.cellSizeForBounds(frame).height;
            let mut r = frame;
            if line < frame.size.height {
                // flipped table: y grows downwards. Half the spare room above.
                r.origin.y += ((frame.size.height - line) / 2.0).floor();
                r.size.height = line;
            }
            // SAFETY: the superclass draws the text in the given frame.
            unsafe { let _: () = msg_send![super(self), drawInteriorWithFrame: r, inView: view]; }
        }
    }
);

impl CenteredCell {
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        // SAFETY: NSTextFieldCell's designated initializer.
        unsafe { msg_send![super(this), initTextCell: &*NSString::from_str("")] }
    }
}

define_class!(
    /// The sidebar table. It is an ordinary NSTableView that also answers the Left and Right arrow keys (fold and unfold, go to the parent).
    #[unsafe(super(NSTableView))]
    #[thread_kind = MainThreadOnly]
    #[name = "MMailSideTable"]
    pub struct SideTable;

    impl SideTable {
        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            if !self.arrow(event) {
                // SAFETY: forwarding the same event to the superclass implementation.
                unsafe { let _: () = msg_send![super(self), keyDown: event]; }
            }
        }
    }
);

impl SideTable {
    pub fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(());
        // SAFETY: NSTableView's designated initializer.
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    /// An unmodified Left or Right arrow: ask the controller. True when it did something.
    fn arrow(&self, event: &NSEvent) -> bool {
        let mods = event.modifierFlags() & (NSEventModifierFlags::Command | NSEventModifierFlags::Option | NSEventModifierFlags::Control | NSEventModifierFlags::Shift);
        if !mods.is_empty() { return false; }
        let key = match event.keyCode() { 123 => crate::model::Arrow::Left, 124 => crate::model::Arrow::Right, _ => return false };
        crate::sync_bridge::with_controller(|c| c.side_key(key)).unwrap_or(false)
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "MailController"]
    #[ivars = Ivars]
    pub struct Controller;

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSApplicationDelegate for Controller {
        #[unsafe(method(applicationDidFinishLaunching:))]
        fn did_finish_launching(&self, _n: &NSNotification) {
            self.build_window();
            // the first sidebar and list are read in the background (answers are immediate in tests and snapshots)
            self.request_sidebar();
            self.set_view(None, None, None, false);
            if self.ivars().selftest {
                self.settle();
                crate::selftest::run(self);
            }
            // measurement/debug aid: MAIL_OPEN_TAB=web|rich opens that tab on the first message at launch
            // launch options: --open-id=N selects that message; --tab=text|rich|web picks the tab
            if std::env::var("MAIL_OPEN_ID").is_ok() || std::env::var("MAIL_OPEN_TAB").is_ok() {
                // the message is selected and opened when the view arrives
                if let Some(id) = std::env::var("MAIL_OPEN_ID").ok().and_then(|i| i.parse::<i64>().ok()) { self.set_view(None, None, Some(id), true); }
                if let Ok(t) = std::env::var("MAIL_OPEN_TAB") {
                    self.set_tab(match t.as_str() { "web" => Tab::Web, "rich" => Tab::Rich, _ => Tab::Text });
                }
            }
            if let Some(path) = self.ivars().snapshot.clone() {
                crate::selftest::snapshot(self, &path);
            }
        }

        #[unsafe(method(applicationWillTerminate:))]
        fn will_terminate(&self, _n: &NSNotification) { crate::sync_bridge::shutdown(); }

        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window_closed(&self, _app: &NSApplication) -> bool { true }
    }

    impl Controller {
        #[unsafe(method(renameAccount:))]
        fn rename_account_action(&self, _s: Option<&AnyObject>) { self.do_rename(false); }
        #[unsafe(method(resetAccountName:))]
        fn reset_account_name_action(&self, _s: Option<&AnyObject>) { self.do_rename(true); }
        #[unsafe(method(syncNow:))]
        fn sync_now_action(&self, _s: Option<&AnyObject>) { self.do_sync_now(); }
        #[unsafe(method(toggleOffline:))]
        fn toggle_offline_action(&self, _s: Option<&AnyObject>) { self.do_toggle_offline(); }
        #[unsafe(method(searchHere:))]
        fn search_here_action(&self, _s: Option<&AnyObject>) { self.do_search_here(); }
        #[unsafe(method(moveAccountUp:))]
        fn move_account_up_action(&self, _s: Option<&AnyObject>) { self.do_move_account(true); }
        #[unsafe(method(moveAccountDown:))]
        fn move_account_down_action(&self, _s: Option<&AnyObject>) { self.do_move_account(false); }
        #[unsafe(method(markAllRead:))]
        fn mark_all_read_action(&self, _s: Option<&AnyObject>) { self.do_mark_all_read(); }
        #[unsafe(method(newFolder:))]
        fn new_folder_action(&self, _s: Option<&AnyObject>) { self.do_new_folder(); }
        #[unsafe(method(renameFolder:))]
        fn rename_folder_action(&self, _s: Option<&AnyObject>) { self.do_rename_folder(); }
        #[unsafe(method(deleteFolder:))]
        fn delete_folder_action(&self, _s: Option<&AnyObject>) { self.do_delete_folder(); }
        #[unsafe(method(emptyFolder:))]
        fn empty_folder_action(&self, _s: Option<&AnyObject>) { self.do_empty_folder(); }
        #[unsafe(method(showProperties:))]
        fn show_properties_action(&self, _s: Option<&AnyObject>) { self.do_properties(); }
        #[unsafe(method(markSpecialUse:))]
        fn mark_special_use_action(&self, _s: Option<&AnyObject>) { self.do_mark_special(); }
        #[unsafe(method(manageFolders:))]
        fn manage_folders_action(&self, _s: Option<&AnyObject>) { self.do_manage_folders(); }
        #[unsafe(method(editConnection:))]
        fn edit_connection_action(&self, _s: Option<&AnyObject>) { self.do_edit_connection(); }
        #[unsafe(method(changePassword:))]
        fn change_password_action(&self, _s: Option<&AnyObject>) { self.do_change_password(); }
        #[unsafe(method(signInAgain:))]
        fn sign_in_again_action(&self, _s: Option<&AnyObject>) { self.do_sign_in_again(); }
        #[unsafe(method(testConnection:))]
        fn test_connection_action(&self, _s: Option<&AnyObject>) { self.do_test_connection(); }

    }

    unsafe impl NSMenuDelegate for Controller {
        // Right-click on the sidebar: built fresh for the clicked row (an account gets the account menu, other rows no menu).
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            if self.ivars().list.get().and_then(|l| l.menu()).is_some_and(|m| std::ptr::eq(&*m, menu)) { return self.fill_list_menu(menu); }
            if menu.title().to_string() == "Message" { return self.update_message_menu(menu); }
            if menu.title().to_string() == "Move to" { return self.fill_move_menu(menu); }
            let row = self.ivars().sidebar.get().map(|t| t.clickedRow()).unwrap_or(-1);
            self.fill_side_menu(row, menu);
        }
    }

    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, table: &NSTableView) -> NSInteger { self.count_rows(table) as NSInteger }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn object_value(&self, table: &NSTableView, column: Option<&NSTableColumn>, row: NSInteger) -> Option<Retained<AnyObject>> {
            let id = column.map(|c| c.identifier().to_string()).unwrap_or_default();
            let side = if self.is_sidebar(table) && id == "name" { self.ivars().side.borrow().get(row.max(0) as usize).cloned().filter(|r| !r.header) } else { None };
            match side {
                Some(r) => Some(Retained::into_super(Retained::into_super(self.side_label(&r)))),
                None => {
                    let s = self.cell_text(table, &id, row.max(0) as usize);
                    Some(Retained::into_super(Retained::into_super(NSString::from_str(&s))))
                }
            }
        }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {}

    unsafe impl WKNavigationDelegate for Controller {
        // Nothing may navigate. Our own page load is allowed; a clicked link is cancelled and goes through the link policy.
        #[unsafe(method(webView:decidePolicyForNavigationAction:decisionHandler:))]
        fn decide_policy(&self, _wv: &WKWebView, action: &WKNavigationAction, handler: &block2::DynBlock<dyn Fn(WKNavigationActionPolicy)>) {
            let url = unsafe { action.request().URL() }.and_then(|u| u.absoluteString()).map(|s| s.to_string()).unwrap_or_default();
            let ty = unsafe { action.navigationType() };
            if ty == WKNavigationType::LinkActivated { self.handle_link(&url, ""); }
            let ours = ty == WKNavigationType::Other && (url.is_empty() || url.starts_with("about:"));
            handler.call((if ours { WKNavigationActionPolicy::Allow } else { WKNavigationActionPolicy::Cancel },));
        }

        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish_navigation(&self, _wv: &WKWebView, _nav: Option<&WKNavigation>) { self.ivars().web_loaded.set(self.ivars().web_loaded.get() + 1); }
    }

    unsafe impl NSTextDelegate for Controller {}

    unsafe impl NSTextViewDelegate for Controller {
        // A link was clicked in the Rich tab. Nothing opens without passing the policy and a confirmation.
        #[unsafe(method(textView:clickedOnLink:atIndex:))]
        fn clicked_on_link(&self, tv: &NSTextView, link: &AnyObject, index: NSUInteger) -> bool {
            let url = if let Some(u) = link.downcast_ref::<NSURL>() { u.absoluteString().map(|s| s.to_string()).unwrap_or_default() }
                      else if let Some(s) = link.downcast_ref::<NSString>() { s.to_string() } else { String::new() };
            self.activate_link(&url, &self.link_text_at(tv, index));
            true
        }
    }

    unsafe impl NSTableViewDelegate for Controller {
        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_changed(&self, n: &NSNotification) {
            let Some(obj) = n.object() else { return };
            let table: &NSTableView = unsafe { &*(Retained::as_ptr(&obj) as *const NSTableView) };
            self.on_selection(table);
        }

        #[unsafe(method(tableView:isGroupRow:))]
        fn is_group_row(&self, table: &NSTableView, row: NSInteger) -> bool {
            self.is_sidebar(table) && self.ivars().side.borrow().get(row.max(0) as usize).is_some_and(|r| r.header)
        }

        // Group headers in the sidebar are labels, not choices. A click on a folder's arrow folds or unfolds it and selects nothing.
        #[unsafe(method(tableView:shouldSelectRow:))]
        fn should_select_row(&self, table: &NSTableView, row: NSInteger) -> bool { self.may_select(table, row) }

        // Hovering a sidebar row: the whole name and its totals.
        #[unsafe(method_id(tableView:toolTipForCell:rect:tableColumn:row:mouseLocation:))]
        fn tool_tip(&self, table: &NSTableView, _cell: &AnyObject, _rect: *mut NSRect, _col: Option<&NSTableColumn>, row: NSInteger, _at: NSPoint) -> Option<Retained<NSString>> {
            self.tooltip_for(table, row)
        }

        // Typing letters in the sidebar jumps to the folder with that name (the cell itself holds an icon and a tab, not just the name).
        #[unsafe(method_id(tableView:typeSelectStringForTableColumn:row:))]
        fn type_select_string(&self, table: &NSTableView, _col: Option<&NSTableColumn>, row: NSInteger) -> Option<Retained<NSString>> {
            self.type_select_for(table, row)
        }

        // The sidebar shows names, it does not edit them (renaming is in the right-click menu).
        #[unsafe(method(tableView:shouldEditTableColumn:row:))]
        fn should_edit_column(&self, _table: &NSTableView, _col: Option<&NSTableColumn>, _row: NSInteger) -> bool { false }

        // The dot column: a small green dot for unread mail. Text is never bold.
        #[unsafe(method(tableView:willDisplayCell:forTableColumn:row:))]
        fn will_display_cell(&self, table: &NSTableView, cell: &AnyObject, col: Option<&NSTableColumn>, _row: NSInteger) {
            if !self.is_list(table) { return; }
            let id = col.map(|c| c.identifier().to_string()).unwrap_or_default();
            if id == "mark" {
                let cell: &NSTextFieldCell = unsafe { &*(cell as *const AnyObject as *const NSTextFieldCell) };
                cell.setFont(Some(&*NSFont::systemFontOfSize(NSFont::systemFontSize() * 0.75)));
                let starred = self.row_at(_row as usize).is_some_and(|r| r.flags & mail_core::FLAGGED != 0);
                cell.setTextColor(Some(&*if starred { NSColor::systemOrangeColor() } else { NSColor::secondaryLabelColor() }));
                return;
            }
            if id != "dot" { return; }
            let cell: &NSTextFieldCell = unsafe { &*(cell as *const AnyObject as *const NSTextFieldCell) };
            cell.setFont(Some(&*NSFont::systemFontOfSize(NSFont::systemFontSize() * 0.6)));
            cell.setTextColor(Some(&*NSColor::systemGreenColor()));
        }
    }

    impl Controller {
        #[unsafe(method(sendReceipt:))]
        fn send_receipt_clicked(&self, _s: Option<&AnyObject>) { self.answer_receipt(true); }
        #[unsafe(method(skipReceipt:))]
        fn skip_receipt_clicked(&self, _s: Option<&AnyObject>) { self.answer_receipt(false); }
        #[unsafe(method(toggleRead:))]
        fn toggle_read_clicked_menu(&self, _s: Option<&AnyObject>) { self.toggle_read_selected(); }
        #[unsafe(method(toggleFlag:))]
        fn toggle_flag_menu(&self, _s: Option<&AnyObject>) { self.toggle_flag(false); }
        #[unsafe(method(toggleFlagClicked:))]
        fn toggle_flag_row(&self, _s: Option<&AnyObject>) { self.toggle_flag(true); }
        #[unsafe(method(toggleJunk:))]
        fn toggle_junk_menu(&self, _s: Option<&AnyObject>) { self.toggle_junk(false); }
        #[unsafe(method(toggleJunkClicked:))]
        fn toggle_junk_row(&self, _s: Option<&AnyObject>) { self.toggle_junk(true); }
        #[unsafe(method(deleteMessages:))]
        fn delete_messages_menu(&self, _s: Option<&AnyObject>) { self.delete_selected(false); }
        #[unsafe(method(deleteMessagesClicked:))]
        fn delete_messages_row(&self, _s: Option<&AnyObject>) { self.delete_selected(true); }
        #[unsafe(method(archiveMessages:))]
        fn archive_messages_menu(&self, _s: Option<&AnyObject>) { self.archive_selected(false); }
        #[unsafe(method(archiveMessagesClicked:))]
        fn archive_messages_row(&self, _s: Option<&AnyObject>) { self.archive_selected(true); }
        #[unsafe(method(moveTo:))]
        fn move_to_menu(&self, s: Option<&AnyObject>) { if let Some(i) = s.and_then(|o| o.downcast_ref::<NSMenuItem>()) { self.move_to_chosen(i, false); } }
        #[unsafe(method(moveToClicked:))]
        fn move_to_row(&self, s: Option<&AnyObject>) { if let Some(i) = s.and_then(|o| o.downcast_ref::<NSMenuItem>()) { self.move_to_chosen(i, true); } }
        #[unsafe(method(toggleTag:))]
        fn toggle_tag_menu(&self, s: Option<&AnyObject>) {
            let n: isize = s.map(|o| unsafe { objc2::msg_send![o, tag] }).unwrap_or(-1);
            if n >= 0 { self.toggle_tag(n as usize); }
        }
        #[unsafe(method(toggleReadClicked:))]
        fn toggle_read_row_clicked(&self, _s: Option<&AnyObject>) { self.toggle_read_clicked(); }
        #[unsafe(method(copyMessageId:))]
        fn copy_message_id_clicked(&self, _s: Option<&AnyObject>) { self.copy_message_id(); }
        #[unsafe(method(zoomIn:))]
        fn zoom_in(&self, _s: Option<&AnyObject>) { self.zoom_by(Some(1.0)); }
        #[unsafe(method(zoomOut:))]
        fn zoom_out(&self, _s: Option<&AnyObject>) { self.zoom_by(Some(-1.0)); }
        #[unsafe(method(zoomReset:))]
        fn zoom_reset(&self, _s: Option<&AnyObject>) { self.zoom_by(None); }
        #[unsafe(method(openConfig:))]
        fn open_config_clicked(&self, _s: Option<&AnyObject>) { self.open_config(); }

        #[unsafe(method(searchChanged:))]
        fn search_changed(&self, sender: &NSSearchField) {
            let q = sender.stringValue().to_string();
            self.set_view(None, Some(q), None, false);
        }

        #[unsafe(method(copyTable:))]
        fn copy_table_clicked(&self, sender: &NSButton) { self.pop_copy_menu(sender); }

        #[unsafe(method(copyTableItem:))]
        fn copy_table_item(&self, sender: &NSMenuItem) {
            let tag = sender.tag() as usize;
            self.copy_table(tag / 2, tag % 2 == 1);
        }

        #[unsafe(method(showImages:))]
        fn show_images_clicked(&self, _s: Option<&AnyObject>) {
            self.ivars().show_images.set(true);
            self.show_message(self.ivars().list.get().map(|l| l.selectedRow()).filter(|r| *r >= 0).map(|r| r as usize));
        }

        #[unsafe(method(toggleLook:))]
        fn toggle_look(&self, _s: Option<&AnyObject>) { self.set_web_clean(!self.ivars().web_clean.get()); }

        #[unsafe(method(tabChanged:))]
        fn tab_changed(&self, sender: &NSSegmentedControl) {
            let t = match sender.selectedSegment() { 1 => Tab::Rich, 2 => Tab::Web, _ => Tab::Text };
            self.set_tab(t);
        }

        #[unsafe(method(newMessage:))]
        fn new_message(&self, _s: Option<&AnyObject>) { self.start_compose(None); }

        #[unsafe(method(replyMessage:))]
        fn reply_message(&self, _s: Option<&AnyObject>) { self.start_compose(Some(false)); }

        #[unsafe(method(replyAllMessage:))]
        fn reply_all_message(&self, _s: Option<&AnyObject>) { self.start_compose(Some(true)); }

        #[unsafe(method(sendCompose:))]
        fn send_compose(&self, _s: Option<&AnyObject>) { self.do_send(); }

        #[unsafe(method(cancelCompose:))]
        fn cancel_compose(&self, _s: Option<&AnyObject>) { self.close_compose(); }

        #[unsafe(method(focusSearch:))]
        fn focus_search(&self, _sender: Option<&AnyObject>) {
            if let (Some(w), Some(s)) = (self.ivars().window.get(), self.ivars().search.get()) {
                w.makeFirstResponder(Some(s));
            }
        }
    }
);

impl Controller {
    pub fn new(mtm: MainThreadMarker, model: Model, selftest: bool, snapshot: Option<String>, store_dir: String) -> Retained<Self> {
        let fmt = NSDateFormatter::new();
        fmt.setDateStyle(NSDateFormatterStyle::ShortStyle);
        fmt.setTimeStyle(NSDateFormatterStyle::ShortStyle);
        fmt.setDoesRelativeDateFormatting(true);
        // nothing is read here: the sidebar and the list arrive from the loader after the window exists
        let groups: Vec<Group> = vec![];
        let collapsed = std::collections::HashSet::new();
        let side = flatten(&groups, &collapsed);
        let testing = selftest || snapshot.is_some();
        let loader = match (testing, std::env::var_os("MMAIL_ASYNC").is_some()) {
            (true, false) => crate::loader::Loader::inline(&store_dir),
            (true, true) => crate::loader::Loader::threads_for_test(&store_dir),
            _ => crate::loader::Loader::threads(&store_dir),
        };
        let this = mtm.alloc::<Self>().set_ivars(Ivars {
            sync: RefCell::new(Default::default()),
            menu_account: RefCell::new(None),
            menu_scope: RefCell::new(None),
            last_properties: RefCell::new(String::new()),
            read_gen: Cell::new(0),
            read_timer_test: Cell::new(false),
            tags: RefCell::new(Vec::new()),
            tags_for: Cell::new(0),
            last_plan: RefCell::new(None),
            purge_answer_test: Cell::new(None),
            plan_started: Cell::new(false),
            role_answer_test: RefCell::new(None),
            settings: RefCell::new(if selftest || snapshot.is_some() { Settings::default() } else { Settings::load() }),
            zoom: std::cell::Cell::new(0.0),
            prep: RefCell::new(vec![]),
            pending: RefCell::new(vec![]),
            sync_prep: std::cell::Cell::new(selftest || snapshot.is_some()),
            loader,
            view_gen: Default::default(),
            side_gen: Default::default(),
            msg_gen: Default::default(),
            manage_gen: Default::default(),
            seen_keys: RefCell::new(Default::default()),
            images: RefCell::new(Default::default()),
            compose: RefCell::new(None),
            model: RefCell::new(model),
            groups: RefCell::new(groups),
            side: RefCell::new(side),
            collapsed: RefCell::new(collapsed),
            sidebar: OnceCell::new(),
            list: OnceCell::new(),
            text: OnceCell::new(),
            search: OnceCell::new(),
            window: OnceCell::new(),
            footer: OnceCell::new(),
            date_fmt: fmt,
            selftest,
            snapshot,
            restoring: std::cell::Cell::new(false),
            tab: std::cell::Cell::new(0),
            segments: OnceCell::new(),
            text_scroll: OnceCell::new(),
            rich_scroll: OnceCell::new(),
            rich_wide: std::cell::Cell::new(false),
            rich: OnceCell::new(),
            images_btn: OnceCell::new(),
            look_btn: OnceCell::new(),
            web_clean: std::cell::Cell::new(true),
            open_blocks: RefCell::new(Vec::new()),
            open_links: RefCell::new(Vec::new()),
            text_links16: RefCell::new(Vec::new()),
            open_fields: RefCell::new([false; 3]),
            field_links: RefCell::new(Vec::new()),
            hidden_history: std::cell::Cell::new(0),
            show_images: std::cell::Cell::new(false),
            copy_btn: OnceCell::new(),
            receipt_btns: OnceCell::new(),
            receipt: RefCell::new(None),
            receipt_answer_test: Cell::new(None),
            copy_tables: RefCell::new(vec![]),
            web_host: OnceCell::new(),
            web_view: RefCell::new(None),
            rule_list: RefCell::new(None),
            rule_state: std::cell::Cell::new(0),
            web_loaded: std::cell::Cell::new(0),
            link_log: RefCell::new(vec![]),
            rich_images: std::cell::Cell::new(0),
            store_dir,
        });
        unsafe { msg_send![super(this), init] }
    }

    // ---------------------------------------------------------------- data

    fn is_list(&self, t: &NSTableView) -> bool { self.ivars().list.get().is_some_and(|l| std::ptr::eq(&**l, t)) }
    fn is_sidebar(&self, t: &NSTableView) -> bool { self.ivars().sidebar.get().is_some_and(|l| std::ptr::eq(&**l, t)) }

    pub fn count_rows(&self, table: &NSTableView) -> usize {
        if self.is_sidebar(table) { self.ivars().side.borrow().len() } else { self.ivars().model.borrow().row_count() }
    }

    pub fn row_unread_for_test(&self, row: usize) -> bool { self.row_at(row).is_some_and(|r| r.unread) }

    /// The text of one cell. Used by AppKit through the data source, and by the self-test.
    pub fn cell_text(&self, table: &NSTableView, column: &str, row: usize) -> String {
        if self.is_sidebar(table) {
            // The unread count has its own column (right-aligned by the cell), so every count shares one right edge at any sidebar width.
            return self.ivars().side.borrow().get(row).map(|r| match column {
                "count" => if r.unread > 0 && !r.header { r.unread.to_string() } else { String::new() },
                _ => r.title.clone(),
            }).unwrap_or_default();
        }
        let Some(r) = self.row_at(row) else { return String::new() };
        match column {
            "dot" => if r.unread { "\u{25CF}".into() } else { String::new() },
            "mark" => mark_glyphs(r.flags),
            "from" => r.from,
            "subject" => if r.subject.is_empty() { "(no subject)".into() } else { r.subject },
            "date" if r.date > 0 => {
                let d = NSDate::dateWithTimeIntervalSince1970(r.date as f64);
                self.ivars().date_fmt.stringFromDate(&d).to_string()
            }
            _ => String::new(),
        }
    }

    fn on_selection(&self, table: &NSTableView) {
        if self.ivars().restoring.get() { return; }
        let row = table.selectedRow();
        if self.is_sidebar(table) {
            let scope = if row < 0 { None } else { self.ivars().side.borrow().get(row as usize).and_then(|r| r.scope.clone()) };
            if let Some(scope) = scope {
                self.end_scoped_search();
                self.set_view(Some(scope), None, None, false);
            }
        } else if self.is_list(table) {
            self.message_changed();
            self.forget_tags();
            let several = table.selectedRowIndexes().count() > 1;
            if several { self.ivars().read_gen.set(self.ivars().read_gen.get().wrapping_add(1)); }
            if !several { self.offer_receipt(); self.arm_mark_read(); } else { *self.ivars().receipt.borrow_mut() = None; self.show_receipt_buttons(false); }
            self.ivars().show_images.set(false);
            self.ivars().open_blocks.borrow_mut().clear();
            self.ivars().open_links.borrow_mut().clear();
            *self.ivars().open_fields.borrow_mut() = [false; 3];
            self.show_message(if row < 0 || several { None } else { Some(row as usize) });
            if several { self.set_status(&format!("{} messages selected", table.selectedRowIndexes().count())); }
        }
    }

    /// The header block shared by the Text and Rich tabs: fenced by `---` lines (like front matter), then a blank line.
    fn header_block(&self, m: &mail_core::render::Rendered, id: i64) -> String {
        let date = if m.date > 0 {
            self.ivars().date_fmt.stringFromDate(&NSDate::dateWithTimeIntervalSince1970(m.date as f64)).to_string()
        } else { String::new() };
        let open = *self.ivars().open_fields.borrow();
        let mut links = vec![];
        let mut out = String::from("---\n");
        let fields: [(&str, &[mail_core::compose::Mailbox], &str); 3] = [("From", &m.from_list, &m.from), ("To", &m.to_list, &m.to), ("Cc", &m.cc_list, &m.cc)];
        for (i, (label, list, plain)) in fields.iter().enumerate() {
            if i == 2 && m.cc.is_empty() { continue; }
            let (head, link) = recipient_line(list, plain, open[i]);
            out += &format!("{label}: {head}");
            if let Some(l) = link {
                links.push((i, out.encode_utf16().count(), l.encode_utf16().count()));
                out += &l;
            }
            out.push('\n');
        }
        *self.ivars().field_links.borrow_mut() = links;
        out += &format!("Date: {date}\nSubject: {}\n", if m.subject.is_empty() { "(no subject)" } else { &m.subject });
        if !m.attachments.is_empty() {
            let list: Vec<String> = m.attachments.iter().map(|a| format!("{} ({} KB)", a.name, a.size.div_ceil(1024))).collect();
            out += &format!("Attachments: {}\n", list.join(", "));
        }
        // the store id: short, stable, and enough to point at this exact message (Message > Copy Message ID)
        out += &format!("Id: {id}\n");
        out + "---\n\n"
    }

    /// The Text tab: headers, then the body, as ordinary text. One font, one size, no styling. Earlier messages of a reply or
    /// forward are one header line each (a link that opens the card); open cards are shown with a left rule.
    pub fn message_text(&self, row: usize) -> String { self.message_text_marked(row).map(|x| x.0).unwrap_or_default() }

    /// None while the background worker is still preparing the message (it shows it when done).
    fn message_text_marked(&self, row: usize) -> Option<(String, Vec<Mark16>, usize)> {
        let Some(r) = self.row_at(row) else { return Some((String::new(), vec![], 0)) };
        let p = self.prepared(r.id, Kind::Text)?;
        let Data::Text(Some(m)) = &p.data else { return Some(("(this message could not be read)".into(), vec![], 0)) };
        let mut out = self.header_block(m, r.id);
        let base16 = out.encode_utf16().count();
        self.ivars().hidden_history.set(0);
        let marks = vec![];
        // The Text tab prints the decoded text/plain part, lightly tidied (`render::tidy_plain`). Each URL that has something to hide is a
        // short placeholder (`<host/…>`) until it is clicked; the click shows the address in place, another click hides it again.
        self.ivars().text_links16.borrow_mut().clear();
        if m.has_plain {
            let open = self.ivars().open_links.borrow();
            let (mut cursor, mut used16) = (0usize, out.encode_utf16().count());
            for (i, l) in m.text_links.iter().enumerate() {
                let (before, span) = (&m.text_raw[cursor..l.start], &m.text_raw[l.start..l.end]);
                out += before;
                used16 += before.encode_utf16().count();
                let is_open = open.get(i).copied().unwrap_or(false);
                let shown: String = if is_open { span.to_string() } else { format!("<{}{}/…>", if l.userinfo { "⚠ " } else { "" }, l.host) };
                let len16 = shown.encode_utf16().count();
                self.ivars().text_links16.borrow_mut().push((used16, len16, i, is_open, m.text_raw[l.url.0..l.url.1].to_string()));
                out += &shown;
                used16 += len16;
                cursor = l.end;
            }
            out += &m.text_raw[cursor..];
        }
        else { out += "(This message has no plain-text part. See the Rich or Web tab.)"; }
        if m.truncated { out += "\n\n[message truncated for display]"; }
        Some((out, marks, base16))
    }

    /// Put text into a text view; header lines of earlier-message cards become links, open cards grey.
    fn set_text_marked(&self, tv: &NSTextView, text: &str, marks: &[Mark16], _head16: usize) {
        let attr = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &NSString::from_str(text));
        let total = attr.length();
        // SAFETY: attribute names are AppKit constants; each value is the type AppKit documents for it.
        unsafe {
            // monospace, so the sender's own column layout (signatures, ASCII tables, quote marks) lines up; no tab-column guessing
            attr.addAttribute_value_range(NSFontAttributeName, &*self.named_font(self.ivars().settings.borrow().mono_font.as_deref(), true, self.base_size(), false, false), NSRange::new(0, total));
            attr.addAttribute_value_range(NSForegroundColorAttributeName, &*NSColor::labelColor(), NSRange::new(0, total));
            attr.addAttribute_value_range(NSParagraphStyleAttributeName, &*self.para(), NSRange::new(0, total));
            self.apply_boost(&attr, NSRange::new(0, total));
            for m in marks {
                let r = NSRange::new(m.start, m.len);
                match m.kind {
                    PieceKind::Header(i) => {
                        if let Some(url) = NSURL::URLWithString(&NSString::from_str(&format!("mailblock:{i}"))) {
                            attr.addAttribute_value_range(NSLinkAttributeName, &url, r);
                            attr.addAttribute_value_range(NSToolTipAttributeName, &NSString::from_str("Click to open or close this earlier message"), r);
                        }
                    }
                    PieceKind::Body(_) => attr.addAttribute_value_range(NSForegroundColorAttributeName, &*NSColor::secondaryLabelColor(), r),
                    PieceKind::Head => {}
                }
            }
            self.apply_field_links(&attr);
            // collapsed links: a click shows the address, hovering shows it too; an open one hides it again on a click
            for (start, len, i, open, url) in self.ivars().text_links16.borrow().iter().filter(|(s, l, ..)| s + l <= total) {
                if let Some(link) = NSURL::URLWithString(&NSString::from_str(&format!("textlink:{i}"))) {
                    let r = NSRange::new(*start, *len);
                    let tip: String = if *open { "Click to hide the address".to_string() } else { url.chars().take(600).collect() };
                    attr.addAttribute_value_range(NSLinkAttributeName, &link, r);
                    attr.addAttribute_value_range(NSToolTipAttributeName, &NSString::from_str(&tip), r);
                }
            }
            if let Some(storage) = tv.textStorage() { storage.setAttributedString(&attr); }
        }
    }

    // ---- background preparation (multicore)

    fn kind(&self) -> Kind {
        match self.tab() {
            Tab::Text => Kind::Text,
            Tab::Rich => Kind::Rich,
            Tab::Web => Kind::Web(if self.ivars().web_clean.get() { mail_core::web::Look::Clean } else { mail_core::web::Look::Original }),
        }
    }

    fn cached(&self, id: i64, kind: Kind) -> Option<Rc<Prepared>> {
        self.ivars().prep.borrow().iter().find(|p| p.id == id && p.kind == kind).cloned()
    }

    fn store_prep(&self, p: Rc<Prepared>) {
        let mut v = self.ivars().prep.borrow_mut();
        if v.first().is_some_and(|x| x.id != p.id) { v.clear(); } // a message never changes, but only the selected one is kept
        v.push(p);
    }

    /// The prepared message, or None while a background queue computes it (`prep_done` then shows it).
    /// The UI thread only reads the raw bytes; parsing and sanitizing never block scrolling or typing.
    fn prepared(&self, id: i64, kind: Kind) -> Option<Rc<Prepared>> {
        if let Some(p) = self.cached(id, kind) { return Some(p); }
        if self.ivars().pending.borrow().contains(&(id, kind)) { return None; }
        self.ivars().pending.borrow_mut().push((id, kind));
        self.request_raw(id, kind); // the bytes are read on a loader thread; inline (tests) it is prepared before this returns
        self.cached(id, kind)
    }

    fn prep_done(&self, p: Prepared) {
        self.ivars().pending.borrow_mut().retain(|x| *x != (p.id, p.kind));
        if self.selected_message_id() != Some(p.id) { return; } // the user moved on: drop it
        let current = p.kind == self.kind();
        self.store_prep(Rc::new(p));
        if current {
            let row = self.ivars().list.get().map(|l| l.selectedRow()).filter(|r| *r >= 0).map(|r| r as usize);
            self.show_message(row);
        }
    }

    /// While the worker runs, never leave the previous message's text on screen.
    fn clear_pending_view(&self, tv: &NSTextView) { tv.setString(&NSString::from_str("")); }

    /// Run the main loop until nothing is pending (tests of the background path).
    pub fn wait_prepared(&self, secs: f64) -> bool { self.spin_until(secs, &|| self.ivars().pending.borrow().is_empty()) }

    // ---- zoom and settings

    pub fn zoom_by(&self, delta: Option<f64>) {
        let z = match delta { Some(d) => (self.ivars().zoom.get() + d).clamp(-4.0, 24.0), None => 0.0 };
        self.ivars().zoom.set(z);
        self.redraw_keep_scroll();
    }
    pub fn set_sync_prep_for_test(&self, on: bool) { self.ivars().sync_prep.set(on); }
    pub fn zoom_for_test(&self) -> f64 { self.ivars().zoom.get() }
    pub fn set_settings_for_test(&self, s: Settings) { *self.ivars().settings.borrow_mut() = s; self.redraw_keep_scroll(); }

    /// Cmd+, : create the commented template if there is no file yet, then open it.
    pub fn open_config(&self) {
        let path = Settings::path();
        if let Err(e) = Settings::ensure_file(&path) { return self.set_status(&format!("Cannot create {}: {e}", path.display())); }
        let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
        NSWorkspace::sharedWorkspace().openURL(&url);
    }

    // ---- earlier-message cards

    /// A link was activated in Text or Rich: a card header opens or closes its card, anything else goes through the link policy.
    pub fn activate_link(&self, url: &str, shown: &str) {
        if let Some(i) = url.strip_prefix("mailfield:").and_then(|n| n.parse::<usize>().ok()).filter(|i| *i < 3) {
            { let mut o = self.ivars().open_fields.borrow_mut(); o[i] = !o[i]; }
            return self.redraw_keep_scroll();
        }
        if let Some(i) = url.strip_prefix("textlink:").and_then(|n| n.parse::<usize>().ok()) { return self.toggle_text_link(i); }
        match url.strip_prefix("mailblock:").and_then(|n| n.parse::<usize>().ok()) {
            Some(i) => self.toggle_block(i),
            None => self.handle_link(url, shown),
        }
    }

    /// The fold links of the header block (`… (+N more)` / `(show less)`) as links.
    fn apply_field_links(&self, attr: &NSMutableAttributedString) {
        let total = attr.length();
        for (f, start, len) in self.ivars().field_links.borrow().iter().filter(|(_, s, l)| s + l <= total) {
            if let Some(url) = NSURL::URLWithString(&NSString::from_str(&format!("mailfield:{f}"))) {
                let r = NSRange::new(*start, *len);
                // SAFETY: NSLinkAttributeName takes an NSURL, NSToolTipAttributeName an NSString.
                unsafe {
                    attr.addAttribute_value_range(NSLinkAttributeName, &url, r);
                    attr.addAttribute_value_range(NSToolTipAttributeName, &NSString::from_str("Click to show or hide the full list"), r);
                }
            }
        }
    }

    /// Show or hide the address of the i-th collapsed link of the Text tab.
    pub fn toggle_text_link(&self, i: usize) {
        {
            let mut o = self.ivars().open_links.borrow_mut();
            if o.len() <= i { o.resize(i + 1, false); }
            o[i] = !o[i];
        }
        self.redraw_keep_scroll();
    }

    pub fn open_links_for_test(&self) -> Vec<bool> { self.ivars().open_links.borrow().clone() }

    pub fn toggle_block(&self, i: usize) {
        {
            let mut o = self.ivars().open_blocks.borrow_mut();
            if o.len() <= i { o.resize(i + 1, false); }
            o[i] = !o[i];
        }
        self.redraw_keep_scroll();
    }

    /// Open every card, or close them all when none is closed.
    pub fn toggle_all_blocks(&self) {
        let n = self.ivars().hidden_history.get();
        let any_closed = { let o = self.ivars().open_blocks.borrow(); (0..n).any(|i| !o.get(i).copied().unwrap_or(false)) };
        *self.ivars().open_blocks.borrow_mut() = vec![any_closed; n];
        self.redraw_keep_scroll();
    }

    fn redraw_keep_scroll(&self) {
        let tv = match self.tab() { Tab::Rich => self.ivars().rich.get(), _ => self.ivars().text.get() };
        let y = tv.and_then(|t| t.enclosingScrollView()).map(|sv| sv.contentView().bounds().origin.y);
        self.show_message(self.ivars().list.get().map(|l| l.selectedRow()).filter(|r| *r >= 0).map(|r| r as usize));
        if let (Some(tv), Some(y)) = (tv, y) { tv.scrollPoint(NSPoint::new(0.0, y)); }
    }

    // test hooks
    pub fn toggle_block_for_test(&self, i: usize) { self.toggle_block(i); }
    pub fn toggle_all_for_test(&self) { self.toggle_all_blocks(); }
    pub fn open_fields_for_test(&self) -> [bool; 3] { *self.ivars().open_fields.borrow() }
    pub fn open_cards_for_test(&self) -> Vec<bool> { self.ivars().open_blocks.borrow().clone() }
    /// Click the first link whose visible text contains `needle` in the Text or Rich view, exactly as the delegate would.
    pub fn follow_link_for_test(&self, tab: Tab, needle: &str) -> bool {
        let tv = if tab == Tab::Rich { self.ivars().rich.get() } else { self.ivars().text.get() };
        let Some(tv) = tv else { return false };
        let text = tv.string().to_string();
        let Some(b) = text.find(needle) else { return false };
        let idx = text[..b].encode_utf16().count();
        let Some(st) = (unsafe { tv.textStorage() }) else { return false };
        let mut range = NSRange::new(0, 0);
        let link = unsafe { st.attribute_atIndex_effectiveRange(NSLinkAttributeName, idx, &mut range) };
        let Some(link) = link else { return false };
        let url = if let Some(u) = link.downcast_ref::<NSURL>() { u.absoluteString().map(|s| s.to_string()).unwrap_or_default() } else if let Some(s) = link.downcast_ref::<NSString>() { s.to_string() } else { return false };
        self.activate_link(&url, "");
        true
    }

    // ---------------------------------------------------------------- Rich tab

    fn base_size(&self) -> f64 { (self.ivars().settings.borrow().font_size + self.ivars().zoom.get()).clamp(8.0, 60.0) }

    /// A font from a family name (None or unknown = the system font), with the traits asked for.
    fn named_font(&self, family: Option<&str>, mono: bool, size: f64, bold: bool, italic: bool) -> Retained<NSFont> {
        let named = family.and_then(|n| NSFont::fontWithName_size(&NSString::from_str(n), size));
        let mut f = match named {
            Some(f) => {
                let fm = NSFontManager::sharedFontManager(self.mtm());
                if bold { fm.convertFont_toHaveTrait(&f, NSFontTraitMask::BoldFontMask) } else { f }
            }
            None if mono => NSFont::monospacedSystemFontOfSize_weight(size, unsafe { if bold { NSFontWeightHeavy } else { NSFontWeightRegular } }),
            // bold is deliberately heavier than the system's regular bold: emphasis must stand out in one-font text
            None if bold => NSFont::systemFontOfSize_weight(size, unsafe { NSFontWeightHeavy }),
            None => NSFont::systemFontOfSize(size),
        };
        if italic { f = NSFontManager::sharedFontManager(self.mtm()).convertFont_toHaveTrait(&f, NSFontTraitMask::ItalicFontMask); }
        f
    }

    fn font_for(&self, st: &Style) -> Retained<NSFont> {
        // headings are bold at body size: structure without the sender's size scale
        let size = self.base_size();
        let bold = st.bold || st.heading > 0;
        let cfg = self.ivars().settings.borrow();
        if st.mono { return self.named_font(cfg.mono_font.as_deref(), true, size - 1.0, bold, st.italic); }
        self.named_font(cfg.text_font.as_deref(), false, size, bold, st.italic)
    }

    /// Paragraph style shared by Text, Rich and Source: line gap (Thai marks need room) and tab stops for tables.
    fn para(&self) -> Retained<NSMutableParagraphStyle> {
        let ps = NSMutableParagraphStyle::new();
        ps.setLineSpacing(self.ivars().settings.borrow().line_gap);
        ps.setDefaultTabInterval(110.0);
        ps
    }

    /// Light text on a dark background looks thin on a low-density screen: add a hair of stroke around the glyphs.
    pub fn boost_active(&self) -> bool {
        match self.ivars().settings.borrow().weight_boost {
            Boost::Off => false,
            Boost::On => true,
            Boost::Auto => {
                let dark = NSApplication::sharedApplication(self.mtm()).effectiveAppearance().name().to_string().contains("Dark");
                let scale = self.ivars().window.get().map(|w| w.backingScaleFactor()).unwrap_or(2.0);
                dark && scale < 2.0
            }
        }
    }

    /// Cells separated by tabs (a table flattened to text) line up in columns: each column's tab stop is the widest cell of
    /// that column, measured with the real fonts (Thai marks, CJK and emoji included), plus a gap. A table that would not
    /// fit in the pane keeps the default tab interval.
    fn align_tab_blocks(&self, attr: &NSMutableAttributedString, avail: f64) {
        const GAP: f64 = 18.0;
        const MAX_ROWS: usize = 4000;
        let s = attr.string().to_string();
        if !s.contains('\t') { return; }
        let mut lines: Vec<(usize, &str, bool)> = Vec::new();
        let mut at = 0usize;
        for l in s.split('\n') {
            let row = l.contains('\t') && !l.starts_with('\t') && !l.trim().is_empty();
            lines.push((at, l, row));
            at += l.encode_utf16().count() + 1;
        }
        let mut done = 0usize;
        let mut i = 0;
        while i < lines.len() && done < MAX_ROWS {
            if !lines[i].2 { i += 1; continue; }
            let mut j = i;
            while j < lines.len() && lines[j].2 { j += 1; }
            if j - i >= 2 { self.align_block(attr, &lines[i..j], avail, GAP); done += j - i; }
            i = j;
        }
    }

    fn align_block(&self, attr: &NSMutableAttributedString, rows: &[(usize, &str, bool)], avail: f64, gap: f64) {
        // cells of every row with their UTF-16 ranges
        let mut cells: Vec<Vec<NSRange>> = Vec::with_capacity(rows.len());
        for (start, line, _) in rows {
            let (mut off, mut row) = (*start, Vec::new());
            for c in line.split('\t') {
                let n = c.encode_utf16().count();
                row.push(NSRange::new(off, n));
                off += n + 1;
            }
            cells.push(row);
        }
        let ncols = cells.iter().map(|r| r.len()).max().unwrap_or(0);
        if ncols < 2 || ncols > 24 { return; }
        // numeric columns (digits, "-", %, thousands separators) are right aligned like in the sender's table
        let is_num = |t: &str| -> bool {
            let t = t.trim();
            !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || ",.%$฿()+-–—/: ".contains(c)) && (t.chars().any(|c| c.is_ascii_digit()) || t.chars().all(|c| "-–—".contains(c)))
        };
        let cell_text = |r: &NSRange| -> String { attr.attributedSubstringFromRange(*r).string().to_string() };
        let mut numeric = vec![false; ncols];
        for k in 0..ncols {
            let (mut filled, mut nums) = (0usize, 0usize);
            for row in &cells { if let Some(r) = row.get(k) { let t = cell_text(r); let t = t.trim_matches('\u{200b}'); if !t.trim().is_empty() { filled += 1; if is_num(t) { nums += 1; } } } }
            numeric[k] = filled >= 2 && nums * 100 >= filled * 60;
        }
        // width of column k: every cell for a numeric column; for others the cells that have a cell after them (a long
        // last cell of a row needs no column)
        let mut widths = vec![0.0f64; ncols];
        for row in &cells {
            for (k, r) in row.iter().enumerate() {
                if r.length == 0 { continue; }
                if k + 1 == ncols && !numeric[k] { continue; }
                if k + 1 == row.len() && !numeric[k] { continue; }
                let w = attr.attributedSubstringFromRange(*r).size().width;
                if w > widths[k] { widths[k] = w; }
            }
        }
        let base = unsafe { attr.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, rows[0].0, std::ptr::null_mut()) }
            .and_then(|p| p.downcast_ref::<NSParagraphStyle>().map(|p| p.firstLineHeadIndent())).unwrap_or(0.0);
        // column k starts at start[k]; the stop before column k puts its text there (left) or ends it at start[k] + width (right)
        let mut start = base;
        let mut tabs: Vec<Retained<NSTextTab>> = Vec::with_capacity(ncols - 1);
        let mut x = base;
        for k in 0..ncols {
            if k > 0 {
                let (align, loc) = if numeric[k] { (NSTextAlignment::Right, start + widths[k]) } else { (NSTextAlignment::Left, start) };
                x = loc;
                // SAFETY: plain alignment and location, no options dictionary entries.
                tabs.push(unsafe { NSTextTab::initWithTextAlignment_location_options(NSTextTab::alloc(), align, loc, &NSDictionary::new()) });
            }
            start += widths[k] + gap;
        }
        if x > avail * 0.85 { return; } // too wide to read as columns: leave the default tab interval
        let arr = NSArray::from_retained_slice(&tabs);
        for (ri, (start, line, _)) in rows.iter().enumerate() {
            let range = NSRange::new(*start, line.encode_utf16().count());
            let old = unsafe { attr.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, *start, std::ptr::null_mut()) };
            let ps = self.para();
            if let Some(o) = old.as_ref().and_then(|p| p.downcast_ref::<NSParagraphStyle>()) {
                ps.setFirstLineHeadIndent(o.firstLineHeadIndent());
                ps.setHeadIndent(o.headIndent());
            }
            ps.setTabStops(Some(&arr));
            // a long last cell wraps under its own column, not back at the left margin (rows that fill every column only)
            if !numeric[ncols - 1] && cells[ri].len() == ncols { ps.setHeadIndent(x); }
            // SAFETY: NSParagraphStyleAttributeName takes an NSParagraphStyle.
            unsafe { attr.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, attr.string().paragraphRangeForRange(range)); }
        }
    }

    fn text_avail_width(&self, tv: &NSTextView) -> f64 {
        // the pane, not the text view: a table wider than the pane makes the view itself wider (it scrolls sideways)
        let w = tv.enclosingScrollView().map_or(tv.frame().size.width, |s| s.contentSize().width);
        w - 2.0 * tv.textContainerInset().width - 10.0
    }

    fn apply_boost(&self, attr: &NSMutableAttributedString, range: NSRange) {
        if !self.boost_active() { return; }
        let w = self.ivars().settings.borrow().boost;
        // SAFETY: NSStrokeWidthAttributeName takes an NSNumber; negative means fill AND stroke in the text colour.
        unsafe { attr.addAttribute_value_range(NSStrokeWidthAttributeName, &NSNumber::new_f64(-w), range); }
    }

    /// Headers and styled body as one attributed string, plus how many embedded (cid) images the message has.
    /// None while the background worker is still preparing the message (it shows it when done).
    fn rich_attributed(&self, row: usize, show_images: bool) -> Option<(Retained<NSMutableAttributedString>, usize, f64)> {
        let empty = || (NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &NSString::from_str("")), 0, 0.0);
        let Some(r) = self.row_at(row) else { return Some(empty()) };
        let p = self.prepared(r.id, Kind::Rich)?;
        let Data::Rich(Some((hdr, doc0))) = &p.data else { return Some(empty()) };
        self.ivars().hidden_history.set(0);
        let (doc, card_marks) = match mail_core::quotes::compose_rich(doc0, &hdr.subject, &self.ivars().open_blocks.borrow()) {
            Some((d, c)) => { self.ivars().hidden_history.set(c.blocks); let m = marks16(&c.text, &c.pieces, 0); (d, m) }
            None => (doc0.clone(), vec![]),
        };

        let header = self.header_block(hdr, r.id);
        let head16 = header.encode_utf16().count();
        let full = format!("{header}{}", doc.text);
        let attr = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &NSString::from_str(&full));
        let total = attr.length();

        let base = self.font_for(&Style::default());
        let label = NSColor::labelColor();
        let grey = NSColor::secondaryLabelColor();
        // SAFETY (all `unsafe` blocks below): attribute names are AppKit constants; each value is the type AppKit documents for it.
        unsafe {
            attr.addAttribute_value_range(NSFontAttributeName, &base, NSRange::new(0, total));
            attr.addAttribute_value_range(NSForegroundColorAttributeName, &label, NSRange::new(0, total));
            // same paragraph style over header and body, so the line gap is identical to the Text tab
            let ps = self.para();
            attr.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, NSRange::new(0, total));
        }

        // earlier-message cards: header lines are links, open cards are grey and indented
        for m in &card_marks {
            let r = NSRange::new(head16 + m.start, m.len);
            unsafe {
                match m.kind {
                    PieceKind::Header(i) => {
                        if let Some(url) = NSURL::URLWithString(&NSString::from_str(&format!("mailblock:{i}"))) {
                            attr.addAttribute_value_range(NSLinkAttributeName, &url, r);
                            attr.addAttribute_value_range(NSToolTipAttributeName, &NSString::from_str("Click to open or close this earlier message"), r);
                        }
                    }
                    PieceKind::Body(_) => {
                        attr.addAttribute_value_range(NSForegroundColorAttributeName, &grey, r);
                        let ps = self.para();
                        ps.setFirstLineHeadIndent(14.0);
                        ps.setHeadIndent(14.0);
                        ps.setDefaultTabInterval(110.0);
                        attr.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, attr.string().paragraphRangeForRange(r));
                    }
                    PieceKind::Head => {}
                }
            }
        }

        self.apply_field_links(&attr);

        // runs: byte offsets in doc.text -> UTF-16 offsets, with one forward-moving cursor
        let (mut cb, mut cu) = (0usize, 0usize);
        let mut adv = |b: usize| { cu += doc.text[cb..b].encode_utf16().count(); cb = b; cu };
        for run in &doc.runs {
            let (u0, u1) = (adv(run.start), adv(run.end));
            let range = NSRange::new(head16 + u0, u1 - u0);
            let st = &run.style;
            unsafe {
                if st.bold || st.italic || st.mono || st.heading > 0 { attr.addAttribute_value_range(NSFontAttributeName, &self.font_for(st), range); }
                if st.underline && st.link.is_some() { attr.addAttribute_value_range(NSUnderlineStyleAttributeName, &NSNumber::new_isize(1), range); }
                if st.strike { attr.addAttribute_value_range(NSStrikethroughStyleAttributeName, &NSNumber::new_isize(1), range); }
                if st.quote > 0 { attr.addAttribute_value_range(NSForegroundColorAttributeName, &grey, range); }
                if let Some(l) = st.link {
                    let href = &doc.links[l as usize];
                    if !matches!(links::decide(href), LinkAction::Refuse(_)) {
                        if let Some(url) = NSURL::URLWithString(&NSString::from_str(href)) {
                            attr.addAttribute_value_range(NSLinkAttributeName, &url, range);
                            attr.addAttribute_value_range(NSToolTipAttributeName, &NSString::from_str(href), range);
                        }
                    }
                }
                if st.quote > 0 || st.list > 0 {
                    // paragraph indent: nesting depth of quotes and lists
                    let para = attr.string().paragraphRangeForRange(range);
                    let ps = self.para();
                    let (q, l) = (st.quote as f64, st.list as f64);
                    ps.setDefaultTabInterval(110.0);
                    // an open card is indented as a whole; list and quote nesting stacks on top of that
                    let card = if card_marks.iter().any(|m| matches!(m.kind, PieceKind::Body(_)) && head16 + m.start <= range.location && range.location < head16 + m.start + m.len) { 14.0 } else { 0.0 };
                    ps.setFirstLineHeadIndent(card + q * 16.0 + (l - 1.0).max(0.0) * 18.0);
                    ps.setHeadIndent(card + q * 16.0 + l * 18.0);
                    attr.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, para);
                }
            }
        }

        // data tables drawn as cells (only when the document has grids): styled before the image markers are replaced, whose edits move the ranges along
        let avail = self.ivars().rich.get().map_or(480.0, |t| self.text_avail_width(t));
        let container = self.apply_grids(&attr, &doc, head16, avail);

        // images: the text holds U+FFFC markers. Embedded ones are decoded only when asked; remote ones never load.
        let id = r.id;
        let is_cid = |s: &str| s.get(..4).is_some_and(|p| p.eq_ignore_ascii_case("cid:"));
        let cid_count = doc.images.iter().filter(|im| is_cid(&im.src)).count();
        let mut places: Vec<(usize, &mail_core::html_text::ImageRef)> = Vec::new();
        let (mut ib, mut iu) = (0usize, 0usize);
        for im in &doc.images { iu += doc.text[ib..im.at].encode_utf16().count(); ib = im.at; places.push((head16 + iu, im)); }
        for (pos, im) in places.into_iter().rev() {
            let range = NSRange::new(pos, 1);
            let decoded = (show_images && is_cid(&im.src)).then(|| self.cid_image(id, &im.src)).flatten().and_then(|(_, data)| {
                NSImage::initWithData(NSImage::alloc(), &NSData::with_bytes(&data))
            });
            let replacement = match decoded {
                Some(img) => {
                    let (mut w, mut h) = (img.size().width, img.size().height);
                    if w > 480.0 { h *= 480.0 / w; w = 480.0; }
                    let att = NSTextAttachment::new();
                    att.setImage(Some(&img));
                    att.setBounds(NSRect::new(NSPoint::ZERO, NSSize::new(w, h)));
                    NSAttributedString::attributedStringWithAttachment(&att)
                }
                None => {
                    let label = if is_cid(&im.src) { "[image]".to_string() } else if im.alt.is_empty() { "[remote image blocked]".to_string() } else { format!("[image: {}]", im.alt) };
                    let t = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &NSString::from_str(&label));
                    let len = t.length();
                    unsafe {
                        t.addAttribute_value_range(NSFontAttributeName, &*self.font_for(&Style::default()), NSRange::new(0, len));
                        t.addAttribute_value_range(NSForegroundColorAttributeName, &grey, NSRange::new(0, len));
                    }
                    t.into_super()
                }
            };
            attr.replaceCharactersInRange_withAttributedString(range, &replacement);
        }
        self.apply_boost(&attr, NSRange::new(0, total)); // header block included, same as Text
        Some((attr, cid_count, container))
    }

    fn show_rich(&self, row: Option<usize>) {
        let Some(tv) = self.ivars().rich.get() else { return };
        let (attr, images, container) = match row {
            Some(r) => match self.rich_attributed(r, self.ivars().show_images.get()) {
                Some(x) => x,
                None => { self.clear_pending_view(tv); return; }
            },
            None => (NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &NSString::from_str("")), 0, 0.0),
        };
        self.align_tab_blocks(&attr, self.text_avail_width(tv));
        self.set_rich_width(tv, container, self.text_avail_width(tv)); // a wide table scrolls sideways; any other message resets it
        if let Some(storage) = unsafe { tv.textStorage() } { storage.setAttributedString(&attr); }
        tv.scrollRangeToVisible(NSRange::new(0, 0));
        self.ivars().rich_images.set(images);
        self.update_images_button(images);
        self.update_history_button();
    }

    /// "Show images" appears only on the Rich tab, for a message with embedded images not yet shown.
    fn update_images_button(&self, images: usize) {
        if let Some(b) = self.ivars().images_btn.get() {
            b.setHidden(!(self.tab() == Tab::Rich && images > 0 && !self.ivars().show_images.get()));
        }
    }

    /// "Expand all" / "Collapse all" appears on the Text and Rich tabs for a message that has earlier-message cards.
    fn update_history_button(&self) {
        // the hidden count is computed while the text is built; Web folds in the page itself
        if self.tab() == Tab::Web { self.ivars().hidden_history.set(0); }
    }

    // ---------------------------------------------------------------- Copy table

    /// "Copy table" appears for a message with at least one data table, on every tab except Source.
    fn update_copy_button(&self, row: Option<usize>) {
        let tables = match (row, self.tab()) {
            (Some(r), _) => {
                let id = self.row_at(r).map(|x| x.id);
                id.and_then(|id| self.cached(id, self.kind())).map(|p| p.tables.clone()).unwrap_or_default()
            }
            _ => vec![],
        };
        if let Some(b) = self.ivars().copy_btn.get() {
            b.setHidden(tables.is_empty());
            b.setTitle(&NSString::from_str(if tables.len() > 1 { "Copy table…" } else { "Copy table" }));
        }
        *self.ivars().copy_tables.borrow_mut() = tables;
    }

    /// Menu titles for the current message's tables: spreadsheet and Markdown for each.
    pub fn copy_menu_titles(&self) -> Vec<String> {
        let t = self.ivars().copy_tables.borrow();
        let many = t.len() > 1;
        t.iter().enumerate().flat_map(|(n, tb)| {
            let what = if many { format!("Table {} ({} columns × {} rows): ", n + 1, tb.rows.first().map_or(0, |r| r.len()), tb.rows.len()) } else { String::new() };
            [format!("{what}Copy for spreadsheet"), format!("{what}Copy as Markdown")]
        }).collect()
    }

    fn pop_copy_menu(&self, button: &NSButton) {
        let menu = NSMenu::new(self.mtm());
        let target: &AnyObject = self.as_ref();
        for (i, title) in self.copy_menu_titles().iter().enumerate() {
            let item = unsafe { NSMenuItem::initWithTitle_action_keyEquivalent(self.mtm().alloc(), &NSString::from_str(title), Some(sel!(copyTableItem:)), &NSString::from_str("")) };
            item.setTag(i as NSInteger);
            unsafe { item.setTarget(Some(target)); }
            menu.addItem(&item);
        }
        let h = button.bounds().size.height;
        menu.popUpMenuPositioningItem_atLocation_inView(None, NSPoint::new(0.0, h), Some(button));
    }

    /// The tests use a private pasteboard so running them never touches the user's clipboard.
    pub fn pasteboard(&self) -> Retained<NSPasteboard> {
        if self.ivars().selftest { NSPasteboard::pasteboardWithName(&NSString::from_str("mac_mail.selftest")) } else { NSPasteboard::generalPasteboard() }
    }

    /// Message > Copy Message ID: the selected message's store id on the clipboard, so a message can be named in a few characters.
    pub fn copy_message_id(&self) -> Option<i64> {
        let id = self.selected_message_id()?;
        let pb = self.pasteboard();
        pb.clearContents();
        pb.setString_forType(&NSString::from_str(&id.to_string()), unsafe { NSPasteboardTypeString });
        self.set_status(&format!("Copied message id {id}"));
        Some(id)
    }

    pub fn copy_table(&self, index: usize, markdown: bool) {
        let Some(t) = self.ivars().copy_tables.borrow().get(index).cloned() else { return };
        let text = if markdown { t.to_markdown() } else { t.to_tsv() };
        let pb = self.pasteboard();
        pb.clearContents();
        pb.setString_forType(&NSString::from_str(&text), unsafe { NSPasteboardTypeString });
        self.set_status(&format!("Copied table ({} columns × {} rows) {}", t.rows.first().map_or(0, |r| r.len()), t.rows.len(), if markdown { "as Markdown" } else { "for a spreadsheet" }));
    }

    pub fn status_text(&self) -> String { self.ivars().footer.get().map(|f| f.0.stringValue().to_string()).unwrap_or_default() }
    /// Frames of the two footer labels (tests).
    pub fn last_properties(&self) -> String { self.ivars().last_properties.borrow().clone() }
    pub fn shown_rows(&self) -> usize { self.ivars().model.borrow().row_count() }
    pub fn footer_frames(&self) -> Vec<NSRect> { self.ivars().footer.get().map(|f| vec![f.0.frame(), f.1.frame()]).unwrap_or_default() }
    /// What the footer's right side says now.
    pub fn footer_right_text(&self) -> String { self.ivars().footer.get().map(|f| f.1.stringValue().to_string()).unwrap_or_default() }
    pub fn copy_button_visible(&self) -> bool { self.ivars().copy_btn.get().is_some_and(|b| !b.isHidden()) }

    // ---------------------------------------------------------------- Web tab

    /// Blocks every request except data: and about: (our own page and its inlined images). Compiled once, asynchronously.
    const BLOCK_RULES: &'static str = r#"[{"trigger":{"url-filter":".*"},"action":{"type":"block"}},{"trigger":{"url-filter":"^data:"},"action":{"type":"ignore-previous-rules"}},{"trigger":{"url-filter":"^about:"},"action":{"type":"ignore-previous-rules"}}]"#;

    /// Is the safety rule list ready? Starts compiling it if needed; `show_message` runs again when it is.
    fn ensure_rules(&self) -> bool {
        match self.ivars().rule_state.get() {
            2 => return true,
            1 | 3 => return false,
            _ => {}
        }
        self.ivars().rule_state.set(1);
        let Some(store) = (unsafe { WKContentRuleListStore::defaultStore(self.mtm()) }) else { self.ivars().rule_state.set(3); return false };
        let me: Retained<Controller> = unsafe { Retained::retain(self as *const Controller as *mut Controller) }.expect("self");
        let done = block2::RcBlock::new(move |list: *mut WKContentRuleList, _err: *mut NSError| {
            match unsafe { Retained::retain(list) } {
                Some(l) => {
                    *me.ivars().rule_list.borrow_mut() = Some(l);
                    me.ivars().rule_state.set(2);
                    me.show_message(me.ivars().list.get().map(|t| t.selectedRow()).filter(|r| *r >= 0).map(|r| r as usize));
                }
                None => { me.ivars().rule_state.set(3); me.set_status("⚠︎ Web view unavailable: its safety rules could not be set up"); }
            }
        });
        unsafe {
            store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
                Some(&NSString::from_str("mac_mail.block-all")), Some(&NSString::from_str(Self::BLOCK_RULES)), Some(&done));
        }
        false
    }

    fn ensure_web_view(&self) -> Option<Retained<WKWebView>> {
        if let Some(w) = self.ivars().web_view.borrow().as_ref() { return Some(w.clone()); }
        let rules = self.ivars().rule_list.borrow().clone()?; // never create a view without the rules
        let host = self.ivars().web_host.get()?;
        let mtm = self.mtm();
        let wv = unsafe {
            let cfg = WKWebViewConfiguration::new(mtm);
            cfg.setWebsiteDataStore(&WKWebsiteDataStore::nonPersistentDataStore(mtm)); // nothing is ever stored
            cfg.defaultWebpagePreferences().setAllowsContentJavaScript(false);           // no scripts from the message
            cfg.preferences().setJavaScriptCanOpenWindowsAutomatically(false);
            cfg.userContentController().addContentRuleList(&rules);                      // no network at all
            WKWebView::initWithFrame_configuration(mtm.alloc(), host.bounds(), &cfg)
        };
        unsafe { wv.setNavigationDelegate(Some(ProtocolObject::from_ref(self))); }
        // white behind and around the page too (overscroll, before the page paints), so a dark app theme never shows through
        unsafe { wv.setUnderPageBackgroundColor(Some(&NSColor::whiteColor())); }
        wv.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        host.addSubview(&wv);
        *self.ivars().web_view.borrow_mut() = Some(wv.clone());
        Some(wv)
    }

    fn release_web_view(&self) {
        if let Some(wv) = self.ivars().web_view.borrow_mut().take() {
            unsafe { wv.stopLoading(); wv.setNavigationDelegate(None); }
            wv.removeFromSuperview();
        }
    }

    pub fn set_web_clean(&self, clean: bool) {
        self.ivars().web_clean.set(clean);
        self.update_look_button();
        if self.tab() == Tab::Web { self.show_message(self.ivars().list.get().map(|l| l.selectedRow()).filter(|r| *r >= 0).map(|r| r as usize)); }
    }
    pub fn web_clean(&self) -> bool { self.ivars().web_clean.get() }

    /// The Clean/Original switch is only on the Web tab. Its title names what a click will do.
    fn update_look_button(&self) {
        if let Some(b) = self.ivars().look_btn.get() {
            b.setHidden(self.tab() != Tab::Web);
            b.setTitle(&NSString::from_str(if self.ivars().web_clean.get() { "Show original" } else { "Show clean" }));
        }
        self.layout_buttons();
    }
    pub fn look_button_visible(&self) -> bool { self.ivars().look_btn.get().is_some_and(|b| !b.isHidden()) }
    pub fn look_button_title(&self) -> String { self.ivars().look_btn.get().map(|b| b.title().to_string()).unwrap_or_default() }

    fn show_web(&self, row: Option<usize>) {
        self.update_images_button(0);
        self.update_look_button();
        let Some(row) = row else { return self.release_web_view() };
        if self.ivars().rule_state.get() == 3 { return self.set_status("⚠︎ Web view unavailable: its safety rules could not be set up"); }
        if !self.ensure_rules() { return; } // the compile callback calls us again
        let Some(wv) = self.ensure_web_view() else { return };
        let Some(r) = self.row_at(row) else { return };
        let look = if self.ivars().web_clean.get() { mail_core::web::Look::Clean } else { mail_core::web::Look::Original };
        let Some(p) = self.prepared(r.id, Kind::Web(look)) else { return };
        let page = match &p.data { Data::Web(Some(h)) => h.clone(), _ => "<p>(this message could not be read)</p>".into() };
        unsafe {
            wv.setPageZoom(self.base_size() / self.ivars().settings.borrow().font_size);
            wv.loadHTMLString_baseURL(&NSString::from_str(&page), None);
        }
    }

    // ---- Web tab test hooks
    pub fn web_view_exists(&self) -> bool { self.ivars().web_view.borrow().is_some() }
    pub fn web_loads(&self) -> u32 { self.ivars().web_loaded.get() }
    pub fn rule_state(&self) -> u8 { self.ivars().rule_state.get() }

    /// Run the main loop until `cond` holds or `secs` pass.
    pub fn spin_until(&self, secs: f64, cond: &dyn Fn() -> bool) -> bool {
        let end = std::time::Instant::now() + std::time::Duration::from_secs_f64(secs);
        while std::time::Instant::now() < end {
            if cond() { return true; }
            unsafe { NSRunLoop::currentRunLoop().runMode_beforeDate(NSDefaultRunLoopMode, &NSDate::dateWithTimeIntervalSinceNow(0.03)); }
        }
        cond()
    }

    /// Load HTML straight into the locked-down engine, BYPASSING the sanitizer. Tests use it to prove the engine layers
    /// (script switch, content security policy, network rules) hold even if the sanitizer were fooled.
    pub fn web_load_unsanitized_for_test(&self, html: &str) {
        let before = self.web_loads();
        if let Some(wv) = self.ivars().web_view.borrow().as_ref() { unsafe { wv.loadHTMLString_baseURL(&NSString::from_str(html), None); } }
        self.spin_until(8.0, &|| self.web_loads() > before);
    }

    /// Evaluate JavaScript in OUR content world (page scripts stay disabled) and return the result as text.
    pub fn web_eval(&self, js: &str) -> Option<String> {
        let wv = self.ivars().web_view.borrow().clone()?;
        let out: std::rc::Rc<RefCell<Option<String>>> = Default::default();
        let o2 = out.clone();
        let done = block2::RcBlock::new(move |res: *mut AnyObject, _e: *mut NSError| {
            let s = if res.is_null() { "null".to_string() } else { unsafe { let d: Retained<NSString> = msg_send![&*res, description]; d.to_string() } };
            *o2.borrow_mut() = Some(s);
        });
        unsafe { wv.evaluateJavaScript_completionHandler(&NSString::from_str(js), Some(&done)); }
        self.spin_until(8.0, &|| out.borrow().is_some());
        let r = out.borrow().clone();
        r
    }

    // ---------------------------------------------------------------- links

    fn link_text_at(&self, tv: &NSTextView, index: usize) -> String {
        let Some(st) = (unsafe { tv.textStorage() }) else { return String::new() };
        if index >= st.length() { return String::new(); }
        let mut range = NSRange::new(0, 0);
        let _ = unsafe { st.attribute_atIndex_effectiveRange(NSLinkAttributeName, index, &mut range) };
        st.string().substringWithRange(range).to_string()
    }

    /// Decide, confirm, then act. The dialog shows the REAL destination and warns when the visible text says otherwise.
    pub fn handle_link(&self, url: &str, shown: &str) {
        match links::decide(url) {
            LinkAction::Open { url, host } => {
                self.ivars().link_log.borrow_mut().push(format!("open:{url}"));
                if self.ivars().selftest { return; }
                let warn = links::mismatch_warning(shown, &host);
                let alert = NSAlert::new(self.mtm());
                alert.setMessageText(&NSString::from_str(if warn.is_some() { "This link may not go where it says" } else { "Open this link in your browser?" }));
                alert.setInformativeText(&NSString::from_str(&format!("{}{url}", warn.map(|w| format!("{w}\n\n")).unwrap_or_default())));
                alert.addButtonWithTitle(&NSString::from_str("Cancel"));
                alert.addButtonWithTitle(&NSString::from_str("Open"));
                if alert.runModal() == 1001 {
                    if let Some(u) = NSURL::URLWithString(&NSString::from_str(&url)) { NSWorkspace::sharedWorkspace().openURL(&u); }
                }
            }
            LinkAction::Compose { to } => {
                self.ivars().link_log.borrow_mut().push(format!("compose:{to}"));
                if !self.ivars().selftest { self.start_compose_to(&to); }
            }
            LinkAction::Refuse(why) => {
                self.ivars().link_log.borrow_mut().push(format!("refuse:{why}"));
                self.set_status(&format!("Link not opened: {why}"));
            }
        }
    }

    fn start_compose_to(&self, to: &str) {
        let Some((account, me)) = self.ivars().model.borrow().identity() else { return self.set_status("Cannot write: no outgoing mail server is set up") };
        let mut d = Draft::new(me);
        d.to = vec![Mailbox::new(to)];
        self.open_compose(d, account);
    }

    pub fn link_log(&self) -> Vec<String> { self.ivars().link_log.borrow().clone() }

    /// The Source tab: MIME structure, then the raw message.
    pub fn tab(&self) -> Tab {
        match self.ivars().tab.get() { 1 => Tab::Rich, 2 => Tab::Web, _ => Tab::Text }
    }

    pub fn set_tab(&self, tab: Tab) {

        self.ivars().tab.set(tab as usize);
        self.update_look_button();
        if let Some(seg) = self.ivars().segments.get() { seg.setSelectedSegment(tab as NSInteger); }
        if let (Some(t), Some(r), Some(w)) = (self.ivars().text_scroll.get(), self.ivars().rich_scroll.get(), self.ivars().web_host.get()) {
            t.setHidden(tab != Tab::Text);
            r.setHidden(tab != Tab::Rich);
            w.setHidden(tab != Tab::Web);
        }
        if tab != Tab::Web { self.release_web_view(); } // leaving the Web tab frees the engine's processes
        if !self.ivars().selftest { NSUserDefaults::standardUserDefaults().setInteger_forKey(tab as NSInteger, &NSString::from_str(TAB_KEY)); }
        self.show_message(self.ivars().list.get().map(|l| l.selectedRow()).filter(|r| *r >= 0).map(|r| r as usize));
    }

    /// Only the visible tab is computed. Switching tabs computes the other one on demand.
    fn show_message(&self, row: Option<usize>) {
        self.show_message_inner(row);
        self.update_copy_button(row);
        self.layout_buttons();
    }

    /// The action buttons share one row above the text. Visible ones are placed left to right at their natural width,
    /// so a longer title (or one more button) can never overlap its neighbour.
    fn layout_buttons(&self) {
        let iv = self.ivars();
        let mut x = 280.0;
        let y = iv.segments.get().map(|s| s.frame().origin.y - 2.0).unwrap_or(748.0);
        for b in [iv.look_btn.get(), iv.images_btn.get(), iv.copy_btn.get(), iv.receipt_btns.get().map(|r| &r.0), iv.receipt_btns.get().map(|r| &r.1)].into_iter().flatten() {
            if b.isHidden() { continue; }
            b.sizeToFit();
            let w = b.frame().size.width.max(60.0);
            b.setFrame(NSRect::new(NSPoint::new(x, y), NSSize::new(w, 28.0)));
            x += w + 8.0;
        }
    }

    /// Frames of the visible action buttons (for tests).
    pub fn visible_button_frames(&self) -> Vec<NSRect> {
        let iv = self.ivars();
        [iv.look_btn.get(), iv.images_btn.get(), iv.copy_btn.get(), iv.receipt_btns.get().map(|r| &r.0), iv.receipt_btns.get().map(|r| &r.1)].into_iter().flatten().filter(|b| !b.isHidden()).map(|b| b.frame()).collect()
    }

    fn show_message_inner(&self, row: Option<usize>) {
        self.ivars().field_links.borrow_mut().clear(); // set again by the header block, if this message has one
        if self.tab() == Tab::Rich { return self.show_rich(row); }
        if self.tab() == Tab::Web { return self.show_web(row); }
        self.update_images_button(0);
        self.ivars().hidden_history.set(0);
        let view = self.ivars().text.get();
        let got = match row {
            None => Some((String::new(), vec![], 0)),
            Some(r) => self.message_text_marked(r),
        };
        self.update_history_button();
        let Some(tv) = view else { return };
        let Some((text, marks, head16)) = got else { return self.clear_pending_view(tv) };
        self.set_text_marked(tv, &text, &marks, head16);
        tv.scrollRangeToVisible(NSRange::new(0, 0));
    }

    pub fn reload_list(&self) {
        if let Some(l) = self.ivars().list.get() {
            l.reloadData();
            unsafe { l.deselectAll(None) };
        }
        self.show_message(None);
    }

    pub fn selected_message_id(&self) -> Option<i64> {
        let row = self.ivars().list.get()?.selectedRow();
        if row < 0 { return None; }
        self.row_at(row as usize).map(|r| r.id)
    }

    /// Recompute the visible sidebar rows from the cached groups and keep the current scope selected.
    pub fn rebuild_side(&self) {
        let rows = flatten(&self.ivars().groups.borrow(), &self.ivars().collapsed.borrow());
        *self.ivars().side.borrow_mut() = rows;
        let Some(t) = self.ivars().sidebar.get() else { return };
        let was = self.ivars().restoring.replace(true);
        t.reloadData();
        let scope = self.ivars().model.borrow().scope().clone();
        if let Some(i) = self.ivars().side.borrow().iter().position(|r| r.scope.as_ref() == Some(&scope)) {
            t.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(i), false);
        }
        self.ivars().restoring.set(was);
    }

    /// May the user select this row? Headers no. A click on a folder's fold arrow toggles it instead of selecting.
    pub fn may_select(&self, table: &NSTableView, row: NSInteger) -> bool {
        if !self.is_sidebar(table) { return true; }
        let Some(r) = self.ivars().side.borrow().get(row.max(0) as usize).cloned() else { return false };
        if r.header { return false; }
        if r.expandable {
            if let Some(ev) = NSApplication::sharedApplication(self.mtm()).currentEvent() {
                if ev.r#type() == NSEventType::LeftMouseDown {
                    let x = table.convertPoint_fromView(ev.locationInWindow(), None).x - table.frameOfCellAtColumn_row(0, row).origin.x;
                    if hits_triangle(r.level, x) {
                        // After this click is handled: the rows change under the table, so not from inside its own callback.
                        crate::sync_bridge::on_main(move |c| c.toggle_side(row));
                        return false;
                    }
                }
            }
        }
        r.scope.is_some() // a container (`\\Noselect`) holds no messages: it folds, it does not select
    }

    /// An arrow key in the sidebar (see `model::arrow_move`). True when it did something.
    pub fn side_key(&self, key: crate::model::Arrow) -> bool {
        use crate::model::KeyMove;
        let Some(t) = self.ivars().sidebar.get() else { return false };
        let sel = usize::try_from(t.selectedRow()).ok();
        let act = crate::model::arrow_move(&self.ivars().side.borrow(), sel, key);
        match act {
            KeyMove::Expand(i) | KeyMove::Collapse(i) => { self.toggle_side(i as NSInteger); true }
            KeyMove::Select(i) => {
                t.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(i), false);
                t.scrollRowToVisible(i as NSInteger);
                true
            }
            KeyMove::Nothing => false,
        }
    }

    pub fn tooltip_text(&self, row: NSInteger) -> Option<String> {
        self.ivars().side.borrow().get(usize::try_from(row).ok()?).and_then(crate::model::side_tooltip)
    }

    fn tooltip_for(&self, table: &NSTableView, row: NSInteger) -> Option<Retained<NSString>> {
        if !self.is_sidebar(table) { return None; }
        self.tooltip_text(row).map(|t| NSString::from_str(&t))
    }

    fn type_select_for(&self, table: &NSTableView, row: NSInteger) -> Option<Retained<NSString>> {
        if !self.is_sidebar(table) { return None; }
        self.type_select_text(row).map(|t| NSString::from_str(&t))
    }

    /// What typing a few letters in the sidebar matches: the folder's name. Headings are not matched.
    pub fn type_select_text(&self, row: NSInteger) -> Option<String> {
        self.ivars().side.borrow().get(usize::try_from(row).ok()?).filter(|r| !r.header).map(|r| r.title.clone())
    }

    /// Fold or unfold the sidebar folder at `row` (no-op for leaves and headers).
    pub fn toggle_side(&self, row: NSInteger) {
        let key = self.ivars().side.borrow().get(row.max(0) as usize).filter(|r| row >= 0 && r.expandable).map(|r| r.key.clone());
        let Some(key) = key else { return };
        { let mut c = self.ivars().collapsed.borrow_mut(); if !c.remove(&key) { c.insert(key); } }
        self.rebuild_side();
    }

    /// The name cell of one sidebar row: disclosure triangle, role icon, title and sync mark. The unread count is its own column.
    pub fn side_label(&self, r: &SideRow) -> Retained<NSAttributedString> {
        let sym = match (&r.scope, r.role) {
            (Some(Scope::Unread), _) => "envelope.badge",
            (Some(Scope::Flagged), _) => "flag",
            (_, Role::Inbox) => "tray", (_, Role::Drafts) => "doc", (_, Role::Sent) => "paperplane", (_, Role::Junk) => "xmark.bin",
            (_, Role::Trash) => "trash", (_, Role::Archive) => "archivebox", (_, Role::AllMail) => "tray.full",
            (_, Role::Outbox) => "tray.and.arrow.up", (_, Role::Account) => "person.crop.circle", _ => "folder",
        };
        let out = NSMutableAttributedString::new();
        // The triangle (or nothing) is followed by a TAB to a fixed column, so the icon starts at the same x on every row of a level,
        // whether or not the row has children. (Padding with spaces drifted: a space pair is wider than "▸ ".)
        let tri = if r.expandable { if r.expanded { "▾\t" } else { "▸\t" } } else { "\t" };
        out.appendAttributedString(&NSAttributedString::from_nsstring(&NSString::from_str(tri)));
        if let Some(img) = NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(sym), None) {
            let att = NSTextAttachment::new();
            att.setImage(Some(&img));
            out.appendAttributedString(&NSAttributedString::attributedStringWithAttachment(&att));
        }
        let mark = match self.sync_mark(r) { "" => String::new(), g => format!(" {g}") };
        out.appendAttributedString(&NSAttributedString::from_nsstring(&NSString::from_str(&format!("\t{}{mark}", r.title))));
        let len = out.length();
        if r.scope.is_none() {
            // a container that cannot hold messages is greyed out
            // SAFETY: NSForegroundColorAttributeName takes an NSColor.
            unsafe { out.addAttribute_value_range(NSForegroundColorAttributeName, &*NSColor::tertiaryLabelColor(), NSRange::new(0, len)); }
        }
        let ps = NSMutableParagraphStyle::new();
        ps.setFirstLineHeadIndent(14.0 * r.level as f64);
        ps.setHeadIndent(14.0 * r.level as f64);
        ps.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        // SAFETY: plain alignment and location, no options.
        let (icon, title) = unsafe { (
            NSTextTab::initWithTextAlignment_location_options(NSTextTab::alloc(), NSTextAlignment::Left, icon_column(r.level), &NSDictionary::new()),
            NSTextTab::initWithTextAlignment_location_options(NSTextTab::alloc(), NSTextAlignment::Left, title_column(r.level), &NSDictionary::new()),
        ) };
        ps.setTabStops(Some(&NSArray::from_retained_slice(&[icon, title])));
        ps.setAlignment(NSTextAlignment::Left);
        // AppKit's own "tighten spacing to avoid truncation" misjudges a tabbed line and spreads or squeezes the glyphs, differently per row and width
        ps.setAllowsDefaultTighteningForTruncation(false);
        // SAFETY: NSParagraphStyleAttributeName takes an NSParagraphStyle.
        unsafe { out.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, NSRange::new(0, len)); }
        out.into_super()
    }

    pub fn set_badge(&self, unread: i64) {
        let label = (unread > 0).then(|| NSString::from_str(&unread.to_string()));
        NSApplication::sharedApplication(self.mtm()).dockTile().setBadgeLabel(label.as_deref());
    }

    /// Short sync status in the footer, left side.
    pub fn set_status(&self, text: &str) {
        if let Some(f) = self.ivars().footer.get() { f.0.setStringValue(&NSString::from_str(text)); f.0.setToolTip(Some(&NSString::from_str(text))); }
    }

    /// What the list shows (message count, unread), right side of the footer. Called when a view or the sidebar arrives.
    pub fn update_footer(&self) {
        let Some(f) = self.ivars().footer.get() else { return };
        let iv = self.ivars();
        let text = {
            let m = iv.model.borrow();
            let (scope, q) = m.shown();
            let searching = !q.trim().is_empty();
            let unread = crate::footer::unread_for(&iv.groups.borrow(), scope);
            crate::footer::right(m.row_count(), unread, searching)
        };
        f.1.setStringValue(&NSString::from_str(&text));
    }

    // ---------------------------------------------------------------- compose

    /// `None` = new message; `Some(all)` = reply (to all) to the selected message.
    pub fn start_compose(&self, reply: Option<bool>) {
        let Some((account, me)) = self.ivars().model.borrow().identity() else {
            self.set_status("Cannot write: no outgoing mail server is set up for any account");
            return;
        };
        let draft = match reply {
            None => Draft::new(me),
            Some(all) => {
                let Some(id) = self.selected_message_id() else { return self.set_status("Select a message to reply to") };
                return self.request_reply(id, all, me, account); // read and built in the background; the window opens when it is ready
            }
        };
        self.open_compose(draft, account);
    }

    pub fn open_compose(&self, d: Draft, account: String) {
        if let Some(c) = self.ivars().compose.borrow().as_ref() { c.window.makeKeyAndOrderFront(None); return; } // one at a time
        let mtm = self.mtm();
        let frame = NSRect::new(NSPoint::new(200.0, 160.0), NSSize::new(680.0, 540.0));
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable;
        let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(mtm.alloc(), frame, style, NSBackingStoreType::Buffered, false) };
        window.setTitle(&NSString::from_str(if d.in_reply_to.is_some() { "Reply" } else { "New Message" }));
        unsafe { window.setReleasedWhenClosed(false) };
        let content = window.contentView().expect("content view");
        let top = frame.size.height;

        let field = |y: f64, label: &str, text: &str| {
            let l = NSTextField::labelWithString(&NSString::from_str(label), mtm);
            l.setFrame(NSRect::new(NSPoint::new(12.0, y), NSSize::new(60.0, 22.0)));
            l.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
            let f = NSTextField::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::new(76.0, y), NSSize::new(frame.size.width - 88.0, 24.0)));
            f.setStringValue(&NSString::from_str(text));
            f.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
            content.addSubview(&l);
            content.addSubview(&f);
            f
        };
        let to = field(top - 36.0, "To:", &compose::format_mailboxes(&d.to));
        let cc = field(top - 68.0, "Cc:", &compose::format_mailboxes(&d.cc));
        let subject = field(top - 100.0, "Subject:", &d.subject);

        let scroll = NSTextView::scrollableTextView(mtm);
        let body: Retained<NSTextView> = unsafe { Retained::cast_unchecked(scroll.documentView().expect("text view")) };
        body.setRichText(false);
        body.setFont(Some(&*NSFont::systemFontOfSize(13.0)));
        body.setTextContainerInset(NSSize::new(8.0, 8.0));
        // Autocorrect would silently rewrite plain-text mail: smart quotes, dashes, replacements, links.
        body.setAutomaticQuoteSubstitutionEnabled(false);
        body.setAutomaticDashSubstitutionEnabled(false);
        body.setAutomaticTextReplacementEnabled(false);
        body.setAutomaticSpellingCorrectionEnabled(false);
        body.setAutomaticLinkDetectionEnabled(false);
        body.setString(&NSString::from_str(&d.body));
        body.setSelectedRange(NSRange::new(0, 0));
        scroll.setFrame(NSRect::new(NSPoint::new(0.0, 52.0), NSSize::new(frame.size.width, top - 116.0 - 52.0)));
        scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        content.addSubview(&scroll);

        let target: &AnyObject = self.as_ref();
        let send = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str("Send"), Some(target), Some(sel!(sendCompose:)), mtm) };
        send.setKeyEquivalent(&NSString::from_str("\r"));
        send.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
        send.setFrame(NSRect::new(NSPoint::new(frame.size.width - 92.0, 12.0), NSSize::new(80.0, 28.0)));
        send.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
        let cancel = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str("Cancel"), Some(target), Some(sel!(cancelCompose:)), mtm) };
        cancel.setFrame(NSRect::new(NSPoint::new(frame.size.width - 180.0, 12.0), NSSize::new(80.0, 28.0)));
        cancel.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinXMargin);
        content.addSubview(&send);
        content.addSubview(&cancel);

        window.makeKeyAndOrderFront(None);
        window.makeFirstResponder(Some(if d.to.is_empty() { &*to as &NSResponder } else { &*body as &NSResponder }));
        *self.ivars().compose.borrow_mut() = Some(Compose {
            window, to, cc, subject, body, account, from: d.from.clone(), in_reply_to: d.in_reply_to.clone(), references: d.references.clone(),
        });
    }

    fn close_compose(&self) {
        if let Some(c) = self.ivars().compose.borrow_mut().take() { c.window.orderOut(None); }
    }

    fn compose_warning(&self, text: &str) {
        if let Some(c) = self.ivars().compose.borrow().as_ref() { c.window.setSubtitle(&NSString::from_str(text)); }
    }

    /// Turn the window's contents into a message and put it in the outbox. On any problem the window stays open
    /// with the text intact and a warning; it closes only after the message is safely stored.
    pub fn do_send(&self) -> bool {
        let built = {
            let guard = self.ivars().compose.borrow();
            let Some(c) = guard.as_ref() else { return false };
            let parse = |f: &NSTextField| compose::parse_mailboxes(&f.stringValue().to_string());
            let (to, cc) = match (parse(&c.to), parse(&c.cc)) {
                (Ok(t), Ok(c)) => (t, c),
                (Err(e), _) | (_, Err(e)) => { drop(guard); self.compose_warning(&format!("⚠︎ {e}")); return false; }
            };
            let mut d = Draft::new(c.from.clone());
            d.to = to;
            d.cc = cc;
            d.subject = c.subject.stringValue().to_string();
            d.body = c.body.string().to_string();
            d.in_reply_to = c.in_reply_to.clone();
            d.references = c.references.clone();
            (d, c.account.clone())
        };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.as_secs() as i64).unwrap_or(0);
        // Release the model borrow BEFORE acting on the result: refresh_all needs to borrow it mutably.
        let queued = self.ivars().model.borrow().queue(&built.0, &built.1, now);
        match queued {
            Ok(_) => {
                self.close_compose();
                crate::sync_bridge::notify_outbox();
                self.set_status("Sending…");
                self.refresh_all();
                true
            }
            Err(e) => { self.compose_warning(&format!("⚠︎ {e}")); false }
        }
    }

    /// (kind, text/title, x, y, w, h) for every control in the compose window, for layout checks.
    pub fn compose_layout(&self) -> Vec<(String, String, f64, f64, f64, f64)> {
        let g = self.ivars().compose.borrow();
        let Some(c) = g.as_ref() else { return vec![] };
        let Some(v) = c.window.contentView() else { return vec![] };
        let b = v.bounds();
        let mut out = vec![("content".to_string(), String::new(), 0.0, 0.0, b.size.width, b.size.height)];
        for sv in v.subviews().iter() {
            let f = sv.frame();
            let kind = if sv.downcast_ref::<NSButton>().is_some() { "button" } else if sv.downcast_ref::<NSTextField>().is_some() { "field" } else { "other" };
            let text = if let Some(b) = sv.downcast_ref::<NSButton>() { b.title().to_string() } else if let Some(t) = sv.downcast_ref::<NSTextField>() { t.stringValue().to_string() } else { String::new() };
            out.push((kind.into(), text, f.origin.x, f.origin.y, f.size.width, f.size.height));
        }
        out
    }

    /// Snapshots only: draw in light appearance so dark-mode (white) text is visible on the transparent export background.
    pub fn compose_force_light(&self) {
        if let Some(c) = self.ivars().compose.borrow().as_ref() {
            c.window.setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua }).as_deref());
        }
    }

    // test hooks
    // ---- Rich tab test helpers
    /// Scroll the Rich view so the first occurrence of `needle` is visible (snapshots of tables far down a message).
    pub fn scroll_rich_to(&self, needle: &str) {
        let (Some(tv), Some(i)) = (self.ivars().rich.get(), self.rich_index_of(needle)) else { return };
        // SAFETY: the layout manager and container belong to this view; the range is inside the text.
        unsafe {
            let (Some(lm), Some(cont)) = (tv.layoutManager(), tv.textContainer()) else { return };
            lm.ensureLayoutForTextContainer(&cont); // positions are lazy: lay everything out first
            let g = lm.glyphRangeForCharacterRange_actualCharacterRange(NSRange::new(i, 1), std::ptr::null_mut());
            let r = lm.boundingRectForGlyphRange_inTextContainer(g, &cont);
            tv.scrollPoint(NSPoint::new(0.0, (r.origin.y - 30.0).max(0.0)));
        }
    }

    pub fn rich_string(&self) -> String { self.ivars().rich.get().map(|t| t.string().to_string()).unwrap_or_default() }

    fn rich_index_of(&self, needle: &str) -> Option<usize> {
        let tv = self.ivars().rich.get()?;
        let r = tv.string().rangeOfString(&NSString::from_str(needle));
        (r.location != NSNotFound as usize).then_some(r.location)
    }

    /// (bold, italic, point size) of the font at the first occurrence of `needle` in the Rich view.
    pub fn rich_font_at(&self, needle: &str) -> Option<(bool, bool, f64)> {
        let st = unsafe { self.ivars().rich.get()?.textStorage() }?;
        let i = self.rich_index_of(needle)?;
        let mut range = NSRange::new(0, 0);
        let obj = unsafe { st.attribute_atIndex_effectiveRange(NSFontAttributeName, i, &mut range) }?;
        let font = obj.downcast_ref::<NSFont>()?;
        let t = NSFontManager::sharedFontManager(self.mtm()).traitsOfFont(font);
        Some((t.contains(NSFontTraitMask::BoldFontMask), t.contains(NSFontTraitMask::ItalicFontMask), font.pointSize()))
    }

    pub fn rich_font_name_at(&self, needle: &str) -> Option<String> {
        let st = unsafe { self.ivars().rich.get()?.textStorage() }?;
        let i = self.rich_index_of(needle)?;
        let mut range = NSRange::new(0, 0);
        let obj = unsafe { st.attribute_atIndex_effectiveRange(NSFontAttributeName, i, &mut range) }?;
        Some(obj.downcast_ref::<NSFont>()?.fontName().to_string())
    }

    pub fn rich_link_at(&self, needle: &str) -> Option<String> {
        let st = unsafe { self.ivars().rich.get()?.textStorage() }?;
        let i = self.rich_index_of(needle)?;
        let mut range = NSRange::new(0, 0);
        let obj = unsafe { st.attribute_atIndex_effectiveRange(NSLinkAttributeName, i, &mut range) }?;
        obj.downcast_ref::<NSURL>().and_then(|u| u.absoluteString()).map(|s| s.to_string())
    }

    /// Point size and colour-is-secondary of the first character of the Text / Rich view (the header block).
    pub fn header_style_for_test(&self, tab: Tab) -> Option<(f64, bool)> {
        let tv = if tab == Tab::Rich { self.ivars().rich.get()? } else { self.ivars().text.get()? };
        let st = unsafe { tv.textStorage() }?;
        let mut range = NSRange::new(0, 0);
        let f = unsafe { st.attribute_atIndex_effectiveRange(NSFontAttributeName, 4, &mut range) }?;
        let size = f.downcast_ref::<NSFont>()?.pointSize();
        let c = unsafe { st.attribute_atIndex_effectiveRange(NSForegroundColorAttributeName, 4, &mut range) }?;
        let grey = NSColor::secondaryLabelColor();
        Some((size, c.downcast_ref::<NSColor>().is_some_and(|c| c.isEqual(Some(&grey)))))
    }

    /// (first-line indent, head indent) of the paragraph holding `needle` in the Rich view.
    pub fn rich_indent_at(&self, needle: &str) -> Option<(f64, f64)> {
        let st = unsafe { self.ivars().rich.get()?.textStorage() }?;
        let i = self.rich_index_of(needle)?;
        let mut range = NSRange::new(0, 0);
        let obj = unsafe { st.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, i, &mut range) }?;
        let ps = obj.downcast_ref::<NSParagraphStyle>()?;
        Some((ps.firstLineHeadIndent(), ps.headIndent()))
    }

    /// (font name, point size, line spacing, stroke width) at UTF-16 index `at` of the Text / Rich / Source view.
    pub fn style_at_for_test(&self, tab: Tab, at: usize) -> Option<(String, f64, f64, f64)> {
        let tv = match tab { Tab::Rich => self.ivars().rich.get()?, _ => self.ivars().text.get()? };
        let st = unsafe { tv.textStorage() }?;
        if at >= st.length() { return None; }
        let mut r = NSRange::new(0, 0);
        let f = unsafe { st.attribute_atIndex_effectiveRange(NSFontAttributeName, at, &mut r) }?;
        let f = f.downcast_ref::<NSFont>()?;
        let ls = unsafe { st.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, at, &mut r) }.and_then(|p| p.downcast_ref::<NSParagraphStyle>().map(|p| p.lineSpacing())).unwrap_or(-1.0);
        let sw = unsafe { st.attribute_atIndex_effectiveRange(NSStrokeWidthAttributeName, at, &mut r) }.and_then(|n| n.downcast_ref::<NSNumber>().map(|n| n.doubleValue())).unwrap_or(0.0);
        Some((f.fontName().to_string(), f.pointSize(), ls, sw))
    }

    /// Widths that decide wrapping, for one tab (diagnostics).
    pub fn layout_report(&self, tab: Tab) -> String {
        if tab == Tab::Web {
            let js = "(function(){var d=document.documentElement,b=document.body;var w=0,el='';var all=b.getElementsByTagName('*');for(var i=0;i<all.length;i++){var r=all[i].getBoundingClientRect();if(r.right>w){w=r.right;el=all[i].tagName+'.'+(all[i].className||'')+' w='+Math.round(r.width)}}return 'viewport='+window.innerWidth+' scrollWidth='+d.scrollWidth+' bodyWidth='+b.getBoundingClientRect().width+' rightmost='+Math.round(w)+' by '+el;})()";
            return self.web_eval(js).unwrap_or_else(|| "(no web view)".into());
        }
        let tv = if tab == Tab::Rich { self.ivars().rich.get() } else { self.ivars().text.get() };
        let Some(tv) = tv else { return String::new() };
        let sv = tv.enclosingScrollView();
        let (frame, cont) = (tv.frame().size.width, unsafe { tv.textContainer() });
        let used = match (unsafe { tv.layoutManager() }, cont.as_ref()) { (Some(lm), Some(c)) => lm.usedRectForTextContainer(c).size.width, _ => -1.0 };
        let (cw, pad, tracks) = cont.as_ref().map(|c| (c.containerSize().width, c.lineFragmentPadding(), c.widthTracksTextView())).unwrap_or((-1.0, -1.0, false));
        let inset = tv.textContainerInset().width;
        format!("scrollview={} textview={} container={} padding={} inset={} widthTracksTextView={} horizontallyResizable={} usedWidth={:.0} horizontalScroller={}",
            sv.as_ref().map(|s| s.frame().size.width).unwrap_or(-1.0), frame, cw, pad, inset, tracks, tv.isHorizontallyResizable(), used, sv.map(|s| s.hasHorizontalScroller()).unwrap_or(false))
    }

    /// Tab stop locations of the paragraph holding `needle`, and the x position where `needle` is drawn.
    pub fn tab_layout_for_test(&self, tab: Tab, needle: &str) -> Option<(Vec<f64>, f64)> {
        let tv = if tab == Tab::Rich { self.ivars().rich.get()? } else { self.ivars().text.get()? };
        let st = unsafe { tv.textStorage() }?;
        let text = tv.string().to_string();
        let b = text.find(needle)?;
        let i = text[..b].encode_utf16().count();
        let ps = unsafe { st.attribute_atIndex_effectiveRange(NSParagraphStyleAttributeName, i, std::ptr::null_mut()) }?;
        let stops: Vec<f64> = ps.downcast_ref::<NSParagraphStyle>()?.tabStops().iter().map(|t| t.location()).collect();
        let lm = unsafe { tv.layoutManager() }?;
        let cont = unsafe { tv.textContainer() }?;
        lm.ensureLayoutForTextContainer(&cont); // glyph positions are lazy: lay everything out before reading them
        // SAFETY: a null actual-range pointer is allowed; the range is inside the text.
        let g = unsafe { lm.glyphRangeForCharacterRange_actualCharacterRange(NSRange::new(i, 1), std::ptr::null_mut()) };
        // the glyph's pen position (a bounding box would include side bearings and shift for Thai clusters)
        let x = lm.locationForGlyphAtIndex(g.location).x;
        Some((stops, x))
    }

    /// Right edge (x) of the first occurrence of `needle` in the Text / Rich view, from the laid-out glyphs.
    pub fn right_edge_for_test(&self, tab: Tab, needle: &str) -> Option<f64> {
        let tv = if tab == Tab::Rich { self.ivars().rich.get()? } else { self.ivars().text.get()? };
        let text = tv.string().to_string();
        let b = text.find(needle)?;
        let (i, n) = (text[..b].encode_utf16().count(), needle.encode_utf16().count());
        let lm = unsafe { tv.layoutManager() }?;
        let cont = unsafe { tv.textContainer() }?;
        lm.ensureLayoutForTextContainer(&cont);
        // SAFETY: a null actual-range pointer is allowed; the range is inside the text.
        let g = unsafe { lm.glyphRangeForCharacterRange_actualCharacterRange(NSRange::new(i, n), std::ptr::null_mut()) };
        let r = lm.boundingRectForGlyphRange_inTextContainer(g, &cont);
        Some(r.origin.x + r.size.width)
    }

    /// Do the action buttons sit on the same row as the tab control?
    pub fn buttons_on_tab_row(&self) -> bool {
        let Some(seg) = self.ivars().segments.get() else { return false };
        let mid = seg.frame().origin.y + seg.frame().size.height / 2.0;
        self.visible_button_frames().iter().all(|f| (f.origin.y + f.size.height / 2.0 - mid).abs() < 3.0)
    }

    pub fn images_button_visible(&self) -> bool { self.ivars().images_btn.get().is_some_and(|b| !b.isHidden()) }
    pub fn show_images_for_test(&self) { self.ivars().show_images.set(true); self.show_message(self.ivars().list.get().map(|l| l.selectedRow()).filter(|r| *r >= 0).map(|r| r as usize)); }
    pub fn rich_visible(&self) -> bool { self.ivars().rich_scroll.get().is_some_and(|s| !s.isHidden()) }

    /// Is every character in this tab's text view drawn with the same attributes (one run: same font, size, colour)?
    pub fn tab_is_single_style(&self, tab: Tab) -> bool {
        let tv = self.ivars().text.get();
        let Some(storage) = tv.and_then(|t| unsafe { t.textStorage() }) else { return false };
        let len = storage.length();
        if len == 0 { return true; }
        let mut range = NSRange::new(0, 0);
        let _ = unsafe { storage.attributesAtIndex_effectiveRange(0, &mut range) };
        if range.length == len { return true; }
        // Text: the small grey header block is its own run (same as Rich); everything after it must be one run
        let s = storage.string().to_string();
        let Some(end) = (tab == Tab::Text).then(|| s.match_indices("---\n").nth(1).map(|(i, _)| s[..i + 4].encode_utf16().count())).flatten() else { return false };
        let _ = unsafe { storage.attributesAtIndex_effectiveRange(len - 1, &mut range) };
        range.location <= end + 2 && range.location + range.length == len
    }
    pub fn tab_view_text(&self, tab: Tab) -> String {
        let tv = match tab { Tab::Rich => self.ivars().rich.get(), _ => self.ivars().text.get() };
        tv.map(|t| t.string().to_string()).unwrap_or_default()
    }
    pub fn tab_enabled(&self, i: isize) -> bool { self.ivars().segments.get().map(|s| s.isEnabledForSegment(i)).unwrap_or(false) }
    pub fn tab_visible(&self, tab: Tab) -> bool {
        let sc = match tab { Tab::Rich => self.ivars().rich_scroll.get(), _ => self.ivars().text_scroll.get() };
        sc.map(|s| !s.isHidden()).unwrap_or(false)
    }

    pub fn compose_content_view(&self) -> Option<Retained<NSView>> { self.ivars().compose.borrow().as_ref().and_then(|c| c.window.contentView()) }
    pub fn cancel_compose_for_test(&self) { self.close_compose(); }
    pub fn compose_open(&self) -> bool { self.ivars().compose.borrow().is_some() }
    pub fn compose_set(&self, to: &str, cc: &str, subject: &str, body: &str) {
        if let Some(c) = self.ivars().compose.borrow().as_ref() {
            c.to.setStringValue(&NSString::from_str(to));
            c.cc.setStringValue(&NSString::from_str(cc));
            c.subject.setStringValue(&NSString::from_str(subject));
            c.body.setString(&NSString::from_str(body));
        }
    }
    pub fn compose_fields(&self) -> Option<(String, String, String, String)> {
        let g = self.ivars().compose.borrow();
        let c = g.as_ref()?;
        Some((c.to.stringValue().to_string(), c.cc.stringValue().to_string(), c.subject.stringValue().to_string(), c.body.string().to_string()))
    }
    pub fn compose_warning_text(&self) -> String {
        self.ivars().compose.borrow().as_ref().map(|c| c.window.subtitle().to_string()).unwrap_or_default()
    }
    pub fn model_queue_len(&self) -> usize { self.ivars().model.borrow().outbox_len() }

    // ---------------------------------------------------------------- window

    fn build_window(&self) {
        let mtm = self.mtm();
        let frame = NSRect::new(NSPoint::new(120.0, 120.0), NSSize::new(1240.0, 780.0));
        let style = NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Miniaturizable | NSWindowStyleMask::Resizable;
        let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(mtm.alloc(), frame, style, NSBackingStoreType::Buffered, false) };
        window.setTitle(&NSString::from_str("mMail"));
        // tests and snapshots neither read nor write the saved window and pane sizes (their layout checks assume the built-in sizes)
        let remember = !self.ivars().selftest && self.ivars().snapshot.is_none();
        if remember { window.setFrameAutosaveName(&NSString::from_str("MainWindow")); }
        unsafe { window.setReleasedWhenClosed(false) };

        let sidebar = self.make_table(mtm, &[("name", "Mailboxes", 160.0), ("count", "", SIDE_COUNT_WIDTH)], false);
        sidebar.setStyle(NSTableViewStyle::SourceList);
        let list = self.make_table(mtm, &[("dot", "", DOT_WIDTH), ("mark", "", MARK_WIDTH), ("from", "From", 135.0), ("subject", "Subject", 225.0), ("date", "Date", 105.0)], true);
        let list_scroll = Self::scroll(mtm, &list);
        // right-click on a row: Mark as Read / Mark as Unread (filled for the clicked row)
        {
            let menu = NSMenu::new(mtm);
            menu.setDelegate(Some(ProtocolObject::from_ref(self)));
            // SAFETY: a plain NSMenu whose delegate is this controller, which outlives the table.
            unsafe { list.setMenu(Some(&menu)); }
        }

        // search field above the list
        let search = NSSearchField::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::new(8.0, 0.0), NSSize::new(300.0, 24.0)));
        unsafe {
            search.setPlaceholderString(Some(&NSString::from_str("Search mail")));
            search.setTarget(Some(self));
            search.setAction(Some(sel!(searchChanged:)));
            search.setSendsSearchStringImmediately(true);
            search.setSendsWholeSearchString(false);
        }
        let mid = NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(760.0, 780.0)));
        search.setFrame(NSRect::new(NSPoint::new(8.0, 750.0), NSSize::new(744.0, 24.0)));
        search.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin);
        list_scroll.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(760.0, 744.0)));
        list_scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        mid.addSubview(&search);
        mid.addSubview(&list_scroll);

        // reading pane: tabs above two plain text views. Same font and size everywhere; no special styling.
        let body_font = self.font_for(&Style::default());
        let make_text = |font: &NSFont| {
            let scroll = NSTextView::scrollableTextView(mtm);
            let tv: Retained<NSTextView> = unsafe { Retained::cast_unchecked(scroll.documentView().expect("text view")) };
            tv.setEditable(false);
            tv.setSelectable(true);
            tv.setRichText(false);
            tv.setFont(Some(font));
            tv.setTextContainerInset(NSSize::new(12.0, 10.0));
            tv.setAutomaticLinkDetectionEnabled(false);
            scroll.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
            (scroll, tv)
        };
        let (text_scroll, text) = make_text(&body_font);
        text.setDelegate(Some(ProtocolObject::from_ref(self)));
        let (rich_scroll, rich) = make_text(&body_font);
        rich_scroll.setHidden(true);
        rich.setDelegate(Some(ProtocolObject::from_ref(self)));
        rich.setAutomaticLinkDetectionEnabled(false);

        let reading = NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 780.0)));
        let labels: Vec<Retained<NSString>> = TAB_LABELS.iter().map(|l| NSString::from_str(l)).collect();
        let target: &AnyObject = self.as_ref();
        let seg = unsafe {
            NSSegmentedControl::segmentedControlWithLabels_trackingMode_target_action(
                &NSArray::from_retained_slice(&labels), NSSegmentSwitchTracking::SelectOne, Some(target), Some(sel!(tabChanged:)), mtm)
        };
        seg.setFrame(NSRect::new(NSPoint::new(10.0, 750.0), NSSize::new(260.0, 24.0)));
        seg.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        seg.setSelectedSegment(0);
        let web_host = NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 740.0)));
        web_host.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        web_host.setHidden(true);
        reading.addSubview(&web_host);
        let _ = self.ivars().web_host.set(web_host);
        for sc in [&text_scroll, &rich_scroll] { sc.setFrame(NSRect::new(NSPoint::ZERO, NSSize::new(480.0, 740.0))); reading.addSubview(sc); }
        reading.addSubview(&seg);
        let images_btn = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str("Show images"), Some(target), Some(sel!(showImages:)), mtm) };
        images_btn.setFrame(NSRect::new(NSPoint::new(280.0, 748.0), NSSize::new(110.0, 28.0)));
        images_btn.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        images_btn.setHidden(true);
        reading.addSubview(&images_btn);
        let _ = self.ivars().images_btn.set(images_btn);
        let look_btn = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str("Show original"), Some(target), Some(sel!(toggleLook:)), mtm) };
        look_btn.setFrame(NSRect::new(NSPoint::new(280.0, 748.0), NSSize::new(130.0, 28.0)));
        look_btn.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        look_btn.setHidden(true);
        reading.addSubview(&look_btn);
        let _ = self.ivars().look_btn.set(look_btn);
        let copy_btn = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str("Copy table"), Some(target), Some(sel!(copyTable:)), mtm) };
        copy_btn.setFrame(NSRect::new(NSPoint::new(400.0, 748.0), NSSize::new(120.0, 28.0)));
        copy_btn.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
        copy_btn.setHidden(true);
        reading.addSubview(&copy_btn);
        let _ = self.ivars().copy_btn.set(copy_btn);
        let send_btn = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str("Send Read Receipt…"), Some(target), Some(sel!(sendReceipt:)), mtm) };
        let skip_btn = unsafe { NSButton::buttonWithTitle_target_action(&NSString::from_str("Don’t Send"), Some(target), Some(sel!(skipReceipt:)), mtm) };
        for b in [&send_btn, &skip_btn] {
            b.setFrame(NSRect::new(NSPoint::new(280.0, 748.0), NSSize::new(150.0, 28.0)));
            b.setAutoresizingMask(NSAutoresizingMaskOptions::ViewMinYMargin);
            b.setHidden(true);
            reading.addSubview(b);
        }
        let _ = self.ivars().receipt_btns.set((send_btn, skip_btn));
        let _ = self.ivars().rich_scroll.set(rich_scroll);
        let _ = self.ivars().rich.set(rich);
        let _ = self.ivars().text_scroll.set(text_scroll);
        let _ = self.ivars().segments.set(seg);

        let split = NSSplitView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, frame.size));
        split.setVertical(true);
        split.setDividerStyle(NSSplitViewDividerStyle::Thin);
        split.addSubview(&Self::scroll(mtm, &sidebar));
        split.addSubview(&mid);
        split.addSubview(&reading);
        if remember { split.setAutosaveName(Some(&NSString::from_str("MainSplit"))); }
        // the footer: a thin bar under the three panes
        const FOOTER_H: f64 = 26.0;
        let small = NSFont::systemFontOfSize(NSFont::smallSystemFontSize());
        let mk = |align: NSTextAlignment, x: f64, w: f64, mask: NSAutoresizingMaskOptions| {
            let l = NSTextField::labelWithString(&NSString::from_str(""), mtm);
            l.setFont(Some(&small));
            l.setTextColor(Some(&NSColor::secondaryLabelColor()));
            l.setAlignment(align);
            l.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
            l.setFrame(NSRect::new(NSPoint::new(x, 4.0), NSSize::new(w, FOOTER_H - 10.0)));
            l.setAutoresizingMask(mask);
            l
        };
        let (fw, fh) = (frame.size.width, frame.size.height);
        let left = mk(NSTextAlignment::Left, 10.0, fw * 0.6, NSAutoresizingMaskOptions::ViewWidthSizable);
        let right = mk(NSTextAlignment::Right, fw * 0.6 + 10.0, fw * 0.4 - 20.0, NSAutoresizingMaskOptions::ViewMinXMargin);
        let rule = NSBox::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::new(0.0, FOOTER_H - 1.0), NSSize::new(fw, 1.0)));
        rule.setBoxType(NSBoxType::Separator);
        rule.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable);
        let holder = NSView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, frame.size));
        split.setFrame(NSRect::new(NSPoint::new(0.0, FOOTER_H), NSSize::new(fw, fh - FOOTER_H)));
        split.setAutoresizingMask(NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);
        for v in [&*split as &NSView, &rule, &left, &right] { holder.addSubview(v); }
        window.setContentView(Some(&holder));
        let _ = self.ivars().footer.set((left, right));
        split.setPosition_ofDividerAtIndex(210.0, 0);
        split.setPosition_ofDividerAtIndex(210.0 + 480.0, 1);

        // Register the tables BEFORE the first reload: the data source tells them apart by identity.
        let (sidebar, list) = (self.ivars().sidebar.get_or_init(|| sidebar), self.ivars().list.get_or_init(|| list));
        let _ = self.ivars().text.set(text);
        let _ = self.ivars().search.set(search);
        sidebar.reloadData();
        list.reloadData();
        window.makeKeyAndOrderFront(None);
        let _ = self.ivars().window.set(window);
        if !self.ivars().selftest && self.ivars().snapshot.is_none() {
            let saved = NSUserDefaults::standardUserDefaults().integerForKey(&NSString::from_str(TAB_KEY));
            self.set_tab(match saved { x if x == Tab::Rich as NSInteger => Tab::Rich, _ => Tab::Text }); // Web is never restored at launch: it starts only when asked
        }
    }

    fn make_table(&self, mtm: MainThreadMarker, cols: &[(&str, &str, f64)], list: bool) -> Retained<NSTableView> {
        let frame = NSRect::new(NSPoint::ZERO, NSSize::new(600.0, 400.0));
        let t = if list { NSTableView::initWithFrame(mtm.alloc(), frame) } else { Retained::into_super(SideTable::new(mtm, frame)) };
        for (id, title, width) in cols {
            let c = NSTableColumn::initWithIdentifier(mtm.alloc(), &NSString::from_str(id));
            c.setTitle(&NSString::from_str(title));
            c.setWidth(*width);
            c.setMinWidth(40.0);
            if list {
                // SAFETY: a text field cell is a cell.
                unsafe { c.setDataCell(&CenteredCell::new(mtm)); }
            }
            let cell = c.dataCell();
            if let Some(cell) = cell.downcast_ref::<NSTextFieldCell>() {
                cell.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
                // Cells are editable by default: a click on a selected row would start typing into the name.
                cell.setEditable(false);
                cell.setSelectable(false);
            }
            if *id == "mark" {
                c.setMinWidth(MARK_WIDTH); c.setMaxWidth(MARK_WIDTH);
                c.setResizingMask(NSTableColumnResizingOptions::NoResizing);
                if let Some(cell) = c.dataCell().downcast_ref::<NSTextFieldCell>() { cell.setAlignment(NSTextAlignment::Center); }
            }
            if *id == "dot" {
                c.setMinWidth(DOT_WIDTH); c.setMaxWidth(DOT_WIDTH);
                c.setResizingMask(NSTableColumnResizingOptions::NoResizing);
                if let Some(cell) = c.dataCell().downcast_ref::<NSTextFieldCell>() { cell.setAlignment(NSTextAlignment::Center); }
            }
            if *id == "count" {
                // Fixed width, right-aligned digits: the name column takes all the slack.
                c.setMinWidth(SIDE_COUNT_WIDTH); c.setMaxWidth(SIDE_COUNT_WIDTH);
                c.setResizingMask(NSTableColumnResizingOptions::NoResizing);
                if let Some(cell) = c.dataCell().downcast_ref::<NSTextFieldCell>() { cell.setAlignment(NSTextAlignment::Right); }
            }
            c.setEditable(false); // the column's own flag (default true) is what lets a click open an editor
            t.addTableColumn(&c);
        }
        unsafe {
            t.setDataSource(Some(ProtocolObject::from_ref(self)));
            t.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        if list {
            t.setUsesAlternatingRowBackgroundColors(true);
            t.setAllowsMultipleSelection(true); // one message shows; the Message menu acts on all selected
            t.setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::UniformColumnAutoresizingStyle);
        } else {
            t.setHeaderView(None);
            t.setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::FirstColumnOnlyAutoresizingStyle);
            // Right-click menu: filled on demand for the clicked row (rename, connection, credentials). A plain click never edits anything.
            let menu = NSMenu::new(self.mtm());
            menu.setDelegate(Some(ProtocolObject::from_ref(self)));
            // SAFETY: a plain NSMenu whose delegate is this controller, which outlives the table.
            unsafe { t.setMenu(Some(&menu)); }
        }
        t
    }

    fn scroll(mtm: MainThreadMarker, table: &NSTableView) -> Retained<NSScrollView> {
        let s = NSScrollView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(400.0, 400.0)));
        s.setHasVerticalScroller(true);
        s.setDocumentView(Some(table));
        s
    }

    pub fn store_dir(&self) -> &str { &self.ivars().store_dir }
    pub fn window(&self) -> &NSWindow { self.ivars().window.get().expect("built") }

    // accessors for the self-test
    pub fn sidebar(&self) -> &NSTableView { self.ivars().sidebar.get().expect("built") }
    pub fn list(&self) -> &NSTableView { self.ivars().list.get().expect("built") }
    pub fn text(&self) -> &NSTextView { self.ivars().text.get().expect("built") }
    pub fn search_field(&self) -> &NSSearchField { self.ivars().search.get().expect("built") }
    pub fn model(&self) -> &RefCell<Model> { &self.ivars().model }
    pub fn side_rows(&self) -> Vec<SideRow> { self.ivars().side.borrow().clone() }
}

pub fn build_menu(mtm: MainThreadMarker, controller: &Controller) -> Retained<NSMenu> {
    let item = |title: &str, action: Option<objc2::runtime::Sel>, key: &str| unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(mtm.alloc(), &NSString::from_str(title), action, &NSString::from_str(key))
    };
    let main = NSMenu::new(mtm);

    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::new(mtm);
    let cfg = item("Open Config File…", Some(sel!(openConfig:)), ",");
    unsafe { cfg.setTarget(Some(controller)) };
    app_menu.addItem(&cfg);
    app_menu.addItem(&item("Quit mMail", Some(sel!(terminate:)), "q"));
    app_item.setSubmenu(Some(&app_menu));
    main.addItem(&app_item);

    let edit_item = NSMenuItem::new(mtm);
    let edit = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Edit"));
    edit.addItem(&item("Copy", Some(sel!(copy:)), "c"));
    edit.addItem(&item("Select All", Some(sel!(selectAll:)), "a"));
    let msg_item = NSMenuItem::new(mtm);
    let msg = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Message"));
    for (title, sel, key, shift) in [("New Message", sel!(newMessage:), "n", false), ("Reply", sel!(replyMessage:), "r", false), ("Reply All", sel!(replyAllMessage:), "r", true)] {
        let it = item(title, Some(sel), key);
        if shift { it.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift); }
        unsafe { it.setTarget(Some(controller)) };
        msg.addItem(&it);
    }
    let toggle = item("Mark as Read", Some(sel!(toggleRead:)), "u");
    toggle.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    unsafe { toggle.setTarget(Some(controller)) };
    msg.addItem(&toggle);
    let flag = item("Flag", Some(sel!(toggleFlag:)), "l");
    flag.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    unsafe { flag.setTarget(Some(controller)) };
    msg.addItem(&flag);
    let junk = item("Mark as Junk", Some(sel!(toggleJunk:)), "j");
    junk.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Shift);
    unsafe { junk.setTarget(Some(controller)) };
    msg.addItem(&junk);
    let tags_item = NSMenuItem::new(mtm);
    tags_item.setTitle(&NSString::from_str("Tags"));
    let tags = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Tags"));
    for (n, (_, name)) in message_actions::TAGS.iter().enumerate() {
        let t = item(name, Some(sel!(toggleTag:)), "");
        t.setTag(n as isize);
        unsafe { t.setTarget(Some(controller)) };
        tags.addItem(&t);
    }
    tags_item.setSubmenu(Some(&tags));
    msg.addItem(&tags_item);
    let archive = item("Archive", Some(sel!(archiveMessages:)), "a");
    archive.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Control);
    unsafe { archive.setTarget(Some(controller)) };
    msg.addItem(&archive);
    let move_item = NSMenuItem::new(mtm);
    move_item.setTitle(&NSString::from_str("Move to"));
    let move_menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Move to"));
    unsafe { move_menu.setDelegate(Some(ProtocolObject::from_ref(controller))); }
    move_item.setSubmenu(Some(&move_menu));
    msg.addItem(&move_item);
    let delete = item("Delete", Some(sel!(deleteMessages:)), "\u{8}");
    delete.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
    unsafe { delete.setTarget(Some(controller)) };
    msg.addItem(&delete);
    let copy_id = item("Copy Message ID", Some(sel!(copyMessageId:)), "c");
    copy_id.setKeyEquivalentModifierMask(NSEventModifierFlags::Command | NSEventModifierFlags::Option);
    unsafe { copy_id.setTarget(Some(controller)) };
    msg.addItem(&copy_id);
    unsafe { msg.setDelegate(Some(ProtocolObject::from_ref(controller))); }
    msg_item.setSubmenu(Some(&msg));
    main.addItem(&msg_item);

    let view_item = NSMenuItem::new(mtm);
    let view = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("View"));
    for (title, sel, key) in [("Zoom In", sel!(zoomIn:), "+"), ("Zoom Out", sel!(zoomOut:), "-"), ("Actual Size", sel!(zoomReset:), "0")] {
        let it = item(title, Some(sel), key);
        unsafe { it.setTarget(Some(controller)) };
        view.addItem(&it);
    }
    view_item.setSubmenu(Some(&view));
    main.addItem(&view_item);

    let find = item("Search Mail", Some(sel!(focusSearch:)), "f");
    unsafe { find.setTarget(Some(controller)) };
    edit.addItem(&find);
    edit_item.setSubmenu(Some(&edit));
    main.addItem(&edit_item);
    main
}

/// A piece of the composed Text/Rich view in UTF-16 units (what AppKit text storage uses).
pub struct Mark16 { pub kind: PieceKind, pub start: usize, pub len: usize }

fn marks16(text: &str, pieces: &[mail_core::quotes::Piece], base16: usize) -> Vec<Mark16> {
    pieces.iter().filter(|p| !matches!(p.kind, PieceKind::Head)).map(|p| Mark16 {
        kind: p.kind,
        start: base16 + text[..p.out.0].encode_utf16().count(),
        len: text[p.out.0..p.out.1].encode_utf16().count(),
    }).collect()
}

/// Width of the mail list's unread-dot column.
const DOT_WIDTH: f64 = 12.0;
const MARK_WIDTH: f64 = 24.0;

/// The small signs in the list's mark column: a star for flagged mail, then one of "junk", "answered", "forwarded".
fn mark_glyphs(flags: u8) -> String {
    let mut s = String::new();
    if flags & mail_core::FLAGGED != 0 { s.push('\u{2605}'); }
    if flags & mail_core::JUNK != 0 { s.push('\u{2298}'); }
    else if flags & mail_core::FORWARDED != 0 { s.push('\u{21AA}'); }
    else if flags & mail_core::ANSWERED != 0 { s.push('\u{21A9}'); }
    s
}
/// Width of the sidebar's unread-count column.
pub const SIDE_COUNT_WIDTH: f64 = 44.0;

/// x of the role icon in a sidebar row: one indent step per level plus the triangle column.

pub fn icon_column(level: usize) -> f64 { 14.0 * level as f64 + 16.0 }

/// x where every title starts in a row at `level`, whatever the icon's width (an icon is at most about 20 pt wide).
pub fn title_column(level: usize) -> f64 { icon_column(level) + 26.0 }

/// Is a click at `x` (points from the left edge of the cell) on the fold arrow of a row at `level`? The arrow sits just before the icon column.
pub fn hits_triangle(level: usize, x: f64) -> bool {
    x >= 14.0 * level as f64 - 4.0 && x < icon_column(level)
}

#[cfg(test)]
mod tests {
    use super::{hits_triangle, icon_column};

    #[test]
    fn only_the_arrow_area_before_the_icon_folds() {
        for level in 0..3 {
            let (arrow, icon) = (14.0 * level as f64, icon_column(level));
            assert!(hits_triangle(level, arrow + 2.0), "on the arrow, level {level}");
            assert!(hits_triangle(level, icon - 0.5), "just before the icon, level {level}");
            assert!(!hits_triangle(level, icon + 1.0), "on the icon or the name must select, level {level}");
            assert!(!hits_triangle(level, icon + 60.0), "the name selects, level {level}");
            if level > 0 { assert!(!hits_triangle(level, arrow - 12.0), "left of the arrow, in the indent of a deeper row, level {level}"); }
        }
    }
}
