//! The "Manage Folders" window of one account: a table of its folders with a Show box and a Sync box, Move Up / Move Down (or drag) for the
//! user's own folders, Reset Order, Cancel and Save. Nothing is stored until Save. The rules (what a box does, what may move)
//! live in `mail_core::manage` and are unit-tested; this file only puts them on screen.
use mail_core::manage::Manage;
use objc2::{define_class, msg_send, rc::Retained, runtime::{AnyObject, ProtocolObject}, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::*;
use objc2_foundation::*;
use std::cell::{Cell, OnceCell, RefCell};

pub struct ManageIvars {
    manage: RefCell<Manage>,
    table: OnceCell<Retained<NSTableView>>,
    window: OnceCell<Retained<NSWindow>>,
    up: OnceCell<Retained<NSButton>>,
    down: OnceCell<Retained<NSButton>>,
    store_dir: String,
    saved: Cell<bool>,
    /// The row being dragged (set when a drag starts).
    dragging: Cell<Option<usize>>,
}

fn ns(s: &str) -> Retained<NSString> { NSString::from_str(s) }

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "ManageFoldersController"]
    #[ivars = ManageIvars]
    pub struct ManageController;

    unsafe impl NSObjectProtocol for ManageController {}

    unsafe impl NSTableViewDataSource for ManageController {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _t: &NSTableView) -> NSInteger { self.ivars().manage.borrow().rows.len() as NSInteger }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn object_value(&self, _t: &NSTableView, column: Option<&NSTableColumn>, row: NSInteger) -> Option<Retained<AnyObject>> {
            let id = column.map(|c| c.identifier().to_string()).unwrap_or_default();
            self.value(&id, row.max(0) as usize)
        }

        // dragging a folder to another place among its siblings
        #[unsafe(method(tableView:writeRowsWithIndexes:toPasteboard:))]
        fn write_rows(&self, _t: &NSTableView, rows: &NSIndexSet, pb: &NSPasteboard) -> bool { self.start_drag(rows.firstIndex(), pb) }

        #[unsafe(method(tableView:validateDrop:proposedRow:proposedDropOperation:))]
        fn validate_drop(&self, t: &NSTableView, _info: &ProtocolObject<dyn NSDraggingInfo>, row: NSInteger, _op: NSTableViewDropOperation) -> NSDragOperation {
            let Some(from) = self.ivars().dragging.get() else { return NSDragOperation::None };
            match self.drop_target(from, row.max(0) as usize) {
                Some((slot, _)) => { t.setDropRow_dropOperation(slot as NSInteger, NSTableViewDropOperation::Above); NSDragOperation::Move }
                None => NSDragOperation::None,
            }
        }

        #[unsafe(method(tableView:acceptDrop:row:dropOperation:))]
        fn accept_drop(&self, _t: &NSTableView, _info: &ProtocolObject<dyn NSDraggingInfo>, row: NSInteger, _op: NSTableViewDropOperation) -> bool { self.finish_drag(row.max(0) as usize) }

        // a click on a box
        #[unsafe(method(tableView:setObjectValue:forTableColumn:row:))]
        fn set_value(&self, _t: &NSTableView, _v: Option<&AnyObject>, column: Option<&NSTableColumn>, row: NSInteger) {
            let id = column.map(|c| c.identifier().to_string()).unwrap_or_default();
            self.toggle(&id, row.max(0) as usize);
        }
    }

    unsafe impl NSControlTextEditingDelegate for ManageController {}

    unsafe impl NSTableViewDelegate for ManageController {
        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_changed(&self, _n: &NSNotification) { self.update_buttons(); }

        // boxes that cannot change (the inbox, a container's Sync) are disabled and ignore clicks
        #[unsafe(method(tableView:shouldEditTableColumn:row:))]
        fn should_edit(&self, _t: &NSTableView, column: Option<&NSTableColumn>, row: NSInteger) -> bool {
            let id = column.map(|c| c.identifier().to_string()).unwrap_or_default();
            self.can_toggle(&id, row.max(0) as usize)
        }

        #[unsafe(method(tableView:willDisplayCell:forTableColumn:row:))]
        fn will_display(&self, _t: &NSTableView, cell: &AnyObject, column: Option<&NSTableColumn>, row: NSInteger) {
            let id = column.map(|c| c.identifier().to_string()).unwrap_or_default();
            if id == "name" { return; }
            let cell: &NSButtonCell = unsafe { &*(cell as *const AnyObject as *const NSButtonCell) };
            cell.setEnabled(self.can_toggle(&id, row.max(0) as usize));
        }
    }

    impl ManageController {
        #[unsafe(method(moveUp:))]
        fn move_up_action(&self, _s: Option<&AnyObject>) { self.move_selected(true); }
        #[unsafe(method(moveDown:))]
        fn move_down_action(&self, _s: Option<&AnyObject>) { self.move_selected(false); }
        #[unsafe(method(resetOrder:))]
        fn reset_order_action(&self, _s: Option<&AnyObject>) { self.reset_order(); }
        #[unsafe(method(saveFolders:))]
        fn save_action(&self, _s: Option<&AnyObject>) { self.save_in_background(); self.finish(1); }
        #[unsafe(method(cancelFolders:))]
        fn cancel_action(&self, _s: Option<&AnyObject>) { self.finish(0); }
    }
);

