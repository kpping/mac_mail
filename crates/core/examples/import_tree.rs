//! Import every mbox under a Thunderbird "Local Folders" tree. Read-only on the source.
use std::{path::{Path, PathBuf}, time::Instant};

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut es: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(|e| e.ok()).collect();
    es.sort_by_key(|e| e.file_name());
    for e in es {
        let p = e.path();
        if p.is_dir() { walk(&p, out) }
        else if p.extension().is_none_or(|x| x != "msf") && p.metadata().map(|m| m.len() > 0).unwrap_or(false) { out.push(p) }
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (root, store_dir) = (Path::new(&a[1]), &a[2]);
    let mut files = Vec::new();
    walk(root, &mut files);
    let store = mail_core::Store::open(store_dir).unwrap();
    store.set_cache_kib(32768).unwrap(); // bulk import: trade memory for speed
    let t0 = Instant::now();
    let (mut tot, mut bytes) = (mail_core::ImportStats::default(), 0u64);
    for (i, f) in files.iter().enumerate() {
        let name = f.strip_prefix(root).unwrap().to_string_lossy().replace(".sbd/", "/");
        let sz = f.metadata().unwrap().len();
        let t = Instant::now();
        let s = store.import_mbox(f.to_str().unwrap(), &name, |_| {}).unwrap();
        bytes += sz;
        tot.seen += s.seen; tot.added += s.added; tot.duplicates += s.duplicates; tot.unparsable += s.unparsable;
        println!("[{}/{}] {:<36} {:>6.0} MB {:>6} msgs (+{} dup {} bad {}) {:.1}s", i + 1, files.len(), name,
            sz as f64 / 1e6, s.seen, s.added, s.duplicates, s.unparsable, t.elapsed().as_secs_f32());
    }
    println!("TOTAL {:?}  {:.1} GB in {:.0}s  store count {}", tot, bytes as f64 / 1e9, t0.elapsed().as_secs_f32(), store.count().unwrap());
}
