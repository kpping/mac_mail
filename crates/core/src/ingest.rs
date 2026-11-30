//! Storing a message in two halves, so the expensive half can run on many cores:
//!
//! * `Files::prepare` is pure CPU and file work with no database: hash, parse, pick the attachment bodies to share, prove the rebuild is
//!   exact, compress, and write the content-addressed files (temp name then rename, so two threads writing the same part are safe).
//!   `Files` is `Send + Sync + Clone`; any number of threads may call it at once.
//! * `Store::commit_prepared` is the database half: one writer, a handful of INSERTs. It must stay on the thread that owns the store.
//!
//! `Store::ingest` is the two halves in a row on one thread and gives exactly the same stored result.
use crate::{headers, Store, INDEX_MAX, INLINE_MAX, PART_MIN};
use mail_parser::MessageParser;
use rusqlite::params;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

/// Where the content-addressed files of a store live.
#[derive(Debug, Clone)]
pub struct Files {
    pub(crate) blobs: PathBuf,
    pub(crate) parts: PathBuf,
    /// How many messages were fully prepared (parsed, compressed, files written) through this store's files. A message the store
    /// already holds is not (see `Prepared::known`).
    pub(crate) prepared: std::sync::Arc<AtomicU64>,
}

/// A message ready to be written: everything computed, nothing in the database yet.
#[derive(Debug)]
pub struct Prepared {
    pub hash: blake3::Hash,
    pub size: usize,
    pub subject: String,
    pub from: String,
    pub date: i64,
    pub mid: String,
    /// Text for the full-text index.
    pub body: String,
    /// Shared attachment bodies: (offset in the skeleton, content hash, size). Their files are already written.
    pub parts: Vec<(usize, blake3::Hash, usize)>,
    /// The compressed skeleton when it is stored in SQLite; None when it went to a file (already written).
    pub inline: Option<Vec<u8>>,
}

impl Prepared {
    /// Stand-in for a message the store already has (same hash): nothing was parsed or written. `commit_prepared` finds the stored one.
    pub fn known(hash: blake3::Hash, size: usize) -> Prepared {
        Prepared { hash, size, subject: String::new(), from: String::new(), date: 0, mid: String::new(), body: String::new(), parts: vec![], inline: None }
    }
}

static TMP: AtomicU64 = AtomicU64::new(0);

/// Write `bytes` to `path` so that a reader never sees half a file and writers on other threads cannot collide.
fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
    let tmp = path.with_extension(format!("tmp{}-{}", std::process::id(), TMP.fetch_add(1, Ordering::Relaxed)));
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

impl Files {
    pub(crate) fn blob_path(&self, hash: &str) -> PathBuf { self.blobs.join(&hash[..2]).join(format!("{}.zst", &hash[2..])) }
    pub(crate) fn part_path(&self, hash: &blake3::Hash) -> PathBuf {
        let h = hash.to_hex();
        self.parts.join(&h[..2]).join(format!("{}.zst", &h[2..]))
    }

    /// Store an attachment body once, by content.
    fn put_part(&self, body: &[u8]) -> Result<blake3::Hash, String> {
        let h = blake3::hash(body);
        let p = self.part_path(&h);
        if !p.exists() { write_atomic(&p, &zstd::encode_all(body, 3).map_err(|e| e.to_string())?)?; }
        Ok(h)
    }

    pub fn prepare(&self, raw: &[u8]) -> Result<Prepared, String> { self.prepare_with_hash(raw, blake3::hash(raw)) }

