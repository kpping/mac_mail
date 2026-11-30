//! Runs the sync engine on its own thread and tells the window when something changed.
//! The engine thread has its own database connection; SQLite's WAL mode lets the UI keep reading while it writes.
use crate::ui::Controller;
use dispatch2::DispatchQueue;
use mail_core::Store;
use mail_sync::{engine::*, outbox::run_outbox, secrets::{FileSecrets, SecretStore}, sync::Account};
use objc2::rc::Retained;
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{mpsc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::{watch, Notify};

thread_local! {
    /// Only ever touched on the main thread.
    static CONTROLLER: RefCell<Option<Retained<Controller>>> = const { RefCell::new(None) };
}
static STOP: Mutex<Option<watch::Sender<bool>>> = Mutex::new(None);
/// The store folder the engine was started with (for `reload`).
static DIR: Mutex<String> = Mutex::new(String::new());
static OUTBOX_WAKE: OnceLock<std::sync::Arc<Notify>> = OnceLock::new();

/// The UI queued a message: wake the sender loop. Safe from any thread.
pub fn notify_outbox() { if let Some(n) = OUTBOX_WAKE.get() { n.notify_one(); } }
/// One control per account, kept for the whole run of the app (a restart of the engine, e.g. after a password change, keeps "offline").
static CONTROLS: Mutex<Vec<(String, Control)>> = Mutex::new(Vec::new());
fn control_of(id: &str) -> Control {
    let mut all = CONTROLS.lock().unwrap();
    if let Some((_, c)) = all.iter().find(|(i, _)| i == id) { return c.clone(); }
    let c = Control::default();
    all.push((id.to_string(), c.clone()));
    c
}
/// Run a sync pass for this account now (wakes it from IDLE). Safe from any thread.
pub fn sync_now(id: &str) { control_of(id).sync_now(); }
/// Read one folder of an account now (its server name), nothing else. Safe from any thread.
pub fn sync_folder(id: &str, raw: &str) { control_of(id).sync_folder(raw); }
/// Switch an account offline or online. Offline: the connection is closed at the next idle moment and nothing connects until it is switched on.
pub fn set_offline(id: &str, off: bool) { control_of(id).set_offline(off); }
/// Write the user's choice down (a small write, on a thread of its own) so a restart keeps it. Nothing when no store is known.
pub fn remember_offline(id: &str, off: bool) {
    let dir = DIR.lock().unwrap().clone();
    if dir.is_empty() { return; }
    let id = id.to_string();
    std::thread::spawn(move || { if let Ok(st) = Store::open(&dir) { let _ = st.set_account_offline(&id, off); } });
}
pub fn is_offline(id: &str) -> bool { control_of(id).is_offline() }

/// True once the sync engine was started (a normal run). Nothing is sent to a server before that: self-tests and snapshots never connect.
static ENGINE_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Per account: a flush is running (false) or running with another one wanted right after it (true).
static FLUSHING: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());

/// The user marked these messages read (or unread): see `mark`.
pub fn mark_seen(dir: String, ids: Vec<i64>, seen: bool, then: impl FnOnce(&Controller, Result<(), String>) + Send + 'static) {
    mark(dir, ids, mail_core::Mark::Seen(seen), then)
}

/// The user changed a flag (read, star, junk, a tag) on these messages: write it to the store on a thread of its own, then tell the servers
/// (`flush_flags`). `then` runs on the window thread when the store has it (the sidebar counts follow).
pub fn mark(dir: String, ids: Vec<i64>, m: mail_core::Mark, then: impl FnOnce(&Controller, Result<(), String>) + Send + 'static) {
    MARKS_RUNNING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    mark_queue(Box::new(move || {
        let r: Result<Vec<String>, String> = (|| {
            let st = Store::open(&dir).map_err(|e| e.to_string())?;
            let mut accounts = Vec::new();
            for id in ids { st.apply_mark(id, &m).map_err(|e| e.to_string())?; }
            for a in st.accounts_with_pending_flags().map_err(|e| e.to_string())? { accounts.push(a); }
            Ok(accounts)
        })();
        let ok = r.as_ref().map(|_| ()).map_err(|e| e.clone());
        if let Err(e) = &ok { eprintln!("mark failed: {e}"); }
        MARKS_RUNNING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if let Ok(accounts) = r { for a in accounts { flush_flags(&a); } }
        on_main(move |c| then(c, ok));
    }));
}

