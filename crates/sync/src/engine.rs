//! The long-running part: per-account loop that syncs, parks on IDLE, resyncs on a timer, and reconnects with backoff.
//! Designed for one single-threaded runtime shared by all accounts: while waiting, nothing runs.
use crate::sync::{self, idle_inbox, sync_account_opts, sync_folder, Account, Link, Res, SyncStats, Wake};
use crate::tls::TlsInfo;
use async_imap::Session;
use mail_core::Store;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc::UnboundedSender, watch};

#[derive(Debug, Clone)]
pub enum Event {
    Connected { account: String, info: TlsInfo, warnings: Vec<String> },
    Synced { account: String, stats: SyncStats },
    /// A sync pass is running. `stats` are the counters so far (`folders` of `folders_total` done), `folder` the one being read,
    /// `pending` the messages of it still to fetch. Sent when a pass starts, before each folder and after each fetched batch.
    Syncing { account: String, folder: String, pending: usize, stats: SyncStats },
    NewMail { account: String, count: u32 },
    Disconnected { account: String, error: String, retry_in: Duration },
    /// The server accepted an outgoing message.
    Sent { account: String, msg_id: i64, level: crate::tls::Security },
    /// Sending failed. `permanent` = it will not be retried until the user asks.
    SendFailed { account: String, msg_id: i64, error: String, permanent: bool, retry_at: Option<i64> },
    /// The server refused the credentials. The account is not tried again until the user asks (Sync Now, offline then online, or a changed password).
    Refused { account: String, error: String },
    /// The user switched this account offline: the connection is closed and nothing runs until it is switched back on.
    Paused { account: String },
    /// How full the account's mailbox is on the server (KiB), after a pass.
    Quota { account: String, used_kb: u64, limit_kb: u64 },
}

/// What a "Sync Now" asked for: the whole account, or only these folders (server names).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Wanted { pub all: bool, pub folders: Vec<String> }

/// What the user can tell one account's sync loop to do. Cheap to clone; all clones act on the same account.
#[derive(Clone, Debug)]
pub struct Control {
    /// "Sync now": wake the loop (a nudge sent while a pass runs makes the next one start right after). What it asked for is in `wanted`.
    pub nudge: std::sync::Arc<tokio::sync::Notify>,
    wanted: std::sync::Arc<std::sync::Mutex<Wanted>>,
    /// true = offline. The change is noticed while idle or between retries; a pass in progress finishes first.
    pub offline: std::sync::Arc<watch::Sender<bool>>,
}
impl Control {
    /// Run a full pass of the account at once.
    pub fn sync_now(&self) { self.wanted.lock().unwrap().all = true; self.nudge.notify_one(); }
    /// Read only this folder (its server name) at once; the rest of the account waits for its own turn.
    pub fn sync_folder(&self, raw: &str) {
        { let mut w = self.wanted.lock().unwrap(); if !w.folders.iter().any(|f| f == raw) { w.folders.push(raw.to_string()); } }
        self.nudge.notify_one();
    }
    /// What has been asked for since the last call (and forget it).
    pub fn take_wanted(&self) -> Wanted { std::mem::take(&mut *self.wanted.lock().unwrap()) }
    /// (`send_replace`: a plain `send` fails while nobody is subscribed, which is the case before the first connection.)
    pub fn set_offline(&self, off: bool) { self.offline.send_replace(off); }
    pub fn is_offline(&self) -> bool { *self.offline.borrow() }
}
impl Default for Control {
    fn default() -> Self { Control { nudge: Default::default(), wanted: Default::default(), offline: std::sync::Arc::new(watch::channel(false).0) } }
}

/// How a session ended without an error.
#[derive(Debug, PartialEq, Eq)]
pub enum Ending { Shutdown, Offline }

#[derive(Debug, Clone)]
pub struct Settings {
    /// Re-check every folder (flags, deletions, mail in non-INBOX folders) at least this often.
    pub full_sync_every: Duration,
    /// On a server without CONDSTORE, a folder whose EXISTS and UIDNEXT are unchanged is left alone by a quiet pass (start, timer) for this
    /// long after its last complete check; flag changes made elsewhere can show up that much later. "Sync Now" and the Inbox's IDLE never wait.
    pub flag_recheck: Duration,
    /// Longest single IDLE. Servers drop idle sessions after ~30 min, so stay under that.
    pub idle_max: Duration,
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// The user's commands for this account (sync now, go offline).
    pub control: Control,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            full_sync_every: Duration::from_secs(15 * 60),
            flag_recheck: crate::sync::FLAG_RECHECK,
            idle_max: Duration::from_secs(25 * 60),
            backoff_min: Duration::from_secs(5),
            backoff_max: Duration::from_secs(5 * 60),
            control: Control::default(),
        }
    }
}

pub fn next_backoff(cur: Duration, min: Duration, max: Duration) -> Duration {
    cur.saturating_mul(2).clamp(min, max)
}

