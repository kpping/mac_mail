//! Drives the real window programmatically (no eyes needed) and checks that the pieces are wired together.
use crate::ui::{Controller, Tab};
use objc2_foundation::NSString;
use objc2_app_kit::NSTableView;
use mail_core::Store;
use objc2_app_kit::{NSAppearance, NSAppearanceCustomization, NSAppearanceNameDarkAqua, NSPasteboard, NSPasteboardTypeString};

/// Sidebar row index by title (first match).
fn side_row(c: &Controller, title: &str) -> usize {
    c.side_rows().iter().position(|r| r.title == title && !r.header).unwrap_or_else(|| panic!("no sidebar row {title:?}"))
}
fn unread_total(c: &Controller) -> i64 { c.side_rows().iter().find(|r| r.title == "Unread").map(|r| r.unread).unwrap_or(0) }

/// Where message `id` is in the view on screen, read on a connection of its own (not the window's path).
fn position_of(c: &Controller, id: i64) -> Option<usize> {
    let (scope, query) = { let m = c.model().borrow(); let (s, q) = m.shown(); (s.clone(), q.to_string()) };
    let st = mail_core::Store::open(c.store_dir()).ok()?;
    if query.trim().is_empty() { st.position_scope(id, &scope).ok().flatten() } else { st.search_rows(query.trim(), 1000).ok()?.iter().position(|r| r.id == id) }
}

/// The Manage Folders window of an account: read in the background (as the menu does), then built.
fn manage_for(c: &Controller, id: &str) -> Result<objc2::rc::Retained<crate::manage_ui::ManageController>, String> {
    let got = std::sync::Arc::new(std::sync::Mutex::new(None));
    let g2 = got.clone();
    c.fetch_manage(id, move |_c, r| { *g2.lock().unwrap() = Some(r); });
    c.settle();
    let r = got.lock().unwrap().take().unwrap_or(Err("no answer".into()));
    r.map(|m| c.manage_window(id, m))
}

/// Wait for the background reads the last action started (a no-op in the inline run).
fn settle() { crate::sync_bridge::with_controller(|c| c.settle()); }

fn select(t: &NSTableView, row: usize) {
    t.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(row), false);
    settle(); // a click starts background reads; the checks that follow look at their result
}

/// `--only=a,b` limits the self-test to named suites or groups (env MAIL_ONLY); none given = everything.
/// Suites: list, sidebar, search, cells, tabs, async, columns, refresh, readstate, receipt, rich, history, view, grid, recipients, tables, web, compose.
/// Groups (run the ones a change can affect first, the rest once at the end):
/// - `quick`: list, sidebar, search, cells (no message content; about 1 s)
/// - `mail`: quick + tabs, async, columns, refresh, readstate, receipt (lists, sidebar, accounts, read state, receipts)
/// - `content`: rich, history, view, grid, tables, web, recipients, compose (rendering and the Web tab, the slow part)
pub const GROUPS: [(&str, &[&str]); 3] = [
    ("quick", &["list", "sidebar", "search", "cells"]),
    ("mail", &["list", "sidebar", "search", "cells", "tabs", "async", "columns", "refresh", "readstate", "flags", "receipt"]),
    ("content", &["rich", "history", "view", "grid", "tables", "tablecells", "textlinks", "web", "recipients", "compose"]),
];

fn only_names() -> Option<Vec<String>> {
    let v = std::env::var("MAIL_ONLY").ok().filter(|v| !v.is_empty())?;
    let mut out = Vec::new();
    for x in v.split(',') {
        match GROUPS.iter().find(|g| g.0 == x) { Some(g) => out.extend(g.1.iter().map(|s| s.to_string())), None => out.push(x.to_string()) }
    }
    Some(out)
}

pub fn wants(suite: &str) -> bool { only_names().map_or(true, |v| v.iter().any(|x| x == suite)) }

/// True when only suites that need no message content were asked for: the fixture can then skip the heavy messages.
pub fn light() -> bool {
    only_names().is_some_and(|v| v.iter().all(|x| matches!(x.as_str(), "list" | "sidebar" | "search" | "cells")))
}

/// Only with real background threads (`MMAIL_ASYNC=1`): the window never waits for the store. A deliberately slow loader proves it.
pub fn async_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use crate::loader::{RAN, TEST_DELAY_MS};
    use mail_core::sidebar::Scope;
    use std::sync::atomic::Ordering;
    use std::time::Instant;
    let ran = || RAN.load(Ordering::SeqCst);
    let pick = |t: &NSTableView, row: usize| t.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(row), false); // no settle: that is the point
    c.scope_now(Scope::All);
    let all_rows = c.list().numberOfRows();

    // 1. a click returns at once while the answer takes 400 ms; the old list stays until the new one arrives
    TEST_DELAY_MS.store(400, Ordering::SeqCst);
    let (inboxes, unread) = (side_row(c, "All Inboxes"), side_row(c, "Unread"));
    let t = Instant::now();
    pick(c.sidebar(), unread);
    let took = t.elapsed().as_secs_f64() * 1000.0;
    check("async: choosing a folder returns at once while its answer takes 400 ms", took < 60.0, format!("{took:.1} ms"));
    check("async: the old list stays on screen until the new one arrives", c.list().numberOfRows() == all_rows && c.model().borrow().shown().0 == &Scope::All, format!("{} rows", c.list().numberOfRows()));
    c.settle();
    check("async: the answer then replaces it", c.model().borrow().shown().0 == &Scope::Unread && c.list().numberOfRows() as i64 == c.model().borrow().count_of(&Scope::Unread), format!("{} rows", c.list().numberOfRows()));

    // 2. fast switching: only the last request reads the store
    TEST_DELAY_MS.store(150, Ordering::SeqCst);
    let before = ran();
    let (flagged, inbox) = (side_row(c, "Flagged"), side_row(c, "INBOX"));
    for r in [inboxes, unread, flagged, inbox] { pick(c.sidebar(), r); }
    c.settle();
    let shown = c.model().borrow().shown().0.clone();
    check("async: four quick clicks read the store once, for the last folder", ran() - before == 1 && matches!(shown, Scope::Remote { .. }), format!("{} reads, showing {:?}", ran() - before, shown));

    // 3. rows below the first page draw blank at once and fill in when their page arrives
    TEST_DELAY_MS.store(0, Ordering::SeqCst);
    c.scope_now(Scope::All);
    let last = c.list().numberOfRows() as usize - 1;
    let far = (last / 200) * 200 + 5;
    let far = far.min(last);
    TEST_DELAY_MS.store(200, Ordering::SeqCst);
    let first = c.row_at(far);
    let wanted_page = far >= 200;
    check("async: a row whose page is not loaded is blank now (not waited for)", !wanted_page || first.is_none(), format!("row {far}: {}", first.is_some()));
    c.settle();
    check("async: the page arrives and the row is there", c.row_at(far).is_some(), format!("row {far}"));
    TEST_DELAY_MS.store(0, Ordering::SeqCst);

    // 4. a refresh that is still on its way never moves the selection the user has just made
    c.scope_now(Scope::All);
    select(c.list(), 1);
    let keep = c.selected_message_id();
    TEST_DELAY_MS.store(200, Ordering::SeqCst);
    c.refresh_all();                       // asks for the view with message `keep` selected...
    pick(c.list(), 4);                     // ...and the user picks another before it arrives
    let wanted = c.row_at(4).map(|r| r.id);
    c.settle();
    TEST_DELAY_MS.store(0, Ordering::SeqCst);
    check("async: a late refresh does not move the selection", c.selected_message_id() == wanted && wanted != keep && wanted.is_some(), format!("{:?} want {wanted:?} (was {keep:?})", c.selected_message_id()));

    // 5. reading a message: the click returns at once; the text arrives; quick clicks read only the last one
    c.loader().message_on_threads(true);
    TEST_DELAY_MS.store(300, Ordering::SeqCst);
    let t = Instant::now();
    pick(c.list(), 6);
    let took = t.elapsed().as_secs_f64() * 1000.0;
    check("async: selecting a message returns at once while its bytes take 300 ms to read", took < 60.0, format!("{took:.1} ms"));
    check("async: the reading pane shows nothing stale meanwhile", c.text().string().to_string().is_empty(), format!("{} chars", c.text().string().to_string().chars().count()));
    c.settle();
    c.wait_prepared(5.0);
    check("async: the message appears when it has been read", !c.text().string().to_string().is_empty(), String::new());
    TEST_DELAY_MS.store(150, Ordering::SeqCst);
    let before = ran();
    for r in [7, 8, 9, 10] { pick(c.list(), r); }
    c.settle();
    c.wait_prepared(5.0);
    check("async: four quick message clicks read one message", ran() - before == 1, format!("{} reads", ran() - before));
    TEST_DELAY_MS.store(0, Ordering::SeqCst);
    c.loader().message_on_threads(false);
    unsafe { c.sidebar().deselectAll(None) }; // the later suites click rows: none may already be the selected one
    c.scope_now(Scope::All);
}

pub fn run(c: &Controller) {
    let mut failures = 0;
    let mut check = |name: &str, ok: bool, detail: String| {
        println!("{} {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        if !ok { failures += 1; }
    };

    // The app itself starts on All Inboxes; the fixture's messages are local mail, so these checks start from "every message".
    c.scope_now(mail_core::sidebar::Scope::All);

    // 1. the window shows what the store holds
    let total = c.model().borrow().row_count();
    if wants("list") { check("list row count", c.list().numberOfRows() as usize == total && total > 0, format!("{} rows", total));
    }
    if wants("async") && !c.loader_inline() { async_checks(c, &mut check); }
    if wants("sidebar") {
        sidebar_checks(c, &mut check);
        // the sidebar checks end on some row: later suites expect "every message"
        c.scope_now(mail_core::sidebar::Scope::All);
    }
    if wants("sidebar") {
        // the footer: right side counts what the list shows, left side holds the status line, both inside the window
        let n = c.shown_rows();
        let right = c.footer_right_text();
        check("footer: the right side counts the rows in the list", right.starts_with(&format!("{} message", crate::footer::group_for_test(n))), right.clone());
        c.set_status("Hello footer");
        check("footer: set_status shows in the footer", c.status_text() == "Hello footer", c.status_text());
        let (win, f) = (c.window().contentView().expect("content").frame(), c.footer_frames());
        check("footer: both labels sit under the panes, inside the window", f.iter().all(|r| r.origin.y >= 0.0 && r.origin.y + r.size.height <= 26.0 && r.origin.x + r.size.width <= win.size.width), format!("{f:?} in {win:?}"));
        c.query_now("zzzz-no-such-text");
        check("footer: a search says results", c.footer_right_text() == "0 results", c.footer_right_text());
        c.query_now("");
        c.set_status("");
    }

    // 2. selecting a message shows it in the reading pane
    if wants("list") {
        select(c.list(), 0);
        let first = c.row_now(0).unwrap();
        let shown = c.text().string().to_string();
        check("reading pane shows selected subject", shown.contains(&first.subject), format!("{} chars shown", shown.chars().count()));
    }

    if wants("search") {
    // 4. search finds a Thai message and displays it intact
    let field = c.search_field();
    for term in ["ประชุม", "meeting", "invoice"] {
        field.setStringValue(&NSString::from_str(term));
        c.query_now(term);
        let n = c.list().numberOfRows();
        if n > 0 {
            select(c.list(), 0);
            let r = c.row_now(0).unwrap();
            let shown = c.text().string().to_string();
            check(&format!("search \"{term}\""), shown.contains(&r.subject), format!("{n} hits; first: {:?}", r.subject.chars().take(40).collect::<String>()));
            if term == "ประชุม" {
                // Thai must survive the trip into the text view unharmed
                let thai: usize = shown.chars().filter(|c| ('\u{0E00}'..='\u{0E7F}').contains(c)).count();
                check("Thai text intact in reading pane", thai > 0 && !shown.contains('\u{FFFD}'), format!("{thai} Thai characters, no replacement chars"));
            }
            break;
        }
    }

    // 5. clearing the search returns to the folder list
    field.setStringValue(&NSString::from_str(""));
    c.query_now("");
    check("clearing search restores list", c.list().numberOfRows() as usize == total, format!("{} rows", total));

    }

    if wants("cells") {
    // 6. every visible-style cell can be produced for a window of rows, fast
    let t = std::time::Instant::now();
    let mut chars = 0;
    for r in 0..200.min(total) {
        for col in ["from", "subject", "date"] { chars += c.cell_text(c.list(), col, r).len(); }
    }
    // The dot column marks exactly the unread rows.
    let dots = (0..total.min(200)).filter(|r| !c.cell_text(c.list(), "dot", *r).is_empty()).count();
    let unread = (0..total.min(200)).filter(|r| c.row_unread_for_test(*r)).count();
    check("unread rows (and only those) have a dot", dots == unread, format!("{dots} dots, {unread} unread"));
    println!("INFO produced 600 cells ({chars} bytes) in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);

    }

    if wants("tabs") { let t = std::time::Instant::now(); tab_checks(c, &mut check); println!("TIME tabs: {} ms", t.elapsed().as_millis()); }
    if c.store_dir().contains("mailapp-fixture") {
        type Suite = fn(&Controller, &mut dyn FnMut(&str, bool, String));
        let suites: [(&str, Suite); 15] = [("rich", rich_checks), ("history", history_checks), ("view", view_checks), ("columns", column_checks), ("grid", grid_checks), ("recipients", recipient_checks), ("tables", table_checks), ("tablecells", tablecell_checks), ("textlinks", textlink_checks), ("web", web_checks), ("refresh", refresh_checks), ("readstate", read_state_checks), ("flags", flag_checks), ("receipt", receipt_checks), ("compose", compose_checks)];
        for (name, f) in suites {
            if wants(name) { let t = std::time::Instant::now(); f(c, &mut check); println!("TIME {name}: {} ms", t.elapsed().as_millis()); }
        }
    }

    let rss = std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output()
        .ok().and_then(|o| String::from_utf8(o.stdout).ok()).unwrap_or_default();
    println!("INFO resident memory: {} MB", rss.trim().parse::<u64>().unwrap_or(0) / 1024);
    println!("{}", if failures == 0 { "SELFTEST PASSED" } else { "SELFTEST FAILED" });
    std::process::exit(if failures == 0 { 0 } else { 1 });
}

/// Render the window to a PNG by asking the views to draw themselves (needs no screen-recording permission),
/// showing a Thai search result so layout and text rendering can be inspected.
pub fn snapshot(c: &Controller, path: &str) {
    use objc2_app_kit::NSBitmapImageFileType;
    use objc2_foundation::NSDictionary;
    let term = std::env::var("SNAPSHOT_QUERY").unwrap_or_else(|_| "ประชุม".into());
    if let Some(id) = std::env::var("TAB_TIMING").ok().and_then(|v| v.parse::<i64>().ok()) {
        use std::time::Instant;
        c.query_now("");
        let pos = position_of(c, id).expect("message id in the list");
        select(c.list(), pos);
        let raw = c.model().borrow().raw(id).unwrap_or_default();
        println!("message {id}: {} KB raw", raw.len() / 1024);
        let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;
        for (name, kind) in [("Text", crate::prep::Kind::Text), ("Rich", crate::prep::Kind::Rich), ("Web clean", crate::prep::Kind::Web(mail_core::web::Look::Clean))] {
            let t = Instant::now(); let _ = crate::prep::prepare(id, kind, &raw); println!("  compute {name}: {:.1} ms (background thread in the app)", ms(t));
        }
        for round in 1..=2 {
            for tab in [Tab::Rich, Tab::Text, Tab::Web, Tab::Text] {
                c.set_tab(Tab::Text);
                let t = Instant::now();
                let before = c.web_loads();
                c.set_tab(tab); // inline prepare + apply (self-test mode)
                let apply_total = ms(t);
                let shown = if tab == Tab::Web { c.spin_until(10.0, &|| c.web_loads() > before); ms(t) } else { apply_total };
                println!("  round {round} switch to {tab:?}: {apply_total:.1} ms until set_tab returned (compute+apply), {shown:.1} ms until visible");
            }
        }
        std::process::exit(0);
    }
    if let Some(n) = std::env::var("LAYOUT_SCAN").ok().and_then(|v| v.parse::<usize>().ok()) {
        // how many of the first N messages scroll sideways in the Web tab (Clean look)?
        c.query_now("");
        c.set_tab(Tab::Web);
        let (mut wide, mut seen) = (vec![], 0);
        for i in 0..n.min(c.list().numberOfRows() as usize) {
            let before = c.web_loads();
            select(c.list(), i);
            c.spin_until(10.0, &|| c.web_loads() > before);
            let v = c.web_eval("document.documentElement.scrollWidth + ' ' + window.innerWidth").unwrap_or_default();
            let mut it = v.split_whitespace().filter_map(|x| x.parse::<f64>().ok());
            if let (Some(sw), Some(iw)) = (it.next(), it.next()) { seen += 1; if sw > iw + 1.0 { wide.push((i, sw)); } }
        }
        println!("web sideways scroll: {} of {} messages {:?}", wide.len(), seen, &wide[..wide.len().min(12)]);
        std::process::exit(0);
    }
    if let Some(id) = std::env::var("LAYOUT_REPORT").ok().and_then(|v| v.parse::<i64>().ok()) {
        c.query_now("");
        let pos = position_of(c, id).expect("message id in the list");
        select(c.list(), pos);
        c.window().contentView().expect("content view").layoutSubtreeIfNeeded();
        for tab in [Tab::Text, Tab::Rich, Tab::Web] {
            c.set_tab(tab);
            if tab == Tab::Web { c.spin_until(10.0, &|| c.web_loads() > 0); c.spin_until(1.0, &|| false); }
            c.window().contentView().expect("content view").layoutSubtreeIfNeeded();
            println!("{tab:?}: {}", c.layout_report(tab));
        }
        std::process::exit(0);
    }
    c.search_field().setStringValue(&NSString::from_str(&term));
    c.query_now(&term);
    // SNAPSHOT_TIME_SIDEBAR=1: how long the window thread is busy for each sidebar row (select, count, first page drawn) and for the
    // refresh after a sync event. Run on a COPY of a real store to find what makes the window freeze.
    if std::env::var_os("SNAPSHOT_TIME_SIDEBAR").is_some() {
        use std::time::Instant;
        let mut times: Vec<(f64, String)> = Vec::new();
        // two numbers per action: how long the window thread was busy (the click returned), and how long until the answer was shown
        let mut shown_times: Vec<(f64, String)> = Vec::new();
        for round in 0..2 {
            for (i, r) in c.side_rows().iter().enumerate() {
                if r.header || r.scope.is_none() { continue; }
                let t = Instant::now();
                c.sidebar().selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(i), false);
                let busy = t.elapsed().as_secs_f64() * 1000.0;
                c.settle();
                c.list().displayIfNeeded();
                c.settle();
                let name = format!("round {round} select {} (level {})", r.title, r.level);
                times.push((busy, name.clone()));
                shown_times.push((t.elapsed().as_secs_f64() * 1000.0, name));
            }
            let t = Instant::now();
            c.refresh_all();
            let busy = t.elapsed().as_secs_f64() * 1000.0;
            c.settle();
            times.push((busy, format!("round {round} refresh_all (after every sync event)")));
            shown_times.push((t.elapsed().as_secs_f64() * 1000.0, format!("round {round} refresh_all")));
        }
        shown_times.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        println!("loader: {}", if c.loader_inline() { "inline (every read happens on the window thread)" } else { "threads (reads happen off the window thread)" });
        println!("slowest until the answer is shown:");
        for (ms, what) in shown_times.iter().take(5) { println!("{ms:>8.1} ms  {what}"); }
        println!("longest the window thread was busy:");
        times.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap());
        for (ms, what) in times.iter().take(6) { println!("{ms:>8.1} ms  {what}"); }
        println!("{} measurements; click handling total {:.0} ms", times.len(), times.iter().map(|t| t.0).sum::<f64>());
        println!("applying the answers on the window thread: total {:.0} ms, longest single {:.1} ms",
                 crate::loader::APPLY_NS.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6, crate::loader::APPLY_MAX_NS.load(std::sync::atomic::Ordering::Relaxed) as f64 / 1e6);
        std::process::exit(0);
    }
    // SNAPSHOT_ALL=1: list every message (a copy of a store may have nothing in All Inboxes)
    if std::env::var_os("SNAPSHOT_ALL").is_some() { c.scope_now(mail_core::sidebar::Scope::All); }
    if c.list().numberOfRows() > 0 { select(c.list(), 0); }
    if let Some(id) = std::env::var("SNAPSHOT_ID").ok().and_then(|v| v.parse::<i64>().ok()) {
        c.search_field().setStringValue(&NSString::from_str(""));
        c.query_now("");
        let p = position_of(c, id);
        if let Some(p) = p { select(c.list(), p); }
    }
    match std::env::var("SNAPSHOT_TAB").as_deref() { Ok("rich") => c.set_tab(Tab::Rich), _ => {} }
    if let Ok(needle) = std::env::var("SNAPSHOT_SCROLL_TO") { c.scroll_rich_to(&needle); }
    if std::env::var_os("SNAPSHOT_GRID_RECTS").is_some() {
        // per row: the left edge of each column's cell and its width, to see whether the columns line up from row to row
        let mut rows: std::collections::BTreeMap<isize, Vec<(isize, isize, f64, f64)>> = Default::default();
        for (r, col, cs, x, w) in c.rich_cell_rects_for_test() { rows.entry(r).or_default().push((col, cs, x, w)); }
        for (r, cells) in rows.iter().take(14) { println!("ROW {r}: {}", cells.iter().map(|(c, cs, x, w)| format!("c{c}{}@{x:.1}+{w:.1}", if *cs > 1 { format!("x{cs}") } else { String::new() })).collect::<Vec<_>>().join(" ")); }
    }
    if std::env::var_os("SNAPSHOT_IMAGES").is_some() { c.show_images_for_test(); }
    // SNAPSHOT_MANAGE=<account id>: the Manage Folders window of that account instead of the main window
    let manage = std::env::var("SNAPSHOT_MANAGE").ok().map(|id| manage_for(c, &id).unwrap_or_else(|e| panic!("manage window: {e}")));
    let view = if let Some(m) = &manage {
        { let v = m.content_view().expect("manage content view"); unsafe { v.superview() }.unwrap_or(v) } // the frame view draws the window background too
    } else if std::env::var_os("SNAPSHOT_COMPOSE").is_some() {
        c.start_compose(Some(false)); // reply to the first search result; nothing is sent
        c.compose_force_light();
        c.compose_content_view().expect("compose window (is an outgoing server configured?)")
    } else {
        c.window().contentView().expect("content view")
    };
    view.layoutSubtreeIfNeeded();
    view.displayIfNeeded();
    let bounds = view.bounds();
    if path.ends_with(".pdf") {
        // Vector render: draws every control exactly as AppKit would (the bitmap path can omit some).
        let data = view.dataWithPDFInsideRect(bounds);
        let ok = data.writeToFile_atomically(&NSString::from_str(path), true);
        println!("snapshot {path} (pdf) written: {ok}");
        std::process::exit(if ok { 0 } else { 1 });
    }
    let rep = view.bitmapImageRepForCachingDisplayInRect(bounds).expect("bitmap");
    view.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }.expect("png");
    let ok = data.writeToFile_atomically(&NSString::from_str(path), true);
    println!("snapshot {} ({}x{}) written: {ok}", path, bounds.size.width, bounds.size.height);
    std::process::exit(if ok { 0 } else { 1 });
}

