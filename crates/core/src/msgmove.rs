//! Moving and deleting messages: what to ask each server to do (a `Plan`), and what the local store does once the server said yes.
//! Nothing here talks to a server. A message may have several server copies (labels, Gmail's All Mail): an action applies to ONE copy of
//! it per account, the one in the folder being looked at (`prefer`), else the first one found, the Inbox before the rest.
use crate::sidebar::Role;
use crate::Store;
use rusqlite::params;
use std::collections::BTreeMap;

/// Where messages go.
#[derive(Clone, Debug, PartialEq)]
pub enum Dest { Folder { account: String, folder: String }, Role(Role) }

/// Move these UIDs of `from` to `to`, in one account.
#[derive(Clone, Debug, PartialEq)]
pub struct MovePart { pub account: String, pub from: String, pub to: String, pub uids: Vec<u32> }
/// Delete these UIDs of `folder` for good.
#[derive(Clone, Debug, PartialEq)]
pub struct PurgePart { pub account: String, pub folder: String, pub uids: Vec<u32> }

/// What the user asked for.
#[derive(Clone, Debug, PartialEq)]
pub enum Op { Delete, Move(Dest) }

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub moves: Vec<MovePart>,
    pub purges: Vec<PurgePart>,
    /// Messages nothing can be done with, and why (no such folder, other account, no server copy).
    pub skipped: Vec<String>,
    /// Accounts that have no folder for the role asked for (Junk, Archive), and where the user has not said "do not ask": the window offers
    /// to use an existing folder or create one.
    pub missing: Vec<(String, Role)>,
}

impl Plan {
    pub fn move_count(&self) -> usize { self.moves.iter().map(|m| m.uids.len()).sum() }
    pub fn purge_count(&self) -> usize { self.purges.iter().map(|m| m.uids.len()).sum() }
    pub fn is_empty(&self) -> bool { self.moves.is_empty() && self.purges.is_empty() }
    pub fn has_work_or_question(&self) -> bool { !self.is_empty() || !self.missing.is_empty() }
}

impl Store {
    /// For each message, its chosen server copy per account: (account, folder, uid).
    fn chosen_copies(&self, ids: &[i64], prefer: Option<(&str, &str)>) -> rusqlite::Result<(Vec<(String, String, u32)>, usize)> {
        let mut out = Vec::new();
        let mut none = 0;
        for id in ids {
            let copies = self.remote_copies(*id)?;
            if copies.is_empty() { none += 1; continue; }
            let mut per: BTreeMap<String, (String, u32)> = BTreeMap::new();
            for (a, f, u, _) in copies {
                let better = match per.get(&a) {
                    None => true,
                    Some((pf, _)) => {
                        let hit = |x: &str| prefer.is_some_and(|p| p.0 == a && p.1 == x);
                        (hit(&f) && !hit(pf)) || (!hit(pf) && f.eq_ignore_ascii_case("INBOX") && !pf.eq_ignore_ascii_case("INBOX"))
                    }
                };
                if better { per.insert(a, (f, u)); }
            }
            for (a, (f, u)) in per { out.push((a, f, u)); }
        }
        Ok((out, none))
    }

    fn group(items: Vec<(String, String, u32)>) -> BTreeMap<(String, String), Vec<u32>> {
        let mut g: BTreeMap<(String, String), Vec<u32>> = BTreeMap::new();
        for (a, f, u) in items { g.entry((a, f)).or_default().push(u); }
        for v in g.values_mut() { v.sort_unstable(); v.dedup(); }
        g
    }

    fn role_name(&self, account: &str, role: Role) -> rusqlite::Result<Option<String>> {
        Ok(self.role_folders()?.get(&role).and_then(|v| v.iter().find(|(a, _)| a == account).map(|(_, f)| f.clone())))
    }

    pub fn plan(&self, ids: &[i64], prefer: Option<(&str, &str)>, op: &Op) -> rusqlite::Result<Plan> {
        match op { Op::Delete => self.plan_delete(ids, prefer), Op::Move(d) => self.plan_move(ids, prefer, d) }
    }