/// +/-20% so many accounts (or many clients) don't all retry at the same instant.
fn jitter(d: Duration) -> Duration {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|t| t.subsec_nanos()).unwrap_or(0);
    let f = 0.8 + (n % 400) as f64 / 1000.0;
    d.mul_f64(f)
}

/// One full pass over the account, telling the UI how far it is.
async fn pass<S: Link>(store: &Store, s: &mut Session<S>, a: &Account, ev: &UnboundedSender<Event>, quiet_for: Option<Duration>) -> Res<SyncStats> {
    let _ = ev.send(Event::Syncing { account: a.id.clone(), folder: String::new(), pending: 0, stats: SyncStats::default() });
    let st = sync_account_opts(store, s, a, &mut |st, folder, pending| {
        let _ = ev.send(Event::Syncing { account: a.id.clone(), folder: folder.to_string(), pending, stats: st.clone() });
    }, quiet_for).await?;
    if let Ok(Some((used_kb, limit_kb))) = store.quota(&a.id) { let _ = ev.send(Event::Quota { account: a.id.clone(), used_kb, limit_kb }); }
    Ok(st)
}

/// Work on an established session until shutdown (Ok) or the connection fails (Err).
/// `synced_once` is set after the first complete sync, so the caller can reset its backoff.
pub async fn run_session<S: Link>(
    store: &Store, a: &Account, mut s: Session<S>, cfg: &Settings,
    shutdown: &mut watch::Receiver<bool>, ev: &UnboundedSender<Event>, synced_once: &mut bool,
) -> Res<Ending> {
    let emit = |e: Event| { let _ = ev.send(e); };
    let mut first = true;
    let mut last_full = Instant::now();

    let full = |stats: SyncStats, first: &mut bool| {
        if !*first && stats.added > 0 { emit(Event::NewMail { account: a.id.clone(), count: stats.added }); }
        emit(Event::Synced { account: a.id.clone(), stats });
        *first = false;
    };
    cfg.control.take_wanted(); // the pass that starts now answers anything asked before it
    let st = pass(store, &mut s, a, ev, Some(cfg.flag_recheck)).await?;
    *synced_once = true;
    full(st, &mut first);

    loop {
        if *shutdown.borrow() { s.logout().await.ok(); return Ok(Ending::Shutdown); }
        let until_full = cfg.full_sync_every.saturating_sub(last_full.elapsed());
        let wait = cfg.idle_max.min(until_full).max(Duration::from_secs(1));
        let (s2, wake) = idle_inbox(s, wait, shutdown, &cfg.control).await?;
        s = s2;
        if wake == Wake::Shutdown { s.logout().await.ok(); return Ok(Ending::Shutdown); }
        if wake == Wake::Offline { s.logout().await.ok(); return Ok(Ending::Offline); }

        let want = if wake == Wake::Nudge { cfg.control.take_wanted() } else { Wanted::default() };
        let due = last_full.elapsed() >= cfg.full_sync_every;
        if wake == Wake::Nudge && !want.all && !due && !want.folders.is_empty() {
            // "Sync Now" on one folder: read just that folder
            let mut st = SyncStats::default();
            for name in &want.folders {
                emit(Event::Syncing { account: a.id.clone(), folder: name.clone(), pending: 0, stats: st.clone() });
                sync_folder(store, &mut s, a, name, &mut st, &mut |st, folder, pending| {
                    emit(Event::Syncing { account: a.id.clone(), folder: folder.to_string(), pending, stats: st.clone() });
                }).await?;
            }
            full(st, &mut first);
        } else if wake == Wake::Nudge || due {
            // a person asking (Sync Now) gets everything checked; the timer may trust a quiet folder
            let st = pass(store, &mut s, a, ev, if wake == Wake::Nudge { None } else { Some(cfg.flag_recheck) }).await?;
            last_full = Instant::now();
            full(st, &mut first);
        } else if wake == Wake::NewData {
            let mut st = SyncStats::default();
            sync_folder(store, &mut s, a, "INBOX", &mut st, &mut |_, _, _| {}).await?;
            if st.added > 0 { emit(Event::NewMail { account: a.id.clone(), count: st.added }); }
            emit(Event::Synced { account: a.id.clone(), stats: st });
        }
    }
}

/// True when the server (or the token endpoint) said the credentials are wrong. Retrying cannot fix that, and some hosts lock an
/// account after a few wrong attempts, so the loop stops until the user changes the credential or asks to sync. Case does not matter.
/// (Not "expired": an expired certificate or session is a different problem and a retry may help.)
pub fn is_refusal(error: &str) -> bool {
    const SIGNS: [&str; 9] = ["authenticationfailed", "authentication failed", "auth failed", "invalid credentials", "login failed", "invalid login",
        "invalid_grant", "unauthorized", "bad credentials"];
    let e = error.to_lowercase();
    SIGNS.iter().any(|s| e.contains(s))
}

/// A connection made for `run_account_with`: the session, and what the real connection learned (the mock has none).
pub type Made<S> = (Session<S>, Option<(TlsInfo, Vec<String>)>);