    /// Parse and compress a message and write its files. Large attachment bodies are split out and shared; the rest is the "skeleton".
    pub fn prepare_with_hash(&self, raw: &[u8], hash: blake3::Hash) -> Result<Prepared, String> {
        self.prepared.fetch_add(1, Ordering::Relaxed);
        let m = MessageParser::default().parse(raw).ok_or("unparsable")?;
        let subject = headers::repair(raw, "subject", m.subject().unwrap_or(""));
        let from = m.from().and_then(|a| a.first()).and_then(|a| a.address()).unwrap_or("").to_string();
        let date = m.date().map(|d| d.to_timestamp()).unwrap_or(0);
        let mid = m.message_id().unwrap_or("").to_string();
        let mut body = m.body_text(0).map(|b| b.into_owned()).unwrap_or_default();
        if body.len() > INDEX_MAX {
            let mut n = INDEX_MAX;
            while !body.is_char_boundary(n) { n -= 1; }
            body.truncate(n);
        }

        // Choose attachment bodies to split out. Sorted, and nested ones (an attached email's own attachments) dropped.
        let mut ranges: Vec<(usize, usize)> = m.attachments()
            .map(|a| (a.raw_body_offset() as usize, a.raw_end_offset() as usize))
            .filter(|&(b, e)| e > b && e <= raw.len() && e - b >= PART_MIN)
            .collect();
        ranges.sort_unstable();
        let mut kept: Vec<(usize, usize)> = Vec::new();
        for (b, e) in ranges {
            if kept.last().is_none_or(|&(_, pe)| b >= pe) { kept.push((b, e)); }
        }
        let mut skeleton = Vec::with_capacity(raw.len());
        let mut splices: Vec<(usize, &[u8])> = Vec::new(); // (offset in skeleton, body)
        let mut pos = 0;
        for &(b, e) in &kept {
            skeleton.extend_from_slice(&raw[pos..b]);
            splices.push((skeleton.len(), &raw[b..e]));
            pos = e;
        }
        skeleton.extend_from_slice(&raw[pos..]);
        // Safety net: prove the rebuild is exact before trusting it; otherwise store the message whole.
        let mut check = Vec::with_capacity(raw.len());
        let mut p = 0;
        for &(off, body) in &splices {
            check.extend_from_slice(&skeleton[p..off]);
            check.extend_from_slice(body);
            p = off;
        }
        check.extend_from_slice(&skeleton[p..]);
        if check != raw {
            skeleton = raw.to_vec();
            splices.clear();
        }

        let mut parts = Vec::with_capacity(splices.len());
        for &(off, b) in &splices { parts.push((off, self.put_part(b)?, b.len())); }

        let z = zstd::encode_all(&skeleton[..], 3).map_err(|e| e.to_string())?;
        let inline = z.len() <= INLINE_MAX;
        if !inline { write_atomic(&self.blob_path(&hash.to_hex()), &z)?; }
        Ok(Prepared { hash, size: raw.len(), subject, from, date, mid, body, parts, inline: inline.then_some(z) })
    }
}

impl Store {
    /// The file side of this store, for threads that must not touch the database.
    pub fn files(&self) -> Files { Files { blobs: self.blobs.clone(), parts: self.parts.clone(), prepared: self.prepared.clone() } }

    /// Messages fully prepared through this store so far (tests prove duplicates are not).
    pub fn prepared_count(&self) -> u64 { self.prepared.load(Ordering::Relaxed) }

    /// Which of these message hashes are already stored.
    pub fn known_hashes(&self, hashes: &[blake3::Hash]) -> Result<std::collections::HashSet<blake3::Hash>, String> {
        let e = |e: rusqlite::Error| e.to_string();
        let mut out = std::collections::HashSet::new();
        for chunk in hashes.chunks(400) {
            let marks = vec!["?"; chunk.len()].join(",");
            let mut st = self.db.prepare_cached(&format!("SELECT hash FROM msg WHERE hash IN ({marks})")).map_err(e)?;
            let rows = st.query_map(rusqlite::params_from_iter(chunk.iter().map(|h| h.as_bytes().to_vec())), |r| r.get::<_, Vec<u8>>(0)).map_err(e)?;
            for r in rows { if let Ok(b) = <[u8; 32]>::try_from(r.map_err(e)?.as_slice()) { out.insert(blake3::Hash::from_bytes(b)); } }
        }
        Ok(out)
    }