/// Synthetic mailbox covering every script we care about, for tests that must not touch real mail.
/// Differential layout fixtures: the same page with remote images (blocked, so the stand-in is drawn) and with real PNGs of known
/// proportions. Horizontal geometry must agree; heights may not (the stand-in guesses them).
const DIFF_LAYOUTS: &[(&str, &[&str])] = &[
    ("slices", &["s0", "n0", "n1", "n2", "n3", "c0", "c1", "t0", "t1", "t2", "x0", "x1", "x2", "x3", "x4", "x5"]),
    ("bare cells", &["b0", "b1", "b2"]),
    ("image beside text", &["d0", "d1"]),
    ("nested tables", &["e0", "e1"]),
    ("pixel-width cells", &["f0", "f1", "f2"]),
    ("widths only in style", &["g0", "g1"]),
    ("inline-block columns", &["h0", "h1", "h2"]),
    ("icons in a text line", &["i0", "i1"]),
    ("known limit: image narrower than its cell", &["j0", "j1"]),
];

/// A valid 1-bit grey PNG of w x h (stored deflate blocks, no compression library).
fn tiny_png(w: u32, h: u32) -> Vec<u8> {
    fn crc(d: &[u8]) -> u32 { let mut c = !0u32; for &b in d { c ^= b as u32; for _ in 0..8 { c = if c & 1 != 0 { 0xEDB88320 ^ (c >> 1) } else { c >> 1 }; } } !c }
    fn chunk(o: &mut Vec<u8>, t: &[u8; 4], d: &[u8]) { o.extend((d.len() as u32).to_be_bytes()); let mut x = t.to_vec(); x.extend(d); o.extend(&x); o.extend(crc(&x).to_be_bytes()); }
    let row = ((w + 7) / 8) as usize;
    let mut raw = Vec::new();
    for _ in 0..h { raw.push(0); raw.extend(std::iter::repeat(0x55).take(row)); }
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (i, b) in blocks.iter().enumerate() { z.push((i + 1 == blocks.len()) as u8); z.extend((b.len() as u16).to_le_bytes()); z.extend((!(b.len() as u16)).to_le_bytes()); z.extend(*b); }
    let (mut a, mut bb) = (1u32, 0u32); for &x in &raw { a = (a + x as u32) % 65521; bb = (bb + a) % 65521; }
    z.extend(((bb << 16) | a).to_be_bytes());
    let mut o = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::new(); ihdr.extend(w.to_be_bytes()); ihdr.extend(h.to_be_bytes()); ihdr.extend([1, 0, 0, 0, 0]);
    chunk(&mut o, b"IHDR", &ihdr); chunk(&mut o, b"IDAT", &z); chunk(&mut o, b"IEND", &[]);
    o
}

/// The page for the differential test. `real`: every image is a real PNG at the design size (as a newsletter ships it), same proportions; otherwise a remote URL.
fn diff_page(real: bool) -> String {
    let img = |id: &str, w: f64, ratio: f64, attr_w: bool, style: &str| -> String {
        let src = if real { format!("data:image/png;base64,{}", b64(&tiny_png((w.ceil() as u32).max(2), ((w.ceil() * ratio).round() as u32).max(1)))) } else { format!("https://cdn.example/{id}.png") };
        let wa = if attr_w { format!(" width=\"{w}\"") } else { String::new() };
        format!("<img id=\"{id}\" src=\"{src}\"{wa} height=\"auto\" style=\"{style}\">")
    };
    let fill = "display:block;width:100%;height:auto";
    let mut h = String::new();
    // slices: a band, 4 x 25%, 2 x 50%, 3 x 33%, 6 x 1/6, every cell filled by its picture (the Bee / Iterable shape)
    h.push_str(&format!("<table width=\"600\" style=\"width:600px\"><tr><td width=\"100%\">{}</td></tr></table>", img("s0", 600.0, 0.66, true, fill)));
    h.push_str(&format!("<table width=\"600\" style=\"width:600px\"><tr>{}</tr></table>", (0..4).map(|i| format!("<td width=\"25%\">{}</td>", img(&format!("n{i}"), 150.0, 0.5 + i as f64 * 0.1, true, fill))).collect::<String>()));
    h.push_str(&format!("<table width=\"600\" style=\"width:600px\"><tr>{}</tr></table>", (0..2).map(|i| format!("<td width=\"50%\">{}</td>", img(&format!("c{i}"), 300.0, 1.2 - i as f64 * 0.4, true, fill))).collect::<String>()));
    h.push_str(&format!("<table width=\"600\" style=\"width:600px\"><tr>{}</tr></table>", (0..3).map(|i| format!("<td width=\"33.333333333333336%\">{}</td>", img(&format!("t{i}"), 200.0, 0.3 + i as f64 * 0.5, true, fill))).collect::<String>()));
    h.push_str(&format!("<table width=\"600\" style=\"width:600px\"><tr>{}</tr></table>", (0..6).map(|i| format!("<td width=\"16.666666666666668%\">{}</td>", img(&format!("x{i}"), 100.0, 1.0, true, fill))).collect::<String>()));
    h.push_str(&format!("<p>bare</p><table width=\"600\"><tr>{}</tr></table>", (0..3).map(|i| format!("<td>{}</td>", img(&format!("b{i}"), 200.0, 0.75, true, ""))).collect::<String>()));
    h.push_str(&format!("<p>beside text</p><table width=\"600\"><tr><td>{}</td><td id=\"d1\">A column of words that has to wrap over several lines, because it is much longer than the picture next to it, and it must keep the room it needs.</td></tr></table>", img("d0", 150.0, 1.0, true, "")));
    h.push_str(&format!("<p>nested</p><table width=\"100%\"><tr><td><table width=\"600\"><tr>{}</tr></table></td></tr></table>", (0..2).map(|i| format!("<td width=\"50%\">{}</td>", img(&format!("e{i}"), 300.0, 0.5, true, "width:100%;height:auto"))).collect::<String>()));
    h.push_str(&format!("<p>pixel cells</p><table width=\"600\"><tr>{}</tr></table>", (0..3).map(|i| format!("<td width=\"200\">{}</td>", img(&format!("f{i}"), 200.0, 0.5, true, "width:100%;height:auto"))).collect::<String>()));
    h.push_str(&format!("<p>style only</p><table style=\"width:600px\"><tr>{}</tr></table>", (0..2).map(|i| format!("<td style=\"width:50%\">{}</td>", img(&format!("g{i}"), 300.0, 0.4, false, "width:300px;height:auto"))).collect::<String>()));
    h.push_str(&format!("<p>inline-block</p><div style=\"width:600px\">{}</div>", (0..3).map(|i| format!("<div style=\"display:inline-block;width:200px;vertical-align:top\">{}</div>", img(&format!("h{i}"), 200.0, 0.6, true, "width:100%;height:auto"))).collect::<String>()));
    h.push_str(&format!("<p>icons <img id=\"i0\" src=\"{}\" width=\"40\" height=\"auto\"> in a line of text <img id=\"i1\" src=\"{}\" width=\"40\" height=\"auto\"> end</p>",
        if real { format!("data:image/png;base64,{}", b64(&tiny_png(40, 40))) } else { "https://cdn.example/i0.png".into() },
        if real { format!("data:image/png;base64,{}", b64(&tiny_png(40, 40))) } else { "https://cdn.example/i1.png".into() }));
    h.push_str(&format!("<p>narrower than cell</p><table width=\"400\"><tr>{}</tr></table>", (0..2).map(|i| format!("<td width=\"50%\">{}</td>", img(&format!("j{i}"), 150.0, 0.5, true, "width:100%;height:auto"))).collect::<String>()));
    h
}

pub fn fixture(st: &Store) {
    st.add_account(&mail_core::AccountRow { id: "fx".into(), host: "imap.fixture.invalid".into(), port: 993, username: "me@example.com".into(), ..Default::default() }).unwrap();
    st.set_smtp("fx", &mail_core::SmtpSettings { host: "smtp.fixture.invalid".into(), port: 465, security: "implicit".into(), username: None }, "", "Fixture Me").unwrap();
    // content-rendering messages: skipped when only list/sidebar/search suites run (--only=)
    if !light() {
    // an HTML message: bold/italic, a safe link, an unsafe link, an embedded PNG and a remote image
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    let html = "<html><body><h2>Big heading</h2><p>Hello <b>Bold</b> and <i>Ital</i> and <a href=\"https://example.com/x\">site</a> and <a href=\"javascript:alert(1)\">evil</a>.</p><ul><li>one</li><li>two</li></ul><p><img src=\"cid:pic@x\"> <img src=\"https://remote.example/p.png\" alt=\"Banner\"> <img src=\"https://track.example/t.gif\" width=\"1\" height=\"1\"></p></body></html>";
    let raw = format!("From: html@example.com\r\nTo: me@example.com\r\nSubject: HTML styles test\r\nDate: Sat, 01 Jan 2028 10:00:00 +0000\r\nMessage-ID: <html1@x>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=R\r\n\r\n--R\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n--R\r\nContent-Type: image/png; name=\"pic.png\"\r\nContent-ID: <pic@x>\r\nContent-Transfer-Encoding: base64\r\n\r\n{png}\r\n--R--\r\n");
    st.ingest(raw.as_bytes(), "INBOX").unwrap();
    // a message with a wide data table (like the credit statements), and a layout-only one
    let table = "<p>Dear team,</p><table border=\"1\"><tr><th>Customer</th><th>Code</th><th>Limit</th><th>Balance</th><th>Available</th></tr><tr><td>20076</td><td>Q421</td><td>70,000,000</td><td>31,276,951</td><td>38,723,049</td></tr><tr><td>20077</td><td>B07</td><td>10,000</td><td></td><td>5,000</td></tr></table><p>Regards</p>";
    st.ingest(format!("From: report@example.com\r\nTo: me@example.com\r\nSubject: Table test\r\nDate: Mon, 01 Jan 2029 10:00:00 +0000\r\nMessage-ID: <tbl1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{table}\r\n").as_bytes(), "INBOX").unwrap();
    // data tables drawn as real cells (suite `tablecells`): a header with Thai SARA AM, a banner span, a link, a number column, a merged cell; and one too wide for the pane
    let cells_html = "<p>Intro paragraph before the table.</p><table border=\"1\"><tr><th>จำนวนเงิน</th><th>Item</th><th>Amount</th></tr><tr><td colspan=\"2\"><b>Banner row</b></td><td>5</td></tr><tr><td>A1</td><td><a href=\"https://example.com/i\">Oil filter</a></td><td>1,250</td></tr><tr><td>A2</td><td>Brake pad</td><td>33.5</td></tr><tr><td rowspan=\"2\">Merged</td><td>x</td><td>7</td></tr><tr><td>y</td><td>8</td></tr></table><p>ทำ text after the table.</p>";
    st.ingest(format!("From: report@example.com\r\nTo: me@example.com\r\nSubject: Cells test\r\nDate: Tue, 02 Jan 2029 10:00:00 +0000\r\nMessage-ID: <cells1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{cells_html}\r\n").as_bytes(), "INBOX").unwrap();
    let wide_rows: String = (0..3).map(|r| format!("<tr>{}</tr>", (0..12).map(|c| format!("<td>Column-{c}-row-{r}</td>")).collect::<String>())).collect();
    let wide_html = format!("<p>Ordinary text above a very wide table, long enough that it needs more than one line in a narrow pane, so that wrapping at the pane width and not at the width of the table can be seen.</p><table border=\"1\">{wide_rows}</table><p>After.</p>");
    st.ingest(format!("From: report@example.com\r\nTo: me@example.com\r\nSubject: Wide cells test\r\nDate: Wed, 03 Jan 2029 10:00:00 +0000\r\nMessage-ID: <cells2@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{wide_html}\r\n").as_bytes(), "INBOX").unwrap();
    // plain text with links of every kind (suite `textlinks`)
    st.ingest("From: news@example.com\r\nTo: me@example.com\r\nSubject: Links test\r\nDate: Thu, 04 Jan 2029 10:00:00 +0000\r\nMessage-ID: <links1@x>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nHello\r\n\r\n<https://www.example.com/long/path/that/hides/things?utm_source=news&id=12345>\r\n\r\nSee https://short.example/a?x=1 and https://bare.example now.\r\nMail mailto:me@example.com?subject=hi or https://paypal.com@evil.example/login?x=1.\r\n".as_bytes(), "INBOX").unwrap();
    st.ingest("From: somchai@example.com\r\nTo: me@example.com\r\nSubject: RE: Order 4471\r\nDate: Sun, 02 Jan 2028 10:00:00 +0000\r\nMessage-ID: <chain1@x>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nThanks, I will check and revert tomorrow. ขอบคุณครับ\r\n\r\nBest regards,\r\nSomchai\r\n\r\nFrom: Malee Suksan <malee@example.com>\r\nSent: Tuesday, December 12, 2023 4:17 PM\r\nTo: Somchai\r\nSubject: RE: Order 4471\r\n\r\nPlease confirm the order today. SECRETWORD-OLD\r\n\r\nFrom: Somchai <somchai@example.com>\r\nSent: Monday, December 11, 2023 9:02 AM\r\nSubject: Order 4471\r\n\r\nPlacing the order as discussed.\r\n".as_bytes(), "INBOX").unwrap();
    st.ingest("From: messy@example.com\r\nTo: me@example.com\r\nSubject: Messy styles test\r\nDate: Mon, 03 Jan 2028 10:00:00 +0000\r\nMessage-ID: <messy1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p id=\"big\" style=\"font-size:30pt;margin:50px;line-height:3\">สวัสดี Big text</p><p>&nbsp;</p><p id=\"small\" style=\"font-size:7pt\">tiny</p><font id=\"f\" size=\"7\" face=\"Papyrus\">fonty</font><br><br><br><br><br><span id=\"red\" style=\"color:#f00\">red end</span><h1 id=\"hh\" style=\"font-size:11px;font-weight:400\">footer line</h1>\r\n".as_bytes(), "INBOX").unwrap();
    {
        let para = "<p>Quarterly report: ขอบคุณครับ <b>bold</b> <a href=\"https://example.com/x\">link</a> 日本語 and more text to make the paragraph longer.</p>";
        let big = format!("From: big@example.com\r\nTo: me@example.com\r\nSubject: Big test\r\nDate: Thu, 30 Dec 2027 10:00:00 +0000\r\nMessage-ID: <big1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{}\r\n", para.repeat(30000));
        st.ingest(big.as_bytes(), "INBOX").unwrap();
    }
    st.ingest("From: wide@example.com\r\nTo: me@example.com\r\nSubject: Wide table test\r\nDate: Wed, 29 Dec 2027 10:00:00 +0000\r\nMessage-ID: <wide1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<table width=\"1200\" style=\"width:1200px\"><tr><td width=\"600\" nowrap style=\"white-space:nowrap\">A long cell that the sender refuses to wrap: ข้อความภาษาไทยที่ยาวมากไม่มีที่ว่างให้ตัดบรรทัด and more words here</td><td width=\"600\">second column text</td></tr></table>\r\n".as_bytes(), "INBOX").unwrap();
    {
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
        let html = "<img id=\"a\" src=\"cid:pic@x\" width=\"1200\" height=\"100\"><img id=\"b\" src=\"cid:pic@x\" style=\"width:1200px;height:50px\"><img id=\"c\" src=\"cid:pic@x\" style=\"height:20px\">";
        let raw = format!("From: img@example.com\r\nTo: me@example.com\r\nSubject: Image ratio test\r\nDate: Tue, 28 Dec 2027 10:00:00 +0000\r\nMessage-ID: <imgratio1@x>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=R\r\n\r\n--R\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n--R\r\nContent-Type: image/png; name=\"pic.png\"\r\nContent-ID: <pic@x>\r\nContent-Transfer-Encoding: base64\r\n\r\n{png}\r\n--R--\r\n");
        st.ingest(raw.as_bytes(), "INBOX").unwrap();
    }
    // remote images are never fetched; the boxes the sender sized must still occupy that space
    st.ingest("From: layout@example.com\r\nTo: me@example.com\r\nSubject: Remote layout test\r\nDate: Fri, 10 Dec 2027 10:00:00 +0000\r\nMessage-ID: <remotelay1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Remote layout.</p><img id=\"banner\" src=\"https://cdn.example/banner.png\" width=\"600\" height=\"200\" alt=\"Sale\"><img id=\"logo\" src=\"https://cdn.example/logo.png\" style=\"width:80px;height:40px\" alt=\"Logo\"><img id=\"gap\" src=\"https://t.example/s.gif\" width=\"20\" height=\"40\"><img id=\"bar\" src=\"https://cdn.example/bar.png\" width=\"100%\" height=\"12\" alt=\"rule\"><img id=\"px\" src=\"https://t.example/t.gif\" width=\"1\" height=\"1\">\r\n".as_bytes(), "INBOX").unwrap();
    // a newsletter skeleton: height left to the picture, columns stated on the cells
    st.ingest("From: layout@example.com\r\nTo: me@example.com\r\nSubject: Outline test\r\nDate: Sat, 11 Dec 2027 10:00:00 +0000\r\nMessage-ID: <outline1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<table width=\"600\" style=\"width:600px\"><tr><td><img id=\"band\" src=\"https://cdn.example/band.png\" width=\"600\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td></tr></table><table width=\"600\" style=\"width:600px\"><tr><td width=\"25%\"><img id=\"n1\" src=\"https://cdn.example/n.png\" width=\"150\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td><td width=\"25%\"><img id=\"n2\" src=\"https://cdn.example/n.png\" width=\"150\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td><td width=\"25%\"><img id=\"n3\" src=\"https://cdn.example/n.png\" width=\"150\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td><td width=\"25%\"><img id=\"n4\" src=\"https://cdn.example/n.png\" width=\"150\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td></tr></table><table width=\"600\" style=\"width:600px\"><tr><td width=\"50%\"><img id=\"c1\" src=\"https://cdn.example/c.png\" width=\"300\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td><td width=\"50%\"><img id=\"c2\" src=\"https://cdn.example/c.png\" width=\"300\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td></tr></table>\r\n".as_bytes(), "INBOX").unwrap();
    // no widths on the cells, an image column beside a text column, and a table inside a table
    st.ingest("From: layout@example.com\r\nTo: me@example.com\r\nSubject: Outline plain test\r\nDate: Sun, 12 Dec 2027 10:00:00 +0000\r\nMessage-ID: <outline2@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<table width=\"600\"><tr><td><img id=\"p1\" src=\"https://cdn.example/a.png\" width=\"200\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td><td><img id=\"p2\" src=\"https://cdn.example/a.png\" width=\"200\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td><td><img id=\"p3\" src=\"https://cdn.example/a.png\" width=\"200\" height=\"auto\" style=\"display:block;width:100%;height:auto\"></td></tr></table><table width=\"600\"><tr><td><img id=\"side\" src=\"https://cdn.example/s.png\" width=\"150\" height=\"auto\"></td><td id=\"txt\">TEXTCOLUMN a paragraph of words that wraps across several lines because this column must keep the room it needs and not be squeezed into an equal share by the image beside it.</td></tr></table><table width=\"100%\"><tr><td><table width=\"600\"><tr><td width=\"50%\"><img id=\"q1\" src=\"https://cdn.example/q.png\" width=\"300\" height=\"auto\" style=\"width:100%;height:auto\"></td><td width=\"50%\"><img id=\"q2\" src=\"https://cdn.example/q.png\" width=\"300\" height=\"auto\" style=\"width:100%;height:auto\"></td></tr></table></td></tr></table>\r\n".as_bytes(), "INBOX").unwrap();
    for (real, subject, mid) in [(false, "Diff stand-in test", "diffa"), (true, "Diff real test", "diffb")] {
        st.ingest(format!("From: layout@example.com\r\nTo: me@example.com\r\nSubject: {subject}\r\nDate: Mon, 13 Dec 2027 10:00:00 +0000\r\nMessage-ID: <{mid}@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{}\r\n", diff_page(real)).as_bytes(), "INBOX").unwrap();
    }
    // a centred 400px column (margin:0 auto, align=center) with an icon row in percentage cells and a centred line: Clean must keep its places
    st.ingest("From: layout@example.com\r\nTo: me@example.com\r\nSubject: Centre test\r\nDate: Tue, 14 Dec 2027 10:00:00 +0000\r\nMessage-ID: <centre1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<table width=\"100%\"><tr><td><table id=\"kt\" align=\"center\" width=\"400\" style=\"width:400px;margin:0 auto\"><tr><td id=\"kh\" width=\"100%\" style=\"text-align:center\"><p id=\"kp\" style=\"margin:0;text-align:center\"><b>Centred line of text</b></p></td></tr></table><table align=\"center\" width=\"400\" style=\"width:400px;margin:0 auto\"><tr><td width=\"33.3%\"><img id=\"k0\" src=\"https://cdn.example/a.png\" width=\"40\" height=\"auto\" style=\"display:block;margin:0 auto\"></td><td width=\"33.3%\"><img id=\"k1\" src=\"https://cdn.example/a.png\" width=\"40\" height=\"auto\" style=\"display:block;margin:0 auto\"></td><td width=\"33.3%\"><img id=\"k2\" src=\"https://cdn.example/a.png\" width=\"40\" height=\"auto\" style=\"display:block;margin:0 auto\"></td></tr></table></td></tr></table>\r\n".as_bytes(), "INBOX").unwrap();
    // the Instagram shape: an unsized centred table, the column stated only by max-width / min-width on a block
    st.ingest("From: layout@example.com\r\nTo: me@example.com\r\nSubject: Container test\r\nDate: Wed, 15 Dec 2027 10:00:00 +0000\r\nMessage-ID: <container1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<table align=\"center\" id=\"ce\" style=\"border-collapse:collapse\"><tr><td><div id=\"cd\" style=\"max-width:400px;min-width:300px\"><p>A long paragraph of words that is much wider than the column the sender asked for, so that the column width is decided by the stated maximum and not by the text, repeated: the quick brown fox jumps over the lazy dog, the quick brown fox jumps over the lazy dog, the quick brown fox jumps over the lazy dog.</p><table width=\"100%\"><tr><td id=\"cc\">cell</td></tr></table></div></td></tr></table>\r\n".as_bytes(), "INBOX").unwrap();
    // the Instagram canvas: nothing states the outer width; a fixed 394px table inside it decides it, and long text must not widen it
    st.ingest("From: layout@example.com\r\nTo: me@example.com\r\nSubject: Fixed inner test\r\nDate: Thu, 16 Dec 2027 10:00:00 +0000\r\nMessage-ID: <fixedinner1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<table align=\"center\" id=\"fe\" style=\"border-collapse:collapse\"><tr><td><table width=\"100%\"><tr><td width=\"16\" style=\"display:block;width:16px\">&nbsp;&nbsp;&nbsp;</td><td><table width=\"100%\"><tr><td><table id=\"fi\" width=\"394\" style=\"width:394px;margin:0 auto\"><tr><td id=\"fc\" width=\"394px\"><p>A long caption that is much wider than three hundred and ninety four pixels when it is set on one line, so that the width of the column is the number the sender wrote and not the length of the text: the quick brown fox jumps over the lazy dog and keeps running past the end of the line.</p></td></tr></table></td></tr><tr><td><table width=\"342px\" style=\"width:342px;margin:0 auto\"><tr><td>Another fixed block with some words in it that also run on and on and on.</td></tr></table></td></tr></table></td><td width=\"16\" style=\"display:block;width:16px\">&nbsp;&nbsp;&nbsp;</td></tr></table></td></tr></table>\r\n".as_bytes(), "INBOX").unwrap();
    st.ingest("From: cols@example.com\r\nTo: me@example.com\r\nSubject: Columns test\r\nDate: Mon, 27 Dec 2027 10:00:00 +0000\r\nMessage-ID: <cols1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Intro paragraph before the table, long enough to matter.</p><table><tr><td><p>short</p></td><td><p>SECONDCELL-A</p></td><td><p>tail one</p></td></tr><tr><td><p>a much longer first cell ขอบคุณครับ</p></td><td><p>SECONDCELL-B</p></td></tr><tr><td><p>middle cell</p></td><td><p>SECONDCELL-C</p></td><td><p>tail three</p></td></tr></table><p>after the table</p>\r\n".as_bytes(), "INBOX").unwrap();
    st.ingest("From: grid@example.com\r\nTo: me@example.com\r\nSubject: Grid test\r\nDate: Sun, 26 Dec 2027 10:00:00 +0000\r\nMessage-ID: <grid1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Report intro paragraph that is long enough to count as text.</p><table><tr><td rowspan=2>Group</td><td>alpha item</td><td>1</td><td>note a</td></tr><tr><td>beta longer item here</td><td>1,250</td><td></td></tr><tr><td></td><td>gamma</td><td>33.3%</td><td>note c</td></tr><tr><td>total</td><td>done</td></tr></table><p>after</p>\r\n".as_bytes(), "INBOX").unwrap();
    {
        // long To and Cc lists (a mailing list), one name with a comma in it
        let to: Vec<String> = (1..=40).map(|i| if i == 7 { "\"Doe, John\" <doe.john@example.com>".to_string() } else { format!("Person Number{i:02} <person{i:02}@example.com>") }).collect();
        let cc: Vec<String> = (1..=30).map(|i| format!("cc{i:02}@example.org")).collect();
        let raw = format!("From: Lists Owner <owner@example.com>\r\nTo: {}\r\nCc: {}\r\nSubject: Recipients test\r\nDate: Sat, 25 Dec 2027 10:00:00 +0000\r\nMessage-ID: <rcpt1@x>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nBody of the recipients test.\r\n", to.join(",\r\n "), cc.join(",\r\n "));
        st.ingest(raw.as_bytes(), "INBOX").unwrap();
    }
    st.ingest("From: list@example.com\r\nTo: me@example.com\r\nSubject: List chain\r\nDate: Fri, 31 Dec 2027 10:00:00 +0000\r\nMessage-ID: <listchain1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Thanks, noted. Please see below and tell me what you think about it.</p><p>From: Malee Suksan &lt;malee@example.com&gt;<br>Sent: Tuesday, December 12, 2023 4:17 PM<br>To: Somchai<br>Subject: List chain</p><p>OLDPARA before the list</p><ul><li>OLDLIST item one</li><li>OLDLIST item two</li></ul><p>OLDPARA after the list</p>\r\n".as_bytes(), "INBOX").unwrap();
    st.ingest("From: owa@example.com\r\nTo: me@example.com\r\nSubject: Web chain test\r\nDate: Tue, 01 Dec 2026 10:00:00 +0000\r\nMessage-ID: <webchain1@x>\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Thanks, I will check and revert tomorrow.</p><hr><div id=\"divRplyFwdMsg\"><b>From:</b> Malee Suksan<br><b>Sent:</b> Tuesday, December 12, 2023 4:17 PM<br><b>Subject:</b> RE: Order 4471</div><div>OLDWEB-ONE please confirm.</div><div><div style=\"border:none;border-top:solid #E1E1E1 1.0pt\"><p><b>From:</b> Somchai<br><b>Sent:</b> Monday, December 11, 2023 9:02 AM<br><b>Subject:</b> Order 4471</p></div></div><div>OLDWEB-TWO placing the order.</div>\r\n".as_bytes(), "INBOX").unwrap();
    }
    // an imported tree with a parent folder (starts folded in the sidebar)
    for (i, mb) in [(1, "Old/2023"), (2, "Old/2024")] {
        st.ingest(format!("From: old{i}@example.com\r\nTo: me@example.com\r\nSubject: old {i}\r\nDate: Sat, 01 Jan 2022 10:0{i}:00 +0000\r\nMessage-ID: <old{i}@x>\r\n\r\nold body {i}\r\n").as_bytes(), mb).unwrap();
    }
    for i in 0..600u32 {
        let (folder, subject, body) = match i {
            _ if i % 7 == 0 => ("INBOX", format!("ประชุมทีมประจำสัปดาห์ {i}"), "พรุ่งนี้ 10 โมง ห้องประชุมใหญ่ 🎉".to_string()),
            _ if i % 11 == 0 => ("INBOX", format!("会議のお知らせ {i}"), "明日の会議は10時です。".to_string()),
            _ if i % 13 == 0 => ("Archive", format!("项目更新 {i}"), "你好，世界。进度正常。".to_string()),
            _ => (if i % 2 == 0 { "INBOX" } else { "Archive" }, format!("Report number {i}"), format!("Plain English body {i}")),
        };
        let raw = format!(
            "From: sender{i}@example.com\r\nTo: me@example.com\r\nSubject: =?UTF-8?B?{}?=\r\nDate: Mon, 01 Jan 2024 {:02}:{:02}:00 +0000\r\nMessage-ID: <fx{i}@x>\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n{body}\r\n",
            b64(subject.as_bytes()), (i / 60) % 24, i % 60);
        let (id, _) = st.ingest(raw.as_bytes(), folder).unwrap();
        if folder == "INBOX" { st.record_remote("fx", "INBOX", i + 1, id, if i % 3 == 0 { 0 } else { mail_core::SEEN }).unwrap(); }
    }
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 { out.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' }); }
    }
    out
}

