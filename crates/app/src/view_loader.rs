//! Everything the window reads from the store goes through here, off the window thread: the sidebar, the message list (a folder or a
//! search), more pages while scrolling, the raw bytes of a message, inline images, and the draft for a reply. The window thread keeps only
//! the answers (see `model::Model`) and never waits for one: a row that is not loaded yet draws blank and fills in when its page arrives.
//! Child module of `ui`, so it can use the controller's private state.
use super::*;
use crate::loader::Lane;
use crate::model::{load_page, load_view, node_keys, ViewData};
use mail_core::Row;

/// Rows within this distance of a page edge also ask for the neighbouring page, so scrolling meets loaded rows.
const PREFETCH: usize = 40;
const PAGE_ROWS: usize = 200;

impl Controller {
    // ------------------------------------------------------------ the sidebar

    /// Read the sidebar (folders, counts) in the background; `sidebar_arrived` shows it. Obsolete requests are skipped.
    pub fn request_sidebar(&self) {
        let iv = self.ivars();
        let gen = iv.side_gen.next();
        iv.loader.submit(self, Lane::View, &iv.side_gen, gen, |st| st.sidebar().unwrap_or_default(), |c, groups| {
            if let Some(g) = groups { c.sidebar_arrived(g); }
        });
    }

    fn sidebar_arrived(&self, groups: Vec<Group>) {
        let unread = groups.iter().find(|g| g.title == "Favorites").and_then(|g| g.nodes.iter().find(|n| n.scope == Some(Scope::Unread))).map(|n| n.unread).unwrap_or(0);
        // folders seen for the first time start folded or open by the usual rule; ones the user already toggled keep their state
        {
            let mut seen = self.ivars().seen_keys.borrow_mut();
            let mut collapsed = self.ivars().collapsed.borrow_mut();
            for k in default_collapsed(&groups) { if !seen.contains(&k) { collapsed.insert(k); } }
            seen.extend(node_keys(&groups));
        }
        *self.ivars().groups.borrow_mut() = groups;
        self.rebuild_side();
        self.set_badge(unread);
        self.update_footer();
    }

    // ------------------------------------------------------------ the list

    /// Ask for another folder and/or search (`None` keeps the current one). The list keeps showing what it has until the answer arrives;
    /// the selection is then cleared (a new folder or search starts with nothing selected).
    pub fn set_view(&self, scope: Option<Scope>, query: Option<String>, keep: Option<i64>, show: bool) {
        self.ivars().model.borrow_mut().want(scope, query.as_deref());
        self.submit_view(keep, show, false);
    }

    /// Read the current view again (after a sync). The message being read stays selected. If the user picks another message before
    /// the answer arrives, the answer is dropped and asked again for that one, so a late refresh never moves the selection.
    fn submit_refresh(&self, keep: Option<i64>) { self.submit_view(keep, false, true); }

    fn submit_view(&self, keep: Option<i64>, show: bool, refresh: bool) {
        let iv = self.ivars();
        let (scope, query, within) = { let m = iv.model.borrow(); (m.scope().clone(), m.query().to_string(), m.search_in().cloned()) };
        let gen = iv.view_gen.next();
        iv.loader.submit(self, Lane::View, &iv.view_gen, gen, move |st| load_view(st, &scope, &query, keep, within.as_ref()), move |c, v| {
            let Some(v) = v else { return };
            if refresh {
                let now = c.selected_message_id();
                if now != keep { return c.submit_refresh(now); }
            }
            c.view_arrived(v, show);
        });
    }

    fn view_arrived(&self, v: ViewData, show: bool) {
        let pos = v.pos;
        self.ivars().model.borrow_mut().install_view(v);
        let Some(l) = self.ivars().list.get() else { return };
        let was = self.ivars().restoring.replace(true);
        l.reloadData();
        match pos {
            Some(p) => {
                l.selectRowIndexes_byExtendingSelection(&NSIndexSet::indexSetWithIndex(p), false);
                l.scrollRowToVisible(p as NSInteger);
            }
            None => unsafe { l.deselectAll(None) },
        }
        self.ivars().restoring.set(was);
        self.update_footer();
        match (pos, show) {
            (Some(p), true) => self.show_message(Some(p)),
            (None, _) => self.show_message(None), // nothing selected in the new view: the reading pane empties
            _ => {}
        }
    }

    /// The row at `i`, from the cache. Never waits: a row whose page is not here yet is None (drawn blank) and its page is requested.
    pub fn row_at(&self, i: usize) -> Option<Row> {
        let hit = self.ivars().model.borrow().cached_row(i);
        if hit.is_some() {
            // near a page edge: also ask for the neighbour
            let off = i % PAGE_ROWS;
            if off + PREFETCH >= PAGE_ROWS { self.want_page(i + PAGE_ROWS); }
            if off < PREFETCH && i >= PAGE_ROWS { self.want_page(i - PAGE_ROWS); }
            return hit;
        }
        self.want_page(i);
        // inline mode (tests, snapshots) has its answer already
        self.ivars().model.borrow().cached_row(i)
    }

    /// Make sure the page holding row `i` is cached or on its way.
    fn want_page(&self, i: usize) {
        let iv = self.ivars();
        let need = iv.model.borrow_mut().page_needed(i);
        let Some(start) = need else { return };
        let (scope, query) = { let m = iv.model.borrow(); let (s, q) = m.shown(); (s.clone(), q.to_string()) };
        let gen = iv.view_gen.current();
        let (scope2, query2) = (scope.clone(), query.clone());
        iv.loader.submit(self, Lane::View, &iv.view_gen, gen, move |st| load_page(st, &scope, start), move |c, rows| {
            let Some(rows) = rows else { return c.ivars().model.borrow_mut().forget_ask(start) };
            c.page_arrived(&scope2, &query2, start, rows);
        });
    }