    /// Write a prepared message. Returns (id, newly_added); a message already stored (also one written a moment ago from the same batch)
    /// is not stored twice.
    pub fn commit_prepared(&self, p: Prepared, mailbox: &str) -> Result<(i64, bool), String> {
        let e = |e: rusqlite::Error| e.to_string();
        // prepared statements are cached per connection: the SQL is parsed once, not for every message
        if let Ok(id) = self.db.prepare_cached("SELECT id FROM msg WHERE hash=?").map_err(e)?.query_row([p.hash.as_bytes().as_slice()], |r| r.get::<_, i64>(0)) {
            return Ok((id, false));
        }
        for (_, h, size) in &p.parts {
            self.db.prepare_cached("INSERT OR IGNORE INTO part(hash,size) VALUES(?,?)").map_err(e)?.execute(params![h.as_bytes().as_slice(), *size as i64]).map_err(e)?;
        }
        self.db.prepare_cached("INSERT INTO msg(hash,message_id,from_addr,subject,date,mailbox,size,raw) VALUES(?,?,?,?,?,?,?,?)").map_err(e)?
            .execute(params![p.hash.as_bytes().as_slice(), p.mid, p.from, p.subject, p.date, mailbox, p.size as i64, p.inline.as_deref()]).map_err(e)?;
        let id = self.db.last_insert_rowid();
        for (off, h, _) in &p.parts {
            self.db.prepare_cached("INSERT INTO msg_part(msg_id,off,hash) VALUES(?,?,?)").map_err(e)?.execute(params![id, *off as i64, h.as_bytes().as_slice()]).map_err(e)?;
        }
        self.db.prepare_cached("INSERT INTO msg_fts(rowid,subject,body) VALUES(?,?,?)").map_err(e)?.execute(params![id, p.subject, p.body]).map_err(e)?;
        Ok((id, true))
    }

