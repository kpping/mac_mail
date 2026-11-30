//! Actions that CHANGE a server mailbox, run only because the user asked for them in the window (mark all read, new folder, rename,
//! delete, empty). The sync path never calls anything here. A destructive action carries the number the user was shown; if the
//! folder holds a different number when the action starts, nothing is done.
//!
//! Each action runs on a connection of its own (one login, the action, a fresh LIST, logout), never on the sync engine's.
use crate::sync::{connect_checked, store_listing, Account, Link, Res};
use async_imap::Session;
use futures::TryStreamExt;
use mail_core::Store;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Set `\Seen` on every message of the folder.
    MarkAllRead { folder: String },
    /// A new folder; `name` is the full server name (parent, delimiter, leaf), already encoded.
    Create { name: String },
    /// A new folder that is to be this account's Junk or Archive folder (`role`: "junk" or "archive"). The server is told so when it
    /// can be (CREATE-SPECIAL-USE, RFC 6154); either way the role is kept here.
    CreateRole { name: String, role: String },
    /// `from` and everything below it move to `to` (the server renames the children too).
    Rename { from: String, to: String },
    /// Delete the folder and its messages for good. `expected` = how many messages the user was told it holds.
    Delete { folder: String, expected: u32 },
    /// Delete every message of the folder for good (the folder stays). `expected` = how many the user was told.
    Empty { folder: String, expected: u32 },
    /// Move these messages of `from` to `to` (UID MOVE when the server has MOVE, else COPY, flag `\Deleted`, UID EXPUNGE).
    MoveMessages { from: String, to: String, uids: Vec<u32> },
    /// Delete these messages of `folder` for good (`\Deleted`, then UID EXPUNGE; a server without UIDPLUS can only EXPUNGE the folder).
    /// The caller has asked the user, naming the count, before it builds this.
    PurgeMessages { folder: String, uids: Vec<u32> },
}

/// The server name of a new folder called `leaf` below `parent` (a raw server name, or None for the top level). `delim` is the account's
/// hierarchy delimiter. The leaf is what the user typed: it is checked here and encoded (modified UTF-7) for the server.
pub fn child_name(parent: Option<&str>, delim: &str, leaf: &str) -> Result<String, String> {
    let leaf = leaf.trim();
    if leaf.is_empty() { return Err("Enter a name for the folder".into()); }
    if !delim.is_empty() && leaf.contains(delim) { return Err(format!("A folder name cannot contain “{delim}”")); }
    if leaf.chars().any(|c| c.is_control() || c == '*' || c == '%' || c == '"' || c == '\\') { return Err("A folder name cannot contain * % \" \\ or control characters".into()); }
    if leaf == "." || leaf == ".." { return Err("That is not a usable folder name".into()); }
    let enc = utf7_imap::encode_utf7_imap(leaf.to_string());
    match parent {
        None if leaf.eq_ignore_ascii_case("INBOX") => Err("INBOX is the name of the Inbox".into()),
        None => Ok(enc),
        Some(_) if delim.is_empty() => Err("This server does not have folders inside folders".into()),
        Some(p) => Ok(format!("{p}{delim}{enc}")),
    }
}

/// The part of a raw folder name before its last delimiter (None at the top level).
pub fn parent_of<'a>(raw: &'a str, delim: &str) -> Option<&'a str> { if delim.is_empty() { None } else { raw.rsplit_once(delim).map(|x| x.0) } }

/// The last part of a raw folder name, readable (decoded).
pub fn leaf_of(raw: &str, delim: &str) -> String {
    let last = if delim.is_empty() { raw } else { raw.rsplit(delim).next().unwrap_or(raw) };
    utf7_imap::decode_utf7_imap(last.to_string())
}

/// What the server says about a folder before a destructive action: how many messages it holds.
pub async fn count_messages<S: Link>(s: &mut Session<S>, folder: &str) -> Res<u32> {
    Ok(s.status(folder, "(MESSAGES)").await?.exists)
}

