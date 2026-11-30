//! One-off check on ONE account (the user allowed it): does the server keep a `$Junk` keyword? Sets it on the newest Inbox message,
//! reads the flags back, removes it again and reads them again. Prints flags only, never message content or secrets.
//! Usage: junk_probe STORE_COPY ACCOUNT_ID
use futures::TryStreamExt;
use mail_sync::{secrets::FileSecrets, sync::{connect_checked, Account}};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let store = mail_core::Store::open(&a[1]).unwrap();
    let acct = Account::load(&store, &FileSecrets::standard(), &a[2]).expect("account");
    let mut c = connect_checked(&store, &acct).await.expect("connect");
    let s = &mut c.session;
    let mb = s.select("INBOX").await.expect("select");
    println!("PERMANENTFLAGS: {:?}", mb.permanent_flags);
    let uid = mb.uid_next.unwrap() - 1;
    let perm: Vec<String> = mb.permanent_flags.iter().filter_map(|f| match f { async_imap::types::Flag::Custom(c) => Some(c.to_string()), _ => None }).collect();
    let any = mb.permanent_flags.iter().any(|f| matches!(f, async_imap::types::Flag::MayCreate));
    let wire = "$Junk";
    println!("does the server list $Junk in PERMANENTFLAGS? {}", mail_sync::actions::kept_by_server(wire, &perm, any));
    let flags = |s: &mut mail_sync::sync::Sess| { let _ = s; };
    let _ = flags;
    macro_rules! show { ($label:expr) => {{
        let v: Vec<_> = s.uid_fetch(uid.to_string(), "(UID FLAGS)").await.unwrap().try_collect().await.unwrap();
        println!("{:<28} {:?}", $label, v.iter().flat_map(|f| f.flags().map(|x| format!("{x:?}"))).collect::<Vec<_>>());
    }}; }
    show!("before:");
    let had = { let v: Vec<_> = s.uid_fetch(uid.to_string(), "(UID FLAGS)").await.unwrap().try_collect().await.unwrap(); v.iter().any(|f| f.flags().any(|x| format!("{x:?}").to_lowercase().contains("junk"))) };
    if had { println!("the message already has a junk keyword: not touching it"); let _ = s.logout().await; return; }
    let r = match s.uid_store(uid.to_string(), &format!("+FLAGS.SILENT ({wire})")).await { Ok(st) => st.try_collect::<Vec<_>>().await.map(|_| ()), Err(e) => Err(e) };
    match r { Ok(()) => println!("STORE +$Junk: ok"), Err(e) => println!("STORE +$Junk: ERROR {e}") }
    show!("after +$Junk:");
    let r = match s.uid_store(uid.to_string(), &format!("-FLAGS.SILENT ({wire})")).await { Ok(st) => st.try_collect::<Vec<_>>().await.map(|_| ()), Err(e) => Err(e) };
    match r { Ok(()) => println!("STORE -$Junk: ok"), Err(e) => println!("STORE -$Junk: ERROR {e}") }
    show!("after -$Junk (restored):");
    let _ = s.logout().await;
}
