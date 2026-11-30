//! One IMAP login per account over its pinned connection, then LOGOUT. No sync, no mail read, nothing sent.
//!   login_check STORE [ID...]     (default: every account that has a certificate pin)
//! Records the observed TLS level in the store (the same baseline the app keeps). Never prints a password.
use mail_sync::sync::*;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let store = mail_core::Store::open(&a[1]).unwrap();
    let ids = &a[2..];
    let kc = mail_sync::secrets::FileSecrets::standard();
    for row in store.accounts().unwrap() {
        // One account at a time: an account that cannot load (e.g. OAuth without a client id yet) must not stop the others.
        let acct = match Account::load(&store, &kc, &row.id) { Ok(a) => a, Err(e) => { if !ids.is_empty() { println!("CANNOT LOAD {}: {e}", row.id); } continue } };
        let pinned = store.trust(&acct.id).unwrap().map(|t| t.pin_sha256.is_some()).unwrap_or(false);
        if if ids.is_empty() { !pinned } else { !ids.contains(&acct.id) } { continue; }
        match tokio::time::timeout(std::time::Duration::from_secs(30), connect_checked(&store, &acct)).await {
            Ok(Ok(mut c)) => {
                println!("LOGIN OK  {:<45} {} {} cert={:?}", acct.id, c.info.protocol, c.info.cipher, c.info.cert);
                for w in &c.warnings { println!("          WARNING: {w}"); }
                let _ = c.session.logout().await;
            }
            Ok(Err(e)) => println!("LOGIN FAIL {:<44} {e}", acct.id),
            Err(_) => println!("LOGIN TIMEOUT {}", acct.id),
        }
    }
}