/// The folder and every folder below it, as the server lists them, the deepest first (so each can be deleted before its parent).
/// A name that merely starts with the folder's (`Work2` next to `Work`) is not below it.
pub async fn tree_of<S: Link>(s: &mut Session<S>, folder: &str) -> Res<Vec<String>> {
    let names: Vec<async_imap::types::Name> = s.list(Some(""), Some("*")).await?.try_collect().await?;
    let delim = names.iter().find_map(|n| n.delimiter().filter(|d| !d.is_empty())).unwrap_or("").to_string();
    let below = format!("{folder}{delim}");
    let mut v: Vec<String> = names.iter().map(|n| n.name().to_string()).filter(|n| n == folder || (!delim.is_empty() && n.starts_with(&below))).collect();
    if !v.iter().any(|n| n == folder) { v.push(folder.to_string()); }
    v.sort_by_key(|n| std::cmp::Reverse(n.len()));
    v.dedup();
    Ok(v)
}

/// How many messages the folder and everything below it hold. A container that cannot be opened (\Noselect) holds none.
pub async fn count_tree<S: Link>(s: &mut Session<S>, folder: &str) -> Res<u32> {
    let mut n = 0;
    for f in tree_of(s, folder).await? { n += count_messages(s, &f).await.unwrap_or(0); }
    Ok(n)
}

/// "1:3,7,9:10" for the UIDs (any order): short enough for one command line even for a huge folder.
pub fn uid_set(uids: &[u32]) -> String {
    let mut v = uids.to_vec();
    v.sort_unstable(); v.dedup();
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < v.len() {
        let mut j = i;
        while j + 1 < v.len() && v[j + 1] == v[j] + 1 { j += 1; }
        out.push(if j == i { v[i].to_string() } else { format!("{}:{}", v[i], v[j]) });
        i = j + 1;
    }
    out.join(",")
}