fn inject(dir: &str, n: u32, subject: &str) {
    let st = Store::open(dir).unwrap();
    let raw = format!("From: new{n}@example.com\r\nSubject: {subject}\r\nDate: Tue, 01 Jan 2030 00:{:02}:00 +0000\r\nMessage-ID: <inj{n}@x>\r\n\r\nfresh mail {n}\r\n", n % 60);
    let (id, _) = st.ingest(raw.as_bytes(), "INBOX").unwrap();
    st.record_remote("fx", "INBOX", 10_000 + n, id, 0).unwrap(); // unread on the server
}

/// New mail arriving from another connection / thread, as the sync engine does it.
/// The mailbox tree: groups, headers, per-account folders, imported archive tree, folding.
pub fn sidebar_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use mail_core::sidebar::Scope;
    let rows = c.side_rows();
    let heads: Vec<&str> = rows.iter().filter(|r| r.header).map(|r| r.title.as_str()).collect();
    check("sidebar: groups in order", heads == ["Favorites", "Accounts", "Imported"], format!("{heads:?}"));
    check("sidebar: row count matches the table", c.sidebar().numberOfRows() as usize == rows.len(), format!("{} rows", rows.len()));
    let total = c.model().borrow().count_of(&Scope::All) as usize;

    // choosing rows narrows the list; the sidebar's own count and the list agree
    let acct = rows.iter().find(|r| r.scope.as_ref().is_some_and(|s| matches!(s, Scope::Account(_)))).cloned();
    check("sidebar: the account shows under Accounts with a short name", acct.as_ref().is_some_and(|a| a.title == "example" && a.expandable && a.expanded), format!("{:?}", acct.as_ref().map(|a| &a.title)));
    let inbox = side_row(c, "INBOX");
    select(c.sidebar(), inbox);
    let n = c.side_rows()[inbox].count as usize;
    check("sidebar: account INBOX narrows the list to its own messages", c.list().numberOfRows() as usize == n && n > 0 && n < total, format!("{total} -> {n} rows"));
    let all_inboxes = side_row(c, "All Inboxes");
    select(c.sidebar(), all_inboxes);
    check("sidebar: All Inboxes lists every account's INBOX", c.list().numberOfRows() as usize == c.side_rows()[all_inboxes].count as usize, format!("{} rows", c.list().numberOfRows()));
    let unread = side_row(c, "Unread");
    select(c.sidebar(), unread);
    check("sidebar: Unread lists exactly the unread messages", c.list().numberOfRows() as i64 == c.model().borrow().count_of(&Scope::Unread) && unread_total(c) > 0, format!("{} unread", unread_total(c)));
    let arch = side_row(c, "Archive");
    select(c.sidebar(), arch);
    check("sidebar: an imported folder narrows the list", c.list().numberOfRows() as usize == c.side_rows()[arch].count as usize && c.list().numberOfRows() > 0, format!("{} rows", c.list().numberOfRows()));
    check("sidebar: there is no All Mail entry", !rows.iter().any(|r| r.title == "All Mail"), String::new());

    // folding: a parent combines its children, starts folded, double-click unfolds
    let old = side_row(c, "Old");
    let before = c.side_rows().len();
    check("sidebar: archive parent starts folded and counts its children", { let r = &c.side_rows()[old]; r.expandable && !r.expanded && r.count == 2 }, format!("{:?}", c.side_rows()[old].count));
    select(c.sidebar(), old);
    check("sidebar: selecting the parent lists both children's messages", c.list().numberOfRows() == 2, format!("{} rows", c.list().numberOfRows()));
    c.toggle_side(old as isize);
    check("sidebar: unfolding adds the children and keeps the selection", c.side_rows().len() == before + 2 && c.sidebar().selectedRow() == old as isize, format!("{} -> {} rows", before, c.side_rows().len()));
    c.toggle_side(old as isize);
    check("sidebar: folding hides them again", c.side_rows().len() == before, format!("{} rows", c.side_rows().len()));
    c.toggle_side(0); // a group header: nothing happens
    check("sidebar: headers do not fold", c.side_rows().len() == before, String::new());
    select(c.sidebar(), side_row(c, "All Inboxes"));

    // keyboard: Left/Right fold and walk the tree through real key events; typing matches folder names
    {
        use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
        let key = |t: &objc2_app_kit::NSTableView, code: u16| {
            let ev = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
                NSEventType::KeyDown, objc2_foundation::NSPoint::ZERO, NSEventModifierFlags::empty(), 0.0, 0, None,
                &objc2_foundation::NSString::from_str(""), &objc2_foundation::NSString::from_str(""), false, code);
            if let Some(ev) = ev { t.keyDown(&ev); }
        };
        let t = c.sidebar();
        let cls = t.class().name().to_string_lossy().into_owned();
        let acct = c.side_rows().iter().position(|r| r.role == mail_core::sidebar::Role::Account).expect("an account row");
        select(t, acct);
        let open_rows = c.side_rows().len();
        key(t, 123); // Left on an unfolded account folds it
        let folded = c.side_rows().len() < open_rows && !c.side_rows()[acct].expanded;
        key(t, 124); // Right unfolds it
        let unfolded = c.side_rows().len() == open_rows && c.side_rows()[acct].expanded;
        key(t, 124); // Right again: goes to its first folder
        let first = t.selectedRow() as usize == acct + 1;
        key(t, 123); // Left on that folder: back to the account
        let back = t.selectedRow() as usize == acct;
        check("keyboard: Left and Right fold, unfold and walk the sidebar tree (real key events)", cls.contains("MMailSideTable") && folded && unfolded && first && back, format!("{cls} {folded} {unfolded} {first} {back}"));
        let rows = c.side_rows();
        let head = rows.iter().position(|r| r.header).unwrap();
        check("keyboard: typing matches a folder's name, never a heading", c.type_select_text(acct as isize).as_deref() == Some(rows[acct].title.as_str()) && c.type_select_text(head as isize).is_none() && c.type_select_text(-1).is_none() && c.type_select_text(9999).is_none(), String::new());
        let tip = c.tooltip_text(acct as isize).unwrap_or_default();
        check("sidebar: hovering a row says its whole name and totals; a heading says nothing", tip.starts_with(&rows[acct].title) && tip.contains("message") && c.tooltip_text(head as isize).is_none(), tip);
        select(c.sidebar(), side_row(c, "All Inboxes"));
    }

    // right-click menu: an account gets the account menu (password kind here), any other row gets none
    {
        let rows = c.side_rows();
        let ai = rows.iter().position(|r| r.role == mail_core::sidebar::Role::Account).expect("an account row");
        let menu = objc2_app_kit::NSMenu::new(objc2_foundation::MainThreadMarker::new().unwrap());
        c.fill_side_menu(ai as isize, &menu);
        let titles: Vec<String> = menu.itemArray().iter().map(|i| i.title().to_string()).collect();
        check("sidebar menu: an account row offers rename, folders, connection, password, test", ["Rename…", "Use Automatic Name", "Manage Folders…", "Edit Connection…", "Change Password…", "Test Connection"].iter().all(|t| titles.iter().any(|x| x == t)) && !titles.iter().any(|x| x == "Sign In Again…"), format!("{titles:?}"));
        let moves: Vec<(String, bool)> = menu.itemArray().iter().filter(|i| i.title().to_string().starts_with("Move ")).map(|i| (i.title().to_string(), i.isEnabled())).collect();
        check("sidebar menu: an only account offers Move Up and Move Down, both off", moves == [("Move Up".to_string(), false), ("Move Down".to_string(), false)], format!("{moves:?}"));
        let fi = rows.iter().position(|r| matches!(r.scope, Some(Scope::Remote { .. })) && r.title == "INBOX").expect("a server folder row");
        c.fill_side_menu(fi as isize, &menu);
        let ft: Vec<String> = menu.itemArray().iter().map(|i| i.title().to_string()).collect();
        check("sidebar menu: a folder row offers sync and a search inside it, nothing that changes the server", ft.iter().any(|t| t == "Search in “INBOX”") && ft.iter().any(|t| t == "Sync Now") && !ft.iter().any(|t| t.contains("Delete") || t.contains("Rename")), format!("{ft:?}"));
        check("sidebar menu: a server folder can mark all read and take a subfolder; the Inbox cannot be renamed or deleted",
              ["Mark All as Read", "New Subfolder…"].iter().all(|t| ft.iter().any(|x| x == t)) && !ft.iter().any(|x| x.starts_with("Rename") || x.starts_with("Delete") || x.starts_with("Empty")), format!("{ft:?}"));
        c.do_mark_all_read();
        check("folder actions: Mark All as Read asks for that folder only", c.last_properties().contains("MarkAllRead { folder: \"INBOX\" }"), c.last_properties());
        check("sidebar menu: the account menu offers Sync Now, Go Offline and a search", ["Sync Now", "Go Offline", "Search This Account", "New Folder…"].iter().all(|t| titles.iter().any(|x| x == t)), format!("{titles:?}"));
        c.fill_side_menu(0, &menu);
        let none = menu.numberOfItems() == 0;
        c.fill_side_menu(-1, &menu);
        check("sidebar menu: header and click outside rows get none", none && menu.numberOfItems() == 0, String::new());

        // Properties: the facts of the clicked folder and account (read in the background; no window opens in a self-test)
        {
            c.fill_side_menu(fi as isize, &menu);
            let items: Vec<(String, bool)> = menu.itemArray().iter().map(|i| (i.title().to_string(), i.isEnabled())).collect();
            check("sidebar menu: the Inbox has Properties but cannot be marked as something else",
                  items.contains(&("Properties…".to_string(), true)) && items.contains(&("Mark as Special Use…".to_string(), false)), format!("{items:?}"));
            c.do_properties();
            settle();
            let f = c.last_properties();
            check("properties: a folder lists its server name, kind and counts", f.contains("Server name: INBOX") && f.contains("Kind: Inbox (the Inbox)") && f.contains("Messages: ") && f.contains("Size: "), f.clone());
            c.fill_side_menu(ai as isize, &menu);
            c.do_properties();
            settle();
            let a = c.last_properties();
            check("properties: an account lists its server and totals", a.contains("Server: ") && a.contains("Folders: ") && a.contains("Messages: "), a.clone());
        }

        // search inside the account: only its messages are found; picking a folder ends the scoped search
        {
            let acct_scope = rows[ai].scope.clone().unwrap();
            let everything = c.model().borrow().count_of(&Scope::All);
            c.search_in(acct_scope.clone(), "example");
            settle();
            let placeholder = c.search_field().placeholderString().map(|s| s.to_string()).unwrap_or_default();
            c.query_now("the");
            let (global_like, scoped) = (c.shown_rows(), c.model().borrow().search_in().cloned());
            let only_inside = (0..c.shown_rows().min(50)).filter_map(|i| c.row_now(i)).all(|r| c.model().borrow().count_of(&acct_scope) > 0 && r.id > 0);
            c.query_now("");
            select(c.sidebar(), side_row(c, "All Inboxes"));
            let ended = c.model().borrow().search_in().is_none();
            let back = c.search_field().placeholderString().map(|s| s.to_string()).unwrap_or_default();
            check("sidebar search: Search in an account scopes the search field and its hint; picking a folder ends it",
                  placeholder == "Search in example" && scoped == Some(acct_scope) && ended && back == "Search mail" && only_inside && global_like <= everything as usize,
                  format!("{placeholder:?} {ended} {back:?}"));
        }

        // rename through the model: the sidebar shows the new name, and "automatic" brings the old one back
        let id = match &rows[ai].scope { Some(Scope::Account(id)) => id.clone(), _ => unreachable!() };
        let before = rows[ai].title.clone();
        let renamed = c.model().borrow().rename_account(&id, "  Work mail ").unwrap();
        { c.refresh_all(); settle(); }
        let shown = c.side_rows().iter().any(|r| r.role == mail_core::sidebar::Role::Account && r.title == "Work mail");
        c.model().borrow().rename_account(&id, "").unwrap();
        { c.refresh_all(); settle(); }
        let back = c.side_rows().iter().any(|r| r.role == mail_core::sidebar::Role::Account && r.title == before);
        check("sidebar rename: shown in the sidebar, automatic name restored", renamed == "Work mail" && shown && back, format!("{renamed:?} {shown} {back} (was {before:?})"));

        // status mark: syncing shows a mark after the name, up to date shows none; the menu's first line tells the state
        use mail_sync::{engine::Event, sync::SyncStats};
        c.sync_event(&Event::Syncing { account: id.clone(), folder: "INBOX".into(), pending: 5, stats: SyncStats { folders: 1, folders_total: 4, fetched: 10, ..Default::default() } });
        let row = c.side_rows().into_iter().find(|r| r.role == mail_core::sidebar::Role::Account).unwrap();
        let busy = c.side_label(&row).string().to_string().contains('↻');
        c.fill_side_menu(ai as isize, &menu);
        let line = menu.itemArray().iter().next().map(|i| i.title().to_string()).unwrap_or_default();
        c.sync_event(&Event::Synced { account: id.clone(), stats: SyncStats::default() });
        let idle = !c.side_label(&row).string().to_string().contains('↻');
        check("sidebar status: a syncing account is marked, the menu names the folder, up to date clears the mark", busy && idle && line.contains("INBOX") && line.contains("folder 2 of 4"), format!("{busy} {idle} {line:?}"));
        // a refused password shows a key, a nearly full mailbox a triangle; the menu's first line says what to do
        c.sync_event(&Event::Disconnected { account: id.clone(), error: "NO [AUTHENTICATIONFAILED] Invalid credentials".into(), retry_in: std::time::Duration::from_secs(60) });
        let row = c.side_rows().into_iter().find(|r| r.role == mail_core::sidebar::Role::Account).unwrap();
        let key = c.side_label(&row).string().to_string().contains('🔑');
        c.fill_side_menu(ai as isize, &menu);
        let first = menu.itemArray().iter().next().map(|i| i.title().to_string()).unwrap_or_default();
        c.sync_event(&Event::Synced { account: id.clone(), stats: SyncStats::default() });
        c.sync_event(&Event::Quota { account: id.clone(), used_kb: 96, limit_kb: 100 });
        let tri = c.side_label(&c.side_rows().into_iter().find(|r| r.role == mail_core::sidebar::Role::Account).unwrap()).string().to_string().contains('▲');
        check("sidebar status: a refused password shows a key and says how to fix it; a nearly full mailbox shows a triangle", key && tri && first.contains("Change Password"), format!("{key} {tri} {first:?}"));
        c.sync_reset();
    }

    // a click must never start typing into a sidebar name (it did: a click on the selected row opened an editor)
    {
        let cols = c.sidebar().tableColumns();
        let cells: Vec<(String, bool)> = cols.iter().map(|col| { let d = col.dataCell(); let cls = d.class().name().to_string_lossy().into_owned(); let ed = d.downcast_ref::<objc2_app_kit::NSCell>().map(|c| c.isEditable()).unwrap_or(true); (format!("{cls} column.editable={}", col.isEditable()), ed || col.isEditable()) }).collect();
        check("sidebar: cells are not editable (renaming is in the right-click menu only)", !cells.is_empty() && cells.iter().all(|c| !c.1), format!("{cells:?}"));
    }

    // the unread count is its own right-aligned column: one right edge for every row at any sidebar width
    {
        let t = c.sidebar();
        let cols = t.tableColumns();
        let count = cols.iter().find(|col| col.identifier().to_string() == "count");
        let aligned = count.as_ref().and_then(|col| col.dataCell().downcast_ref::<objc2_app_kit::NSTextFieldCell>().map(|x| x.alignment() == objc2_app_kit::NSTextAlignment::Right)).unwrap_or(false);
        check("sidebar: the unread count is a separate right-aligned column", count.is_some() && cols.len() == 2 && aligned, format!("{} columns, right-aligned={aligned}", cols.len()));
        let texts: Vec<(i64, String)> = c.side_rows().iter().enumerate().filter(|(_, r)| !r.header).map(|(i, r)| (r.unread, c.cell_text(t, "count", i))).collect();
        check("sidebar: the count column shows the unread number, blank for 0", !texts.is_empty() && texts.iter().all(|(n, s)| if *n > 0 { *s == n.to_string() } else { s.is_empty() }), format!("{:?}", texts.iter().take(5).collect::<Vec<_>>()));
        let titles_clean = c.side_rows().iter().enumerate().all(|(i, r)| c.cell_text(t, "name", i) == r.title);
        check("sidebar: the name cell no longer carries the count", titles_clean, String::new());
        let h = t.frame().size.height;
        let mut edges = Vec::new();
        for w in [210.0, 320.0] {
            // the way a divider drag does it: the scroll view changes width and the table follows its clip view
            if let Some(sv) = t.enclosingScrollView() { sv.setFrameSize(objc2_foundation::NSSize::new(w, h)); sv.layoutSubtreeIfNeeded(); }
            t.layoutSubtreeIfNeeded();
            let n = t.numberOfRows();
            let right: Vec<f64> = (0..n).map(|r| { let f = t.frameOfCellAtColumn_row(1, r); f.origin.x + f.size.width }).collect();
            let same = right.windows(2).all(|p| (p[0] - p[1]).abs() < 0.5);
            edges.push((w, same, right.first().copied().unwrap_or(0.0)));
        }
        // the edge follows the width (so the count hugs the right edge) and the column keeps its width
        check("sidebar: count right edge is identical on every row and follows the sidebar width",
              edges.iter().all(|e| e.1) && (edges[1].2 - edges[0].2 - 110.0).abs() < 1.5, format!("{edges:?}"));
    }

    // a server container (\\Noselect) and an empty folder, as the server's LIST described them
    {
        use mail_core::sidebar::ListedFolder;
        let st = mail_core::Store::open(c.store_dir()).unwrap();
        let none: [&str; 0] = [];
        st.set_listed_folders("fx", &[
            ListedFolder::new("INBOX", Some("/"), none), ListedFolder::new("Projects", Some("/"), ["\\Noselect", "\\HasChildren"]),
            ListedFolder::new("Projects/Alpha", Some("/"), none), ListedFolder::new("Empty", Some("/"), none),
        ]).unwrap();
        { c.refresh_all(); settle(); }
        let rows = c.side_rows();
        let find = |t: &str| rows.iter().position(|r| !r.header && r.title == t);
        let (proj, alpha, empty) = (find("Projects"), find("Alpha"), find("Empty"));
        check("sidebar: a container and an empty folder from the server's list are shown", proj.is_some() && alpha.is_some() && empty.is_some(), format!("{proj:?} {alpha:?} {empty:?}"));
        if let (Some(p), Some(a), Some(e)) = (proj, alpha, empty) {
            check("sidebar: a container is not selectable, its folders and an empty folder are", !c.may_select(c.sidebar(), p as isize) && c.may_select(c.sidebar(), a as isize) && c.may_select(c.sidebar(), e as isize), String::new());
            let colour = |r: &crate::model::SideRow| unsafe { c.side_label(r).attribute_atIndex_effectiveRange(objc2_app_kit::NSForegroundColorAttributeName, 0, std::ptr::null_mut()) }.is_some();
            check("sidebar: a container is greyed out, a folder is not", colour(&rows[p]) && !colour(&rows[a]), String::new());
            check("sidebar: a container starts unfolded so its folders show", rows[p].expandable && rows[p].expanded && rows[a].level == rows[p].level + 1, format!("{:?}", (rows[p].expanded, rows[p].level, rows[a].level)));
        }
        st.set_listed_folders("fx", &[]).unwrap();
        { c.refresh_all(); settle(); }
    }

    // unified entries: one per special-folder role, from each account's own folder list
    {
        use mail_core::sidebar::{ListedFolder, Role};
        let st = mail_core::Store::open(c.store_dir()).unwrap();
        let none: [&str; 0] = [];
        st.set_listed_folders("fx", &[ListedFolder::new("INBOX", Some("/"), none), ListedFolder::new("Gesendet", Some("/"), ["\\Sent"]), ListedFolder::new("Papierkorb", Some("/"), ["\\Trash"])]).unwrap();
        { c.refresh_all(); settle(); }
        let rows = c.side_rows();
        let favs: Vec<(String, usize, Role)> = rows.iter().take_while(|r| !(r.header && r.title == "Accounts")).filter(|r| !r.header).map(|r| (r.title.clone(), r.level, r.role)).collect();
        check("sidebar: Favorites hold the unified Sent and Trash when an account has them (and no Drafts/Archive/Junk when none does)",
              favs.iter().any(|f| f == &("Sent".to_string(), 0, Role::Sent)) && favs.iter().any(|f| f == &("Trash".to_string(), 0, Role::Trash)) && !favs.iter().any(|f| matches!(f.0.as_str(), "Drafts" | "Archive" | "Junk")), format!("{favs:?}"));
        let t = side_row(c, "Trash");
        select(c.sidebar(), t);
        check("sidebar: choosing a unified entry selects its role and lists that role's mail", c.model().borrow().scope() == &Scope::Role(Role::Trash) && c.list().numberOfRows() as i64 == c.model().borrow().count_of(&Scope::Role(Role::Trash)), format!("{:?}", c.model().borrow().scope()));
        select(c.sidebar(), side_row(c, "All Inboxes"));
        st.set_listed_folders("fx", &[]).unwrap();
        { c.refresh_all(); settle(); }
    }

    // the Manage Folders window (built and driven directly: a modal loop cannot run in a test)
    {
        use mail_core::sidebar::ListedFolder;
        let st = mail_core::Store::open(c.store_dir()).unwrap();
        let none: [&str; 0] = [];
        st.set_listed_folders("fx", &[
            ListedFolder::new("INBOX", Some("/"), none), ListedFolder::new("Drafts", Some("/"), ["\\Drafts"]), ListedFolder::new("Zebra", Some("/"), none),
            ListedFolder::new("Apple", Some("/"), none), ListedFolder::new("Work", Some("/"), ["\\Noselect"]), ListedFolder::new("Work/Alpha", Some("/"), none),
        ]).unwrap();
        { c.refresh_all(); settle(); }
        match manage_for(c, "fx") {
            Err(e) => check("manage folders: the window opens for an account with a folder list", false, e),
            Ok(w) => {
                let t = w.table();
                let m = w.snapshot();
                let names: Vec<String> = (0..m.rows.len()).map(|i| w.cell_text("name", i)).collect();
                check("manage folders: every folder is a row, in sidebar order, with Show and Sync boxes",
                      t.numberOfRows() as usize == m.rows.len() && names == ["INBOX", "Drafts", "Apple", "Work", "Alpha", "Zebra"] && (0..m.rows.len()).all(|i| w.cell_text("show", i) == "true"), format!("{names:?}"));
                let boxes = t.tableColumns().iter().filter(|col| col.dataCell().class().name().to_string_lossy().contains("ButtonCell")).count();
                check("manage folders: Show and Sync are check boxes", boxes == 2 && t.tableColumns().len() == 3, format!("{boxes} button columns"));
                let (inbox, work, zebra) = (0usize, 3usize, 5usize);
                check("manage folders: the inbox and a container's Sync cannot be switched; a normal folder can",
                      !w.can_toggle("show", inbox) && !w.can_toggle("sync", inbox) && !w.can_toggle("sync", work) && w.can_toggle("show", work) && w.can_toggle("show", zebra) && w.can_toggle("sync", zebra), String::new());
                w.toggle("show", inbox);
                check("manage folders: a click on the inbox box changes nothing", w.cell_text("show", inbox) == "true", w.cell_text("show", inbox));
                // move: select Zebra (last), it can only go up; Apple (first user folder) only down
                select(t, zebra);
                let up_only = w.buttons_enabled() == (true, false);
                select(t, 2);
                let down_only = w.buttons_enabled() == (false, true) || w.buttons_enabled() == (true, true);
                select(t, 1);
                let special = w.buttons_enabled() == (false, false);
                check("manage folders: Move Up / Down follow what can move (a special folder cannot)", up_only && down_only && special, format!("{:?}", w.buttons_enabled()));
                select(t, zebra);
                w.move_selected(true);
                check("manage folders: Move Up puts Zebra above Work and keeps it selected", (0..6).map(|i| w.cell_text("name", i)).collect::<Vec<_>>() == ["INBOX", "Drafts", "Apple", "Zebra", "Work", "Alpha"] && t.selectedRow() == 3, format!("row {}", t.selectedRow()));
                // hide Apple, switch Sync off for Zebra, save: the sidebar and the store follow
                w.toggle("show", 2);
                w.toggle("sync", 3);
                check("manage folders: the boxes show the new state", w.cell_text("show", 2) == "false" && w.cell_text("sync", 3) == "false", String::new());
                check("manage folders: nothing is stored until Save (so Cancel keeps the old choices)", st.folder_prefs("fx").unwrap().is_empty(), String::new());
                check("manage folders: Save stores the choices", w.save() && st.folder_prefs("fx").unwrap().len() == 3, format!("{:?}", st.folder_prefs("fx").unwrap()));
                { c.refresh_all(); settle(); }
                let side: Vec<String> = c.side_rows().iter().filter(|r| !r.header && r.level == 1).map(|r| r.title.clone()).collect();
                check("manage folders: the sidebar drops the hidden folder and follows the order", side == ["INBOX", "Drafts", "Zebra", "Work"] && !c.side_rows().iter().any(|r| r.title == "Apple"), format!("{side:?}"));
                let w2 = manage_for(c, "fx").ok().unwrap();
                check("manage folders: the window opens again with the saved choices (the hidden folder is still listed, unticked)", w2.cell_text("show", 2) == "false" && w2.cell_text("name", 2) == "Apple" && w2.cell_text("name", 3) == "Zebra", String::new());
                w2.reset_order();
                check("manage folders: Reset Order brings alphabetical order back", (0..6).map(|i| w2.cell_text("name", i)).collect::<Vec<_>>() == ["INBOX", "Drafts", "Apple", "Work", "Alpha", "Zebra"], String::new());
                // drag and drop: the same moves as the buttons, from any row to any place among the siblings
                let order = |w: &crate::manage_ui::ManageController| (0..6).map(|i| w.cell_text("name", i)).collect::<Vec<_>>();
                let moved = w2.drop_row(5, 2);
                check("manage folders: dropping Zebra above Apple moves it there", moved && order(&w2) == ["INBOX", "Drafts", "Zebra", "Apple", "Work", "Alpha"], format!("{:?}", order(&w2)));
                let refused = !w2.drop_row(2, 1) && !w2.drop_row(1, 4) && !w2.drop_row(2, 2) && !w2.drop_row(2, 3);
                check("manage folders: a drop above a special folder, or of a special folder, or onto its own place, changes nothing", refused && order(&w2) == ["INBOX", "Drafts", "Zebra", "Apple", "Work", "Alpha"], format!("{:?}", order(&w2)));
                let to_end = w2.drop_row(2, 6);
                check("manage folders: dropping below the last row puts the folder last", to_end && order(&w2) == ["INBOX", "Drafts", "Apple", "Work", "Alpha", "Zebra"], format!("{:?}", order(&w2)));
            }
        }
        check("manage folders: an account without a folder list gets an explanation, not an empty window", manage_for(c, "no-such-account").is_err(), String::new());
        st.set_folder_prefs("fx", &std::collections::HashMap::new()).unwrap();
        st.set_listed_folders("fx", &[]).unwrap();
        { c.refresh_all(); settle(); }
    }

    // alignment: the icon starts at the same column for rows with and without children (a text triangle once pushed them apart)
    let rows = c.side_rows();
    let col = |r: &crate::model::SideRow| -> (bool, f64) {
        let l = c.side_label(r);
        let s = l.string().to_string();
        let pre: String = s.chars().take_while(|&ch| ch != '\u{FFFC}').collect();
        let only_tab = pre.trim_end_matches('\t').chars().all(|ch| ch == '▾' || ch == '▸') && pre.ends_with('\t') && pre.matches('\t').count() == 1;
        let ps = unsafe { l.attribute_atIndex_effectiveRange(objc2_app_kit::NSParagraphStyleAttributeName, 0, std::ptr::null_mut()) };
        let loc = ps.and_then(|p| p.downcast_ref::<objc2_app_kit::NSParagraphStyle>().map(|p| p.tabStops().iter().next().map(|t| t.location()).unwrap_or(-1.0))).unwrap_or(-1.0);
        (only_tab, loc)
    };
    // every title starts in one column per level whatever its icon, and AppKit may not "tighten" the tabbed line (it spread or squeezed glyphs per row and width)
    {
        let bad: Vec<String> = rows.iter().filter(|r| !r.header).filter_map(|r| {
            let l = c.side_label(r);
            let s = l.string().to_string();
            let after_icon: String = s.chars().skip_while(|&ch| ch != '\u{FFFC}').skip(1).collect();
            let ps = unsafe { l.attribute_atIndex_effectiveRange(objc2_app_kit::NSParagraphStyleAttributeName, 0, std::ptr::null_mut()) };
            let ps = ps?;
            let ps = ps.downcast_ref::<objc2_app_kit::NSParagraphStyle>()?;
            let stops: Vec<f64> = ps.tabStops().iter().map(|t| t.location()).collect();
            let ok = after_icon.starts_with('\t') && stops == [crate::ui::icon_column(r.level), crate::ui::title_column(r.level)] && !ps.allowsDefaultTighteningForTruncation();
            (!ok).then(|| format!("{} {:?} {:?}", r.title, stops, after_icon.chars().next()))
        }).collect();
        check("sidebar: every title starts at its level's title column (tab), and the line is never auto-tightened", bad.is_empty(), format!("{bad:?}"));
    }
    let with = rows.iter().find(|r| !r.header && r.level == 0 && r.expandable).map(col);
    let without = rows.iter().find(|r| !r.header && r.level == 0 && !r.expandable).map(col);
    check("sidebar: icon column identical for rows with and without a triangle",
          matches!((with, without), (Some((true, a)), Some((true, b))) if a == b && a == crate::ui::icon_column(0)), format!("{with:?} {without:?}"));
}