/// Flag changes are written one after the other, in the order the user made them: two quick marks on one message (flag, unflag) must
/// not race on separate threads, or the one that finishes last wins whatever the order was.
fn mark_queue(job: Box<dyn FnOnce() + Send>) {
    static TX: std::sync::OnceLock<Mutex<mpsc::Sender<Box<dyn FnOnce() + Send>>>> = std::sync::OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::Builder::new().name("marks".into()).spawn(move || { while let Ok(j) = rx.recv() { j(); } }).expect("marks thread");
        Mutex::new(tx)
    });
    let _ = tx.lock().unwrap().send(job);
}

/// Flag changes whose store write has not finished yet (self-tests wait for 0 instead of sleeping).
pub static MARKS_RUNNING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The person answered a read-receipt request. `send`: build the receipt and queue it in the outbox (the sender loop sends it); either way the
/// message gets `$MDNSent` (here and, through the flag queue, on the server) so nobody is asked again. `then` runs on the window thread.
pub fn answer_receipt(dir: String, msg_id: i64, account: String, req: mail_core::mdn::Request, send: bool, then: impl FnOnce(&Controller, Result<(), String>) + Send + 'static) {
    std::thread::spawn(move || {
        let r: Result<(), String> = (|| {
            let st = Store::open(&dir).map_err(|e| e.to_string())?;
            if send {
                let row = st.accounts().map_err(|e| e.to_string())?.into_iter().find(|a| a.id == account).ok_or("the account is gone")?;
                let addr = if row.from_addr.is_empty() { row.username.clone() } else { row.from_addr.clone() };
                let me = mail_core::compose::Mailbox { name: (!row.from_name.is_empty()).then(|| row.from_name.clone()), addr };
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
                let built = mail_core::mdn::build(&req, &me, now).map_err(|e| e.to_string())?;
                st.enqueue(&built.raw, &account, &built.recipients, now)?;
            }
            st.set_flag_bit(msg_id, mail_core::MDNSENT, "$MDNSent", true).map_err(|e| e.to_string())?;
            Ok(())
        })();
        if r.is_ok() { if send { notify_outbox(); } flush_flags(&account); }
        on_main(move |c| then(c, r));
    });
}

/// "This server does not keep tags/junk": what the user sees when a server's PERMANENTFLAGS does not list a keyword they set.
pub fn not_kept_note(account: &str, flags: &[String]) -> Option<String> {
    let names: Vec<String> = flags.iter().filter(|f| !f.eq_ignore_ascii_case("$NotJunk")).map(|f| {
        if f.eq_ignore_ascii_case("$Junk") { "the junk mark".to_string() }
        else if let Some((_, name)) = crate::ui::TAGS.iter().find(|(k, _)| k.eq_ignore_ascii_case(f)) { format!("the tag “{name}”") }
        else { format!("the keyword {f}") }
    }).collect();
    (!names.is_empty()).then(|| format!("{}: the server does not keep {}; it may be gone at the next sync", account.rsplit('@').next().unwrap_or(account), names.join(", ")))
}