    /// Parse a raw RFC822 message and store + index it. Returns (id, newly_added).
    /// Large attachment bodies are split out and shared; `raw()` rebuilds the original byte for byte.
    pub fn ingest(&self, raw: &[u8], mailbox: &str) -> Result<(i64, bool), String> {
        let hash = blake3::hash(raw);
        if let Ok(id) = self.db.query_row("SELECT id FROM msg WHERE hash=?", [hash.as_bytes().as_slice()], |r| r.get::<_, i64>(0)) {
            return Ok((id, false)); // already stored: skip all the parsing work
        }
        let p = self.files().prepare_with_hash(raw, hash)?;
        self.commit_prepared(p, mailbox)
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// Where does the single writer spend its time? `cargo test --release -p mail-core writer_cost -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn writer_cost_split() {
        let dir = format!("{}/writer-cost-{}", std::env::temp_dir().display(), std::process::id());
        let _ = fs::remove_dir_all(&dir);
        let st = Store::open(&dir).unwrap();
        let files = st.files();
        let msgs: Vec<Vec<u8>> = (0..1500u32).map(|n| {
            let text: String = (0..(40 + n % 90)).map(|k| format!("line {k} of message {n} ข้อความ unique-{n}-{k}\r\n")).collect();
            format!("From: s{n}@x.com\r\nSubject: weighty {n}\r\nMessage-ID: <w{n}@x>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n{text}").into_bytes()
        }).collect();
        let prepared: Vec<Prepared> = msgs.iter().map(|m| files.prepare(m).unwrap()).collect();
        let mut t = [std::time::Duration::ZERO; 4];
        let t0 = std::time::Instant::now();
        st.in_transaction::<_, rusqlite::Error>(|| {
            for p in prepared.into_iter() {
                let a = std::time::Instant::now();
                let _ = st.db.prepare_cached("SELECT id FROM msg WHERE hash=?")?.query_row([p.hash.as_bytes().as_slice()], |r| r.get::<_, i64>(0));
                t[0] += a.elapsed();
                let a = std::time::Instant::now();
                st.db.prepare_cached("INSERT INTO msg(hash,message_id,from_addr,subject,date,mailbox,size,raw) VALUES(?,?,?,?,?,?,?,?)")?
                    .execute(params![p.hash.as_bytes().as_slice(), p.mid, p.from, p.subject, p.date, "bench", p.size as i64, p.inline.as_deref()])?;
                t[1] += a.elapsed();
                let id = st.db.last_insert_rowid();
                let a = std::time::Instant::now();
                st.db.prepare_cached("INSERT INTO msg_fts(rowid,subject,body) VALUES(?,?,?)")?.execute(params![id, p.subject, p.body])?;
                t[2] += a.elapsed();
                let a = std::time::Instant::now();
                st.db.prepare_cached("INSERT OR REPLACE INTO remote(account,folder,uid,msg_id,flags) VALUES(?,?,?,?,?)")?.execute(params!["a", "INBOX", id, id, 0])?;
                t[3] += a.elapsed();
            }
            Ok(())
        }).unwrap();
        let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
        println!("1500 commits in one transaction: {:.0} ms total = dedupe SELECT {:.0} + INSERT msg {:.0} + full-text INSERT {:.0} + remote INSERT {:.0} ms", ms(t0.elapsed()), ms(t[0]), ms(t[1]), ms(t[2]), ms(t[3]));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Does an FTS5 setting make the full-text insert cheaper without changing what search finds? Prints the cost per setting.
    #[test]
    #[ignore]
    fn fts_setting_cost() {
        let msgs: Vec<Vec<u8>> = (0..1500u32).map(|n| {
            let text: String = (0..(40 + n % 90)).map(|k| format!("line {k} of message {n} ข้อความ unique-{n}-{k}\r\n")).collect();
            format!("From: s{n}@x.com\r\nSubject: weighty {n}\r\nMessage-ID: <w{n}@x>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n{text}").into_bytes()
        }).collect();
        for (name, pre) in [("default", ""), ("automerge=0", "INSERT INTO msg_fts(msg_fts,rank) VALUES('automerge',0);"), ("automerge=0 + crisismerge=64", "INSERT INTO msg_fts(msg_fts,rank) VALUES('automerge',0); INSERT INTO msg_fts(msg_fts,rank) VALUES('crisismerge',64);"),
                            ("usermerge=16", "INSERT INTO msg_fts(msg_fts,rank) VALUES('usermerge',16);"), ("cache 64MB", "PRAGMA cache_size=-65536;")] {
            let dir = format!("{}/fts-cost-{}", std::env::temp_dir().display(), std::process::id());
            let _ = fs::remove_dir_all(&dir);
            let st = Store::open(&dir).unwrap();
            if !pre.is_empty() { st.db.execute_batch(pre).unwrap(); }
            let files = st.files();
            let prepared: Vec<Prepared> = msgs.iter().map(|m| files.prepare(m).unwrap()).collect();
            let t0 = std::time::Instant::now();
            st.in_transaction::<_, rusqlite::Error>(|| {
                for (id, p) in prepared.iter().enumerate() { st.db.prepare_cached("INSERT INTO msg_fts(rowid,subject,body) VALUES(?,?,?)")?.execute(params![id as i64 + 1, p.subject, p.body])?; }
                Ok(())
            }).unwrap();
            let insert = t0.elapsed();
            let t1 = std::time::Instant::now();
            let hits = st.db.query_row("SELECT count(*) FROM msg_fts WHERE msg_fts MATCH '\"unique-77-5\"'", [], |r| r.get::<_, i64>(0)).unwrap();
            println!("{name:32} insert {:6.0} ms, one search {:5.1} ms ({hits} hit), db {} KB", insert.as_secs_f64() * 1000.0, t1.elapsed().as_secs_f64() * 1000.0,
                     fs::metadata(format!("{dir}/mail.db")).map(|m| m.len() / 1024).unwrap_or(0));
            let _ = fs::remove_dir_all(&dir);
        }
    }
}