pub fn refresh_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use objc2_foundation::{NSDate, NSRunLoop};
    select(c.sidebar(), 0);
    c.search_field().setStringValue(&NSString::from_str(""));
    c.query_now("");
    select(c.list(), 3);
    let (id, subject) = { let r = c.row_now(3).unwrap(); (r.id, r.subject) };
    let (rows, unread) = (c.list().numberOfRows(), unread_total(c));

    inject(c.store_dir(), 1, "brand new one");
    inject(c.store_dir(), 2, "brand new two");
    { c.refresh_all(); settle(); }
    check("refresh: two new rows appear", c.list().numberOfRows() == rows + 2, format!("{} -> {}", rows, c.list().numberOfRows()));
    check("refresh: selection follows the message, not the row number", c.list().selectedRow() == 5 && c.selected_message_id() == Some(id), format!("now row {}", c.list().selectedRow()));
    check("refresh: reading pane unchanged", c.text().string().to_string().contains(&subject), format!("still showing {:?}", subject));
    let unread2 = unread_total(c);
    check("refresh: unread count rose by 2", unread2 == unread + 2, format!("{unread} -> {unread2}"));
    check("refresh: unread messages are listed as unread", c.row_now(0).map(|r| r.unread).unwrap_or(false), "top row is unread".into());

    // From a background thread through the main queue: the path the sync engine uses.
    let dir = c.store_dir().to_string();
    std::thread::spawn(move || {
        inject(&dir, 3, "from another thread");
        crate::sync_bridge::on_main(|c| c.refresh_all());
    });
    let before = c.list().numberOfRows();
    NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(1.0));
    check("refresh: background thread -> main queue -> window", c.list().numberOfRows() == before + 1, format!("{} -> {}", before, c.list().numberOfRows()));
    check("refresh: selection still on the same message", c.selected_message_id() == Some(id), format!("row {}", c.list().selectedRow()));
}

/// Read and unread: the dot, the Message menu, the right-click item, and the timer that marks a message read after a moment.
pub fn read_state_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use objc2_foundation::{NSDate, NSRunLoop};
    let wait = |s: f64| NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(s));
    let dot = |c: &Controller, row: usize| !c.cell_text(c.list(), "dot", row).is_empty();
    select(c.sidebar(), 0);
    c.search_field().setStringValue(&NSString::from_str(""));
    c.query_now("");
    let total = c.list().numberOfRows() as usize;
    let unread: Vec<usize> = (0..total.min(60)).filter(|r| dot(c, *r)).collect();
    check("read state: the fixture has unread and read rows", unread.len() >= 3 && unread.len() < total.min(60), format!("{} unread of {}", unread.len(), total.min(60)));
    let (a, b, d) = (unread[0], unread[1], unread[2]);

    // by hand: the Message menu says what it will do, and the dot follows at once
    select(c.list(), a);
    check("read state: menu offers Mark as Read for an unread message", c.message_menu_toggle() == Some(("Mark as Read".into(), true)), format!("{:?}", c.message_menu_toggle()));
    c.toggle_read_selected();
    check("read state: marking read clears the dot at once", !dot(c, a) && c.row_now(a).is_some_and(|r| !r.unread), format!("dot={}", dot(c, a)));
    check("read state: the menu now offers Mark as Unread", c.message_menu_toggle() == Some(("Mark as Unread".into(), true)), format!("{:?}", c.message_menu_toggle()));
    check("read state: the right-click item matches", c.list_menu_title(a).as_deref() == Some("Mark as Unread"), format!("{:?}", c.list_menu_title(a)));
    c.toggle_read_selected();
    check("read state: and back to unread", dot(c, a), format!("dot={}", dot(c, a)));
    unsafe { c.list().deselectAll(None) };
    check("read state: nothing selected, nothing to toggle", c.message_menu_toggle().is_some_and(|t| !t.1), format!("{:?}", c.message_menu_toggle()));

    // the timer: a message that stays open is marked, one that is passed over is not
    c.read_timer_for_test(Some(0.15));
    select(c.list(), b);
    select(c.list(), d); // skimmed past b at once
    wait(0.6);
    check("read state: a message skimmed past stays unread", dot(c, b), format!("dot={}", dot(c, b)));
    check("read state: a message kept open is marked read after the delay", !dot(c, d), format!("dot={}", dot(c, d)));
    // and an already read message is left alone (no flicker, no write)
    select(c.list(), d);
    wait(0.3);
    check("read state: a read message stays read", !dot(c, d), String::new());
    c.read_timer_for_test(None);
    select(c.list(), b);
    wait(0.4);
    check("read state: with the timer off nothing is marked", dot(c, b), format!("dot={}", dot(c, b)));
}