    fn page_arrived(&self, scope: &Scope, query: &str, start: usize, rows: Vec<Row>) {
        let n = rows.len();
        {
            let mut m = self.ivars().model.borrow_mut();
            if m.shown() != (scope, query) { return; } // another view arrived meanwhile
            let selected = self.ivars().list.get().map(|l| l.selectedRow()).and_then(|r| usize::try_from(r).ok());
            m.install_page(start, rows, selected);
        }
        // draw the new rows; the selection stays (these are not user clicks)
        if let Some(l) = self.ivars().list.get() {
            let was = self.ivars().restoring.replace(true);
            let rows = NSIndexSet::indexSetWithIndexesInRange(NSRange::new(start, n));
            l.reloadDataForRowIndexes_columnIndexes(&rows, &NSIndexSet::indexSetWithIndexesInRange(NSRange::new(0, l.numberOfColumns() as usize)));
            self.ivars().restoring.set(was);
        }
    }

    /// After a sync changed something: new counts, new rows, and the message being read stays selected
    /// (new mail shifts every row down, so the row NUMBER is not stable; the message id is).
    pub fn refresh_all(&self) {
        let keep = self.selected_message_id();
        self.request_sidebar();
        self.submit_refresh(keep);
    }

    // ------------------------------------------------------------ a message

    /// A new message was selected: reads still queued for the previous one are obsolete.
    pub fn message_changed(&self) {
        self.ivars().msg_gen.next();
        self.ivars().images.borrow_mut().clear(); // inline images are only kept for the message on screen
    }

    /// Read the raw bytes of a message in the background, then prepare it. `None` result: not wanted any more.
    pub fn request_raw(&self, id: i64, kind: Kind) {
        let iv = self.ivars();
        let gen = iv.msg_gen.current();
        iv.loader.submit(self, Lane::Message, &iv.msg_gen, gen, move |st| st.raw(id).unwrap_or_default(), move |c, raw| {
            match raw {
                Some(raw) => c.raw_arrived(id, kind, raw),
                None => c.ivars().pending.borrow_mut().retain(|x| *x != (id, kind)),
            }
        });
    }

    fn raw_arrived(&self, id: i64, kind: Kind, raw: Vec<u8>) {
        let iv = self.ivars();
        if iv.sync_prep.get() {
            // tests and snapshots: prepare right here; an inline caller reads the cache when this returns, a threaded test run is shown now
            let p = prep::prepare(id, kind, &raw);
            if iv.loader.message_is_inline() {
                iv.pending.borrow_mut().retain(|x| *x != (id, kind));
                self.store_prep(Rc::new(p));
            } else {
                self.prep_done(p);
            }
            return;
        }
        dispatch2::DispatchQueue::global_queue(dispatch2::GlobalQueueIdentifier::QualityOfService(dispatch2::DispatchQoS::UserInitiated)).exec_async(move || {
            let p = prep::prepare(id, kind, &raw);
            crate::sync_bridge::on_main(move |c| c.prep_done(p));
        });
    }

    /// An inline (cid:) image of a message. None while it is being read; the view redraws when it arrives.
    pub fn cid_image(&self, id: i64, cid: &str) -> Option<(String, Vec<u8>)> {
        let key = (id, cid.to_string());
        if let Some(hit) = self.ivars().images.borrow().get(&key) { return hit.clone(); }
        let iv = self.ivars();
        let gen = iv.msg_gen.current();
        let cid2 = cid.to_string();
        iv.loader.submit(self, Lane::Message, &iv.msg_gen, gen, move |st| st.raw(id).ok().and_then(|raw| mail_core::render::inline_image(&raw, &cid2)), move |c, img| {
            let Some(img) = img else { return };
            c.ivars().images.borrow_mut().insert(key, img);
            if !c.ivars().loader.message_is_inline() && c.selected_message_id() == Some(id) { c.redraw_keep_scroll(); }
        });
        self.ivars().images.borrow().get(&(id, cid.to_string())).cloned().flatten()
    }

    /// Build the reply draft for message `id` in the background, then open the compose window.
    pub fn request_reply(&self, id: i64, all: bool, me: mail_core::compose::Mailbox, account: String) {
        let iv = self.ivars();
        let gen = iv.msg_gen.current();
        iv.loader.submit(self, Lane::Message, &iv.msg_gen, gen,
            move |st| st.raw(id).ok().and_then(|raw| mail_core::render::render(&raw)).map(|r| compose::reply_draft(&r, &me, all)),
            move |c, d| match d.flatten() {
                Some(d) => c.open_compose(d, account),
                None => c.set_status("That message could not be read"),
            });
    }

    // ------------------------------------------------------------ for tests

    /// Test helpers: do what the window does (ask in the background), then wait for the answer.
    pub fn query_now(&self, q: &str) { self.set_view(None, Some(q.to_string()), None, false); self.settle(); }
    pub fn scope_now(&self, scope: Scope) { self.set_view(Some(scope), None, None, false); self.settle(); }
    /// The row at `i`, waiting for its page if needed.
    pub fn row_now(&self, i: usize) -> Option<Row> {
        if let Some(r) = self.row_at(i) { return Some(r); }
        self.settle();
        self.row_at(i)
    }
    /// True when answers are immediate (tests without threads).
    pub fn loader_inline(&self) -> bool { self.ivars().loader.is_inline() }
    pub fn loader(&self) -> &crate::loader::Loader { &self.ivars().loader }

    /// Wait until every background read has been applied (a no-op in inline mode).
    pub fn settle(&self) {
        let out = self.ivars().loader.outstanding.clone();
        self.spin_until(15.0, &|| out.load(std::sync::atomic::Ordering::SeqCst) == 0);
    }
}
