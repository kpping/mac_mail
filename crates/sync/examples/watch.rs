//! Run the real engine on every account in the store (passwords from the Keychain) for N seconds, printing events. Read-only on the server.
use mail_sync::{engine::*, sync::Account};
use std::{rc::Rc, time::Duration};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let secs: u64 = a[2].parse().unwrap();
    let store = Rc::new(mail_core::Store::open(&a[1]).unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let cfg = Settings { full_sync_every: Duration::from_secs(secs / 2 + 1), ..Default::default() };

    let t0 = std::time::Instant::now();
    let local = tokio::task::LocalSet::new();
    let (accounts, skipped) = Account::load_each(&store, &mail_sync::secrets::FileSecrets::standard()).expect("loading accounts");
    println!("{} account(s) loaded from the store + Keychain", accounts.len());
    for (id, why) in &skipped { println!("NOT LOADED {id}: {why}"); }
    for acct in accounts {
        let (store, rx, tx, cfg) = (store.clone(), stop_rx.clone(), tx.clone(), cfg.clone());
        local.spawn_local(async move { run_account(&store, &acct, cfg, rx, tx).await });
    }
    local.spawn_local(async move {
        while let Some(e) = rx.recv().await {
            let t = t0.elapsed().as_secs_f32();
            match e {
                Event::Connected { info, warnings, .. } => println!("[{t:5.1}s] connected {:?} {} {:?} warnings={warnings:?}", info.backend, info.protocol, info.level),
                Event::Synced { stats, .. } => println!("[{t:5.1}s] synced folders={} fetched={} flags={} expunged={} failed={:?}", stats.folders, stats.fetched, stats.flag_updates, stats.expunged, stats.failed_folders),
                Event::Syncing { folder, pending, stats, .. } => println!("[{t:5.1}s] syncing {}/{} folders, {} fetched, {folder:?} pending={pending}", stats.folders, stats.folders_total, stats.fetched),
                Event::NewMail { count, .. } => println!("[{t:5.1}s] NEW MAIL x{count}"),
                Event::Disconnected { error, retry_in, .. } => println!("[{t:5.1}s] disconnected: {error} (retry in {:.0}s)", retry_in.as_secs_f32()),
                Event::Sent { msg_id, level, .. } => println!("[{t:5.1}s] SENT message {msg_id} ({level:?})"),
                Event::Paused { .. } => println!("[{t:5.1}s] paused"),
                Event::Refused { error, .. } => println!("[{t:5.1}s] sign-in refused, not retrying: {error}"),
                Event::Quota { used_kb, limit_kb, .. } => println!("[{t:5.1}s] quota {used_kb}/{limit_kb} KiB"),
                Event::SendFailed { msg_id, error, permanent, .. } => println!("[{t:5.1}s] SEND FAILED message {msg_id} permanent={permanent}: {error}"),
            }
        }
    });
    local.run_until(async { tokio::time::sleep(Duration::from_secs(secs)).await; let _ = stop.send(true); tokio::time::sleep(Duration::from_secs(3)).await; }).await;
    println!("[{:5.1}s] stopped cleanly; store has {} messages", t0.elapsed().as_secs_f32(), store.count().unwrap());
}
