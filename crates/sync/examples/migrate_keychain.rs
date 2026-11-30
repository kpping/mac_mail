//! Copy Keychain passwords from one service name to another (e.g. mac_mail -> mMail). Never prints a secret, never deletes the old item.
//!   migrate_keychain OLD_SERVICE NEW_SERVICE ACCOUNT_ID...
use mail_sync::secrets::{Keychain, SecretStore};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (old, new) = (Keychain::with_service(&a[1]), Keychain::with_service(&a[2]));
    for id in &a[3..] {
        match old.get(id) {
            Ok(Some(s)) => {
                new.set(id, &s).unwrap();
                let back = new.get(id).unwrap().expect("missing after set");
                assert_eq!(back.expose(), s.expose(), "read-back differs");
                println!("{id}: copied to '{}' and verified ({} chars). Old item kept.", a[2], s.expose().chars().count());
            }
            Ok(None) => println!("{id}: no item under '{}'", a[1]),
            Err(e) => println!("{id}: {e}"),
        }
    }
}