/// Tell the account's server about queued read/unread changes (does nothing when there are none, when the account is offline, or when
/// the engine is not running). One flush per account at a time; a request made during one runs again right after it.
pub fn flush_flags(id: &str) {
    if !ENGINE_ON.load(std::sync::atomic::Ordering::SeqCst) || is_offline(id) { return; }
    {
        let mut f = FLUSHING.lock().unwrap();
        if let Some(e) = f.iter_mut().find(|e| e.0 == id) { e.1 = true; return; }
        f.push((id.to_string(), false));
    }
    let (id, dir) = (id.to_string(), DIR.lock().unwrap().clone());
    std::thread::spawn(move || loop {
        let r: Result<mail_sync::actions::Flushed, String> = (|| {
            let store = Store::open(&dir).map_err(|e| e.to_string())?;
            if store.pending_flags(&id).map_err(|e| e.to_string())?.is_empty() { return Ok(Default::default()); }
            let acct = Account::load(&store, &FileSecrets::standard(), &id).map_err(|e| e.to_string())?;
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            rt.block_on(async {
                match tokio::time::timeout(Duration::from_secs(60), mail_sync::actions::flush_flags(&store, &acct)).await {
                    Err(_) => Err("no answer within 1 minute".to_string()),
                    Ok(r) => r.map_err(|e| e.to_string()),
                }
            })
        })();
        if let Err(e) = &r { eprintln!("sync: could not send read state for {id}: {e} (kept for the next try)"); }
        if let Ok(f) = &r { if let Some(note) = not_kept_note(&id, &f.not_kept) { on_main(move |c| c.set_status(&note)); } }
        let mut f = FLUSHING.lock().unwrap();
        let again = f.iter().find(|e| e.0 == id).map(|e| e.1).unwrap_or(false);
        if again && r.is_ok() { if let Some(e) = f.iter_mut().find(|e| e.0 == id) { e.1 = false; } continue; }
        f.retain(|e| e.0 != id);
        return;
    });
}

static DONE: Mutex<Option<mpsc::Receiver<()>>> = Mutex::new(None);

/// Run `f` with the controller right now (main thread only; the self-test uses it from helpers that have no controller at hand).
pub fn with_controller<R>(f: impl FnOnce(&Controller) -> R) -> Option<R> { CONTROLLER.with(|slot| slot.borrow().as_ref().map(|c| f(c))) }

pub fn set_controller(c: Retained<Controller>) { CONTROLLER.with(|slot| *slot.borrow_mut() = Some(c)); }

/// Run `f` on the main thread with the controller. Safe to call from any thread.
pub fn on_main(f: impl FnOnce(&Controller) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        CONTROLLER.with(|slot| if let Some(c) = slot.borrow().as_ref() { f(c) });
    });
}

pub fn start(dir: String) {
    ENGINE_ON.store(true, std::sync::atomic::Ordering::SeqCst);
    crate::power::follow(); // Low Power Mode makes the ingest pool use one worker
    let (stop_tx, stop_rx) = watch::channel(false);
    *STOP.lock().unwrap() = Some(stop_tx);
    *DIR.lock().unwrap() = dir.clone();
    let (done_tx, done_rx) = mpsc::channel();
    *DONE.lock().unwrap() = Some(done_rx);
    std::thread::Builder::new()
        .name("sync".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            let local = tokio::task::LocalSet::new();
            rt.block_on(local.run_until(engine(dir, stop_rx)));
            let _ = done_tx.send(());
        })
        .expect("spawn sync thread");
}