/// Keep one account in sync forever: connect, run, and on any failure wait (exponential backoff) and retry.
/// A refused password is the exception: it is reported once (`Event::Refused`) and not tried again until the user nudges the account
/// ("Sync Now"), switches it offline and on, or changes the credential (which restarts the engine).
/// Returns only when `shutdown` is signalled.
pub async fn run_account(store: &Store, a: &Account, cfg: Settings, shutdown: watch::Receiver<bool>, ev: UnboundedSender<Event>) {
    run_account_with(a, cfg, shutdown, ev, || async move {
        sync::connect_checked(store, a).await.map(|c| (c.session, Some((c.info, c.warnings))))
    }, store).await
}

/// `run_account` with the way of connecting given (so a test can use a mock server without TLS).
pub async fn run_account_with<S, F, Fut>(a: &Account, cfg: Settings, mut shutdown: watch::Receiver<bool>, ev: UnboundedSender<Event>, connect: F, store: &Store)
where S: Link, F: Fn() -> Fut, Fut: std::future::Future<Output = Res<Made<S>>> {
    let mut backoff = cfg.backoff_min;
    loop {
        if *shutdown.borrow() { return; }
        if *cfg.control.offline.borrow() {
            let _ = ev.send(Event::Paused { account: a.id.clone() });
            let mut off = cfg.control.offline.subscribe();
            loop {
                if !*off.borrow_and_update() { break; }
                tokio::select! { _ = off.changed() => {} _ = shutdown.changed() => { return; } }
            }
            backoff = cfg.backoff_min;
            continue;
        }
        let mut synced = false;
        let err = match connect().await {
            Ok((session, info)) => {
                if let Some((info, warnings)) = info { let _ = ev.send(Event::Connected { account: a.id.clone(), info, warnings }); }
                match run_session(store, a, session, &cfg, &mut shutdown, &ev, &mut synced).await {
                    Ok(Ending::Shutdown) => return,
                    Ok(Ending::Offline) => continue,
                    Err(e) => e.to_string(),
                }
            }
            Err(e) => e.to_string(),
        };
        if is_refusal(&err) {
            // Wait for the user: a nudge, offline/online, or the end of the run. Nothing is sent to the server meanwhile.
            let _ = ev.send(Event::Refused { account: a.id.clone(), error: err });
            let mut off = cfg.control.offline.subscribe();
            tokio::select! {
                _ = cfg.control.nudge.notified() => {}
                _ = shutdown.changed() => { return; }
                _ = off.changed() => {}
            }
            backoff = cfg.backoff_min;
            continue;
        }
        if synced { backoff = cfg.backoff_min; } // it worked for a while: start the retry ladder from the bottom
        let wait = jitter(backoff);
        let _ = ev.send(Event::Disconnected { account: a.id.clone(), error: err, retry_in: wait });
        let mut off = cfg.control.offline.subscribe();
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => { return; }
            _ = off.changed() => {}
        }
        backoff = next_backoff(backoff, cfg.backoff_min, cfg.backoff_max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backoff_doubles_and_caps() {
        let (min, max) = (Duration::from_secs(5), Duration::from_secs(60));
        let mut d = min;
        let mut seen = vec![];
        for _ in 0..6 { d = next_backoff(d, min, max); seen.push(d.as_secs()); }
        assert_eq!(seen, [10, 20, 40, 60, 60, 60]);
    }
    #[test]
    fn jitter_stays_within_20_percent() {
        for _ in 0..200 {
            let j = jitter(Duration::from_secs(100)).as_secs_f64();
            assert!((80.0..=120.0).contains(&j), "{j}");
        }
    }

    #[tokio::test]
    async fn unreachable_server_retries_with_growing_waits_and_stops_on_shutdown() {
        let dir = std::env::temp_dir().join(format!("mailsync-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(dir.to_str().unwrap()).unwrap();
        let a = Account { id: "x".into(), host: "127.0.0.1".into(), port: 1, username: "u".into(), password: crate::secrets::Secret::new("p"), oauth: None, tls: Default::default(), smtp_pinned: None, smtp: None, from_addr: String::new(), from_name: String::new() };
        let cfg = Settings { backoff_min: Duration::from_millis(100), backoff_max: Duration::from_millis(800), ..Default::default() };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);

        let run = run_account(&store, &a, cfg, stop_rx, tx);
        let watcher = async {
            let mut waits = vec![];
            while waits.len() < 4 {
                if let Some(Event::Disconnected { retry_in, .. }) = rx.recv().await { waits.push(retry_in); }
            }
            stop.send(true).unwrap();
            waits
        };
        let (waits, ()) = tokio::time::timeout(Duration::from_secs(10), async { let (w, r) = tokio::join!(watcher, run); (w, r) })
            .await.expect("must stop promptly on shutdown, not sleep out the backoff");
        assert!(waits[3] > waits[0] * 3 / 2, "waits should grow: {waits:?}");
        assert!(waits.iter().all(|w| *w <= Duration::from_millis(960)), "capped (800ms +20% jitter): {waits:?}");
    }
}