/// Star, junk, tags, and acting on several messages at once.
pub fn flag_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use objc2_foundation::{NSDate, NSRunLoop, NSRange};
    let wait = |s: f64| NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(s));
    let stored = || { for _ in 0..100 { if crate::sync_bridge::MARKS_RUNNING.load(std::sync::atomic::Ordering::SeqCst) == 0 { break; } wait(0.05); } };
    let dot = |c: &Controller, row: usize| !c.cell_text(c.list(), "dot", row).is_empty();
    // two unread messages with a server copy each (flags are kept per server copy), newest in the list
    let (m1, m2) = (inject_receipt(c.store_dir(), 21, "", 0), inject_receipt(c.store_dir(), 22, "", 0));
    {   // the fixture store lives between runs and the two messages are the same ones each time: back to unmarked
        let st = Store::open(c.store_dir()).unwrap();
        for m in [m1, m2] {
            for (bit, name) in [(mail_core::FLAGGED, "\\Flagged"), (mail_core::JUNK, "$Junk"), (mail_core::SEEN, "\\Seen")] { st.set_flag_bit(m, bit, name, false).unwrap(); }
            for k in ["$label1", "$notjunk"] { st.set_keyword(m, k, false).unwrap(); }
        }
    }
    select(c.sidebar(), 0);
    c.search_field().setStringValue(&NSString::from_str(""));
    c.query_now("");
    c.refresh_all(); settle();
    let mark = |c: &Controller, row: usize| c.cell_text(c.list(), "mark", row);
    let (a, b) = (position_of(c, m1).expect("in the list"), position_of(c, m2).expect("in the list"));
    let (a, b) = (a.min(b), a.min(b) + 1);
    let id = c.row_now(a).unwrap().id;
    check("flags: the two messages sit side by side", a.abs_diff(position_of(c, m1).unwrap()) <= 1 && a.abs_diff(position_of(c, m2).unwrap()) <= 1, format!("{a}"));
    select(c.list(), a);
    check("flags: the menu offers Flag, Mark as Junk and five unchecked tags", c.mark_menu_state() == Some(("Flag".into(), "Mark as Junk".into(), vec![false; 5])), format!("{:?}", c.mark_menu_state()));
    c.toggle_flag(false);
    check("flags: flagging shows a star at once and the menu offers Unflag", mark(c, a).contains('\u{2605}') && c.mark_menu_state().is_some_and(|m| m.0 == "Unflag"), format!("{:?} {:?}", mark(c, a), c.mark_menu_state()));
    c.toggle_flag(false);
    check("flags: unflagging clears it", !mark(c, a).contains('\u{2605}'), format!("{:?}", mark(c, a)));
    c.toggle_junk(false);
    check("flags: junk shows its sign and the menu offers Not Junk", mark(c, a).contains('\u{2298}') && c.mark_menu_state().is_some_and(|m| m.1 == "Not Junk"), format!("{:?} {:?}", mark(c, a), c.mark_menu_state()));
    c.toggle_junk(false);
    check("flags: not junk clears it", !mark(c, a).contains('\u{2298}'), String::new());
    c.toggle_tag(0);
    settle();
    check("flags: a tag is checked in the Tags menu", c.mark_menu_state().is_some_and(|m| m.2 == [true, false, false, false, false]), format!("{:?}", c.mark_menu_state()));
    stored();
    let st = Store::open(c.store_dir()).unwrap();
    check("flags: the store has the tag and the queue has it for the server", st.keywords_of(id).unwrap().contains(&"$label1".to_string()), format!("{:?}", st.keywords_of(id)));
    select(c.list(), b);
    check("flags: the tags of another message are not checked", c.mark_menu_state().is_some_and(|m| m.2 == [false; 5]), format!("{:?}", c.mark_menu_state()));
    select(c.list(), a);
    c.mark_menu_state(); settle(); // opening the menu reads the tags of the message on screen
    check("flags: and come back with the message", c.mark_menu_state().is_some_and(|m| m.2[0]), format!("{:?}", c.mark_menu_state()));
    c.toggle_tag(0);
    settle(); stored();
    check("flags: choosing the tag again removes it", !st.keywords_of(id).unwrap().contains(&"$label1".to_string()), format!("{:?}", st.keywords_of(id)));
    // several at once
    c.list().selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndexesInRange(NSRange::new(a, 2)), false);
    settle();
    check("flags: two rows can be selected and the message pane shows neither", c.selected_rows().len() == 2, format!("{}", c.selected_rows().len()));
    let before = (dot(c, a), dot(c, b));
    c.toggle_read_selected();
    let after = (dot(c, a), dot(c, b));
    check("flags: Mark as Read on several: when any is unread, all become read", !after.0 && !after.1 && (before.0 || before.1), format!("{before:?} -> {after:?}"));
    c.toggle_read_selected();
    check("flags: and again, all become unread", dot(c, a) && dot(c, b), format!("{:?}", (dot(c, a), dot(c, b))));
    c.toggle_flag(false);
    check("flags: Flag acts on all selected", mark(c, a).contains('\u{2605}') && mark(c, b).contains('\u{2605}'), format!("{:?} {:?}", mark(c, a), mark(c, b)));
    c.toggle_flag(false);
    check("flags: and Unflag on all", mark(c, a).is_empty() && mark(c, b).is_empty(), String::new());
    select(c.list(), a);

    // move and delete: the plan is made from the store, the permanent part waits for a yes, and a test never reaches a server
    let fresh = |c: &Controller| { stored(); wait(0.3); c.ivars_clear_plan(); if let Some(p) = position_of(c, id) { select(c.list(), p); } }; // a late refresh may have reloaded the list: select the message again // earlier actions may still be answering
    // a plan that moves something (an earlier, empty answer may still be on its way and arrive first)
    let waited_moves = |c: &Controller| { for _ in 0..100 { if c.last_plan().is_some_and(|p| !p.moves.is_empty()) { break; } wait(0.05); } c.last_plan() };
    let waited = |c: &Controller| { for _ in 0..100 { if c.last_plan().is_some() { break; } wait(0.05); } c.last_plan() };
    stored();
    let places = |id: i64| st.remote_copies(id).unwrap().into_iter().map(|c| (c.0, c.1, c.2)).collect::<Vec<_>>();
    // the fixture store lives between runs: start without choices an earlier run left
    for r in [mail_core::sidebar::Role::Junk, mail_core::sidebar::Role::Archive] { st.unskip_role("fx", r).unwrap(); }
    for f in ["Work", "Junk", "Archive"] { st.set_folder_role("fx", f, None).unwrap(); }
    let copies_before: Vec<(String, String, u32)> = places(id);
    check("move: the Move to menu lists the folders of the sidebar", !c.move_targets().is_empty(), format!("{:?}", c.move_targets().len()));
    fresh(c);
    c.delete_selected(false);
    let p = waited(c);
    check("delete: an account with no Trash folder: for good, one message, asking first", p.as_ref().is_some_and(|p| p.purge_count() == 1 && p.move_count() == 0), format!("{p:?}"));
    wait(0.2);
    check("delete: with no yes, nothing is handed to a server and nothing is deleted", !c.plan_started() && places(id) == copies_before && st.raw(id).is_ok(), String::new());
    fresh(c);
    c.purge_answer_for_test(Some(true));
    c.delete_selected(false);
    waited(c); wait(0.5);
    check("delete: after a yes it is carried out (a test run has no server, so nothing changed)", c.plan_started() && places(id) == copies_before && st.raw(id).is_ok(), format!("{}", c.status_text()));
    c.purge_answer_for_test(None);
    st.set_listed_folders("fx", &[mail_core::sidebar::ListedFolder::new("INBOX", Some("/"), Vec::<String>::new()), mail_core::sidebar::ListedFolder::new("Trash", Some("/"), ["\\Trash"]),
        mail_core::sidebar::ListedFolder::new("Archive", Some("/"), ["\\Archive"]), mail_core::sidebar::ListedFolder::new("Junk", Some("/"), ["\\Junk"])]).unwrap();
    fresh(c);
    c.delete_selected(false);
    let p = waited_moves(c);
    check("delete: with a Trash folder it is a move there, no question", p.as_ref().is_some_and(|p| p.purge_count() == 0 && p.moves.len() == 1 && p.moves[0].to == "Trash" && p.moves[0].uids == [copies_before[0].2]), format!("{p:?}"));
    fresh(c);
    c.archive_selected(false);
    let p = waited_moves(c);
    check("archive: a move to the account's Archive folder", p.as_ref().is_some_and(|p| p.moves.len() == 1 && p.moves[0].to == "Archive"), format!("{p:?}"));
    fresh(c);
    c.toggle_junk(false);
    let p = waited_moves(c);
    check("junk: marking junk also plans a move to the account's Junk folder", p.as_ref().is_some_and(|p| p.moves.len() == 1 && p.moves[0].to == "Junk"), format!("{p:?} row flags {:?} copies {:?} skip {:?} junk folders {:?}", c.row_now(a).map(|r| r.flags), st.remote_copies(id), st.role_skipped("fx", mail_core::sidebar::Role::Junk), st.role_folders().map(|m| m.get(&mail_core::sidebar::Role::Junk).cloned())));
    c.toggle_junk(false); // flag off again (the message is still in the inbox here: nothing to move back)
    wait(0.3);
    stored();
    check("move: still nothing changed here without a server", places(id) == copies_before, String::new());

    // an account with no Archive or Junk folder: a question, and nothing is created or moved without an answer
    use mail_core::sidebar::{ListedFolder, Role as R};
    use crate::ui::RoleAnswer;
    st.set_listed_folders("fx", &[ListedFolder::new("INBOX", Some("/"), Vec::<String>::new()), ListedFolder::new("Work", Some("/"), Vec::<String>::new()), ListedFolder::new("Trash", Some("/"), ["\\Trash"])]).unwrap();
    let roles = |r: R| st.role_folders().unwrap().get(&r).map(|v| v.iter().filter(|x| x.0 == "fx").map(|x| x.1.clone()).collect::<Vec<_>>()).unwrap_or_default();
    fresh(c);
    c.archive_selected(false);
    let p = waited(c);
    check("archive: no Archive folder is a question (not an error), and Cancel moves nothing", p.as_ref().is_some_and(|p| p.missing == [("fx".to_string(), R::Archive)] && p.moves.is_empty()) && !c.plan_started() && roles(R::Archive).is_empty(), format!("{p:?}"));
    fresh(c);
    c.role_answer_for_test(Some(RoleAnswer::Create));
    c.archive_selected(false);
    waited(c); wait(0.5);
    check("archive: Create without a server run creates nothing", roles(R::Archive).is_empty() && !c.plan_started() && c.status_text().contains("not connected"), c.status_text());
    fresh(c);
    c.role_answer_for_test(Some(RoleAnswer::Existing("Work".into())));
    c.archive_selected(false);
    for _ in 0..100 { if c.last_plan().is_some_and(|p| !p.moves.is_empty()) { break; } wait(0.05); }
    let p = c.last_plan();
    check("archive: Use an Existing Folder gives it the role here and the move is planned to it", roles(R::Archive) == ["Work"] && p.as_ref().is_some_and(|p| p.moves.len() == 1 && p.moves[0].to == "Work"), format!("{:?} {p:?}", roles(R::Archive)));
    fresh(c);
    c.role_answer_for_test(Some(RoleAnswer::JustFlag));
    c.toggle_junk(false);
    for _ in 0..100 { if st.role_skipped("fx", R::Junk).unwrap_or(false) { break; } wait(0.05); }
    wait(0.3);
    check("junk: Just Mark It is remembered for the account", st.role_skipped("fx", R::Junk).unwrap(), String::new());
    fresh(c);
    c.role_answer_for_test(None);
    c.toggle_junk(false);
    let p = waited(c); wait(0.2);
    check("junk: and it is not asked again", p.as_ref().is_some_and(|p| p.missing.is_empty() && p.moves.is_empty()), format!("{p:?}"));
    c.role_answer_for_test(None);
}

/// A message that asks for a read receipt, with one server copy (`flags` as the server has them).
fn inject_receipt(dir: &str, n: u32, extra: &str, flags: u8) -> i64 {
    let st = Store::open(dir).unwrap();
    let raw = format!("From: Ann <ann@corp.example>\r\nTo: me@example.com\r\nSubject: receipt please {n}\r\nDate: Tue, 01 Jan 2030 01:{:02}:00 +0000\r\nMessage-ID: <rc{n}@corp.example>\r\nDisposition-Notification-To: ann@corp.example\r\n{extra}\r\nplease confirm {n}\r\n", n % 60);
    let (id, _) = st.ingest(raw.as_bytes(), "INBOX").unwrap();
    st.record_remote("fx", "INBOX", 20_000 + n, id, flags).unwrap();
    id
}

/// Read receipts: offered only for an unread message that asks and was not answered; sent only after a yes; either answer is remembered.
pub fn receipt_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use objc2_foundation::{NSDate, NSRunLoop};
    let wait = |s: f64| NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(s));
    let dir = c.store_dir().to_string();
    let pos = |c: &Controller, id: i64| position_of(c, id).expect("the message is in the list");
    let (a, b, d, robot, answered) = (inject_receipt(&dir, 1, "", 0), inject_receipt(&dir, 2, "", 0), inject_receipt(&dir, 3, "", 0),
        inject_receipt(&dir, 4, "Auto-Submitted: auto-generated\r\n", 0), inject_receipt(&dir, 5, "", mail_core::MDNSENT));
    select(c.sidebar(), 0);
    c.search_field().setStringValue(&NSString::from_str(""));
    c.query_now("");
    c.refresh_all(); settle();
    let st = Store::open(&dir).unwrap();
    let outbox_before = st.outbox_list().unwrap().len();

    select(c.list(), pos(c, a));
    check("receipt: an unread message that asks shows the two buttons", c.receipt_buttons_visible() && c.receipt_offer().is_some_and(|o| o.request.to.addr == "ann@corp.example" && o.account == "fx"), format!("{:?}", c.receipt_offer()));
    let widths = c.visible_button_frames();
    check("receipt: the buttons do not overlap", widths.windows(2).all(|w| w[0].origin.x + w[0].size.width <= w[1].origin.x), format!("{widths:?}"));
    // asked, answered no to the confirmation: nothing queued, nothing marked, the buttons stay
    c.receipt_answer_for_test(Some(false));
    c.answer_receipt_for_test(true);
    wait(0.3);
    check("receipt: cancelling the question sends and records nothing", st.outbox_list().unwrap().len() == outbox_before && st.pending_flags("fx").unwrap().iter().all(|p| p.2 != "$MDNSent") && c.receipt_buttons_visible(), String::new());
    // yes: queued for the outbox to ann, and marked answered here and for the server
    c.receipt_answer_for_test(Some(true));
    c.answer_receipt_for_test(true);
    wait(0.5);
    let q = st.outbox_list().unwrap();
    check("receipt: yes queues exactly one receipt to the requester", q.len() == outbox_before + 1 && q.last().is_some_and(|i| i.rcpts == ["ann@corp.example"] && i.account == "fx"), format!("{q:?}"));
    check("receipt: and marks the message answered here and on the server queue", st.remote_copies(a).unwrap()[0].3 & mail_core::MDNSENT != 0 && st.pending_flags("fx").unwrap().iter().any(|p| p.2 == "$MDNSent" && p.3), String::new());
    check("receipt: the buttons are gone", !c.receipt_buttons_visible(), String::new());

    // "Don't Send": only the marker
    select(c.list(), pos(c, b));
    check("receipt: the next message that asks gets its own offer", c.receipt_offer().is_some_and(|o| o.msg_id == b), format!("{:?}", c.receipt_offer().map(|o| o.msg_id)));
    c.answer_receipt_for_test(false);
    wait(0.4);
    check("receipt: Don't Send marks it answered and queues no mail", st.remote_copies(b).unwrap()[0].3 & mail_core::MDNSENT != 0 && st.outbox_list().unwrap().len() == outbox_before + 1, String::new());

    // no offer: already answered elsewhere, automatic mail, read before, another message
    for (what, id) in [("answered on another device", answered), ("automatic mail", robot)] {
        select(c.list(), pos(c, id));
        check(&format!("receipt: no offer for {what}"), !c.receipt_buttons_visible() && c.receipt_offer().is_none(), String::new());
    }
    select(c.list(), pos(c, d));
    check("receipt: offered again for the third", c.receipt_buttons_visible(), String::new());
    c.toggle_read_selected(); // read by hand ...
    wait(0.3);
    select(c.list(), pos(c, robot));
    select(c.list(), pos(c, d)); // ... and opened again: a receipt is for the first opening
    check("receipt: an already read message is not offered", !c.receipt_buttons_visible(), String::new());
    c.receipt_answer_for_test(None);
}

/// Compose window: write, send (into the outbox, never the network), error handling, replies.
pub fn compose_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use mail_core::render::render;
    select(c.sidebar(), 0);
    c.query_now("");

    // 1. a multilingual message goes into the outbox, intact
    c.start_compose(None);
    check("compose: new message opens a window", c.compose_open(), String::new());
    let before = c.model_queue_len();
    c.compose_set("สมชาย ใจดี <somchai@example.co.th>, \"Last, First\" <lf@example.org>", "cc@example.net", "ประชุมพรุ่งนี้ 会議 🎉", "สวัสดีครับ\n明日の会議は10時です。\n你好，世界 🎉\n");
    let sent = c.do_send();
    check("compose: send queues the message and closes the window", sent && !c.compose_open() && c.model_queue_len() == before + 1, format!("outbox {} -> {}", before, c.model_queue_len()));
    let raw = c.model().borrow().newest_outbox_raw().expect("queued");
    let r = render(&raw).expect("parses");
    check("compose: Thai/Japanese/Chinese/emoji survive into the stored message",
        r.subject == "ประชุมพรุ่งนี้ 会議 🎉" && r.body.contains("สวัสดีครับ") && r.body.contains("明日の会議は10時です。") && r.body.contains("你好，世界 🎉"),
        format!("subject {:?}", r.subject));
    let want = vec![mail_core::compose::Mailbox::named("สมชาย ใจดี", "somchai@example.co.th"), mail_core::compose::Mailbox::named("Last, First", "lf@example.org")];
    check("compose: recipients are exact (a comma inside a quoted name is kept)", r.to_list == want && r.cc_list == vec![mail_core::compose::Mailbox::new("cc@example.net")],
        format!("to: {:?}", r.to_list));
    check("compose: From is the configured identity", r.from == "Fixture Me <me@example.com>", r.from.clone());
    check("compose: message is 7-bit clean on the wire", raw.is_ascii(), format!("{} bytes", raw.len()));
    let outbox_rows = c.model().borrow().count_of(&mail_core::sidebar::Scope::Mailbox("Outbox".into()));
    check("compose: Outbox folder appears in the sidebar data", outbox_rows >= 1, format!("{outbox_rows} queued"));

    // layout: every control exists and sits inside the window
    c.start_compose(None);
    let lay = c.compose_layout();
    let (w, h) = (lay[0].4, lay[0].5);
    let inside = lay.iter().skip(1).all(|(_, _, x, y, fw, fh)| *x >= 0.0 && *y >= 0.0 && x + fw <= w + 0.5 && y + fh <= h + 0.5);
    let labels: Vec<&str> = lay.iter().filter(|e| e.0 == "field" && e.1.ends_with(':')).map(|e| e.1.as_str()).collect();
    let buttons: Vec<&str> = lay.iter().filter(|e| e.0 == "button").map(|e| e.1.as_str()).collect();
    check("compose: labels To/Cc/Subject and Send/Cancel buttons exist inside the window",
        inside && labels == ["To:", "Cc:", "Subject:"] && buttons == ["Send", "Cancel"], format!("labels {labels:?} buttons {buttons:?} window {w}x{h}"));
    c.cancel_compose_for_test();

    // 2. a bad address keeps the window and the text
    c.start_compose(None);
    let before = c.model_queue_len();
    c.compose_set("not an address", "", "keep me", "my careful text");
    let sent = c.do_send();
    let kept = c.compose_fields().map(|f| f.0 == "not an address" && f.2 == "keep me" && f.3 == "my careful text").unwrap_or(false);
    check("compose: invalid address is refused, window stays open, text kept", !sent && c.compose_open() && kept && c.model_queue_len() == before, c.compose_warning_text());
    check("compose: the warning names the problem", c.compose_warning_text().contains("not a valid address"), c.compose_warning_text());
    // a header-injection attempt typed (or pasted) into the subject must be refused too
    c.compose_set("a@example.org", "", "hello\nBcc: attacker@evil.example", "x");
    check("compose: line break in the subject is refused", !c.do_send() && c.model_queue_len() == before, c.compose_warning_text());
    c.cancel_compose_for_test();
    check("compose: cancel closes without queueing", !c.compose_open() && c.model_queue_len() == before, String::new());

    // 3. reply
    c.scope_now(mail_core::sidebar::Scope::All); // this suite must not depend on what an earlier one left selected
    let at = (0..12).find(|r| c.row_now(*r).is_some_and(|x| !x.subject.to_lowercase().starts_with("re:"))).expect("a message to reply to");
    select(c.list(), at);
    let orig = c.row_now(at).unwrap();
    c.start_compose(Some(false));
    let f = c.compose_fields().expect("reply window");
    check("reply: subject, recipient and quote are prefilled",
        f.2 == format!("Re: {}", orig.subject) && f.0.contains(&orig.from) && f.3.contains("wrote:") && f.3.contains("> "),
        format!("to {:?} subject {:?}", f.0, f.2));
    let before = c.model_queue_len();
    check("reply: sends", c.do_send() && c.model_queue_len() == before + 1, String::new());
    let raw = String::from_utf8(c.model().borrow().newest_outbox_raw().unwrap()).unwrap();
    let orig_id = c.model().borrow().open(orig.id).map(|r| r.message_id).unwrap_or_default();
    check("reply: carries In-Reply-To = the original's Message-ID, so it threads",
        !orig_id.is_empty() && raw.contains(&format!("In-Reply-To: {orig_id}\r\n")), format!("original {orig_id}"));
}

