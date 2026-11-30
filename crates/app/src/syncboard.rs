//! What each account's sync is doing right now, built from the engine's events. No AppKit here, so it is unit-testable.
//! The sidebar shows a small glyph per account, the window subtitle shows the summary, and the right-click menu shows the detail.
use mail_sync::engine::Event;
use std::{collections::HashMap, time::{Duration, Instant}};

/// Why an account is offline, as far as the error text says. A wrong or expired credential needs the user; a dropped line does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault { Credentials, Other }

/// Decide from the server's or the library's message. Case does not matter.
pub fn classify(error: &str) -> Fault {
    let e = error.to_lowercase();
    const SIGNS: [&str; 12] = ["authenticationfailed", "authentication failed", "auth failed", "invalid credentials", "login failed", "invalid login", "invalid_grant",
        "unauthorized", "bad credentials", "needs sign-in", "sign in again", "expired"];
    if SIGNS.iter().any(|s| e.contains(s)) { Fault::Credentials } else { Fault::Other }
}

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Connecting,
    Syncing { folder: String, done: u32, total: u32, fetched: u32, pending: usize },
    /// `added` is what the last pass downloaded.
    Idle { at: Instant, added: u32 },
    Offline { error: String, retry_at: Instant, fault: Fault },
    /// The account could not even start (no password, OAuth not set up, ...).
    NotLoaded(String),
    /// The user switched the account offline.
    Paused,
    /// The server refused the credentials; nothing is retried until the user acts.
    Refused { error: String },
}

#[derive(Default)]
pub struct Board { states: HashMap<String, State>, /// How full each account's mailbox is, in percent.
    quota: HashMap<String, u8> }

impl Board {
    /// Apply one engine event. Returns the account whose state changed (events about sending change nothing here).
    pub fn apply(&mut self, ev: &Event, now: Instant) -> Option<String> {
        let (id, st) = match ev {
            Event::Connected { account, .. } => (account, State::Connecting),
            Event::Syncing { account, folder, pending, stats } => (account, State::Syncing {
                folder: folder.clone(), done: stats.folders, total: stats.folders_total, fetched: stats.fetched, pending: *pending }),
            Event::Synced { account, stats } => (account, State::Idle { at: now, added: stats.added }),
            Event::Disconnected { account, error, retry_in } => (account, State::Offline { error: error.clone(), retry_at: now + *retry_in, fault: classify(error) }),
            Event::Quota { account, used_kb, limit_kb } => { self.quota.insert(account.clone(), mail_core::props::quota_percent(*used_kb, *limit_kb)); return Some(account.clone()); }
            Event::Paused { account } => (account, State::Paused),
            Event::Refused { account, error } => (account, State::Refused { error: error.clone() }),
            Event::NewMail { .. } | Event::Sent { .. } | Event::SendFailed { .. } => return None,
        };
        // IDLE wake-ups send Synced for a one-folder check: keep the "last pass" figure only when it found something.
        self.states.insert(id.clone(), st);
        Some(id.clone())
    }

    /// True when the account is full enough to warn about.
    pub fn quota_warning(&self, id: &str) -> bool { self.quota.get(id).is_some_and(|p| *p >= mail_core::props::QUOTA_WARN_PERCENT) }
    pub fn quota_percent(&self, id: &str) -> Option<u8> { self.quota.get(id).copied() }

    pub fn not_loaded(&mut self, id: &str, why: &str) { self.states.insert(id.to_string(), State::NotLoaded(why.to_string())); }
    pub fn state(&self, id: &str) -> Option<&State> { self.states.get(id) }

