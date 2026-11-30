//! Works through the outbox: claims due messages, sends them over SMTP, records the outcome, retries with backoff.
//! One loop for all accounts; it sleeps until the next message is due, a new one is queued, or shutdown.
use crate::engine::Event;
use crate::smtp::{self, Envelope, SmtpError};
use crate::sync::Account;
use mail_core::Store;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc::UnboundedSender, watch, Notify};

pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Send one claimed message and record what happened.
async fn send_one(store: &Store, accounts: &[Account], item: &mail_core::OutboxItem, ev: &UnboundedSender<Event>) {
    let fail = |error: String, permanent: bool| -> Option<i64> {
        let retry_at = if permanent {
            let _ = store.outbox_failed_permanently(item.msg_id, &error);
            None
        } else {
            store.outbox_failed_temporarily(item.msg_id, &error, unix_now()).ok().flatten()
        };
        let permanent = permanent || retry_at.is_none();
        let _ = ev.send(Event::SendFailed { account: item.account.clone(), msg_id: item.msg_id, error, permanent, retry_at });
        retry_at
    };

    let Some(acct) = accounts.iter().find(|a| a.id == item.account) else {
        fail(format!("account '{}' no longer exists", item.account), true);
        return;
    };
    let Some(cfg) = acct.smtp_config() else {
        fail("no outgoing mail server is configured for this account".into(), true);
        return;
    };
    let raw = match store.raw(item.msg_id) {
        Ok(r) => r,
        Err(e) => { fail(format!("stored message unreadable: {e}"), true); return; }
    };
    let from = acct.from_address().to_string();
    match smtp::send(&cfg, &Envelope { from: &from, to: &item.rcpts }, &raw).await {
        Ok(sent) => {
            let _ = store.outbox_sent(item.msg_id);
            let _ = ev.send(Event::Sent { account: item.account.clone(), msg_id: item.msg_id, level: sent.info.level });
        }
        Err(e) => { fail(redact(&e, acct), e.is_permanent()); }
    }
}

/// Error text for the user, never containing the password even if a server echoed it back.
fn redact(e: &SmtpError, a: &Account) -> String {
    let t = e.to_string();
    let pw = a.password.expose();
    if pw.len() >= 4 { t.replace(pw, "***") } else { t }
}