async fn engine(dir: String, stop: watch::Receiver<bool>) {
    let store = match Store::open(&dir) { Ok(s) => Rc::new(s), Err(e) => return eprintln!("sync: cannot open store: {e}") };
    // Reading the credential file is quick, but loading accounts still stays off the UI thread.
    // Each account separately: one that cannot load (no password, OAuth not set up) is reported and skipped, the rest still sync.
    let (accounts, skipped) = match Account::load_each(&store, &FileSecrets::standard()) {
        Ok(r) => r,
        Err(e) => { on_main(move |c| c.set_status(&format!("Sync off: {e}"))); return; }
    };
    for (id, why) in &skipped { eprintln!("sync: account not loaded: {why} [{id}]"); }
    { let skipped = skipped.clone(); on_main(move |c| c.sync_not_loaded(&skipped)); }
    if accounts.is_empty() {
        let msg = match skipped.first() { Some((_, why)) => format!("Sync off: {why}"), None => "No accounts configured".to_string() };
        on_main(move |c| c.set_status(&msg));
        return;
    }
    if !skipped.is_empty() {
        let msg = format!("⚠︎ {} account(s) not syncing: {}", skipped.len(), skipped[0].1);
        on_main(move |c| c.set_status(&msg));
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    // Accounts the user switched offline in an earlier run stay offline (nothing connects until "Go Online").
    for id in store.offline_accounts().unwrap_or_default() { control_of(&id).set_offline(true); }
    for a in accounts.iter().cloned() {
        let (store, stop, tx) = (store.clone(), stop.clone(), tx.clone());
        tokio::task::spawn_local(async move { run_account(&store, &a, Settings { control: control_of(&a.id), ..Settings::default() }, stop, tx).await });
    }
    let wake = OUTBOX_WAKE.get_or_init(|| std::sync::Arc::new(Notify::new())).clone();
    {
        let (store, stop, tx, accounts) = (store.clone(), stop.clone(), tx.clone(), accounts.clone());
        tokio::task::spawn_local(async move { run_outbox(&store, accounts, wake, stop, tx).await });
    }
    drop(tx);
    while let Some(ev) = rx.recv().await { handle(ev); }
}

/// At most one window refresh waiting at a time. A refresh re-reads the sidebar and the list on the window thread (~45 ms on a big
/// store), and 17 accounts finishing their first sync within seconds used to queue 17 of them back to back.
static REFRESH_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const REFRESH_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

/// Ask for a window refresh soon. Calls that arrive while one is already waiting are folded into it.
pub fn refresh_soon() {
    if !claim_refresh(&REFRESH_PENDING) { return; }
    std::thread::spawn(|| {
        std::thread::sleep(REFRESH_DELAY);
        on_main(|c| { REFRESH_PENDING.store(false, std::sync::atomic::Ordering::SeqCst); c.refresh_all(); });
    });
}

/// True for the caller that must schedule the refresh; false when one is already scheduled.
fn claim_refresh(flag: &std::sync::atomic::AtomicBool) -> bool { !flag.swap(true, std::sync::atomic::Ordering::SeqCst) }

fn handle(ev: Event) {
    if std::env::var_os("MAIL_DEBUG").is_some() {
        eprintln!("[sync event] {}", format!("{ev:?}").chars().take(160).collect::<String>());
    }
    // The per-account state board (sidebar marks, window subtitle, menu) follows every sync event.
    { let e = ev.clone(); on_main(move |c| c.sync_event(&e)); }
    match ev {
        Event::Connected { account, warnings, .. } => { for w in &warnings { eprintln!("sync warning: {w}"); } flush_flags(&account); }
        Event::Syncing { .. } | Event::Paused { .. } | Event::Quota { .. } | Event::Refused { .. } => {}
        Event::Synced { account, stats } => {
            if stats.folders > 0 { flush_flags(&account); } // a full pass: a good moment to retry what could not be sent
            let changed = stats.added > 0 || stats.flag_updates > 0 || stats.expunged > 0;
            if changed { refresh_soon(); }
        }
        Event::NewMail { count, .. } => eprintln!("sync: {count} new message(s)"),
        Event::Sent { level, account, .. } => {
            flush_flags(&account); // the message it answered is now \Answered here: tell the server
            let note = if level == mail_sync::tls::Security::Secure { String::new() } else { format!(" (connection security: {level:?})") };
            on_main(move |c| { c.set_status(&format!("Message sent{note}")); c.refresh_all(); });
        }
        Event::SendFailed { error, permanent, retry_at, .. } => {
            eprintln!("send failed: {error}");
            let msg = if permanent { format!("⚠︎ Could not send: {error}") } else { format!("Send failed, will retry ({error})") };
            let _ = retry_at;
            on_main(move |c| { c.set_status(&msg); c.refresh_all(); });
        }
        Event::Disconnected { error, retry_in, .. } => eprintln!("sync: disconnected: {error} (retry in {}s)", retry_in.as_secs().max(1)),
    }
}

/// Restart the sync engine so it picks up edited connection settings and credentials. Takes a moment (clean logout), so it runs off the UI thread.
pub fn reload() {
    on_main(|c| c.sync_reset());
    std::thread::spawn(|| {
        shutdown();
        let dir = DIR.lock().unwrap().clone();
        if !dir.is_empty() { start(dir); }
    });
}

/// Save the role the user gave a folder (a small local write) on a thread of its own, then refresh the window.
pub fn save_role(dir: String, account: String, name: String, role: Option<mail_core::sidebar::Role>) {
    std::thread::spawn(move || {
        let r = Store::open(&dir).map_err(|e| e.to_string()).and_then(|st| st.set_folder_role(&account, &name, role));
        on_main(move |c| {
            match r { Ok(()) => c.set_status("Folder kind saved"), Err(e) => c.set_status(&format!("⚠︎ {e}")) }
            c.refresh_all();
        });
    });
}

/// What the user chose when an account has no Junk or Archive folder. Local writes on a thread of their own; `then` runs on the window
/// thread with the outcome (the move is planned again after it).
pub fn use_folder_as_role(dir: String, account: String, folder: String, role: mail_core::sidebar::Role, then: impl FnOnce(&Controller, Result<(), String>) + Send + 'static) {
    std::thread::spawn(move || {
        let r = Store::open(&dir).map_err(|e| e.to_string()).and_then(|st| st.set_folder_role(&account, &folder, Some(role)));
        on_main(move |c| { c.refresh_all(); then(c, r) });
    });
}

/// "Just flag it" and do not ask again for this account.
pub fn skip_role(dir: String, account: String, role: mail_core::sidebar::Role, then: impl FnOnce(&Controller, Result<(), String>) + Send + 'static) {
    std::thread::spawn(move || {
        let r = Store::open(&dir).map_err(|e| e.to_string()).and_then(|st| st.skip_role(&account, role).map_err(|e| e.to_string()));
        on_main(move |c| then(c, r));
    });
}

/// Create the account's Junk or Archive folder on the server (the user said yes in the window): at the top level beside INBOX, or inside
/// INBOX on a server that keeps every folder there. Nothing happens unless the sync engine runs (tests never connect).
pub fn create_role_folder(dir: String, account: String, role: mail_core::sidebar::Role, then: impl FnOnce(&Controller, Result<String, String>) + Send + 'static) {
    std::thread::spawn(move || {
        let result: Result<String, String> = (|| {
            if !ENGINE_ON.load(std::sync::atomic::Ordering::SeqCst) { return Err("mail is not connected in this run".to_string()); }
            let (leaf, key) = match role { mail_core::sidebar::Role::Junk => ("Junk", "junk"), mail_core::sidebar::Role::Archive => ("Archive", "archive"), _ => return Err("only Junk and Archive".into()) };
            let store = Store::open(&dir).map_err(|e| e.to_string())?;
            if is_offline(&account) { return Err("The account is offline. Switch it on first.".into()); }
            let acct = Account::load(&store, &FileSecrets::standard(), &account).map_err(|e| e.to_string())?;
            let delim = store.account_delimiter(&account).map_err(|e| e.to_string())?;
            let top = store.account_top_parent(&account).map_err(|e| e.to_string())?;
            let name = mail_sync::actions::child_name(top.as_deref(), &delim, leaf)?;
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            let action = mail_sync::actions::Action::CreateRole { name, role: key.into() };
            rt.block_on(async {
                match tokio::time::timeout(Duration::from_secs(60), mail_sync::actions::run_action(&store, &acct, &action)).await {
                    Err(_) => Err("no answer within 1 minute".to_string()),
                    Ok(r) => r.map_err(|e| e.to_string()),
                }
            })
        })();
        on_main(move |c| { c.refresh_all(); then(c, result) });
    });
}

/// Move an account up or down in the sidebar (a small local write), then refresh the window.
pub fn move_account(dir: String, id: String, up: bool) {
    std::thread::spawn(move || {
        let r = Store::open(&dir).map_err(|e| e.to_string()).and_then(|st| st.move_account(&id, up).map_err(|e| e.to_string()));
        on_main(move |c| { if let Err(e) = r { c.set_status(&format!("⚠︎ {e}")); } c.refresh_all(); });
    });
}

/// Run one folder action on the server (the user asked for it in the window), on a thread of its own, then say how it went and refresh.
pub fn folder_action(dir: String, id: String, action: mail_sync::actions::Action) {
    std::thread::spawn(move || {
        let result: Result<String, String> = (|| {
            let store = Store::open(&dir).map_err(|e| e.to_string())?;
            let acct = Account::load(&store, &FileSecrets::standard(), &id).map_err(|e| e.to_string())?;
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            rt.block_on(async {
                match tokio::time::timeout(Duration::from_secs(120), mail_sync::actions::run_action(&store, &acct, &action)).await {
                    Err(_) => Err("no answer within 2 minutes".to_string()),
                    Ok(r) => r.map_err(|e| e.to_string()),
                }
            })
        })();
        on_main(move |c| c.folder_action_done(&action, result));
    });
}

/// What to do to messages to move or delete them: ask the store (on a thread of its own), nothing is sent. `then` gets the plan.
pub fn plan_messages(dir: String, ids: Vec<i64>, prefer: Option<(String, String)>, op: mail_core::msgmove::Op,
                     then: impl FnOnce(&Controller, Result<mail_core::msgmove::Plan, String>) + Send + 'static) {
    std::thread::spawn(move || {
        let r = Store::open(&dir).map_err(|e| e.to_string()).and_then(|st| {
            st.plan(&ids, prefer.as_ref().map(|(a, f)| (a.as_str(), f.as_str())), &op).map_err(|e| e.to_string())
        });
        on_main(move |c| then(c, r));
    });
}

/// Carry out a plan on the servers: one connection per account, its moves and deletions in order. The user asked for it in the window
/// (and for the permanent part, confirmed the count). Nothing happens unless the sync engine runs (tests never connect).
pub fn run_plan(dir: String, plan: mail_core::msgmove::Plan, then: impl FnOnce(&Controller, Result<String, String>) + Send + 'static) {
    use mail_sync::actions::Action;
    std::thread::spawn(move || {
        let result: Result<String, String> = (|| {
            if !ENGINE_ON.load(std::sync::atomic::Ordering::SeqCst) { return Err("mail is not connected in this run".to_string()); }
            let store = Store::open(&dir).map_err(|e| e.to_string())?;
            let mut accounts: Vec<String> = plan.moves.iter().map(|m| m.account.clone()).chain(plan.purges.iter().map(|m| m.account.clone())).collect();
            accounts.sort(); accounts.dedup();
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            let mut said = Vec::new();
            for id in accounts {
                if is_offline(&id) { return Err(format!("The account {id} is offline. Switch it on first.")); }
                let acct = Account::load(&store, &FileSecrets::standard(), &id).map_err(|e| e.to_string())?;
                let mut list: Vec<Action> = plan.moves.iter().filter(|m| m.account == id)
                    .map(|m| Action::MoveMessages { from: m.from.clone(), to: m.to.clone(), uids: m.uids.clone() }).collect();
                list.extend(plan.purges.iter().filter(|m| m.account == id).map(|m| Action::PurgeMessages { folder: m.folder.clone(), uids: m.uids.clone() }));
                let r = rt.block_on(async {
                    match tokio::time::timeout(Duration::from_secs(300), mail_sync::actions::run_actions(&store, &acct, &list)).await {
                        Err(_) => Err("no answer within 5 minutes".to_string()),
                        Ok(r) => r.map_err(|e| e.to_string()),
                    }
                })?;
                said.push(r);
            }
            // the moved messages show up in their new folders at the next read of those folders: ask for it now
            for m in &plan.moves { sync_folder(&m.account, &m.to); }
            Ok(said.join("; "))
        })();
        on_main(move |c| then(c, result));
    });
}

/// How many messages the server holds in a folder (read-only; `tree`: and in the folders inside it). `then` runs on the window thread.
pub fn count_on_server(dir: String, id: String, folder: String, tree: bool, then: impl FnOnce(&Controller, Result<u32, String>) + Send + 'static) {
    std::thread::spawn(move || {
        let result: Result<u32, String> = (|| {
            let store = Store::open(&dir).map_err(|e| e.to_string())?;
            let acct = Account::load(&store, &FileSecrets::standard(), &id).map_err(|e| e.to_string())?;
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            rt.block_on(async {
                match tokio::time::timeout(Duration::from_secs(60), mail_sync::actions::count_on_server(&store, &acct, &folder, tree)).await {
                    Err(_) => Err("no answer within 1 minute".to_string()),
                    Ok(r) => r.map_err(|e| e.to_string()),
                }
            })
        })();
        on_main(move |c| then(c, result));
    });
}

/// One login with the account's CURRENT settings and credentials, then logout: nothing synced, nothing sent. Reports in a dialog.
pub fn test_connection(dir: String, id: String) {
    std::thread::spawn(move || {
        let result: Result<String, String> = (|| {
            let store = Store::open(&dir).map_err(|e| e.to_string())?;
            let acct = Account::load(&store, &FileSecrets::standard(), &id).map_err(|e| e.to_string())?;
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            rt.block_on(async {
                match tokio::time::timeout(Duration::from_secs(30), mail_sync::sync::connect_checked(&store, &acct)).await {
                    Err(_) => Err("no answer within 30 seconds".to_string()),
                    Ok(Err(e)) => Err(e.to_string()),
                    Ok(Ok(mut c)) => {
                        let _ = c.session.logout().await;
                        let mut s = format!("Signed in over {} ({}).", c.info.protocol, c.info.cipher);
                        for w in &c.warnings { s.push_str(&format!("\n\n⚠︎ {w}")); }
                        Ok(s)
                    }
                }
            })
        })();
        on_main(move |c| c.show_result("Test connection", result));
    });
}

/// First half of an OAuth sign-in: build the address, open the browser, then wait for it (loopback) or ask for the pasted address.
pub fn begin_sign_in(id: String, p: mail_sync::oauth::Provider, client_id: String, secret: Option<mail_sync::secrets::Secret>, hint: String) {
    std::thread::spawn(move || {
        let begun = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())
            .and_then(|rt| rt.block_on(mail_sync::oauth::SignIn::begin(&p, &client_id, secret, &hint)).map_err(|e| e.to_string()));
        match begun {
            Err(e) => on_main(move |c| c.show_result("Sign in", Err(e))),
            Ok(si) => {
                let _ = std::process::Command::new("open").arg(&si.url).status();
                if si.needs_paste() { on_main(move |c| c.ask_pasted_address(id, si)); }
                else {
                    on_main(|c| c.set_status("Waiting for the sign-in in your browser (3 minutes)…"));
                    finish_sign_in(id, si, None);
                }
            }
        }
    });
}

