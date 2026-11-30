//! Import Apple Mail's local `.emlx` files. Read-only on the source.
//!   import_applemail [MAIL_DIR]            dry run: counts per account/mailbox, writes nothing
//!   import_applemail MAIL_DIR STORE_DIR    import into STORE_DIR (use a scratch store first)
//! MAIL_DIR is `~/Library/Mail/V10`. Header-only `.partial.emlx` files are skipped (they have no body) and counted.
//! Account names come from `~/Library/Accounts/Accounts4.sqlite` (opened read-only, immutable).
use std::{collections::BTreeMap, path::{Path, PathBuf}};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut es: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    es.sort_by_key(|e| e.file_name());
    for e in es {
        let p = e.path();
        if p.is_dir() { walk(&p, out) } else if p.extension().is_some_and(|x| x == "emlx") { out.push(p) }
    }
}

fn account_names(home: &str) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    let uri = format!("file:{home}/Library/Accounts/Accounts4.sqlite?immutable=1");
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI;
    if let Ok(db) = rusqlite::Connection::open_with_flags(uri, flags) {
        if let Ok(mut q) = db.prepare("SELECT ZIDENTIFIER, ZACCOUNTDESCRIPTION, ZUSERNAME FROM ZACCOUNT") {
            let rows = q.query_map([], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?)));
            for (id, desc, user) in rows.into_iter().flatten().flatten() {
                if let Some(id) = id { m.insert(id, desc.filter(|d| !d.is_empty()).or(user).unwrap_or_else(|| "unnamed".into())); }
            }
        }
    }
    m
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let home = std::env::var("HOME").unwrap();
    let root = PathBuf::from(a.get(1).cloned().unwrap_or(format!("{home}/Library/Mail/V10")));
    let store = a.get(2).map(|d| mail_core::Store::open(d).unwrap());
    let names = account_names(&home);
    let mut files = Vec::new();
    walk(&root, &mut files);

    // per "account / mailbox": (full, partial, bad, added, dup)
    let mut per: BTreeMap<String, [u64; 5]> = BTreeMap::new();
    for f in &files {
        let rel = f.strip_prefix(&root).unwrap();
        let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
        let acct = names.get(&parts[0]).cloned().unwrap_or_else(|| parts[0].chars().take(8).collect());
        let boxes: Vec<&str> = parts[1..].iter().filter_map(|p| p.strip_suffix(".mbox")).collect();
        let mailbox = format!("AppleMail/{acct}/{}", boxes.join("/"));
        let e = per.entry(mailbox.clone()).or_default();
        if f.to_string_lossy().ends_with(".partial.emlx") { e[1] += 1; continue; }
        let Some(em) = std::fs::read(f).ok().and_then(|d| { let d2 = d; mail_core::emlx::parse(&d2).map(|x| x.message.to_vec()) }) else { e[2] += 1; continue };
        e[0] += 1;
        if let Some(st) = &store {
            match st.ingest(&em, &mailbox) { Ok((_, true)) => e[3] += 1, Ok(_) => e[4] += 1, Err(_) => { e[0] -= 1; e[2] += 1 } }
        }
    }
    println!("{:<60} {:>6} {:>8} {:>5} {:>6} {:>5}", "mailbox", "full", "partial", "bad", "added", "dup");
    let mut t = [0u64; 5];
    for (k, v) in &per { println!("{k:<60} {:>6} {:>8} {:>5} {:>6} {:>5}", v[0], v[1], v[2], v[3], v[4]); for i in 0..5 { t[i] += v[i]; } }
    println!("{:<60} {:>6} {:>8} {:>5} {:>6} {:>5}", "TOTAL", t[0], t[1], t[2], t[3], t[4]);
    if store.is_none() { println!("(dry run: nothing written)"); }
}
