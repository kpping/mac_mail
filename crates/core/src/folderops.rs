//! What the local store does after a folder action succeeded on the server (mark all read, rename, delete, empty).
//! Nothing here talks to a server: the sync crate performs the action first and calls these only when the server said yes.
//! Messages are removed from this Mac only when the user asked for the deletion (see CLAUDE.md), and only the ones this
//! folder's sync stored: a copy that came from an imported archive stays.
use crate::{Store, SEEN};
use rusqlite::params;
use std::fs;

impl Store {
    /// Every message of the folder is now read (the server accepted `\Seen`). Returns how many changed.
    pub fn mark_folder_read_local(&self, account: &str, folder: &str) -> rusqlite::Result<usize> {
        self.db.execute("UPDATE remote SET flags=flags|?3 WHERE account=?1 AND folder=?2 AND (flags & ?3)=0", params![account, folder, SEEN])
    }

    /// The server renamed `from` to `to` (and, by the IMAP rule, every folder below it: `from<delim>x` -> `to<delim>x`).
    /// Messages, sync progress, the folder list and the user's own choices follow the new names.
    pub fn rename_folder_local(&self, account: &str, from: &str, to: &str, delim: &str) -> rusqlite::Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let below = if delim.is_empty() { None } else { Some(format!("{from}{delim}")) };
        // (old name, new name) for the folder and everything below it
        let mut names: Vec<(String, String)> = vec![(from.to_string(), to.to_string())];
        if let Some(prefix) = &below {
            let mut st = tx.prepare("SELECT name FROM folder WHERE account=?1 UNION SELECT folder FROM remote WHERE account=?1 UNION SELECT folder FROM folder_state WHERE account=?1")?;
            let all: Vec<String> = st.query_map([account], |r| r.get(0))?.collect::<Result<_, _>>()?;
            for n in all { if let Some(rest) = n.strip_prefix(prefix.as_str()) { names.push((n.clone(), format!("{to}{delim}{rest}"))); } }
        }
        names.sort();
        names.dedup();
        for (old, new) in &names {
            for (table, col) in [("remote", "folder"), ("folder_state", "folder"), ("folder", "name"), ("folder_pref", "name"), ("folder_role", "name")] {
                tx.execute(&format!("UPDATE OR REPLACE {table} SET {col}=?3 WHERE account=?1 AND {col}=?2"), params![account, old, new])?;
            }
        }
        tx.commit()
    }

    /// The server deleted (or emptied) a folder at the user's request: forget where its messages were and remove the ones this
    /// folder's sync stored and that live nowhere else. `display` is the folder's readable name (what the sync stored as the
    /// message's `mailbox`). Returns how many messages were removed from this Mac.
    pub fn forget_folder_mail(&self, account: &str, folder: &str, display: &str) -> Result<usize, String> {
        let e = |e: rusqlite::Error| e.to_string();
        let ids: Vec<i64> = {
            let mut st = self.db.prepare("SELECT DISTINCT msg_id FROM remote WHERE account=?1 AND folder=?2").map_err(e)?;
            let rows = st.query_map(params![account, folder], |r| r.get(0)).map_err(e)?.collect::<Result<Vec<i64>, _>>().map_err(e)?;
            rows
        };
        self.db.execute("DELETE FROM remote WHERE account=?1 AND folder=?2", params![account, folder]).map_err(e)?;
        self.db.execute("DELETE FROM folder_state WHERE account=?1 AND folder=?2", params![account, folder]).map_err(e)?;
        let mut removed = 0;
        for id in ids {
            let elsewhere: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM remote WHERE msg_id=?1) OR EXISTS(SELECT 1 FROM outbox WHERE msg_id=?1)", [id], |r| r.get(0)).map_err(e)?;
            let mine: bool = self.db.query_row("SELECT mailbox=?2 FROM msg WHERE id=?1", params![id, display], |r| r.get(0)).unwrap_or(false);
            if !elsewhere && mine { self.delete_message(id)?; removed += 1; }
        }
        Ok(removed)
    }

    /// The folder is gone: its list entry and the user's choices for it and for what was below it.
    pub fn forget_folder_entry(&self, account: &str, folder: &str) -> rusqlite::Result<()> {
        for (table, col) in [("folder", "name"), ("folder_pref", "name"), ("folder_role", "name")] {
            self.db.execute(&format!("DELETE FROM {table} WHERE account=?1 AND {col}=?2"), params![account, folder])?;
        }
        Ok(())
    }

    /// Remove one message completely: its row, search entry, splice points, and the stored files nothing else uses.
    pub(crate) fn delete_message(&self, id: i64) -> Result<(), String> {
        let e = |e: rusqlite::Error| e.to_string();
        let (hash, inline): (Vec<u8>, bool) = self.db.query_row("SELECT hash, raw IS NOT NULL FROM msg WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
        let parts: Vec<Vec<u8>> = {
            let mut st = self.db.prepare("SELECT hash FROM msg_part WHERE msg_id=?1").map_err(e)?;
            let rows = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<Vec<Vec<u8>>, _>>().map_err(e)?;
            rows
        };
        self.db.execute("DELETE FROM msg_fts WHERE rowid=?1", [id]).map_err(e)?;
        self.db.execute("DELETE FROM msg_part WHERE msg_id=?1", [id]).map_err(e)?;
        self.db.execute("DELETE FROM msg WHERE id=?1", [id]).map_err(e)?;
        if !inline {
            if let Ok(h) = <[u8; 32]>::try_from(hash.as_slice()) { let _ = fs::remove_file(self.blob_path(&blake3::Hash::from_bytes(h).to_hex())); }
        }
        for p in parts {
            let used: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM msg_part WHERE hash=?1)", [&p], |r| r.get(0)).map_err(e)?;
            if used { continue; }
            self.db.execute("DELETE FROM part WHERE hash=?1", [&p]).map_err(e)?;
            if let Ok(h) = <[u8; 32]>::try_from(p.as_slice()) { let _ = fs::remove_file(self.part_path(&blake3::Hash::from_bytes(h))); }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar::{FolderPref, ListedFolder, Role};
    use std::collections::HashMap;

    fn store(n: &str) -> Store {
        let p = std::env::temp_dir().join(format!("mailcore-fops-{n}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        Store::open(p.to_str().unwrap()).unwrap()
    }
    fn put(st: &Store, n: u32, acct: &str, folder: &str, mailbox: &str, flags: u8) -> i64 {
        let raw = format!("From: a@x.com\r\nSubject: s{n}\r\nMessage-ID: <f{n}@x>\r\n\r\nbody {n}\r\n");
        let id = st.ingest(raw.as_bytes(), mailbox).unwrap().0;
        st.record_remote(acct, folder, n, id, flags).unwrap();
        id
    }
    fn exists(st: &Store, id: i64) -> bool { st.raw(id).is_ok() }

    #[test]
    fn marking_read_sets_seen_on_every_message_of_that_folder_only() {
        let st = store("read");
        put(&st, 1, "a", "Work", "Work", 0);
        put(&st, 2, "a", "Work", "Work", 0);
        put(&st, 3, "a", "Other", "Other", 0);
        assert_eq!(st.mark_folder_read_local("a", "Work").unwrap(), 2);
        assert_eq!((st.flags_of("a", "Work", 1).unwrap(), st.flags_of("a", "Other", 3).unwrap()), (Some(SEEN), Some(0)));
        assert_eq!(st.mark_folder_read_local("a", "Work").unwrap(), 0, "nothing left to change");
    }

    #[test]
    fn a_rename_moves_the_folder_what_is_below_it_and_the_users_choices() {
        let st = store("rename");
        st.set_listed_folders("a", &[ListedFolder::new("Work", Some("."), Vec::<String>::new()), ListedFolder::new("Work.Plans", Some("."), Vec::<String>::new()), ListedFolder::new("Workshop", Some("."), Vec::<String>::new())]).unwrap();
        let (m1, m2, m3) = (put(&st, 1, "a", "Work", "Work", 0), put(&st, 2, "a", "Work.Plans", "Work.Plans", 0), put(&st, 3, "a", "Workshop", "Workshop", 0));
        st.set_folder_state("a", "Work", 7, 1).unwrap();
        st.set_folder_state("a", "Work.Plans", 8, 2).unwrap();
        st.set_folder_prefs("a", &HashMap::from([("Work.Plans".to_string(), FolderPref { show: false, ..Default::default() })])).unwrap();
        st.set_folder_role("a", "Work", Some(Role::Archive)).unwrap();
        st.rename_folder_local("a", "Work", "Jobs", ".").unwrap();
        let names: Vec<String> = st.listed_folders("a").unwrap().into_iter().map(|f| f.name).collect();
        assert!(names.contains(&"Jobs".to_string()) && names.contains(&"Jobs.Plans".to_string()) && names.contains(&"Workshop".to_string()), "{names:?}");
        assert!(!names.contains(&"Work".to_string()) && !names.contains(&"Work.Plans".to_string()));
        assert_eq!((st.folder_state("a", "Jobs").unwrap(), st.folder_state("a", "Jobs.Plans").unwrap()), (Some((7, 1)), Some((8, 2))));
        assert!(st.flags_of("a", "Jobs", 1).unwrap().is_some() && st.flags_of("a", "Jobs.Plans", 2).unwrap().is_some() && st.flags_of("a", "Workshop", 3).unwrap().is_some(), "a sibling that only starts with the same letters is untouched");
        assert!(!st.folder_prefs("a").unwrap()["Jobs.Plans"].show, "the user's choice moved with the folder");
        assert_eq!(st.all_roles().unwrap()["a"]["Jobs"], Role::Archive);
        assert!(exists(&st, m1) && exists(&st, m2) && exists(&st, m3), "a rename never touches a message");
    }

    #[test]
    fn deleting_a_folder_removes_its_own_mail_but_keeps_what_lives_elsewhere() {
        let st = store("forget");
        let only = put(&st, 1, "a", "Gone", "Gone", SEEN);
        let also = put(&st, 2, "a", "Gone", "Gone", SEEN);
        st.record_remote("a", "Kept", 9, also, 0).unwrap();                        // a second copy (a label) elsewhere
        let imported = put(&st, 3, "a", "Gone", "Thunderbird/Old", SEEN);           // first stored by an import
        assert_eq!(st.forget_folder_mail("a", "Gone", "Gone").unwrap(), 1);
        assert!(!exists(&st, only), "its own mail is gone from this Mac");
        assert!(exists(&st, also), "still in another folder");
        assert!(exists(&st, imported), "an imported copy is never removed by a server folder action");
        assert!(st.search("body").unwrap().iter().all(|h| h.id != only), "and from the search index");
        assert!(st.flags_of("a", "Gone", 1).unwrap().is_none() && st.flags_of("a", "Gone", 3).unwrap().is_none());
    }

    #[test]
    fn a_large_attachment_file_goes_with_its_last_message() {
        let st = store("files");
        let big = vec![b'A'; 200_000];
        let raw = [b"From: a@x.com\r\nSubject: big\r\nMessage-ID: <big@x>\r\nMIME-Version: 1.0\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\n".as_slice(), &base64_of(&big)].concat();
        let id = st.ingest(&raw, "Gone").unwrap().0;
        st.record_remote("a", "Gone", 1, id, 0).unwrap();
        let before = file_count(&st);
        assert!(before > 0, "the attachment is stored as a file");
        assert_eq!(st.forget_folder_mail("a", "Gone", "Gone").unwrap(), 1);
        assert_eq!(file_count(&st), 0, "no orphan file is left behind");
    }
    fn file_count(st: &Store) -> usize {
        fn walk(p: &std::path::Path) -> usize { fs::read_dir(p).map(|d| d.flatten().map(|e| if e.path().is_dir() { walk(&e.path()) } else { 1 }).sum()).unwrap_or(0) }
        walk(&st.dir().join("parts")) + walk(&st.dir().join("blobs"))
    }
    fn base64_of(b: &[u8]) -> Vec<u8> {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = Vec::new();
        for (i, c) in b.chunks(3).enumerate() {
            let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
            for k in 0..4 { out.push(if k <= c.len() { A[(n >> (18 - 6 * k) & 63) as usize] } else { b'=' }); }
            if i % 19 == 18 { out.extend_from_slice(b"\r\n"); }
        }
        out.extend_from_slice(b"\r\n");
        out
    }
}