/// Reading-pane tabs: plain Text, laziness, and the other tabs.
pub fn tab_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    select(c.list(), 1);
    let first = c.row_now(1).unwrap();

    // Text: plain. One style run over the whole text = same font, size and colour everywhere; no bold title, no small grey header.
    let t = c.tab_view_text(Tab::Text);
    check("tabs: Text is a single style (same font and size, nothing bold or small)", c.tab_is_single_style(Tab::Text) && !t.is_empty(), format!("{} chars", t.chars().count()));
    check("tabs: Text shows headers as ordinary lines, then the body",
        t.starts_with("---\nFrom: ") && t.contains("\nSubject: ") && t.contains("\nDate: ") && t.contains(&first.subject), t.lines().take(2).collect::<Vec<_>>().join(" | "));

    check("tabs: all three tabs are enabled", (0..3).all(|i| c.tab_enabled(i)), String::new());

    // laziness: while Rich is showing, choosing another message must not rebuild the hidden Text tab
    c.set_tab(Tab::Rich);
    check("tabs: Rich is visible and Text is hidden", c.tab_visible(Tab::Rich) && !c.tab_visible(Tab::Text), String::new());
    let text_before = c.tab_view_text(Tab::Text);
    select(c.list(), 4);
    let second = c.row_now(4).unwrap();
    check("tabs: the hidden Text tab is not recomputed", c.tab_view_text(Tab::Text) == text_before, String::new());
    c.set_tab(Tab::Text);
    check("tabs: switching back computes the current message", c.tab_view_text(Tab::Text).contains(&second.subject) && c.tab_view_text(Tab::Text) != text_before, second.subject.chars().take(30).collect::<String>());

    // non-ASCII survives
    if let Some(thai) = (0..c.list().numberOfRows() as usize).filter_map(|r| c.row_now(r)).find(|r| r.subject.chars().any(|ch| ('\u{0E00}'..='\u{0E7F}').contains(&ch))) {
        let idx = position_of(c, thai.id).unwrap_or(0);
        select(c.list(), idx);
        let s = c.tab_view_text(Tab::Text);
        check("tabs: Text keeps Thai, no replacement characters", !s.contains('\u{FFFD}') && s.contains(&thai.subject), format!("{} chars", s.chars().count()));
    }
}

/// Reply chains: earlier messages are one header line each (cards), opened by clicking the header, never lost.
pub fn history_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let row = (0..12).find(|r| c.row_now(*r).map(|x| x.subject == "RE: Order 4471").unwrap_or(false)).expect("fixture reply chain");
    select(c.list(), row);
    let (h1, h2) = ("▸ Malee Suksan · Tuesday, December 12, 2023 4:17 PM · RE: Order 4471", "▸ Somchai · Monday, December 11, 2023 9:02 AM · Order 4471");
    // the Text tab prints the sender's plain text as it is: no cards, no folding, no marks
    let t = c.tab_view_text(Tab::Text);
    check("cards: Text prints the plain part as sent, with no cards, links or rules added",
        t.contains("Thanks, I will check and revert tomorrow. ขอบคุณครับ") && !t.contains('▸') && !t.contains('▾') && !t.contains("│ ") && c.open_cards_for_test().is_empty(), t.lines().last().unwrap_or("").to_string());
    c.set_tab(Tab::Rich);
    select(c.list(), row + 1); select(c.list(), row);
    let r = c.rich_string();
    check("cards: Rich shows the same closed cards", r.contains("Thanks, I will check") && r.contains(h1) && r.contains(h2) && !r.contains("SECRETWORD-OLD"), String::new());
    check("cards: clicking the second header in Rich opens only the second card (no │ prefix in Rich)",
        c.follow_link_for_test(Tab::Rich, "Somchai ·") && { let r = c.rich_string(); r.contains("▾ Somchai") && r.contains("Placing the order as discussed.") && !r.contains("SECRETWORD-OLD") && !r.contains('│') } && c.open_cards_for_test() == vec![false, true], format!("{:?}", c.open_cards_for_test()));
    c.toggle_all_for_test();
    check("cards: Rich with every card open shows everything", c.rich_string().contains("SECRETWORD-OLD") && c.rich_string().contains("Placing the order as discussed."), String::new());
    select(c.list(), row + 1); select(c.list(), row);
    check("cards: choosing the message again starts with every card closed", !c.rich_string().contains("SECRETWORD-OLD") && c.open_cards_for_test().is_empty(), String::new());
    check("cards: an ordinary link still goes through the link policy, not the card toggle", !c.follow_link_for_test(Tab::Rich, "no such link text"), String::new());
    check("cards: Text and Rich header blocks are both plain body text (13pt, normal colour)", c.header_style_for_test(Tab::Text) == Some((13.0, false)) && c.header_style_for_test(Tab::Rich) == Some((13.0, false)), format!("{:?} / {:?}", c.header_style_for_test(Tab::Text), c.header_style_for_test(Tab::Rich)));
    if let Some(lr) = (0..12).find(|r| c.row_now(*r).map(|x| x.subject == "List chain").unwrap_or(false)) {
        c.set_tab(Tab::Rich);
        select(c.list(), lr);
        let opened = c.follow_link_for_test(Tab::Rich, "Malee Suksan ·");
        let (p, l, a) = (c.rich_indent_at("OLDPARA before"), c.rich_indent_at("OLDLIST item one"), c.rich_indent_at("OLDPARA after"));
        check("cards: in an open card plain paragraphs and list items are all indented by the card, list items a bit more", opened && p.map(|x| x.0) == Some(14.0) && a.map(|x| x.0) == Some(14.0) && l.is_some_and(|x| x.1 > 14.0 && x.0 >= 14.0), format!("{p:?} {l:?} {a:?}"));
        c.set_tab(Tab::Text);
        select(c.list(), row);
    } else { check("cards: list fixture present", false, String::new()); }
    c.set_tab(Tab::Text);
    select(c.list(), row + 5);
}

/// Tables flattened to text: cells share a line and the columns line up, in Text and Rich.
pub fn column_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let row = (0..16).find(|r| c.row_now(*r).map(|x| x.subject == "Columns test").unwrap_or(false));
    let Some(row) = row else { return check("columns: fixture present", false, String::new()) };
    select(c.list(), row);
    for tab in [Tab::Rich] { // the Text tab prints the plain part as sent: it does not lay out columns
        c.set_tab(tab);
        let a = c.tab_layout_for_test(tab, "SECONDCELL-A");
        let b = c.tab_layout_for_test(tab, "SECONDCELL-B");
        let cc = c.tab_layout_for_test(tab, "SECONDCELL-C");
        let t = c.tab_view_text(tab);
        let one_line = t.lines().any(|l| l.contains("short") && l.contains("SECONDCELL-A") && l.contains("tail one"));
        let aligned = match (&a, &b, &cc) { (Some(a), Some(b), Some(c)) => (a.1 - b.1).abs() < 0.5 && (b.1 - c.1).abs() < 0.5 && a.1 > 20.0, _ => false };
        check(&format!("columns {tab:?}: a row's cells share one line"), one_line, t.lines().find(|l| l.contains("SECONDCELL-A")).unwrap_or("").to_string());
        check(&format!("columns {tab:?}: the second column starts at the same x in every row, wherever the first cell ends"), aligned, format!("{a:?} {b:?} {cc:?}"));
        let stops_ok = a.as_ref().is_some_and(|x| x.0.len() == 2 && x.0[0] < x.0[1]);
        check(&format!("columns {tab:?}: one tab stop per column gap, increasing"), stops_ok, format!("{:?}", a.as_ref().map(|x| x.0.clone())));
        // a long last cell wraps under its own column, not back at the left margin
        let hang = c.rich_indent_at("SECONDCELL-A").map(|x| x.1);
        check(&format!("columns {tab:?}: the last column hangs: wrapped lines start at the last tab stop"), matches!((hang, a.as_ref().and_then(|x| x.0.last().copied())), (Some(h), Some(l)) if (h - l).abs() < 0.5 && l > 20.0), format!("{hang:?} {:?}", a.map(|x| x.0)));
    }
    c.set_tab(Tab::Text);
    select(c.list(), row + 1); select(c.list(), row);
}

/// Grid tables (empty and spanned cells keep their column) and right-aligned number columns; the message id line.
pub fn grid_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let row = (0..20).find(|r| c.row_now(*r).map(|x| x.subject == "Grid test").unwrap_or(false));
    let Some(row) = row else { return check("grid: fixture present", false, String::new()) };
    select(c.list(), row);
    let id = c.selected_message_id().unwrap_or(-1);
    for tab in [Tab::Text, Tab::Rich] {
        c.set_tab(tab);
        let t = c.tab_view_text(tab);
        if tab == Tab::Text { check(&format!("id: the header block shows the message id in {tab:?}"), t.contains(&format!("\nId: {id}\n---")) && id > 0, format!("id {id}")); continue; }
        let rows_ok = t.lines().any(|l| l.starts_with("Group\talpha item\t1\tnote a")) && t.lines().any(|l| l.starts_with('\u{200b}') && l.contains("beta longer item here\t1,250"))
            && t.lines().any(|l| l.starts_with('\u{200b}') && l.contains("gamma\t33.3%\tnote c"));
        check(&format!("grid {tab:?}: rows keep every column (empty first cells, spans)"), rows_ok, t.lines().filter(|l| l.contains('\t')).collect::<Vec<_>>().join(" / "));
        let (a, b, d) = (c.right_edge_for_test(tab, "alpha item\t1"), c.right_edge_for_test(tab, "longer item here\t1,250"), c.right_edge_for_test(tab, "gamma\t33.3%"));
        check(&format!("grid {tab:?}: the number column is right aligned (same right edge for 1, 1,250 and 33.3%)"),
            matches!((a, b, d), (Some(a), Some(b), Some(d)) if (a - b).abs() < 1.0 && (b - d).abs() < 1.0), format!("{a:?} {b:?} {d:?}"));
        check(&format!("id: the header block shows the message id in {tab:?}"), t.contains(&format!("\nId: {id}\n---")) && id > 0, format!("id {id}"));
    }
    check("id: Copy Message ID puts the id on the clipboard and says so", c.copy_message_id() == Some(id) && c.pasteboard().stringForType(unsafe { objc2_app_kit::NSPasteboardTypeString }).map(|s| s.to_string()) == Some(id.to_string()), format!("{id}"));
    c.set_tab(Tab::Text);
    select(c.list(), row + 1); select(c.list(), row);
}

/// Long From/To/Cc lists: cut between recipients, counted exactly, folded and unfolded by a link, in Text and Rich.
pub fn recipient_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let row = (0..80).find(|r| c.row_now(*r).map(|x| x.subject == "Recipients test").unwrap_or(false));
    let Some(row) = row else { return check("recipients: fixture present", false, String::new()) };
    select(c.list(), row);
    let line = |t: &str, label: &str| -> String {
        // a header line may wrap visually but is one paragraph in the text
        t.lines().find(|l| l.starts_with(label)).unwrap_or("").to_string()
    };
    for tab in [Tab::Text, Tab::Rich] {
        c.set_tab(tab);
        let t = c.tab_view_text(tab);
        let to = line(&t, "To: ");
        let shown = to.matches("@example.com>").count();
        let more: usize = to.split("(+").nth(1).and_then(|r| r.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
        check(&format!("recipients {tab:?}: a long To is cut with an exact count ({shown} shown + {more} more = 40)"), to.contains("… (+") && shown >= 1 && shown + more == 40, to.clone());
        check(&format!("recipients {tab:?}: the cut falls between recipients, never inside an address"), to.matches('<').count() == to.matches('>').count() && !to.contains("… (+") || to.split("… (+").next().is_some_and(|h| h.trim_end().ends_with('>')), to.clone());
        check(&format!("recipients {tab:?}: a short From has no fold link"), !line(&t, "From: ").contains("(+") && line(&t, "From: ").contains("owner@example.com"), line(&t, "From: "));
        check(&format!("recipients {tab:?}: Cc is cut too"), line(&t, "Cc: ").contains("… (+"), line(&t, "Cc: "));
        check(&format!("recipients {tab:?}: the body is still visible"), t.contains("Body of the recipients test."), String::new());
        // unfold To
        check(&format!("recipients {tab:?}: clicking (+N more) on To is a real link click"), c.follow_link_for_test(tab, "(+"), String::new());
        let t = c.tab_view_text(tab);
        let to = line(&t, "To: ");
        check(&format!("recipients {tab:?}: unfolded To holds all 40 recipients, the comma name intact, then (show less)"),
            to.matches("@example.com>").count() == 40 && to.contains("\"Doe, John\" <doe.john@example.com>") | to.contains("Doe, John <doe.john@example.com>") && to.ends_with("(show less)") && !to.contains("(+"), to.chars().rev().take(60).collect::<String>().chars().rev().collect());
        check(&format!("recipients {tab:?}: only To is open; Cc stays folded"), c.open_fields_for_test() == [false, true, false] && line(&t, "Cc: ").contains("… (+"), format!("{:?}", c.open_fields_for_test()));
        // unfold Cc (the first remaining "(+" is Cc's), then fold both
        check(&format!("recipients {tab:?}: Cc unfolds too"), c.follow_link_for_test(tab, "(+") && line(&c.tab_view_text(tab), "Cc: ").matches("@example.org").count() == 30, String::new());
        check(&format!("recipients {tab:?}: (show less) folds To again"), c.follow_link_for_test(tab, "(show less)") && line(&c.tab_view_text(tab), "To: ").contains("… (+") && c.open_fields_for_test() == [false, false, true], format!("{:?}", c.open_fields_for_test()));
        check(&format!("recipients {tab:?}: choosing the message again folds everything"), { select(c.list(), if row > 0 { row - 1 } else { row + 1 }); select(c.list(), row); c.open_fields_for_test() == [false; 3] && line(&c.tab_view_text(tab), "Cc: ").contains("… (+") }, String::new());
    }
    c.set_tab(Tab::Text);
}

/// Fonts, zoom, line gap, weight boost and the background preparation path.
pub fn view_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use crate::settings::{Boost, Settings};
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let row = (0..12).find(|r| c.row_now(*r).map(|x| x.subject == "HTML styles test").unwrap_or(false)).expect("fixture HTML message");
    select(c.list(), row);
    // Auto depends on the machine (dark mode, screen density): pin it so the checks mean the same everywhere
    let base = Settings { weight_boost: Boost::Off, ..Settings::default() };
    c.set_settings_for_test(base.clone());
    // style of the plain word "Hello" in the body (after the header block)
    let body_at = |tab: Tab| { let t = c.tab_view_text(tab); let i = t.find("Hello").map(|b| t[..b].encode_utf16().count()).unwrap_or(0); c.style_at_for_test(tab, i) };
    let (t0, r0) = (body_at(Tab::Text), { c.set_tab(Tab::Rich); let x = body_at(Tab::Rich); c.set_tab(Tab::Text); x });
    check("settings: default body is the 13pt system font in Text, with the line gap", t0.as_ref().map(|x| (x.1, x.2)) == Some((13.0, 2.0)), format!("{t0:?}"));
    check("settings: Rich uses the same size and line gap as Text", r0.as_ref().map(|x| (x.1, x.2)) == t0.as_ref().map(|x| (x.1, x.2)), format!("{r0:?} vs {t0:?}"));
    let (hl_t, hl_r) = (c.style_at_for_test(Tab::Text, 4), { c.set_tab(Tab::Rich); let h = c.style_at_for_test(Tab::Rich, 4); c.set_tab(Tab::Text); h });
    check("spacing: header block has the same line gap in Text and Rich", hl_t.as_ref().map(|x| x.2) == Some(2.0) && hl_r.as_ref().map(|x| x.2) == Some(2.0), format!("{hl_t:?} {hl_r:?}"));
    check("settings: Text header block is body-sized", c.style_at_for_test(Tab::Text, 4).map(|x| x.1) == Some(13.0), String::new());

    c.zoom_by(Some(2.0));
    let (t1, h1) = (body_at(Tab::Text), c.style_at_for_test(Tab::Text, 4));
    check("zoom: Cmd + makes body and header (same size) 2pt bigger", t1.as_ref().map(|x| x.1) == Some(15.0) && h1.as_ref().map(|x| x.1) == Some(15.0) && c.zoom_for_test() == 2.0, format!("{t1:?} {h1:?}"));
    c.set_tab(Tab::Rich);
    check("zoom: Rich follows", body_at(Tab::Rich).map(|x| x.1) == Some(15.0), String::new());
    c.set_tab(Tab::Text);
    for _ in 0..50 { c.zoom_by(Some(1.0)); }
    check("zoom: bounded above", c.zoom_for_test() == 24.0, format!("{}", c.zoom_for_test()));
    c.zoom_by(None);
    check("zoom: Cmd 0 returns to the configured size", c.zoom_for_test() == 0.0 && body_at(Tab::Text).map(|x| x.1) == Some(13.0), String::new());

    let mut s = base.clone();
    s.line_gap = 6.0; s.font_size = 17.0; s.mono_font = Some("Menlo".into()); s.text_font = Some("Helvetica Neue".into());
    c.set_settings_for_test(s);
    let t2 = body_at(Tab::Text);
    check("settings: line gap, size and font family (monospace for Text) come from the config", t2.as_ref().map(|x| (x.0.contains("Menlo"), x.1, x.2)) == Some((true, 17.0, 6.0)), format!("{t2:?}"));

    let mut on = base.clone(); on.weight_boost = Boost::On; on.boost = 1.5;
    c.set_settings_for_test(on);
    let (bt, hb) = (body_at(Tab::Text), c.style_at_for_test(Tab::Text, 4));
    c.set_tab(Tab::Rich);
    let br = body_at(Tab::Rich);
    let hr = c.style_at_for_test(Tab::Rich, 4);
    c.set_tab(Tab::Text);
    check("boost: on = body text gets a stroke (Text and Rich)", bt.as_ref().map(|x| x.3) == Some(-1.5) && br.as_ref().map(|x| x.3) == Some(-1.5), format!("{bt:?} {br:?}"));
    check("boost: header block gets the same stroke in Text and Rich", hb.as_ref().map(|x| x.3) == Some(-1.5) && hr.as_ref().map(|x| x.3) == Some(-1.5), format!("{hb:?} {hr:?}"));
    let mut off = base.clone(); off.weight_boost = Boost::Off;
    c.set_settings_for_test(off);
    check("boost: off = no stroke", body_at(Tab::Text).map(|x| x.3) == Some(0.0), String::new());
    c.set_settings_for_test(base);

    // background preparation: the UI thread returns first, the worker's result is applied later, a stale result is dropped
    let big = (0..14).find(|r| c.row_now(*r).map(|x| x.subject == "Big test").unwrap_or(false));
    let Some(big) = big else { return check("async: Big test fixture present", false, String::new()) };
    c.set_tab(Tab::Rich);
    select(c.list(), row);
    c.set_sync_prep_for_test(false);
    select(c.list(), big);
    let t0 = std::time::Instant::now();
    select(c.list(), row + 1); select(c.list(), big);
    let returned = t0.elapsed();
    check("async: selecting a big message returns before it is rendered (view is not left showing the old one)", c.rich_string().is_empty(), format!("{} chars after {:?}", c.rich_string().len(), returned));
    check("async: the result arrives and is applied", c.wait_prepared(30.0) && c.spin_until(5.0, &|| c.rich_string().contains("Quarterly report")), String::new());
    select(c.list(), big);
    check("async: a stale result is dropped when the selection moved on", { select(c.list(), row); c.wait_prepared(30.0); !c.rich_string().contains("Quarterly report") }, String::new());
    c.set_sync_prep_for_test(true);
    let t = std::time::Instant::now();
    select(c.list(), row + 1); select(c.list(), big);
    let inline = t.elapsed();
    check("async: inline rendering of the same message takes longer than handing it to the worker", inline > returned, format!("inline {inline:?} vs handoff {returned:?}"));
    c.set_tab(Tab::Text);
    select(c.list(), row);
}

/// Rich tab: real styling in the text storage, links through the policy, images only on request.
pub fn rich_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let row = (0..100).find(|r| c.row_now(*r).map(|x| x.subject == "HTML styles test").unwrap_or(false)).expect("fixture HTML message");
    select(c.list(), row);
    check("rich: is not rebuilt while another tab is showing (only the visible tab works)", !c.rich_string().contains("Hello"), String::new());

    c.set_tab(Tab::Rich);
    let t = c.rich_string();
    check("rich: tab opens and the Text tab is hidden", c.tab() == Tab::Rich && c.rich_visible() && !c.tab_visible(Tab::Text), String::new());
    check("rich: same header block as Text (fenced by ---), then a blank line, then the body", t.starts_with("---\nFrom: html@example.com\nTo: me@example.com\nDate: ") && t.contains("\nSubject: HTML styles test\n") && t.contains("\nId: ") && t.contains("\n---\n\n") && t.contains("Hello Bold and Ital and site and evil."), t.lines().take(3).collect::<Vec<_>>().join(" | "));

    let (hello, bold, ital) = (c.rich_font_at("Hello"), c.rich_font_at("Bold"), c.rich_font_at("Ital"));
    check("rich: <b> is really bold, <i> really italic, ordinary text neither",
        hello.map(|f| !f.0 && !f.1) == Some(true) && bold.map(|f| f.0 && !f.1) == Some(true) && ital.map(|f| f.1 && !f.0) == Some(true), format!("{hello:?} {bold:?} {ital:?}"));
    let (bn, rn) = (c.rich_font_name_at("Bold"), c.rich_font_name_at("Hello"));
    check("rich: bold is the heavy weight, heavier than regular bold", bn.as_deref().is_some_and(|n| n.contains("Heavy")) && rn.as_deref().is_some_and(|n| !n.contains("Heavy")), format!("{bn:?} {rn:?}"));
    let (title, heading, base) = (c.rich_font_at("From: html@example.com"), c.rich_font_at("Big heading"), c.rich_font_at("Hello"));
    check("rich: the header block is plain (not bold); headings are bold at body size (no size scale)",
        title.map(|f| !f.0) == Some(true) && heading.map(|f| f.0 && f.2 == base.unwrap().2) == Some(true), format!("title {title:?} heading {heading:?} body {base:?}"));
    check("rich: list items get bullets", t.contains("• one") && t.contains("• two"), String::new());

    check("rich: a safe link carries its real URL", c.rich_link_at("site").as_deref() == Some("https://example.com/x"), format!("{:?}", c.rich_link_at("site")));
    check("rich: an unsafe link (javascript:) is shown as text but is NOT clickable", c.rich_link_at("evil").is_none() && t.contains("evil"), format!("{:?}", c.rich_link_at("evil")));

    // images: nothing is decoded or fetched until asked; remote images never
    check("rich: images are placeholders at first, remote ones blocked, tracking pixels gone",
        t.contains("[image]") && t.contains("[image: Banner]") && !t.contains("track.example") && !t.contains('\u{FFFC}'), String::new());
    check("rich: a Show images button is offered for the embedded image", c.images_button_visible(), String::new());
    c.show_images_for_test();
    let t2 = c.rich_string();
    check("rich: after Show images the embedded image is drawn (attachment), the remote one still blocked",
        t2.contains('\u{FFFC}') && !t2.contains("[image]") && t2.contains("[image: Banner]") && !c.images_button_visible(), format!("{} attachment char(s)", t2.matches('\u{FFFC}').count()));

    // the choice is per message
    select(c.list(), row + 3);
    check("rich: choosing another message hides images again and shows its own text",
        !c.rich_string().contains('\u{FFFC}') && !c.images_button_visible() && !c.rich_string().contains("Hello Bold"), String::new());
    select(c.list(), row);
    check("rich: coming back to the HTML message asks again", c.rich_string().contains("[image]") && c.images_button_visible(), String::new());

    // link clicks go through the policy (no dialogs or browsers in tests)
    c.handle_link("https://example.com/x", "site");
    c.handle_link("javascript:alert(1)", "click");
    c.handle_link("file:///etc/passwd", "file");
    c.handle_link("https://paypal.com@evil.example/", "pay");
    c.handle_link("mailto:friend@example.org?subject=x", "mail");
    let log = c.link_log();
    check("rich: link clicks: web opens, javascript/file/user@host refused, mailto composes",
        log == vec!["open:https://example.com/x", "refuse:only web and mail links are opened", "refuse:only web and mail links are opened",
                    "refuse:user@host in a web address is a classic disguise", "compose:friend@example.org"], format!("{log:?}"));
    c.set_tab(Tab::Text);
}