/// Do it on this session. Returns a sentence for the status line. Local effects are NOT applied here.
pub async fn perform<S: Link>(s: &mut Session<S>, a: &Action) -> Res<String> {
    match a {
        Action::MarkAllRead { folder } => {
            let n = s.select(folder).await?.exists;
            if n > 0 { let _: Vec<_> = s.uid_store("1:*", "+FLAGS.SILENT (\\Seen)").await?.try_collect().await?; }
            s.close().await.ok();
            Ok(format!("Marked {n} message(s) as read"))
        }
        Action::Create { name } => { s.create(name).await?; Ok("Folder created".into()) }
        Action::CreateRole { name, role } => {
            let attr = match role.as_str() { "junk" => "\\Junk", "archive" => "\\Archive", _ => return Err("only a Junk or Archive folder can be created this way".into()) };
            if s.capabilities().await?.has_str("CREATE-SPECIAL-USE") {
                // a server that refuses the attribute (it only allows some) gets a plain CREATE: the role is kept here anyway
                let cmd = format!("CREATE \"{name}\" (USE ({attr}))");
                if s.run_command_and_check_ok(cmd).await.is_err() { s.create(name).await?; }
            } else { s.create(name).await?; }
            Ok("Folder created".into())
        }
        Action::Rename { from, to } => { s.rename(from, to).await?; Ok("Folder renamed".into()) }
        Action::Empty { folder, expected } => {
            s.select(folder).await?;
            let mut uids: Vec<u32> = s.uid_search("ALL").await?.into_iter().collect();
            uids.sort_unstable();
            let n = uids.len() as u32;
            if n != *expected { return Err(format!("The folder now holds {n} messages, not the {expected} you were shown. Nothing was deleted.").into()); }
            if n > 0 {
                let set = uid_set(&uids);
                let _: Vec<_> = s.uid_store(&set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
                // UID EXPUNGE removes exactly these messages. A plain EXPUNGE would also remove anything another program flagged meanwhile;
                // a server without UIDPLUS can only do that, and the folder is being emptied anyway.
                if s.capabilities().await?.has_str("UIDPLUS") { let _: Vec<_> = s.uid_expunge(&set).await?.try_collect().await?; }
                else { let _: Vec<_> = s.expunge().await?.try_collect().await?; }
            }
            s.close().await.ok();
            Ok(format!("Deleted {n} message(s) permanently"))
        }
        Action::MoveMessages { from, to, uids } => {
            if uids.is_empty() { return Ok("Nothing to move".into()); }
            s.select(from).await?;
            let set = uid_set(uids);
            let caps = s.capabilities().await?;
            if caps.has_str("MOVE") {
                s.uid_mv(&set, to).await?;
            } else {
                s.uid_copy(&set, to).await?;
                // the copy is on the server now: take the originals away (only these UIDs when the server has UIDPLUS; otherwise the folder's EXPUNGE)
                let _: Vec<_> = s.uid_store(&set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
                if caps.has_str("UIDPLUS") { let _: Vec<_> = s.uid_expunge(&set).await?.try_collect().await?; }
                else { let _: Vec<_> = s.expunge().await?.try_collect().await?; } // all the folder's \Deleted: messages already meant to go
            }
            s.close().await.ok();
            Ok(format!("Moved {} message(s)", uids.len()))
        }
        Action::PurgeMessages { folder, uids } => {
            if uids.is_empty() { return Ok("Nothing to delete".into()); }
            s.select(folder).await?;
            let set = uid_set(uids);
            let _: Vec<_> = s.uid_store(&set, "+FLAGS.SILENT (\\Deleted)").await?.try_collect().await?;
            if s.capabilities().await?.has_str("UIDPLUS") { let _: Vec<_> = s.uid_expunge(&set).await?.try_collect().await?; }
            else { let _: Vec<_> = s.expunge().await?.try_collect().await?; }
            s.close().await.ok();
            Ok(format!("Deleted {} message(s) permanently", uids.len()))
        }
        Action::Delete { folder, expected } => {
            // the folder and the folders inside it: `expected` is the total the user was shown
            let tree = tree_of(s, folder).await?;
            let mut n = 0;
            for f in &tree { n += count_messages(s, f).await.unwrap_or(0); }
            if n != *expected { return Err(format!("The folder now holds {n} messages, not the {expected} you were shown. Nothing was deleted.").into()); }
            for f in &tree { s.delete(f).await?; } // deepest first: a server may refuse to delete a folder that still has folders inside
            Ok(if tree.len() > 1 { format!("Folder deleted with {} folder(s) inside it and {n} message(s)", tree.len() - 1) } else { format!("Folder deleted with {n} message(s)") })
        }
    }
}

/// What the local store does once the server said yes (see `mail_core::folderops`). `delim` is the account's hierarchy delimiter.
pub fn apply_local(store: &Store, account: &str, a: &Action, delim: &str) -> Result<(), String> {
    let e = |e: mail_core::rusqlite::Error| e.to_string();
    match a {
        Action::MarkAllRead { folder } => { store.mark_folder_read_local(account, folder).map_err(e)?; }
        Action::Create { .. } => {} // the fresh LIST that follows adds it
        Action::CreateRole { name, role } => {
            let r = mail_core::sidebar::Role::from_key(role).ok_or("unknown role")?;
            store.set_folder_role(account, name, Some(r))?;
        }
        Action::Rename { from, to } => store.rename_folder_local(account, from, to, delim).map_err(e)?,
        Action::Empty { folder, .. } => { store.forget_folder_mail(account, folder, &utf7_imap::decode_utf7_imap(folder.clone()))?; }
        Action::MoveMessages { from, uids, .. } => { store.unlink_copies(account, from, uids).map_err(e)?; }
        Action::PurgeMessages { folder, uids } => { store.delete_copies(account, folder, uids)?; }
        Action::Delete { folder, .. } => {
            // the folder and the folders inside it (as this Mac last heard them listed), deepest first
            let below = format!("{folder}{delim}");
            let mut all: Vec<String> = store.listed_folders(account).map_err(e)?.into_iter().map(|f| f.name).filter(|n| !delim.is_empty() && n.starts_with(&below)).collect();
            all.push(folder.clone());
            all.sort_by_key(|n| std::cmp::Reverse(n.len()));
            for f in &all {
                store.forget_folder_mail(account, f, &utf7_imap::decode_utf7_imap(f.clone()))?;
                store.forget_folder_entry(account, f).map_err(e)?;
            }
        }
    }
    Ok(())
}

/// Perform on this session, then bring the local store along: the action's effect, and the server's folder list again.
pub async fn run_on_session<S: Link>(store: &Store, s: &mut Session<S>, account: &str, delim: &str, a: &Action) -> Res<String> {
    let said = perform(s, a).await?;
    apply_local(store, account, a, delim)?;
    store_listing(store, s, account).await?;
    Ok(said)
}

/// The whole thing on a fresh connection to the account's server.
pub async fn run_action(store: &Store, acct: &Account, a: &Action) -> Res<String> {
    let mut c = connect_checked(store, acct).await?;
    let delim = store.listed_folders(&acct.id)?.into_iter().find_map(|f| (!f.delimiter.is_empty()).then_some(f.delimiter)).unwrap_or_default();
    let r = run_on_session(store, &mut c.session, &acct.id, &delim, a).await;
    let _ = c.session.logout().await;
    r
}

/// Several actions of one account on ONE connection (a move of messages out of three folders is three actions, one login).
/// Stops at the first failure and says which parts were done. Returns the sentences joined.
pub async fn run_actions(store: &Store, acct: &Account, list: &[Action]) -> Res<String> {
    let mut c = connect_checked(store, acct).await?;
    let delim = store.listed_folders(&acct.id)?.into_iter().find_map(|f| (!f.delimiter.is_empty()).then_some(f.delimiter)).unwrap_or_default();
    let r = run_actions_on(store, &mut c.session, &acct.id, &delim, list).await;
    let _ = c.session.logout().await;
    r
}

/// `run_actions` on a session. Flag changes still waiting for this account go FIRST: a moved message gets a new UID, so a flag
/// (Mark as Junk, then the move to Junk) has to reach the server before the move, and the move carries the flags along.
pub async fn run_actions_on<S: Link>(store: &Store, s: &mut Session<S>, account: &str, delim: &str, list: &[Action]) -> Res<String> {
    flush_noted(store, s, account).await?;
    let mut said = Vec::new();
    let mut failed: Option<Box<dyn std::error::Error + Send + Sync>> = None;
    for a in list {
        match run_on_session(store, s, account, delim, a).await {
            Ok(t) => said.push(t),
            Err(e) => { failed = Some(e); break; }
        }
    }
    match failed {
        None => Ok(said.join("; ")),
        Some(e) if said.is_empty() => Err(e),
        Some(e) => Err(format!("{e} (done before that: {})", said.join("; ")).into()),
    }
}

/// Tell the server about the read/unread (and receipt keyword) changes the user made here and that are still queued. One login, one
/// SELECT per folder with something to send, one UID STORE per flag and direction, then logout. Nothing queued = no connection at all.
/// Returns how many messages were told. An unreachable server keeps everything queued for the next try. A folder that no longer exists
/// drops its entries; a server that refuses a keyword (no `$MDNSent` allowed) drops that entry instead of asking forever.
pub async fn flush_flags(store: &Store, acct: &Account) -> Res<Flushed> {
    if store.pending_flags(&acct.id)?.is_empty() { return Ok(Flushed::default()); }
    let mut c = connect_checked(store, acct).await?;
    let r = flush_noted(store, &mut c.session, &acct.id).await;
    let _ = c.session.logout().await;
    r
}

/// Does the folder's PERMANENTFLAGS say the server keeps this flag? (`perm`: the keywords it lists, `any`: it also takes new ones, `\\*`.)
/// A server that says nothing is given the benefit of the doubt. Some (Yahoo, Exchange, Gmail, one real server) answer OK to any
/// keyword and forget what they do not list; we still send the standard keyword, the spec's signal, and only tell the user.
pub fn kept_by_server(flag: &str, perm: &[String], any: bool) -> bool {
    flag.starts_with('\\') || any || perm.is_empty() || perm.iter().any(|p| p.eq_ignore_ascii_case(flag))
}

/// What a flush did: how many messages it told the server about, and the keywords the server said it will not keep.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Flushed { pub told: usize, pub not_kept: Vec<String> }

pub async fn flush_on_session<S: Link>(store: &Store, s: &mut Session<S>, account: &str) -> Res<usize> {
    Ok(flush_noted(store, s, account).await?.told)
}

pub async fn flush_noted<S: Link>(store: &Store, s: &mut Session<S>, account: &str) -> Res<Flushed> {
    let mut out = Flushed::default();
    let pending = store.pending_flags(account)?;
    let mut folders: Vec<&str> = pending.iter().map(|p| p.0.as_str()).collect();
    folders.dedup();
    for folder in folders {
        let mine: Vec<&(String, u32, String, bool)> = pending.iter().filter(|p| p.0 == folder).collect();
        let opened = s.select(folder).await;
        let (perm, any): (Vec<String>, bool) = match &opened {
            Ok(mb) => (mb.permanent_flags.iter().filter_map(|f| match f { async_imap::types::Flag::Custom(c) => Some(c.to_string()), _ => None }).collect(),
                       mb.permanent_flags.iter().any(|f| matches!(f, async_imap::types::Flag::MayCreate))),
            Err(_) => (vec![], true),
        };
        if let Err(e) = opened {
            let e: Box<dyn std::error::Error + Send + Sync> = e.into();
            if crate::sync::is_connection_error(&*e) { return Err(e); }
            // the folder is gone (or cannot be opened for writing): nothing to tell it
            for p in &mine { store.clear_pending_flags(account, folder, &p.2, p.3, &[p.1])?; }
            continue;
        }
        let mut groups: Vec<(String, bool)> = mine.iter().map(|p| (p.2.clone(), p.3)).collect();
        groups.sort(); groups.dedup();
        for (flag, on) in groups {
            let uids: Vec<u32> = mine.iter().filter(|p| p.2 == flag && p.3 == on).map(|p| p.1).collect();
            let set = uid_set(&uids);
            if on && !kept_by_server(&flag, &perm, any) && !out.not_kept.contains(&flag) { out.not_kept.push(flag.clone()); }
            let cmd = format!("{}FLAGS.SILENT ({flag})", if on { "+" } else { "-" });
            let sent = match s.uid_store(&set, &cmd).await {
                Ok(stream) => stream.try_collect::<Vec<_>>().await.map(|_| ()),
                Err(e) => Err(e),
            };
            match sent {
                Ok(()) => { store.clear_pending_flags(account, folder, &flag, on, &uids)?; out.told += uids.len(); }
                Err(e) => {
                    let e: Box<dyn std::error::Error + Send + Sync> = e.into();
                    if crate::sync::is_connection_error(&*e) || !flag.starts_with('$') { return Err(e); }
                    if on && !out.not_kept.contains(&flag) { out.not_kept.push(flag.clone()); }
                    store.clear_pending_flags(account, folder, &flag, on, &uids)?; // a keyword the server will not store
                }
            }
        }
        s.close().await.ok();
    }
    Ok(out)
}

/// How many messages the server holds in a folder (read-only), on a fresh connection. `tree`: the folders inside it too.
pub async fn count_on_server(store: &Store, acct: &Account, folder: &str, tree: bool) -> Res<u32> {
    let mut c = connect_checked(store, acct).await?;
    let r = if tree { count_tree(&mut c.session, folder).await } else { count_messages(&mut c.session, folder).await };
    let _ = c.session.logout().await;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_folder_name_is_checked_and_encoded_for_the_server() {
        assert_eq!(child_name(None, ".", "  Taxes ").unwrap(), "Taxes");
        assert_eq!(child_name(Some("Work"), ".", "Plans").unwrap(), "Work.Plans");
        assert_eq!(child_name(Some("Work"), "/", "Q1").unwrap(), "Work/Q1");
        assert_eq!(child_name(None, ".", "ภาษี").unwrap(), utf7_imap::encode_utf7_imap("ภาษี".to_string()), "Thai goes out as modified UTF-7");
        assert!(child_name(None, ".", "ภาษี").unwrap().is_ascii());
        for bad in ["", "   ", "a.b", "a*b", "50%", "a\"b", "tab\there", ".", ".."] { assert!(child_name(None, ".", bad).is_err(), "{bad:?}"); }
        assert!(child_name(None, "/", "a.b").is_ok(), "a dot is fine when the separator is a slash");
        assert!(child_name(None, ".", "inbox").is_err(), "no second Inbox");
        assert!(child_name(Some("Work"), "", "x").is_err(), "a server without a separator has no subfolders");
        assert!(child_name(Some("INBOX"), ".", "inbox").is_ok(), "a folder named inbox below another is fine");
    }

    #[test]
    fn uids_become_short_ranges() {
        assert_eq!(uid_set(&[]), "");
        assert_eq!(uid_set(&[5]), "5");
        assert_eq!(uid_set(&[9, 1, 2, 3, 7, 10, 3]), "1:3,7,9:10");
        let big: Vec<u32> = (1..=50_000).filter(|n| n % 1000 != 0).collect();
        assert!(uid_set(&big).len() < 1000, "50,000 messages still fit in one command");
    }

    #[test]
    fn names_split_at_the_servers_separator() {
        assert_eq!((parent_of("Work.Plans.2024", "."), parent_of("Work", "."), parent_of("a.b", "")), (Some("Work.Plans"), None, None));
        assert_eq!(leaf_of("Work.Plans", "."), "Plans");
        assert_eq!(leaf_of(&utf7_imap::encode_utf7_imap("ภาษี".to_string()), "."), "ภาษี");
    }
}