    /// Mark at the end of an account's name in the sidebar: nothing when all is well.
    pub fn glyph(&self, id: &str) -> &'static str {
        match self.states.get(id) {
            Some(State::Connecting | State::Syncing { .. }) => "↻",
            Some(State::Offline { fault: Fault::Credentials, .. } | State::Refused { .. } | State::NotLoaded(_)) => "🔑",
            Some(State::Offline { .. }) => "⚠︎",
            Some(State::Paused) => "⏸",
            _ if self.quota_warning(id) => "▲",
            _ => "",
        }
    }

    /// One line for the window subtitle.
    pub fn summary(&self) -> String {
        let (mut syncing, mut connecting, mut bad, mut idle, mut fetched, mut paused, mut keys) = (0, 0, 0, 0, 0u32, 0, 0);
        for s in self.states.values() {
            match s {
                State::Syncing { fetched: f, .. } => { syncing += 1; fetched += f; }
                State::Connecting => connecting += 1,
                State::Offline { fault: Fault::Credentials, .. } | State::Refused { .. } | State::NotLoaded(_) => keys += 1,
                State::Offline { .. } => bad += 1,
                State::Idle { .. } => idle += 1,
                State::Paused => paused += 1,
            }
        }
        let noun = |n: usize| if n == 1 { "account" } else { "accounts" };
        let mut parts = Vec::new();
        if syncing > 0 {
            parts.push(if fetched > 0 { format!("Syncing {syncing} {} · {} downloaded", noun(syncing), group(fetched)) } else { format!("Syncing {syncing} {}", noun(syncing)) });
        } else if connecting > 0 { parts.push(format!("Connecting {connecting} {}", noun(connecting))); }
        if bad > 0 { parts.push(format!("⚠︎ {bad} {} not syncing", noun(bad))); }
        if keys > 0 { parts.push(format!("🔑 {keys} {} need{} a sign-in", noun(keys), if keys == 1 { "s" } else { "" })); }
        if paused > 0 { parts.push(format!("{paused} {} offline", noun(paused))); }
        let full = self.quota.keys().filter(|id| self.quota_warning(id)).count();
        if full > 0 { parts.push(format!("▲ {full} {} nearly full", noun(full))); }
        if parts.is_empty() { return if idle > 0 { "Up to date".into() } else { String::new() }; }
        parts.join(" · ")
    }

    /// The sentence for one account (right-click menu).
    pub fn detail(&self, id: &str, now: Instant) -> String {
        match self.states.get(id) {
            None => "Not started".into(),
            Some(State::Connecting) => "Connecting…".into(),
            Some(State::Syncing { folder, done, total, fetched, pending }) => {
                let mut s = String::from("Syncing");
                if *total > 0 { s += &format!(": folder {} of {}", (done + 1).min(*total), total); }
                if !folder.is_empty() { s += &format!(" · {folder}"); }
                if *fetched > 0 || *pending > 0 { s += &format!(" · {} downloaded", group(*fetched)); }
                if *pending > 0 { s += &format!(", {} to go in this folder", group(*pending as u32)); }
                s
            }
            Some(State::Idle { at, added }) => {
                let ago = ago(now.saturating_duration_since(*at));
                let base = if *added > 0 { format!("Up to date · {} new at last check, {ago}", group(*added)) } else { format!("Up to date · checked {ago}") };
                match self.quota.get(id) { Some(p) if self.quota_warning(id) => format!("{base} · server storage {p}% full"), _ => base }
            }
            Some(State::Offline { error, retry_at, fault }) => {
                let left = retry_at.saturating_duration_since(now).as_secs();
                match fault {
                    Fault::Credentials => format!("Sign-in refused: {error} · fix it with Change Password… or Sign In Again… below · retrying in {left} s"),
                    Fault::Other => format!("Offline: {error} · retrying in {left} s"),
                }
            }
            Some(State::Refused { error }) => format!("Sign-in refused: {error} · not trying again until you act: Change Password… or Sign In Again… below (Sync Now tries once more)"),
            Some(State::NotLoaded(why)) => format!("Not syncing: {why} · fix it with Change Password… or Sign In Again… below"),
            Some(State::Paused) => "Offline (switched off by you)".into(),
        }
    }
}

fn ago(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 { "just now".into() } else if s < 3600 { format!("{} min ago", s / 60) } else { format!("{} h ago", s / 3600) }
}