/// Second half of an OAuth sign-in: wait for the browser (or use the pasted address), store the refresh token, restart sync.
pub fn finish_sign_in(id: String, si: mail_sync::oauth::SignIn, pasted: Option<String>) {
    std::thread::spawn(move || {
        let result: Result<(), String> = (|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            let token = rt.block_on(si.finish(pasted.as_deref(), Duration::from_secs(180))).map_err(|e| e.to_string())?;
            let secrets = FileSecrets::standard();
            let key = mail_sync::secrets::oauth_key(&id);
            secrets.set(&key, &token).map_err(|e| e.to_string())?;
            match secrets.get(&key) { Ok(Some(b)) if b.expose() == token.expose() => Ok(()), _ => Err("the token could not be read back after saving".into()) }
        })();
        let ok = result.is_ok();
        on_main(move |c| c.show_result("Sign in", result.map(|_| "Signed in. Syncing restarts now.".to_string())));
        if ok { reload(); }
    });
}

/// Ask the engine to log out cleanly and wait briefly for it.
pub fn shutdown() {
    if let Some(s) = STOP.lock().unwrap().take() { let _ = s.send(true); }
    if let Some(rx) = DONE.lock().unwrap().take() { let _ = rx.recv_timeout(Duration::from_secs(3)); }
}

#[cfg(test)]
mod tests {
    use super::claim_refresh;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn only_the_first_of_a_burst_schedules_a_refresh() {
        let flag = AtomicBool::new(false);
        let claims: Vec<bool> = (0..17).map(|_| claim_refresh(&flag)).collect();
        assert_eq!(claims.iter().filter(|c| **c).count(), 1, "17 accounts finishing together: one refresh");
        assert!(claims[0]);
        flag.store(false, Ordering::SeqCst); // the refresh ran
        assert!(claim_refresh(&flag), "the next burst schedules again");
    }
}