/// The Web tab must be unable to reach the network or run scripts, even when fed hostile HTML.
pub fn web_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    use std::sync::{atomic::{AtomicBool, AtomicUsize, Ordering}, Arc};
    // a server that counts every connection made to it: the engine must never make one
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (hits, stop) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let (h2, s2) = (hits.clone(), stop.clone());
    let t = std::thread::spawn(move || {
        while !s2.load(Ordering::Relaxed) {
            match listener.accept() { Ok(_) => { h2.fetch_add(1, Ordering::Relaxed); } Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)) }
        }
    });

    // a hostile message with a real embedded image, stored like any other mail
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    let u = format!("http://127.0.0.1:{port}");
    let html = format!("<p>MARKER_TEXT สวัสดี 你好</p><img src=\"{u}/pixel.gif\"><link rel=stylesheet href=\"{u}/s.css\"><script src=\"{u}/x.js\"></script><script>document.title='pwned'</script>\
        <iframe src=\"{u}/frame\"></iframe><form action=\"{u}/post\"><input name=a></form><style>body{{background:url({u}/bg.png)}} @import url({u}/i.css);</style>\
        <object data=\"{u}/o\"></object><img src=\"cid:pic@x\"><a href=\"https://example.com/x\">link text</a><a href=\"javascript:document.title='pwned2'\">js link</a>");
    let raw = format!("From: evil@example.com\r\nTo: me@example.com\r\nSubject: Web hostile test\r\nDate: Sat, 01 Jan 2027 10:00:00 +0000\r\nMessage-ID: <web1@x>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/related; boundary=R\r\n\r\n--R\r\nContent-Type: text/html; charset=utf-8\r\n\r\n{html}\r\n--R\r\nContent-Type: image/png\r\nContent-ID: <pic@x>\r\nContent-Transfer-Encoding: base64\r\n\r\n{png}\r\n--R--\r\n");
    mail_core::Store::open(c.store_dir()).unwrap().ingest(raw.as_bytes(), "INBOX").unwrap();
    { c.refresh_all(); settle(); }
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let row = (0..100).find(|r| c.row_now(*r).map(|x| x.subject == "Web hostile test").unwrap_or(false)).expect("hostile message");
    select(c.list(), row);

    check("web: no engine and no processes exist until the tab is opened", !c.web_view_exists() && c.rule_state() == 0, String::new());
    let t0 = std::time::Instant::now();
    c.set_tab(Tab::Web);
    let ready = c.spin_until(15.0, &|| c.rule_state() >= 2);
    check("web: the network-blocking rules compile", ready && c.rule_state() == 2, format!("state {}", c.rule_state()));
    println!("TIME web rules: {} ms", t0.elapsed().as_millis());
    let loaded = c.spin_until(15.0, &|| c.web_loads() >= 1);
    check("web: the page loads", loaded && c.web_view_exists(), format!("{} load(s)", c.web_loads()));
    println!("TIME web load: {} ms", t0.elapsed().as_millis());
    std::thread::sleep(std::time::Duration::from_millis(500));
    c.spin_until(1.0, &|| false);

    // what the engine actually shows
    let text = c.web_eval("document.body.innerText").unwrap_or_default();
    check("web: the message text (Thai, Chinese) is shown", text.contains("MARKER_TEXT สวัสดี 你好") && text.contains("link text"), text.chars().take(50).collect::<String>());
    let structure = c.web_eval("[document.scripts.length, document.querySelectorAll('iframe,form,input,link[rel=stylesheet],object,embed').length].join(',')").unwrap_or_default();
    check("web: the sanitizer removed scripts, frames, forms, stylesheets and plugins", structure == "0,0", structure);
    let img = c.web_eval("Array.from(document.images).filter(i => i.getAttribute('src')).map(i => i.src.slice(0,22) + ':' + i.naturalWidth).join(' | ')").unwrap_or_default();
    check("web: the only image with a source is the embedded one, drawn from a data URI",
        img.starts_with("data:image/png;base64,") && img.ends_with(":1") && img.matches('|').count() == 0, img);
    let leaked = c.web_eval("document.documentElement.outerHTML.includes('127.0.0.1')").unwrap_or_default();
    check("web: no reference to the attacker's server remains anywhere in the page", leaked == "0" || leaked == "false", leaked);
    check("web: the page's own script never ran", c.web_eval("document.title").unwrap_or_default().is_empty(), String::new());
    let csp = c.web_eval("document.querySelector('meta[http-equiv=Content-Security-Policy]').content.slice(0,30)").unwrap_or_default();
    check("web: the Content-Security-Policy is in the page", csp.starts_with("default-src 'none'"), csp);
    check("web: ZERO connections reached the counting server (sanitizer + CSP + rules)", hits.load(Ordering::Relaxed) == 0, format!("{} hit(s)", hits.load(Ordering::Relaxed)));

    // light page even when the app is in dark mode: dark text from the sender must stay readable
    c.window().setAppearance(NSAppearance::appearanceNamed(unsafe { NSAppearanceNameDarkAqua }).as_deref());
    c.spin_until(0.5, &|| false);
    let dark_app = c.web_eval("window.matchMedia('(prefers-color-scheme: dark)').matches").unwrap_or_default();
    let colors = c.web_eval("(function(){var b=getComputedStyle(document.body), h=getComputedStyle(document.documentElement); return [h.backgroundColor, b.color, getComputedStyle(document.querySelector('p')).color].join('|')})()").unwrap_or_default();
    c.window().setAppearance(None);
    check("web: the page background is white and default text black, even with the app in dark mode",
        colors.starts_with("rgb(255, 255, 255)|rgb(0, 0, 0)|") , format!("{colors} (page sees dark preference: {dark_app})"));

    // links never navigate
    let before = c.link_log().len();
    c.web_eval("document.querySelector('a').click()");
    c.spin_until(2.0, &|| c.link_log().len() > before);
    let after: Vec<String> = c.link_log().into_iter().skip(before).collect();
    check("web: a clicked link is intercepted and goes through the link policy", after == vec!["open:https://example.com/x"], format!("{after:?}"));
    let url = c.web_eval("location.href").unwrap_or_default();
    check("web: the view itself did not navigate", url.starts_with("about:blank") || url == "null" || url.is_empty(), url);
    check("web: the javascript: link was removed by the sanitizer", c.web_eval("document.querySelectorAll('a').length").as_deref() == Some("2") && c.web_eval("document.querySelectorAll('a[href^=javascript]').length").as_deref() == Some("0"), String::new());

    // engine layers on their own: feed the engine UNSANITIZED hostile HTML directly
    c.web_load_unsanitized_for_test(&format!("<html><head><title>start</title><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src data:\">\
        <script>document.title='pwned'; new Image().src='{u}/js-beacon'; fetch('{u}/js-fetch')</script></head><body onload=\"document.title='pwned2'\">\
        <img src=\"{u}/engine-pixel.gif\"><iframe src=\"{u}/engine-frame\"></iframe><link rel=stylesheet href=\"{u}/engine.css\"></body></html>"));
    std::thread::sleep(std::time::Duration::from_millis(800));
    c.spin_until(1.0, &|| false);
    check("web: engine layers alone: page scripts do not run (title unchanged)", c.web_eval("document.title").as_deref() == Some("start"), c.web_eval("document.title").unwrap_or_default());
    check("web: engine layers alone: still ZERO connections (script switch + CSP + network rules)", hits.load(Ordering::Relaxed) == 0, format!("{} hit(s)", hits.load(Ordering::Relaxed)));
    // the script switch on its own: no CSP in the page, so only "page JavaScript is off" can stop this inline script
    c.web_load_unsanitized_for_test("<html><head><title>start</title><script>document.title='pwned-no-csp'</script></head><body onload=\"document.title='pwned-onload'\">x</body></html>");
    std::thread::sleep(std::time::Duration::from_millis(500));
    c.spin_until(0.5, &|| false);
    check("web: script switch alone (no CSP in the page): inline scripts and onload handlers do not run", c.web_eval("document.title").as_deref() == Some("start"), c.web_eval("document.title").unwrap_or_default());
    // and with the page's own CSP removed too, the network rules still hold on their own
    c.web_load_unsanitized_for_test(&format!("<html><body><img src=\"{u}/rules-only-pixel.gif\"><iframe src=\"{u}/rules-only-frame\"></iframe><link rel=stylesheet href=\"{u}/rules-only.css\"></body></html>"));
    std::thread::sleep(std::time::Duration::from_millis(800));
    c.spin_until(1.0, &|| false);
    check("web: network rules alone (no CSP in the page): still ZERO connections", hits.load(Ordering::Relaxed) == 0, format!("{} hit(s)", hits.load(Ordering::Relaxed)));

    // ---- Clean / Original look
    let find = |subject: &str| (0..100).find(|r| c.row_now(*r).map(|x| x.subject == subject).unwrap_or(false));
    c.set_tab(Tab::Web);
    check("look: Clean is the default and the switch offers the original", c.web_clean() && c.look_button_visible() && c.look_button_title() == "Show original", c.look_button_title());
    let messy = find("Messy styles test").expect("messy fixture");
    select(c.list(), messy);
    let before = c.web_loads();
    c.spin_until(15.0, &|| c.web_loads() > before);
    let probe = "(function(){var q=function(i){return getComputedStyle(document.getElementById(i)).fontSize}; return [q('big'),q('small'),q('f'),getComputedStyle(document.body).fontSize,document.querySelectorAll('p').length,document.querySelectorAll('br').length,getComputedStyle(document.getElementById('big')).marginTop,document.getElementById('red').style.color||getComputedStyle(document.getElementById('red')).color,q('hh')].join('|')})()";
    let clean = c.web_eval(probe).unwrap_or_default();
    check("look: Clean makes every paragraph the same size as the page, drops the spacer and squeezes <br> runs, keeps colour, and a heading tag the sender sized (an h1 at 11px) is the page size too",
        clean == "14px|14px|14px|14px|2|2|0px|rgb(255, 0, 0)|14px", clean.clone());
    let words_clean = c.web_eval("document.body.innerText.replace(/\\s+/g,' ').trim()").unwrap_or_default();
    c.set_web_clean(false);
    check("look: the button now offers the clean look again", c.look_button_title() == "Show clean" && !c.web_clean(), c.look_button_title());
    c.spin_until(15.0, &|| c.web_loads() > before + 1);
    let orig = c.web_eval(probe).unwrap_or_default();
    check("look: Original keeps the sender's own sizes, spacers and line breaks", orig == "40px|9.333333px|48px|13px|3|5|50px|rgb(255, 0, 0)|11px", orig.clone());
    let words_orig = c.web_eval("document.body.innerText.replace(/\\s+/g,' ').trim()").unwrap_or_default();
    check("look: the words are identical in both looks", words_clean == words_orig && words_clean.contains("สวัสดี"), format!("{words_clean:?} vs {words_orig:?}"));
    // the hostile message under the Original look: still no connection, no script
    if let Some(h) = find("Web hostile test") {
        select(c.list(), h);
        let b2 = c.web_loads();
        c.spin_until(15.0, &|| c.web_loads() > b2);
        std::thread::sleep(std::time::Duration::from_millis(500));
        c.spin_until(0.5, &|| false);
        let structure = c.web_eval("[document.scripts.length, document.querySelectorAll('iframe,form,input,link[rel=stylesheet],object,embed').length].join(',')").unwrap_or_default();
        check("look: Original look is just as safe (no script, no frame/form, ZERO connections)", structure == "0,0" && hits.load(Ordering::Relaxed) == 0, format!("{structure}, {} hit(s)", hits.load(Ordering::Relaxed)));
    }
    // ---- earlier messages are closed blocks on the Web tab too
    if let Some(w) = find("Web chain test") {
        select(c.list(), w);
        let b3 = c.web_loads();
        c.spin_until(15.0, &|| c.web_loads() > b3);
        let st = c.web_eval("[document.querySelectorAll('details').length, document.querySelectorAll('details[open]').length, document.body.innerText.includes('OLDWEB-ONE'), document.body.innerText.includes('Thanks, I will check')].join(',')").unwrap_or_default();
        check("web cards: two closed <details> blocks, the newest message visible, the old text hidden", st == "2,0,false,true", st);
        let sum = c.web_eval("Array.from(document.querySelectorAll('summary')).map(s => s.textContent).join(' || ')").unwrap_or_default();
        check("web cards: each block is labelled with who and when", sum == "Malee Suksan · Tuesday, December 12, 2023 4:17 PM · RE: Order 4471 || Somchai · Monday, December 11, 2023 9:02 AM · Order 4471", sum);
        c.web_eval("document.querySelector('details').open = true");
        let t = c.web_eval("document.body.innerText").unwrap_or_default();
        check("web cards: opening a block shows exactly its message, the other stays closed", t.contains("OLDWEB-ONE please confirm.") && !t.contains("OLDWEB-TWO"), t.lines().last().unwrap_or("").to_string());
        check("web cards: still ZERO connections and no script", hits.load(Ordering::Relaxed) == 0 && c.web_eval("document.scripts.length").as_deref() == Some("0"), format!("{} hit(s)", hits.load(Ordering::Relaxed)));
    }

    // buttons never overlap: Web tab with a data table shows both "Show original" and "Copy table"
    c.set_web_clean(true);
    if let Some(t) = find("Table test") {
        select(c.list(), t);
        let f = c.visible_button_frames();
        let overlap = f.iter().enumerate().any(|(i, a)| f.iter().skip(i + 1).any(|b| a.origin.x < b.origin.x + b.size.width && b.origin.x < a.origin.x + a.size.width));
        check("buttons: the visible action buttons do not overlap (Show original + Copy table)", f.len() >= 2 && !overlap && c.buttons_on_tab_row(), format!("{:?}", f.iter().map(|r| (r.origin.x.round(), r.size.width.round())).collect::<Vec<_>>()));
    }
    if let Some(w) = find("Image ratio test") {
        let before = c.web_loads();
        select(c.list(), w);
        c.spin_until(8.0, &|| c.web_loads() > before); // the page is in; then a moment for layout and images
        c.spin_until(0.4, &|| false);
        let v = c.web_eval("['a','b','c'].map(i => { var e = document.getElementById(i); return e.offsetWidth + 'x' + e.offsetHeight; }).join(' ') + ' ' + window.innerWidth").unwrap_or_default();
        let viewport: f64 = v.split_whitespace().nth(3).and_then(|x| x.parse().ok()).unwrap_or(0.0);
        let dims: Vec<(f64, f64)> = v.split_whitespace().take(3).filter_map(|d| d.split_once('x')).filter_map(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))).collect();
        // the test picture is square: a and b must stay square however the sender sized them and wherever the page capped the width;
        // c has only a height (a scaled-down logo): it keeps that height
        check("images: width capped -> height follows (aspect ratio kept), height-only images keep their height", dims.len() == 3 && dims[..2].iter().all(|(w, h)| (w - h).abs() < 1.5 && *w <= viewport) && dims[2].1 == 20.0, v);
    } else { check("images: fixture present", false, String::new()); }
    if let Some(w) = find("Centre test") {
        let ids = "['kt','kp','k0','k1','k2']";
        let js = format!("{ids}.map(function(i){{var r=document.getElementById(i).getBoundingClientRect();return i+'='+r.left.toFixed(1)+','+r.width.toFixed(1)}}).join(' ')");
        let parse = |v: &str| -> Vec<(String, f64, f64)> { v.split_whitespace().filter_map(|t| { let (k, r) = t.split_once('=')?; let (l, w) = r.split_once(',')?; Some((k.to_string(), l.parse().ok()?, w.parse().ok()?)) }).collect() };
        select(c.list(), w);
        let before = c.web_loads();
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let clean = c.web_eval(&js).unwrap_or_default();
        c.set_web_clean(false);
        let before = c.web_loads();
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let orig = c.web_eval(&js).unwrap_or_default();
        c.set_web_clean(true);
        c.spin_until(8.0, &|| false);
        let (a, b) = (parse(&clean), parse(&orig));
        let worst = a.iter().zip(b.iter()).map(|(x, y)| (x.1 - y.1).abs().max((x.2 - y.2).abs())).fold(0.0, f64::max);
        check(&format!("look: a centred column, its icon row and its centred line sit where the sender put them in Clean (worst {worst:.1}px from Original)"), a.len() == 5 && b.len() == 5 && worst <= 3.0, format!("clean {clean} | original {orig}"));
    } else { check("look: centre fixture present", false, String::new()); }
    if let Some(w) = find("Container test") {
        let js = "['ce','cd','cc'].map(function(i){var r=document.getElementById(i).getBoundingClientRect();return i+'='+r.left.toFixed(1)+','+r.width.toFixed(1)}).join(' ')+' scroll='+document.documentElement.scrollWidth+'/'+window.innerWidth";
        select(c.list(), w);
        let before = c.web_loads();
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let clean = c.web_eval(js).unwrap_or_default();
        c.set_web_clean(false);
        let before = c.web_loads();
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let orig = c.web_eval(js).unwrap_or_default();
        c.set_web_clean(true);
        c.spin_until(8.0, &|| false);
        let num = |v: &str, key: &str| -> Option<(f64, f64)> { let t = v.split_whitespace().find(|t| t.starts_with(&format!("{key}=")))?; let (l, w) = t[key.len() + 1..].split_once(',')?; Some((l.parse().ok()?, w.parse().ok()?)) };
        let ok = ["cd", "cc"].iter().all(|k| matches!((num(&clean, k), num(&orig, k)), (Some(a), Some(b)) if (a.0 - b.0).abs() <= 3.0 && (a.1 - b.1).abs() <= 3.0))
            && matches!(num(&clean, "cd"), Some((_, w)) if (w - 400.0).abs() <= 3.0);
        check("look: a column stated by max-width keeps that width in Clean (not the whole window)", ok, format!("clean {clean} | original {orig}"));
    } else { check("look: container fixture present", false, String::new()); }
    if let Some(w) = find("Fixed inner test") {
        let js = "['fe','fi','fc'].map(function(i){var r=document.getElementById(i).getBoundingClientRect();return i+'='+r.left.toFixed(1)+','+r.width.toFixed(1)}).join(' ')";
        select(c.list(), w);
        let before = c.web_loads();
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let clean = c.web_eval(js).unwrap_or_default();
        c.set_web_clean(false);
        let before = c.web_loads();
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let orig = c.web_eval(js).unwrap_or_default();
        c.set_web_clean(true);
        c.spin_until(8.0, &|| false);
        let num = |v: &str, key: &str| -> Option<(f64, f64)> { let t = v.split_whitespace().find(|t| t.starts_with(&format!("{key}=")))?; let (l, w) = t[key.len() + 1..].split_once(',')?; Some((l.parse().ok()?, w.parse().ok()?)) };
        let ok = ["fe", "fi", "fc"].iter().all(|k| matches!((num(&clean, k), num(&orig, k)), (Some(a), Some(b)) if (a.0 - b.0).abs() <= 8.0 && (a.1 - b.1).abs() <= 8.0))
            && matches!(num(&clean, "fe"), Some((_, w)) if w < 470.0);
        check("look: a canvas whose width comes from a fixed 394px table inside it keeps that width in Clean", ok, format!("clean {clean} | original {orig}"));
    } else { check("look: fixed inner fixture present", false, String::new()); }
    if let Some(w) = find("Remote layout test") {
        let before = c.web_loads();
        select(c.list(), w);
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let v = c.web_eval("['banner','logo','gap','bar','px'].map(function(i){var e=document.getElementById(i);return e?e.naturalWidth+'/'+e.offsetWidth+'x'+e.offsetHeight:'missing'}).join(' ')").unwrap_or_default();
        let leaked = c.web_eval("document.documentElement.outerHTML.includes('cdn.example') || document.documentElement.outerHTML.includes('t.example')").unwrap_or_default();
        let dims: Vec<(f64, f64, f64)> = v.split_whitespace().filter_map(|d| {
            let (nw, rest) = d.split_once('/')?;
            let (w, h) = rest.split_once('x')?;
            Some((nw.parse().ok()?, w.parse().ok()?, h.parse().ok()?))
        }).collect();
        let ok = dims.len() == 5 && leaked != "1" && leaked != "true"
            && dims.iter().take(4).all(|(nw, _, _)| *nw == 1.0)
            && (dims[0].2 - dims[0].1 * 200.0 / 600.0).abs() < 8.0 && dims[0].1 > 80.0 && dims[0].2 > 40.0
            && (dims[1].1 - 80.0).abs() < 3.0 && (dims[1].2 - 40.0).abs() < 3.0
            && (dims[2].1 - 20.0).abs() < 3.0 && (dims[2].2 - 40.0).abs() < 3.0
            && (dims[3].2 - 12.0).abs() < 3.0 && dims[3].1 > 80.0
            && dims[4].1 <= 2.0 && dims[4].2 <= 2.0;
        check("web: a blocked remote image keeps the box the sender declared, and its address is not in the page", ok, format!("{v} leaked={leaked}"));
    } else { check("web: remote layout fixture present", false, String::new()); }
    if let Some(w) = find("Outline test") {
        let before = c.web_loads();
        select(c.list(), w);
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        // width, height, top, left for the band, the four nav cells and the two cards
        let v = c.web_eval("['band','n1','n2','n3','n4','c1','c2'].map(function(i){var e=document.getElementById(i);var r=e.getBoundingClientRect();return Math.round(r.width)+'x'+Math.round(r.height)+'@'+Math.round(r.top)+','+Math.round(r.left)}).join(' ')").unwrap_or_default();
        let leaked = c.web_eval("document.documentElement.outerHTML.includes('cdn.example')").unwrap_or_default();
        let scroll = c.web_eval("document.documentElement.scrollWidth+' '+window.innerWidth").unwrap_or_default();
        let boxes: Vec<(f64, f64, f64)> = v.split_whitespace().filter_map(|d| {
            let (wh, top) = d.split_once('@')?;
            let (w, h) = wh.split_once('x')?;
            Some((w.parse().ok()?, h.parse().ok()?, top.split_once(',')?.0.parse().ok()?))
        }).collect();
        let cols = |a: usize, b: usize| boxes.len() > b && (boxes[a].2 - boxes[b].2).abs() < 3.0 && (boxes[a].0 - boxes[b].0).abs() < 8.0;
        let scrolls: Vec<f64> = scroll.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        let ok = boxes.len() == 7 && leaked != "1" && leaked != "true"
            && scrolls.len() == 2 && scrolls[0] <= scrolls[1] + 1.0
            && boxes[0].0 > 200.0 && (boxes[0].1 - 32.0).abs() < 3.0
            && cols(1, 2) && cols(2, 3) && cols(3, 4)
            && boxes[1].0 * 3.2 < boxes[0].0 * 1.3 && boxes[1].0 > 40.0
            && (boxes[1].1 - 32.0).abs() < 3.0
            && cols(5, 6) && boxes[5].0 > boxes[1].0 + 20.0 && boxes[5].0 * 2.3 < boxes[0].0 * 1.4
            && (boxes[5].1 - 32.0).abs() < 3.0;
        check("web: a newsletter with height:auto keeps its columns and an outline band, and does not scroll sideways", ok, format!("{v} scroll={scroll} leaked={leaked}"));
    } else { check("web: outline fixture present", false, String::new()); }
    if let (Some(a), Some(b)) = (find("Diff stand-in test"), find("Diff real test")) {
        let mut geo: Vec<std::collections::HashMap<String, (f64, f64)>> = vec![];
        for row in [a, b] {
            let before = c.web_loads();
            select(c.list(), row);
            c.spin_until(8.0, &|| c.web_loads() > before);
            c.spin_until(0.5, &|| false);
            let ids: Vec<&str> = DIFF_LAYOUTS.iter().flat_map(|(_, i)| i.iter().copied()).collect();
            let js = format!("[{}].map(function(i){{var e=document.getElementById(i);if(!e)return i+'=missing';var r=e.getBoundingClientRect();return i+'='+r.left.toFixed(1)+','+r.width.toFixed(1)}}).join(' ')", ids.iter().map(|i| format!("'{i}'")).collect::<Vec<_>>().join(","));
            let v = c.web_eval(&js).unwrap_or_default();
            geo.push(v.split_whitespace().filter_map(|t| { let (k, rest) = t.split_once('=')?; let (l, w) = rest.split_once(',')?; Some((k.to_string(), (l.parse().ok()?, w.parse().ok()?))) }).collect());
        }
        let scroll = c.web_eval("document.documentElement.scrollWidth+' '+window.innerWidth").unwrap_or_default();
        for (name, ids) in DIFF_LAYOUTS.iter().filter(|(n, _)| !n.starts_with("known limit")) {
            let mut worst = 0.0f64; let mut detail = String::new();
            for id in *ids {
                match (geo[0].get(*id), geo[1].get(*id)) {
                    (Some(x), Some(y)) => { let d = (x.0 - y.0).abs().max((x.1 - y.1).abs()); if d > worst { worst = d; } detail.push_str(&format!("{id}: stand-in {:.0}+{:.0} real {:.0}+{:.0}; ", x.0, x.1, y.0, y.1)); }
                    _ => { worst = 999.0; detail.push_str(&format!("{id} missing; ")); }
                }
            }
            check(&format!("diff: {name}: left edge and width agree with the real images (worst {worst:.1}px)"), worst <= 3.0, detail);
        }
        let _ = scroll;
        // known limit, stated rather than hidden: a picture declared 150px wide but styled width:100% fills its (wider) cell when it loads;
        // the stand-in keeps the declared 150px. The placement of the cell does not move.
        let j = (geo[0].get("j0"), geo[1].get("j0"));
        check("diff: known limit: a 150px picture styled width:100% in a wider cell keeps its declared width as a stand-in (the real one fills the cell)",
            matches!(j, (Some(a), Some(b)) if (a.1 - 150.0).abs() < 3.0 && b.1 > a.1 + 10.0 && (a.0 - b.0).abs() < 3.0), format!("{j:?}"));
    } else { check("diff: fixtures present", false, String::new()); }
    if let Some(w) = find("Outline plain test") {
        let before = c.web_loads();
        select(c.list(), w);
        c.spin_until(8.0, &|| c.web_loads() > before);
        c.spin_until(0.4, &|| false);
        let v = c.web_eval("['p1','p2','p3','side','txt','q1','q2'].map(function(i){var e=document.getElementById(i);var r=e.getBoundingClientRect();return Math.round(r.width)+'x'+Math.round(r.height)+'@'+Math.round(r.top)}).join(' ')").unwrap_or_default();
        let scroll = c.web_eval("document.documentElement.scrollWidth+' '+window.innerWidth").unwrap_or_default();
        let b: Vec<(f64, f64, f64)> = v.split_whitespace().filter_map(|d| { let (wh, t) = d.split_once('@')?; let (w, h) = wh.split_once('x')?; Some((w.parse().ok()?, h.parse().ok()?, t.parse().ok()?)) }).collect();
        let sc: Vec<f64> = scroll.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        // three unwidthed cells stay a row of equal slices; the text column keeps more room than the image beside it; nested halves stay side by side
        let ok = b.len() == 7 && sc.len() == 2 && sc[0] <= sc[1] + 1.0
            && (b[0].2 - b[1].2).abs() < 3.0 && (b[1].2 - b[2].2).abs() < 3.0 && (b[0].0 - b[2].0).abs() < 8.0 && b[0].0 > 40.0
            && b[4].0 > b[3].0 * 1.5 && b[3].0 > 40.0
            && (b[5].2 - b[6].2).abs() < 3.0 && (b[5].0 - b[6].0).abs() < 8.0 && b[5].0 > 40.0;
        check("web: slices without cell widths, an image beside text, and nested tables keep their shape", ok, format!("{v} scroll={scroll}"));
    } else { check("web: outline plain fixture present", false, String::new()); }
    if let Some(w) = find("Wide table test") {
        let before = c.web_loads();
        select(c.list(), w);
        c.spin_until(8.0, &|| c.web_loads() > before); // the page is in; then a moment for layout and images
        c.spin_until(0.4, &|| false);
        let v = c.web_eval("document.documentElement.scrollWidth + ' ' + window.innerWidth").unwrap_or_default();
        let nums: Vec<f64> = v.split_whitespace().filter_map(|x| x.parse().ok()).collect();
        check("layout: Clean look never scrolls sideways, even for a 1200px nowrap table", nums.len() == 2 && nums[0] <= nums[1] + 1.0, v);
    } else { check("layout: wide table fixture present", false, String::new()); }
    c.set_web_clean(true);
    c.set_tab(Tab::Text);
    check("look: the switch is only on the Web tab", !c.look_button_visible(), String::new());
    c.set_tab(Tab::Web);

    // lifecycle: the engine exists only while the tab is open
    c.set_tab(Tab::Text);
    check("web: leaving the tab releases the engine", !c.web_view_exists(), String::new());
    stop.store(true, Ordering::Relaxed);
    let _ = t.join();
}

