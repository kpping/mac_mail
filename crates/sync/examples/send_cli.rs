//! Compose, queue and send ONE message through the real outbox + SMTP path.
//!   send_cli STORE ACCOUNT_ID TO SUBJECT BODY [--yes]
//! Without --yes it only shows what it would send. Nothing is sent unless you pass --yes.
use mail_core::compose::{self, Draft, Mailbox};
use mail_sync::{engine::Event, outbox::{run_outbox, unix_now}, secrets::FileSecrets, sync::Account};
use std::{rc::Rc, sync::Arc, time::Duration};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (dir, id, to, subject, body) = (&a[1], &a[2], &a[3], &a[4], &a[5]);
    let yes = a.iter().any(|x| x == "--yes");
    let store = Rc::new(mail_core::Store::open(dir).unwrap());
    let acct = Account::load(&store, &FileSecrets::standard(), id).expect("account");
    let Some(cfg) = acct.smtp_config() else { return println!("this account has no outgoing server (use account_cli set-smtp)") };

    let mut d = Draft::new(Mailbox { name: (!acct.from_name.is_empty()).then(|| acct.from_name.clone()), addr: acct.from_address().to_string() });
    d.to = compose::parse_mailboxes(to).expect("recipient");
    d.subject = subject.clone();
    d.body = body.clone();
    let built = compose::build(&d, unix_now()).expect("compose");
    println!("from      : {}\nto        : {:?}\nsubject   : {}\nvia       : {}:{} ({:?})\nmessage-id: {}\nsize      : {} bytes",
        acct.from_address(), built.recipients, subject, cfg.host, cfg.port, cfg.security, built.message_id, built.raw.len());
    if !yes { return println!("\n(dry run: nothing queued or sent; add --yes to send)"); }

    let msg_id = store.enqueue(&built.raw, id, &built.recipients, unix_now()).unwrap();
    println!("queued as message {msg_id}; sending...");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let local = tokio::task::LocalSet::new();
    let (st2, wake) = (store.clone(), Arc::new(tokio::sync::Notify::new()));
    local.spawn_local(async move { run_outbox(&st2, vec![acct], wake, stop_rx, tx).await });
    local.run_until(async {
        match tokio::time::timeout(Duration::from_secs(90), rx.recv()).await {
            Ok(Some(Event::Sent { level, .. })) => println!("SENT. connection security: {level:?}"),
            Ok(Some(Event::SendFailed { error, permanent, retry_at, .. })) => println!("FAILED (permanent={permanent}, retry_at={retry_at:?}): {error}"),
            other => println!("no result: {other:?}"),
        }
        let _ = stop.send(true);
    }).await;
}