    /// Move messages to a folder (or to the account's Archive, Junk, Trash). A copy already there is left alone; a copy in another account
    /// than the destination's cannot move (IMAP cannot move between servers) and is reported.
    pub fn plan_move(&self, ids: &[i64], prefer: Option<(&str, &str)>, dest: &Dest) -> rusqlite::Result<Plan> {
        let (copies, none) = self.chosen_copies(ids, prefer)?;
        let mut plan = Plan::default();
        if none > 0 { plan.skipped.push(format!("{none} message(s) have no copy on a server")); }
        let mut other_account = 0;
        let mut no_folder: Vec<String> = Vec::new();
        let roles = self.role_folders()?;
        for ((account, from), uids) in Self::group(copies) {
            let to = match dest {
                Dest::Folder { account: a, folder } => if *a == account { Some(folder.clone()) } else { other_account += uids.len(); continue },
                Dest::Role(r) => {
                    let of = |role: Role| roles.get(&role).and_then(|v| v.iter().find(|(a, _)| *a == account).map(|(_, f)| f.clone()));
                    // Gmail has no Archive folder: archiving is leaving the inbox, and the message stays in All Mail
                    of(*r).or_else(|| if *r == Role::Archive { of(Role::AllMail) } else { None })
                }
            };
            match to {
                Some(to) if to == from => {}
                Some(to) => plan.moves.push(MovePart { account, from, to, uids }),
                None => no_folder.push(account),
            }
        }
        if other_account > 0 { plan.skipped.push(format!("{other_account} message(s) are in another account than that folder")); }
        for a in no_folder {
            match dest {
                Dest::Role(r @ (Role::Junk | Role::Archive)) if !self.role_skipped(&a, *r)? => plan.missing.push((a.clone(), *r)),
                Dest::Role(Role::Junk | Role::Archive) => continue, // the user chose not to be asked: nothing to move, nothing to say
                _ => {}
            }
            plan.skipped.push(format!("account {a} has no such folder"));
        }
        Ok(plan)
    }

    /// Delete messages: into the account's Trash, or for good when they already are in Trash (or the account has none). The permanent ones
    /// are in `purges`; the caller must ask the user, naming `purge_count()`, before it runs them.
    pub fn plan_delete(&self, ids: &[i64], prefer: Option<(&str, &str)>) -> rusqlite::Result<Plan> {
        let (copies, none) = self.chosen_copies(ids, prefer)?;
        let mut plan = Plan::default();
        if none > 0 { plan.skipped.push(format!("{none} message(s) have no copy on a server")); }
        for ((account, folder), uids) in Self::group(copies) {
            match self.role_name(&account, Role::Trash)? {
                Some(trash) if trash != folder => plan.moves.push(MovePart { account, from: folder, to: trash, uids }),
                _ => plan.purges.push(PurgePart { account, folder, uids }),
            }
        }
        Ok(plan)
    }

    /// The server moved these messages: they are no longer in `folder`. The messages stay on this Mac (the next sync of the destination
    /// links them to their new place).
    pub fn unlink_copies(&self, account: &str, folder: &str, uids: &[u32]) -> rusqlite::Result<()> {
        self.remove_remote(account, folder, uids)?;
        let mut st = self.db.prepare("DELETE FROM pending_flag WHERE account=?1 AND folder=?2 AND uid=?3")?;
        for u in uids { st.execute(params![account, folder, u])?; }
        Ok(())
    }