/// Data tables drawn as real cells (NSTextTable) in the Rich tab: the cells, their spans, links, numbers right aligned, Thai SARA AM, a
/// table too wide for the pane scrolling sideways with the text around it still wrapping at the pane width, and the view going back to
/// normal for the next message. The suite turns the feature on for itself.
pub fn tablecell_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    crate::prep::set_grid_tables(true);
    c.set_tab(Tab::Rich);
    select(c.sidebar(), 0);
    c.query_now("");
    let find = |subject: &str| (0..100).find(|r| c.row_now(*r).map(|x| x.subject == subject).unwrap_or(false));
    let (Some(row), Some(wide)) = (find("Cells test"), find("Wide cells test")) else { crate::prep::set_grid_tables(false); return check("tablecells: fixtures present", false, String::new()) };
    select(c.list(), row);
    let cells = c.rich_cells_for_test();
    check("tablecells: every cell of the table is a paragraph in a table block (3 + 2 + 3 + 3 + 3 + 2)", cells.len() == 16, format!("{}", cells.len()));
    check("tablecells: the header row has three cells and the banner spans two columns with a cell after it",
        cells.iter().filter(|x| x.0 == 0).count() == 3 && cells.iter().any(|x| x.0 == 1 && x.2 == 0 && x.3 == 2) && cells.iter().any(|x| x.0 == 1 && x.2 == 2), format!("{cells:?}"));
    check("tablecells: the merged cell spans two rows", cells.iter().any(|x| x.0 == 4 && x.1 == 2 && x.2 == 0), format!("{cells:?}"));
    check("tablecells: no row has cells drawn on top of one another (a measured layout of every row)", c.rich_stacked_rows_for_test() == 0, format!("{}", c.rich_stacked_rows_for_test()));
    // the column lines: a cell that starts in a column starts at the same x in every row (a spanning cell used to come out a point narrow,
    // and every column line after it in that row sat a pixel off from the other rows)
    let rects = c.rich_cell_rects_for_test();
    let mut worst = 0.0f64;
    for col in 0..3isize {
        let xs: Vec<f64> = rects.iter().filter(|r| r.1 == col).map(|r| r.3).collect();
        if let (Some(lo), Some(hi)) = (xs.iter().cloned().reduce(f64::min), xs.iter().cloned().reduce(f64::max)) { worst = worst.max(hi - lo); }
    }
    check("tablecells: the column lines line up from row to row, also after a cell that spans columns", !rects.is_empty() && worst < 0.6, format!("worst difference {worst:.2} pt over {} cells", rects.len()));
    let t = c.rich_string();
    check("tablecells: SARA AM is two characters inside the table and stays one outside it",
        t.contains("\u{0E4D}\u{0E32}") && !t.contains("จำนวน") && t.contains("ทำ text after"), String::new());
    check("tablecells: a link inside a cell is still a link", c.rich_link_at_for_test("Oil filter"), String::new());
    let right = objc2_app_kit::NSTextAlignment::Right.0;
    check("tablecells: the number column is right aligned and the text column is not",
        c.rich_para_for_test("1,250").map(|p| p.0) == Some(right) && c.rich_para_for_test("Brake pad").map(|p| p.0) != Some(right), format!("{:?} {:?}", c.rich_para_for_test("1,250"), c.rich_para_for_test("Brake pad")));
    let w = c.rich_width_for_test().unwrap_or((0.0, false, false));
    check("tablecells: a table that fits leaves the view as it was (width follows the pane, no sideways scroller)", w.1 && !w.2, format!("{w:?}"));

    select(c.list(), wide);
    let (pane, w) = (c.rich_pane_width_for_test(), c.rich_width_for_test().unwrap_or((0.0, true, false)));
    check("tablecells: a table wider than the pane makes the text container wider and the pane scrolls sideways", w.0 > pane + 50.0 && !w.1 && w.2, format!("pane {pane:.0} container {:.0} tracks {} scroller {}", w.0, w.1, w.2));
    let tail = c.rich_para_for_test("Ordinary text above").map(|p| p.1).unwrap_or(0.0);
    check("tablecells: the text around the table still wraps at the pane width (negative tail indent)", (tail + (w.0 - pane)).abs() < 1.0, format!("tail {tail:.0}, container - pane {:.0}", w.0 - pane));
    // the table is never wider than the container made for it (a cell whose text is narrower than its column shrinks to the text, so it
    // may come out narrower)
    let rects = c.rich_cell_rects_for_test();
    let left = rects.iter().map(|r| r.3).fold(f64::MAX, f64::min) - 4.5;
    let right = rects.iter().map(|r| r.3 + r.4).fold(0.0, f64::max) + 4.5;
    check("tablecells: the wide table is not wider than planned", !rects.is_empty() && right - left <= w.0 + 1.0, format!("table {:.1} pt, container {:.1} pt", right - left, w.0));
    check("tablecells: the wide table has all 36 cells and none stacked", c.rich_cells_for_test().len() == 36 && c.rich_stacked_rows_for_test() == 0, format!("{} cells, {} stacked", c.rich_cells_for_test().len(), c.rich_stacked_rows_for_test()));

    // the next message is an ordinary one: the view is as before
    if let Some(r) = find("HTML styles test") { select(c.list(), r); }
    let w = c.rich_width_for_test().unwrap_or((0.0, false, true));
    check("tablecells: the next message resets the view (width follows the pane, no sideways scroller)", w.1 && !w.2 && (w.0 - c.rich_pane_width_for_test()).abs() < 30.0, format!("{w:?} pane {:.0}", c.rich_pane_width_for_test()));
    crate::prep::set_grid_tables(false);
    c.set_tab(Tab::Text);
    select(c.list(), row + 1); select(c.list(), row);
}


/// The Text tab shows each URL that has something to hide as a short placeholder; a click shows that address in place, another hides it.
pub fn textlink_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let Some(row) = (0..60).find(|r| c.row_now(*r).map(|x| x.subject == "Links test").unwrap_or(false)) else { return check("textlinks: fixture present", false, String::new()) };
    select(c.list(), row);
    let long = "https://www.example.com/long/path/that/hides/things?utm_source=news&id=12345";
    let t = c.tab_view_text(Tab::Text);
    check("textlinks: a long URL shows as a placeholder with its host and the path is not shown", t.contains("<www.example.com/…>") && !t.contains("utm_source") && !t.contains("/hides/"), t.lines().find(|l| l.contains("example.com")).unwrap_or("").to_string());
    check("textlinks: a short URL with a query is collapsed too (no length threshold)", t.contains("<short.example/…>") && !t.contains("a?x=1"), String::new());
    check("textlinks: a bare host and a mailto link are left as they are", t.contains("https://bare.example now.") && t.contains("mailto:me@example.com?subject=hi"), String::new());
    check("textlinks: an address with a user part shows the real host and a warning mark", t.contains("<⚠ evil.example/…>") && !t.contains("paypal.com"), String::new());
    check("textlinks: the sentence's full stop stays outside the link", t.contains("<⚠ evil.example/…>."), String::new());
    // a link is a run of its own (the link attribute), but the font and size are the body's everywhere
    let at16 = |needle: &str| t.find(needle).map(|b| t[..b].encode_utf16().count());
    let fonts: Vec<_> = [at16("Hello"), at16("<www.example.com/…>"), at16("<short.example/…>"), at16("now.")].into_iter().map(|i| i.and_then(|i| c.style_at_for_test(Tab::Text, i)).map(|f| (f.0, f.1))).collect();
    check("textlinks: a placeholder has the same font and size as the text around it", fonts.iter().all(|f| f.is_some() && *f == fonts[0]), format!("{fonts:?}"));
    check("textlinks: every link starts collapsed", c.open_links_for_test().iter().all(|o| !*o), format!("{:?}", c.open_links_for_test()));

    // click the first: that address opens in place, the others stay collapsed
    let clicked = c.follow_link_for_test(Tab::Text, "<www.example.com/…>");
    let t = c.tab_view_text(Tab::Text);
    check("textlinks: a click shows the whole address in place, with the sender's brackets", clicked && t.contains(&format!("<{long}>")) && t.contains("<short.example/…>") && t.contains("<⚠ evil.example/…>"), String::new());
    check("textlinks: only that link is open", c.open_links_for_test() == vec![true], format!("{:?}", c.open_links_for_test()));
    // another click on the open address hides it again
    let hidden = c.follow_link_for_test(Tab::Text, "https://www.example.com/long");
    let t = c.tab_view_text(Tab::Text);
    check("textlinks: a click on an open address hides it again", hidden && t.contains("<www.example.com/…>") && !t.contains("utm_source"), String::new());
    // the state belongs to the message: after another message everything is collapsed again
    c.follow_link_for_test(Tab::Text, "<short.example/…>");
    check("textlinks: a link can be opened on its own", c.tab_view_text(Tab::Text).contains("https://short.example/a?x=1"), String::new());
    select(c.list(), if row > 0 { row - 1 } else { row + 1 });
    select(c.list(), row);
    check("textlinks: the next message starts collapsed", c.open_links_for_test().iter().all(|o| !*o) && c.tab_view_text(Tab::Text).contains("<short.example/…>"), format!("{:?}", c.open_links_for_test()));
    // the real text is untouched: opening everything gives back the tidied text
    for i in 0..3 { c.toggle_text_link(i); }
    check("textlinks: with every link open the text is the sender's", { let t = c.tab_view_text(Tab::Text); t.contains(long) && t.contains("https://short.example/a?x=1") && t.contains("https://paypal.com@evil.example/login?x=1") }, String::new());
    select(c.list(), if row > 0 { row - 1 } else { row + 1 });
    select(c.list(), row);
}


/// Data tables: stacked records in Text and Rich, and the Copy table button.
pub fn table_checks(c: &Controller, check: &mut dyn FnMut(&str, bool, String)) {
    c.set_tab(Tab::Text);
    select(c.sidebar(), 0);
    c.query_now("");
    let find = |subject: &str| (0..12).find(|r| c.row_now(*r).map(|x| x.subject == subject).unwrap_or(false));
    let row = find("Table test").expect("table message");
    let general_before = NSPasteboard::generalPasteboard().changeCount();
    select(c.list(), row);

    let t = c.tab_view_text(Tab::Text);
    check("tables: a message with only an HTML table has no plain part, so Text says so and does not rebuild the table",
        t.contains("no plain-text part") && !t.contains("Customer: 20076"), t.lines().skip(6).take(2).collect::<Vec<_>>().join(" | "));
    check("tables: Text is still one plain style (the stacked block adds no formatting)", c.tab_is_single_style(Tab::Text), String::new());
    check("tables: Copy table is offered for this message", c.copy_button_visible() && c.copy_menu_titles() == ["Copy for spreadsheet", "Copy as Markdown"], format!("{:?}", c.copy_menu_titles()));

    c.set_tab(Tab::Rich);
    let (label, value) = (c.rich_font_at("Customer:"), c.rich_font_at("20076"));
    check("tables: Rich shows the labels in bold and the values plain", label.map(|f| f.0) == Some(true) && value.map(|f| f.0) == Some(false), format!("label {label:?} value {value:?}"));
    check("tables: Copy table is offered on Rich too", c.copy_button_visible(), String::new());
    c.set_tab(Tab::Text);

    // copy: exact TSV and Markdown, on the private pasteboard
    c.copy_table(0, false);
    let tsv = c.pasteboard().stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string()).unwrap_or_default();
    check("tables: Copy for spreadsheet gives tab-separated rows (header, then data, blank cell kept)",
        tsv == "Customer\tCode\tLimit\tBalance\tAvailable\n20076\tQ421\t70,000,000\t31,276,951\t38,723,049\n20077\tB07\t10,000\t\t5,000\n", format!("{tsv:?}"));
    c.copy_table(0, true);
    let md = c.pasteboard().stringForType(unsafe { NSPasteboardTypeString }).map(|s| s.to_string()).unwrap_or_default();
    check("tables: Copy as Markdown gives a GFM table",
        md == "| Customer | Code | Limit | Balance | Available |\n| --- | --- | --- | --- | --- |\n| 20076 | Q421 | 70,000,000 | 31,276,951 | 38,723,049 |\n| 20077 | B07 | 10,000 |  | 5,000 |\n", format!("{md:?}"));
    check("tables: the status line says what was copied", c.status_text().contains("Copied table (5 columns × 3 rows) as Markdown"), c.status_text());
    check("tables: the user's real clipboard was not touched by the tests", NSPasteboard::generalPasteboard().changeCount() == general_before, String::new());

    // a message without a table: no button
    select(c.list(), row + 4);
    check("tables: no Copy table button for a message without a data table", !c.copy_button_visible() && c.copy_menu_titles().is_empty(), String::new());
    select(c.list(), row);
    check("tables: and it returns when the table message is selected again", c.copy_button_visible(), String::new());
}