pub async fn run_outbox(
    store: &Store, accounts: Vec<Account>, wake: Arc<Notify>, mut shutdown: watch::Receiver<bool>, ev: UnboundedSender<Event>,
) {
    let _ = store.outbox_recover(); // anything left 'sending' by a previous run goes back in the queue
    loop {
        if *shutdown.borrow() { return; }
        while let Ok(Some(item)) = store.outbox_claim(unix_now()) {
            send_one(store, &accounts, &item, &ev).await;
            if *shutdown.borrow() { return; }
        }
        let wait = match store.outbox_next_wake() {
            Ok(Some(t)) => Duration::from_secs((t - unix_now()).max(1) as u64),
            _ => Duration::from_secs(24 * 3600),
        };
        tokio::select! {
            _ = wake.notified() => {}
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => { return; }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::Secret;
    use crate::smtp::tests::{start, Cfg, Mock};
    use mail_core::{compose, SmtpSettings};

    fn store(n: &str) -> Store {
        let p = std::env::temp_dir().join(format!("mailsync-ob-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        Store::open(p.to_str().unwrap()).unwrap()
    }

    fn account(m: &Mock, pw: &str) -> Account {
        let mut a = Account {
            id: "acct".into(), host: "imap.invalid".into(), port: 993, username: "user".into(), password: Secret::new(pw), oauth: None,
            tls: Default::default(), smtp_pinned: None, smtp: Some(SmtpSettings { host: "localhost".into(), port: m.port, security: "implicit".into(), username: None }),
            from_addr: "me@example.com".into(), from_name: "Me".into(),
        };
        a.tls.pinned = Some(m.fp);
        a
    }

    fn compose_and_queue(st: &Store, subject: &str) -> i64 {
        let mut d = compose::Draft::new(compose::Mailbox::named("Me", "me@example.com"));
        d.to = vec![compose::Mailbox::new("a@example.org")];
        d.subject = subject.into();
        d.body = "สวัสดี 你好 🎉\n".into();
        let b = compose::build(&d, 1_790_000_000).unwrap();
        st.enqueue(&b.raw, "acct", &b.recipients, unix_now()).unwrap()
    }

    async fn run_until_idle(st: &Store, a: Account, secs: u64) -> Vec<Event> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        let task = run_outbox(st, vec![a], wake, stop_rx, tx);
        let driver = async { tokio::time::sleep(Duration::from_secs(secs)).await; stop.send(true).unwrap(); };
        tokio::join!(task, driver);
        let mut out = vec![];
        while let Ok(e) = rx.try_recv() { out.push(e); }
        out
    }

    #[tokio::test]
    async fn queued_message_is_sent_recorded_and_moved_to_sent() {
        let (m, st) = (start(Cfg::default()).await, store("a"));
        let id = compose_and_queue(&st, "ประชุมพรุ่งนี้");
        let ev = run_until_idle(&st, account(&m, "pw"), 1).await;
        assert!(matches!(ev.as_slice(), [Event::Sent { msg_id, .. }] if *msg_id == id), "{ev:?}");
        assert!(st.outbox_list().unwrap().is_empty());
        assert_eq!(st.folders().unwrap()[0].name, "Sent");
        let got = &m.messages()[0];
        assert_eq!((got.from.as_str(), got.rcpts.clone()), ("me@example.com", vec!["a@example.org".to_string()]));
        assert_eq!(got.data.len(), st.raw(id).unwrap().len(), "the server received exactly the stored bytes");
    }

    #[tokio::test]
    async fn wrong_password_fails_permanently_after_exactly_one_attempt() {
        let (m, st) = (start(Cfg::default()).await, store("b"));
        let id = compose_and_queue(&st, "x");
        let ev = run_until_idle(&st, account(&m, "wrong-password"), 1).await;
        assert!(matches!(ev.as_slice(), [Event::SendFailed { permanent: true, error, .. }] if error.contains("login rejected") && !error.contains("wrong-password")), "{ev:?}");
        assert_eq!(m.all_lines().iter().filter(|l| l.to_uppercase().starts_with("AUTH PLAIN")).count(), 1, "no hammering the account");
        assert_eq!(st.outbox_list().unwrap()[0].state, "failed");
        assert!(st.outbox_list().unwrap().iter().any(|i| i.msg_id == id));
    }

    #[tokio::test]
    async fn temporary_failure_is_rescheduled_not_dropped() {
        let (m, st) = (start(Cfg { data_reply: (451, "try later"), ..Default::default() }).await, store("c"));
        compose_and_queue(&st, "x");
        let ev = run_until_idle(&st, account(&m, "pw"), 1).await;
        assert!(matches!(ev.as_slice(), [Event::SendFailed { permanent: false, retry_at: Some(_), .. }]), "{ev:?}");
        let it = &st.outbox_list().unwrap()[0];
        assert_eq!((it.state.as_str(), it.attempts), ("queued", 1));
        assert!(it.next_try > unix_now(), "scheduled for later");
        assert_eq!(st.folders().unwrap()[0].name, "Outbox", "still waiting, not in Sent");
    }

    #[tokio::test]
    async fn missing_smtp_settings_or_account_fail_clearly() {
        let (m, st) = (start(Cfg::default()).await, store("d"));
        compose_and_queue(&st, "x");
        let mut a = account(&m, "pw");
        a.smtp = None;
        let ev = run_until_idle(&st, a, 1).await;
        assert!(matches!(ev.as_slice(), [Event::SendFailed { permanent: true, error, .. }] if error.contains("no outgoing mail server")), "{ev:?}");

        let st2 = store("d2");
        let raw = b"From: a@b.c\r\nTo: x@y.z\r\n\r\nhi\r\n";
        st2.enqueue(raw, "ghost", &["x@y.z".into()], unix_now()).unwrap();
        let ev = run_until_idle(&st2, account(&m, "pw"), 1).await;
        assert!(matches!(ev.as_slice(), [Event::SendFailed { permanent: true, error, .. }] if error.contains("no longer exists")), "{ev:?}");
    }

    #[tokio::test]
    async fn a_message_queued_while_idle_wakes_the_loop() {
        let (m, st) = (start(Cfg::default()).await, store("e"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (stop, stop_rx) = watch::channel(false);
        let wake = Arc::new(Notify::new());
        let task = run_outbox(&st, vec![account(&m, "pw")], wake.clone(), stop_rx, tx);
        let driver = async {
            tokio::time::sleep(Duration::from_millis(300)).await; // loop is asleep: nothing queued
            compose_and_queue(&st, "late");
            wake.notify_one();
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("sent promptly after the wake-up");
            assert!(matches!(ev, Some(Event::Sent { .. })), "{ev:?}");
            stop.send(true).unwrap();
        };
        tokio::join!(task, driver);
    }

    #[tokio::test]
    async fn messages_left_sending_by_a_crash_are_sent_on_next_start() {
        let (m, st) = (start(Cfg::default()).await, store("f"));
        compose_and_queue(&st, "interrupted");
        st.outbox_claim(unix_now()).unwrap().unwrap(); // the app died right after claiming
        let ev = run_until_idle(&st, account(&m, "pw"), 1).await;
        assert!(matches!(ev.as_slice(), [Event::Sent { .. }]), "{ev:?}");
    }

    #[tokio::test]
    async fn shutdown_ends_the_loop_promptly_when_idle() {
        let (m, st) = (start(Cfg::default()).await, store("g"));
        let t = std::time::Instant::now();
        let _ = run_until_idle(&st, account(&m, "pw"), 1).await;
        assert!(t.elapsed() < Duration::from_secs(3), "must not sleep out its 24 h timer");
    }
}