/// 1234567 -> "1,234,567"
fn group(n: u32) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 { out.push(','); }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mail_sync::sync::SyncStats;

    fn syncing(id: &str, done: u32, total: u32, fetched: u32, pending: usize, folder: &str) -> Event {
        Event::Syncing { account: id.into(), folder: folder.into(), pending, stats: SyncStats { folders: done, folders_total: total, fetched, ..Default::default() } }
    }

    #[test]
    fn states_follow_the_events_and_the_summary_counts_them() {
        let (mut b, t0) = (Board::default(), Instant::now());
        assert_eq!(b.summary(), "", "nothing known yet");
        assert_eq!(b.apply(&syncing("a", 2, 12, 1500, 800, "INBOX"), t0).as_deref(), Some("a"));
        b.apply(&syncing("b", 0, 3, 0, 0, ""), t0);
        assert_eq!((b.glyph("a"), b.glyph("zzz")), ("↻", ""));
        assert_eq!(b.summary(), "Syncing 2 accounts · 1,500 downloaded");
        assert_eq!(b.detail("a", t0), "Syncing: folder 3 of 12 · INBOX · 1,500 downloaded, 800 to go in this folder");

        b.apply(&Event::Synced { account: "a".into(), stats: SyncStats { added: 1500, ..Default::default() } }, t0);
        b.apply(&Event::Disconnected { account: "b".into(), error: "connection refused".into(), retry_in: Duration::from_secs(30) }, t0);
        assert_eq!((b.glyph("a"), b.glyph("b")), ("", "⚠︎"), "a dropped connection is not a credential problem");
        assert_eq!(b.summary(), "⚠︎ 1 account not syncing");
        assert_eq!(b.detail("a", t0 + Duration::from_secs(300)), "Up to date · 1,500 new at last check, 5 min ago");
        assert_eq!(b.detail("b", t0 + Duration::from_secs(10)), "Offline: connection refused · retrying in 20 s");

        b.not_loaded("c", "no password stored");
        assert_eq!(b.detail("c", t0), "Not syncing: no password stored · fix it with Change Password… or Sign In Again… below");
        assert_eq!((b.glyph("c"), b.summary().as_str()), ("🔑", "⚠︎ 1 account not syncing · 🔑 1 account needs a sign-in"));
        b.apply(&Event::Synced { account: "b".into(), stats: SyncStats::default() }, t0);
        b.states.remove("c");
        assert_eq!(b.summary(), "Up to date");
        // a refused password is told apart from a dropped line, and a nearly full mailbox is flagged
        b.apply(&Event::Disconnected { account: "a".into(), error: "no response: NO [AUTHENTICATIONFAILED] Invalid credentials".into(), retry_in: Duration::from_secs(60) }, t0);
        assert_eq!(b.glyph("a"), "🔑");
        assert!(b.detail("a", t0).starts_with("Sign-in refused:") && b.detail("a", t0).contains("Change Password…"));
        assert_eq!(b.summary(), "🔑 1 account needs a sign-in");
        // the engine stops retrying a refused password: the line says so and does not count down
        b.apply(&Event::Refused { account: "a".into(), error: "NO [AUTHENTICATIONFAILED]".into() }, t0);
        assert_eq!((b.glyph("a"), b.summary().as_str()), ("🔑", "🔑 1 account needs a sign-in"));
        assert!(b.detail("a", t0).contains("not trying again") && !b.detail("a", t0).contains("retrying in"), "{}", b.detail("a", t0));
        b.apply(&Event::Synced { account: "a".into(), stats: SyncStats::default() }, t0);
        assert_eq!(b.apply(&Event::Quota { account: "a".into(), used_kb: 89, limit_kb: 100 }, t0).as_deref(), Some("a"));
        assert_eq!((b.glyph("a"), b.quota_percent("a")), ("", Some(89)), "89% is not yet a warning");
        b.apply(&Event::Quota { account: "a".into(), used_kb: 95, limit_kb: 100 }, t0);
        assert_eq!(b.glyph("a"), "▲");
        assert!(b.detail("a", t0).ends_with("server storage 95% full"), "{}", b.detail("a", t0));
        assert_eq!(b.summary(), "▲ 1 account nearly full");
        b.apply(&Event::Disconnected { account: "a".into(), error: "connection reset by peer".into(), retry_in: Duration::from_secs(5) }, t0);
        assert_eq!(b.glyph("a"), "⚠︎", "a problem outranks the storage warning");
        b.apply(&Event::Paused { account: "a".into() }, t0);
        assert_eq!((b.glyph("a"), b.detail("a", t0).as_str(), b.summary().as_str()), ("⏸", "Offline (switched off by you)", "1 account offline · ▲ 1 account nearly full"));
    }

    #[test]
    fn errors_are_sorted_into_credentials_and_the_rest() {
        for e in ["NO [AUTHENTICATIONFAILED] Authentication failed.", "no response: LOGIN failed", "oauth: invalid_grant", "NO Invalid credentials (Failure)", "token expired: sign in again"] {
            assert_eq!(classify(e), Fault::Credentials, "{e}");
        }
        for e in ["io: Connection reset by peer (os error 54)", "connection refused", "timed out", "tls: certificate verify failed", "no response: NO [UNAVAILABLE] try later"] {
            assert_eq!(classify(e), Fault::Other, "{e}");
        }
    }

    #[test]
    fn sending_events_do_not_touch_the_board() {
        let mut b = Board::default();
        assert!(b.apply(&Event::NewMail { account: "a".into(), count: 1 }, Instant::now()).is_none());
        assert_eq!(b.summary(), "");
    }

    #[test]
    fn thousands_are_grouped() {
        assert_eq!([group(0), group(999), group(1000), group(1234567)], ["0", "999", "1,000", "1,234,567"]);
    }
}