impl ManageController {
    pub fn new(mtm: MainThreadMarker, manage: Manage, store_dir: &str, title: &str) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(ManageIvars {
            manage: RefCell::new(manage), table: OnceCell::new(), window: OnceCell::new(), up: OnceCell::new(), down: OnceCell::new(),
            store_dir: store_dir.into(), saved: Cell::new(false), dragging: Cell::new(None),
        });
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.build(mtm, title);
        this
    }

    fn build(&self, mtm: MainThreadMarker, title: &str) {
        let (w, h) = (580.0, 520.0);
        let window = unsafe { NSWindow::initWithContentRect_styleMask_backing_defer(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(w, h)), NSWindowStyleMask::Titled, NSBackingStoreType::Buffered, false) };
        unsafe { window.setReleasedWhenClosed(false); }
        window.setTitle(&ns(&format!("Folders: {title}")));
        let content = window.contentView().expect("content view");

        let note = NSTextField::wrappingLabelWithString(&ns("Show: the folder appears in the sidebar. Sync: its mail is read from the server (the inbox is always both). \
            Order applies to your own folders; special folders keep their place. These choices stay on this Mac."), mtm);
        note.setFrame(NSRect::new(NSPoint::new(16.0, h - 78.0), NSSize::new(w - 32.0, 62.0)));
        content.addSubview(&note);

        let table = NSTableView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::ZERO, NSSize::new(w - 32.0, 380.0)));
        for (id, head, width, boxed) in [("name", "Folder", 340.0, false), ("show", "Show", 70.0, true), ("sync", "Sync", 70.0, true)] {
            let c = NSTableColumn::initWithIdentifier(mtm.alloc(), &ns(id));
            c.setTitle(&ns(head));
            c.setWidth(width);
            if boxed {
                let cell = NSButtonCell::new(mtm);
                cell.setButtonType(NSButtonType::Switch);
                cell.setTitle(Some(&ns("")));
                // SAFETY: a button cell is a cell.
                unsafe { c.setDataCell(&cell); }
                c.setResizingMask(NSTableColumnResizingOptions::NoResizing);
            } else if let Some(cell) = c.dataCell().downcast_ref::<NSTextFieldCell>() {
                cell.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
                cell.setEditable(false);
            }
            table.addTableColumn(&c);
        }
        table.setColumnAutoresizingStyle(NSTableViewColumnAutoresizingStyle::FirstColumnOnlyAutoresizingStyle);
        table.setAllowsMultipleSelection(false);
        // SAFETY: NSPasteboardTypeString is a valid type.
        table.registerForDraggedTypes(&NSArray::from_slice(&[unsafe { NSPasteboardTypeString }]));
        table.setDraggingSourceOperationMask_forLocal(NSDragOperation::Move, true);
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(self)));
            table.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        let scroll = NSScrollView::initWithFrame(mtm.alloc(), NSRect::new(NSPoint::new(16.0, 60.0), NSSize::new(w - 32.0, h - 152.0)));
        scroll.setHasVerticalScroller(true);
        scroll.setDocumentView(Some(&table));
        content.addSubview(&scroll);

        let target: &AnyObject = self.as_ref();
        let button = |label: &str, action: objc2::runtime::Sel, x: f64, bw: f64| {
            let b = unsafe { NSButton::buttonWithTitle_target_action(&ns(label), Some(target), Some(action), mtm) };
            b.setFrame(NSRect::new(NSPoint::new(x, 16.0), NSSize::new(bw, 28.0)));
            content.addSubview(&b);
            b
        };
        let up = button("Move Up", sel!(moveUp:), 16.0, 90.0);
        let down = button("Move Down", sel!(moveDown:), 112.0, 100.0);
        button("Reset Order", sel!(resetOrder:), 218.0, 100.0);
        let cancel = button("Cancel", sel!(cancelFolders:), w - 16.0 - 90.0 - 8.0 - 90.0, 90.0);
        cancel.setKeyEquivalent(&ns("\u{1b}"));
        let save = button("Save", sel!(saveFolders:), w - 16.0 - 90.0, 90.0);
        save.setKeyEquivalent(&ns("\r"));

        let _ = self.ivars().table.set(table);
        let _ = self.ivars().window.set(window);
        let _ = self.ivars().up.set(up);
        let _ = self.ivars().down.set(down);
        self.update_buttons();
    }

    // ------------------------------------------------------------ what the table shows

    fn value(&self, col: &str, row: usize) -> Option<Retained<AnyObject>> {
        let m = self.ivars().manage.borrow();
        let r = m.rows.get(row)?;
        match col {
            "name" => {
                let a = NSMutableAttributedString::from_nsstring(&ns(&r.title));
                let len = a.length();
                let ps = NSMutableParagraphStyle::new();
                ps.setFirstLineHeadIndent(16.0 * r.level as f64);
                ps.setHeadIndent(16.0 * r.level as f64);
                ps.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
                ps.setAllowsDefaultTighteningForTruncation(false);
                // SAFETY: NSParagraphStyleAttributeName takes an NSParagraphStyle, NSForegroundColorAttributeName an NSColor.
                unsafe {
                    a.addAttribute_value_range(NSParagraphStyleAttributeName, &ps, NSRange::new(0, len));
                    // folders that cannot hold mail, and folders switched off, are greyed
                    if !r.selectable || !r.show { a.addAttribute_value_range(NSForegroundColorAttributeName, &*NSColor::tertiaryLabelColor(), NSRange::new(0, len)); }
                }
                Some(Retained::into_super(Retained::into_super(Retained::into_super(a))).into())
            }
            "show" => Some(Retained::into_super(Retained::into_super(Retained::into_super(NSNumber::new_bool(r.show)))).into()),
            "sync" => Some(Retained::into_super(Retained::into_super(Retained::into_super(NSNumber::new_bool(r.sync && r.selectable)))).into()),
            _ => None,
        }
    }

    pub fn can_toggle(&self, col: &str, row: usize) -> bool {
        let m = self.ivars().manage.borrow();
        match col { "show" => m.can_toggle_show(row), "sync" => m.can_toggle_sync(row), _ => false }
    }

    /// A click on a box of `col` ("show" or "sync") in `row`.
    pub fn toggle(&self, col: &str, row: usize) {
        if !self.can_toggle(col, row) { return; }
        {
            let mut m = self.ivars().manage.borrow_mut();
            if col == "show" { m.toggle_show(row) } else { m.toggle_sync(row) }
        }
        self.reload(None);
    }

    fn start_drag(&self, row: usize, pb: &NSPasteboard) -> bool {
        if !self.ivars().manage.borrow().rows.get(row).is_some_and(|r| r.movable) { return false; }
        self.ivars().dragging.set(Some(row));
        // SAFETY: the string type is a valid pasteboard type; the content only has to exist (the row itself is kept in `dragging`).
        unsafe { pb.setString_forType(&ns(&row.to_string()), NSPasteboardTypeString); }
        true
    }

    fn finish_drag(&self, slot: usize) -> bool {
        match self.ivars().dragging.take() { Some(from) => self.drop_row(from, slot), None => false }
    }

    /// Where a drop proposed at `slot` (above row `slot`, `rows.len()` = the end) would put row `from`: the slot to show and the row it goes
    /// above (None = last among its siblings). A slot among the children of another folder, or above a special folder, is not a drop.
    fn drop_target(&self, from: usize, slot: usize) -> Option<(usize, Option<usize>)> {
        let m = self.ivars().manage.borrow();
        let n = m.rows.len();
        // the slot may fall between a folder and its children: use the first sibling-level row at or after it
        let level = m.rows.get(from)?.level;
        let mut at = slot.min(n);
        while at < n && m.rows[at].level > level { at += 1; }
        // past the last row of this level's run: "after the last sibling"
        let before = if at < n && m.rows[at].level == level { Some(at) } else { None };
        // the dragged folder's own place, or the place right after it, is no move
        if before == Some(from) || before == Some(m.end_of(from)) { return None; }
        m.can_drop(from, before).then_some((at, before))
    }

    /// Drop row `from` above row `slot`. Returns whether anything moved.
    pub fn drop_row(&self, from: usize, slot: usize) -> bool {
        let Some((_, before)) = self.drop_target(from, slot) else { return false };
        let moved = self.ivars().manage.borrow_mut().move_before(from, before);
        if let Some(at) = moved { self.reload(Some(at)); true } else { false }
    }

    pub fn move_selected(&self, up: bool) {
        let Some(t) = self.ivars().table.get() else { return };
        let Ok(row) = usize::try_from(t.selectedRow()) else { return };
        let moved = self.ivars().manage.borrow_mut().move_row(row, up);
        if let Some(at) = moved { self.reload(Some(at)); }
    }

    pub fn reset_order(&self) {
        let keep = self.selected_raw();
        self.ivars().manage.borrow_mut().reset_order();
        let at = keep.and_then(|k| self.ivars().manage.borrow().rows.iter().position(|r| r.raw == k));
        self.reload(at);
    }

    fn selected_raw(&self) -> Option<String> {
        let row = usize::try_from(self.ivars().table.get()?.selectedRow()).ok()?;
        self.ivars().manage.borrow().rows.get(row).map(|r| r.raw.clone())
    }

    fn reload(&self, select: Option<usize>) {
        let Some(t) = self.ivars().table.get() else { return };
        t.reloadData();
        if let Some(i) = select { t.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(i), false); }
        self.update_buttons();
    }

    fn update_buttons(&self) {
        let (Some(t), Some(up), Some(down)) = (self.ivars().table.get(), self.ivars().up.get(), self.ivars().down.get()) else { return };
        let row = usize::try_from(t.selectedRow()).ok();
        let m = self.ivars().manage.borrow();
        up.setEnabled(row.is_some_and(|r| m.can_move(r, true)));
        down.setEnabled(row.is_some_and(|r| m.can_move(r, false)));
    }

    // ------------------------------------------------------------ saving

    /// Keep the choices in the store on a thread of its own, then refresh the window: the click closes the page at once.
    fn save_in_background(&self) {
        self.ivars().saved.set(true);
        let (dir, m) = (self.ivars().store_dir.clone(), self.ivars().manage.borrow().clone());
        std::thread::spawn(move || {
            let ok = mail_core::Store::open(&dir).and_then(|st| st.save_manage(&m)).is_ok();
            crate::sync_bridge::on_main(move |c| { if !ok { c.set_status("⚠︎ Could not save the folder choices"); } c.refresh_all(); });
        });
    }

    /// Keep the choices in the store and wait for it (tests). Returns whether it worked.
    pub fn save(&self) -> bool {
        let ok = mail_core::Store::open(&self.ivars().store_dir).and_then(|st| st.save_manage(&self.ivars().manage.borrow())).is_ok();
        self.ivars().saved.set(ok);
        ok
    }

    fn finish(&self, code: isize) {
        if let Some(w) = self.ivars().window.get() { w.orderOut(None); }
        NSApplication::sharedApplication(self.mtm()).stopModalWithCode(code);
    }

    /// Show the window and wait. True when the choices were saved.
    pub fn run(&self) -> bool {
        let Some(w) = self.ivars().window.get() else { return false };
        w.center();
        NSApplication::sharedApplication(self.mtm()).runModalForWindow(w);
        self.ivars().saved.get()
    }

    // ------------------------------------------------------------ for the self-test (no modal loop)

    pub fn content_view(&self) -> Option<Retained<NSView>> { self.ivars().window.get().and_then(|w| w.contentView()) }
    pub fn snapshot(&self) -> Manage { self.ivars().manage.borrow().clone() }
    pub fn table(&self) -> &NSTableView { self.ivars().table.get().expect("table") }
    pub fn buttons_enabled(&self) -> (bool, bool) { (self.ivars().up.get().is_some_and(|b| b.isEnabled()), self.ivars().down.get().is_some_and(|b| b.isEnabled())) }
    pub fn cell_text(&self, col: &str, row: usize) -> String {
        let v = self.value(col, row);
        v.map(|o| if let Some(a) = o.downcast_ref::<NSAttributedString>() { a.string().to_string() } else if let Some(n) = o.downcast_ref::<NSNumber>() { n.boolValue().to_string() } else { String::new() }).unwrap_or_default()
    }
}
