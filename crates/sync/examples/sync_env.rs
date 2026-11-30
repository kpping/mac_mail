//! One-shot sync of the first account in the store (password from the Keychain).  sync_env STORE [idle]
use mail_sync::sync::*;
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let store = mail_core::Store::open(&a[1]).unwrap();
    let acct = Account::load_all(&store, &mail_sync::secrets::FileSecrets::standard()).unwrap().into_iter().next().expect("no accounts in the store");

    let t = Instant::now();
    let c = connect_checked(&store, &acct).await.unwrap();
    let (mut s, info) = (c.session, c.info);
    for w in &c.warnings { println!("WARNING: {w}"); }
    println!("TLS: {:?} {} {} -> {:?}, cert {:?}", info.backend, info.protocol, info.cipher, info.level, info.cert);
    let st = sync_account(&store, &mut s, &acct).await.unwrap();
    println!("sync: {st:?} in {:.1}s; store now has {} messages", t.elapsed().as_secs_f32(), store.count().unwrap());

    if a.get(2).map(String::as_str) == Some("idle") {
        println!("IDLE on INBOX for 15s (zero CPU while waiting)...");
        let (_tx, mut rx) = tokio::sync::watch::channel(false);
        let (s2, wake) = idle_inbox(s, std::time::Duration::from_secs(15), &mut rx, &Default::default()).await.unwrap();
        println!("woke: {wake:?}");
        s = s2;
    }
    s.logout().await.ok();
}
