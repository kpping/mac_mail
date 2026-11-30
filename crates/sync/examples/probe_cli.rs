//! Read-only look at what each server offers: capabilities, folder delimiter, LIST attributes, quota. No mail is read, nothing is changed or sent.
//!   probe_cli STORE [--store-list] [ID...]    (default: every account). Point STORE at a scratch copy: connecting records the TLS baseline in it.
//!   --store-list also saves each account's LIST result in STORE (what the app does on every sync), to look at the sidebar it produces.
//! Prints no password or token. Folder names are printed (decoded), so keep the output to yourself.
use async_imap::types::NameAttribute;
use futures::TryStreamExt;
use mail_sync::sync::*;

const INTERESTING: &[&str] = &["SPECIAL-USE", "XLIST", "LIST-EXTENDED", "LIST-STATUS", "CONDSTORE", "QRESYNC", "QUOTA", "MOVE", "IDLE", "UIDPLUS", "NAMESPACE", "UTF8=ACCEPT", "STATUS=SIZE", "NOTIFY", "OBJECTID"];

fn attr(a: &NameAttribute<'_>) -> String {
    match a { NameAttribute::Extension(s) => s.to_string(), other => format!("{other:?}") }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let store = mail_core::Store::open(&a[1]).unwrap();
    let store_list = a.iter().any(|x| x == "--store-list");
    let ids: Vec<String> = a[2..].iter().filter(|x| !x.starts_with("--")).cloned().collect();
    let kc = mail_sync::secrets::FileSecrets::standard();
    for row in store.accounts().unwrap() {
        if !ids.is_empty() && !ids.contains(&row.id) { continue; }
        println!("== {}", row.id);
        let acct = match Account::load(&store, &kc, &row.id) { Ok(a) => a, Err(e) => { println!("   CANNOT LOAD: {e}"); continue } };
        let work = async {
            let mut c = connect_checked(&store, &acct).await?;
            let caps = c.session.capabilities().await?;
            let have: Vec<&str> = INTERESTING.iter().copied().filter(|k| caps.has_str(k)).collect();
            let missing: Vec<&str> = INTERESTING.iter().copied().filter(|k| !caps.has_str(k)).collect();
            println!("   has:     {}", have.join(" "));
            println!("   lacks:   {}", missing.join(" "));
            let names: Vec<_> = c.session.list(Some(""), Some("*")).await?.try_collect().await?;
            for n in &names {
                let attrs: Vec<String> = n.attributes().iter().map(attr).collect();
                println!("   {:<3} {:<34} {}", n.delimiter().unwrap_or("-"), utf7_imap::decode_utf7_imap(n.name().to_string()), attrs.join(" "));
            }
            if store_list {
                let listed: Vec<mail_core::sidebar::ListedFolder> = names.iter().map(|n| mail_core::sidebar::ListedFolder::new(n.name(), n.delimiter(), n.attributes().iter().map(attr))).collect();
                store.set_listed_folders(&acct.id, &listed)?;
            }
            if caps.has_str("QUOTA") {
                match c.session.get_quota_root("INBOX").await {
                    Ok((_, quotas)) => for q in quotas { for r in q.resources { println!("   quota {:?}: {} of {} ({}%)", r.name, r.usage, r.limit, r.get_usage_percentage()); } },
                    Err(e) => println!("   quota query failed: {e}"),
                }
            }
            let _ = c.session.logout().await;
            Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
        };
        match tokio::time::timeout(std::time::Duration::from_secs(45), work).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => println!("   FAILED: {e}"),
            Err(_) => println!("   TIMEOUT"),
        }
    }
}