    /// The server deleted these messages for good at the user's request: forget the copies, and remove each message from this Mac when
    /// nothing else (another server copy, the outbox) still holds it. Returns how many messages were removed.
    pub fn delete_copies(&self, account: &str, folder: &str, uids: &[u32]) -> Result<usize, String> {
        let e = |e: rusqlite::Error| e.to_string();
        let mut ids = Vec::new();
        for u in uids {
            if let Ok(id) = self.db.query_row("SELECT msg_id FROM remote WHERE account=?1 AND folder=?2 AND uid=?3", params![account, folder, u], |r| r.get::<_, i64>(0)) { ids.push(id); }
        }
        self.unlink_copies(account, folder, uids).map_err(e)?;
        let mut removed = 0;
        for id in ids {
            let elsewhere: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM remote WHERE msg_id=?1) OR EXISTS(SELECT 1 FROM outbox WHERE msg_id=?1)", [id], |r| r.get(0)).map_err(e)?;
            if !elsewhere { self.delete_message(id)?; removed += 1; }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::ListedFolder;
    use std::fs;

    fn store(n: &str) -> Store {
        let p = std::env::temp_dir().join(format!("mailcore-mv-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        let st = Store::open(p.to_str().unwrap()).unwrap();
        for a in ["a", "b"] {
            st.set_listed_folders(a, &[ListedFolder::new("INBOX", Some("/"), Vec::<String>::new()), ListedFolder::new("Trash", Some("/"), ["\\Trash"]),
                ListedFolder::new("Archive", Some("/"), ["\\Archive"]), ListedFolder::new("Work", Some("/"), Vec::<String>::new())]).unwrap();
        }
        st
    }
    fn put(st: &Store, n: u32, acct: &str, folder: &str) -> i64 {
        let raw = format!("From: a@x.com\r\nSubject: s{n}\r\nMessage-ID: <mv{n}@x>\r\n\r\nbody {n}\r\n");
        let id = st.ingest(raw.as_bytes(), folder).unwrap().0;
        st.record_remote(acct, folder, n, id, 0).unwrap();
        id
    }

    #[test]
    fn a_move_asks_the_right_server_for_the_right_uids_and_leaves_what_cannot_move() {
        let st = store("plan");
        let (m1, m2, m3) = (put(&st, 1, "a", "INBOX"), put(&st, 2, "a", "INBOX"), put(&st, 3, "b", "INBOX"));
        let work = Dest::Folder { account: "a".into(), folder: "Work".into() };
        let p = st.plan_move(&[m1, m2, m3], None, &work).unwrap();
        assert_eq!(p.moves, [MovePart { account: "a".into(), from: "INBOX".into(), to: "Work".into(), uids: vec![1, 2] }]);
        assert_eq!(p.skipped.len(), 1, "the message of the other account cannot go to a's folder: {:?}", p.skipped);
        // a role resolves per account; a message already in the destination is left alone
        let p = st.plan_move(&[m1, m3], None, &Dest::Role(Role::Archive)).unwrap();
        assert_eq!(p.moves.len(), 2);
        assert!(p.moves.iter().all(|m| m.to == "Archive"));
        let p = st.plan_move(&[put(&st, 8, "a", "Work")], None, &Dest::Role(Role::Inbox)).unwrap();
        assert_eq!(p.moves.len(), 1, "Not Junk goes back to the inbox: {p:?}");
        assert_eq!(p.moves[0].to, "INBOX");
        let p = st.plan_move(&[put(&st, 9, "a", "Archive")], None, &Dest::Role(Role::Archive)).unwrap();
        assert!(p.is_empty() && p.skipped.is_empty());
        // a role the account does not have
        let st2 = store("plan2");
        st2.set_listed_folders("a", &[ListedFolder::new("INBOX", Some("/"), Vec::<String>::new())]).unwrap();
        let m = put(&st2, 1, "a", "INBOX");
        let p = st2.plan_move(&[m], None, &Dest::Role(Role::Archive)).unwrap();
        assert!(p.is_empty() && p.skipped.len() == 1);
    }

    #[test]
    fn archive_falls_back_to_all_mail_and_a_missing_role_is_a_question_unless_the_user_said_not_to_ask() {
        let st = store("fallback");
        st.set_listed_folders("a", &[ListedFolder::new("INBOX", Some("/"), Vec::<String>::new()), ListedFolder::new("[Gmail]/All Mail", Some("/"), ["\\All"])]).unwrap();
        let m = put(&st, 1, "a", "INBOX");
        let p = st.plan_move(&[m], None, &Dest::Role(Role::Archive)).unwrap();
        assert_eq!(p.moves.len(), 1, "{p:?}");
        assert_eq!(p.moves[0].to, "[Gmail]/All Mail");
        assert!(p.missing.is_empty());
        // no Junk folder: a question, once
        let p = st.plan_move(&[m], None, &Dest::Role(Role::Junk)).unwrap();
        assert_eq!((p.moves.len(), p.missing.clone()), (0, vec![("a".to_string(), Role::Junk)]));
        assert!(p.has_work_or_question());
        st.skip_role("a", Role::Junk).unwrap();
        let p = st.plan_move(&[m], None, &Dest::Role(Role::Junk)).unwrap();
        assert!(p.missing.is_empty() && p.skipped.is_empty() && !p.has_work_or_question(), "told not to ask: silent: {p:?}");
        // a folder given the role ends the skip
        st.set_folder_role("a", "[Gmail]/All Mail", Some(Role::Junk)).unwrap();
        assert!(!st.role_skipped("a", Role::Junk).unwrap());
        // Trash and others are never questions
        let p = st.plan_move(&[m], None, &Dest::Role(Role::Trash)).unwrap();
        assert!(p.missing.is_empty());
    }

    #[test]
    fn deleting_goes_to_trash_and_only_what_is_in_trash_or_has_no_trash_is_permanent() {
        let st = store("del");
        let (m1, m2) = (put(&st, 1, "a", "INBOX"), put(&st, 2, "a", "Trash"));
        let p = st.plan_delete(&[m1, m2], None).unwrap();
        assert_eq!(p.moves, [MovePart { account: "a".into(), from: "INBOX".into(), to: "Trash".into(), uids: vec![1] }]);
        assert_eq!(p.purges, [PurgePart { account: "a".into(), folder: "Trash".into(), uids: vec![2] }]);
        assert_eq!((p.move_count(), p.purge_count()), (1, 1));
        // an account without a Trash folder: for good
        let st = store("del2");
        st.set_listed_folders("a", &[ListedFolder::new("INBOX", Some("/"), Vec::<String>::new())]).unwrap();
        let m = put(&st, 1, "a", "INBOX");
        assert_eq!(st.plan_delete(&[m], None).unwrap().purge_count(), 1);
        // a message in two folders: the copy being looked at is the one that goes
        let st = store("del3");
        let m = put(&st, 1, "a", "INBOX");
        st.record_remote("a", "Work", 5, m, 0).unwrap();
        let p = st.plan_delete(&[m], Some(("a", "Work"))).unwrap();
        assert_eq!(p.moves[0].from, "Work");
        let p = st.plan_delete(&[m], None).unwrap();
        assert_eq!(p.moves[0].from, "INBOX", "without a hint the Inbox copy");
    }

    #[test]
    fn after_a_move_the_message_stays_here_and_after_a_delete_it_goes_unless_a_copy_remains() {
        let st = store("local");
        let (m1, m2) = (put(&st, 1, "a", "INBOX"), put(&st, 2, "a", "INBOX"));
        st.record_remote("a", "Work", 8, m2, 0).unwrap();
        st.set_seen(m1, true).unwrap();
        st.unlink_copies("a", "INBOX", &[1]).unwrap();
        assert!(st.raw(m1).is_ok(), "a moved message is kept");
        assert!(st.remote_copies(m1).unwrap().is_empty());
        assert!(st.pending_flags("a").unwrap().is_empty(), "nothing to tell about a UID that is gone");
        assert_eq!(st.delete_copies("a", "INBOX", &[2]).unwrap(), 0, "another server copy remains");
        assert!(st.raw(m2).is_ok());
        assert_eq!(st.delete_copies("a", "Work", &[8]).unwrap(), 1);
        assert!(st.raw(m2).is_err(), "deleted for good: gone here too");
    }
}
