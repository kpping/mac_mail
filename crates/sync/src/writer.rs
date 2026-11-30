//! The thread that writes to the database during a sync. SQLite has one writer; giving it a thread of its own keeps the full-text index
//! inserts (most of the cost of storing a message) off the thread that handles the network for every account.
//!
//! One writer per store folder, started the first time it is needed and stopped when the thread that asked for it ends. It has its own
//! connection (WAL: readers elsewhere are never blocked). Jobs run in the order they were submitted.
use mail_core::Store;
use std::{cell::RefCell, collections::HashMap, path::PathBuf, rc::Rc, sync::mpsc};
use tokio::sync::oneshot;

type Job = Box<dyn FnOnce(&Store) + Send>;

pub struct Writer { tx: mpsc::Sender<Job> }

thread_local! {
    /// Tests make the writer this thread starts slow, to see what the other stages do while it works.
    static SLOW_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub fn slow_writer_for_this_thread(ms: u64) { SLOW_MS.with(|d| d.set(ms)); }

impl Writer {
    fn start(dir: PathBuf) -> Writer {
        let (tx, rx) = mpsc::channel::<Job>();
        let slow = SLOW_MS.with(|d| d.get());
        std::thread::Builder::new().name("mail-writer".into()).spawn(move || {
            let Ok(store) = Store::open(&dir.to_string_lossy()) else { return };
            while let Ok(job) = rx.recv() {
                if slow > 0 { std::thread::sleep(std::time::Duration::from_millis(slow)); }
                job(&store);
            }
        }).expect("cannot start the writer thread");
        Writer { tx }
    }

    /// Queue `f` for the writer thread; the answer arrives on the receiver.
    pub fn submit<R: Send + 'static>(&self, f: impl FnOnce(&Store) -> R + Send + 'static) -> oneshot::Receiver<R> {
        let (done, rx) = oneshot::channel();
        let _ = self.tx.send(Box::new(move |st: &Store| { let _ = done.send(f(st)); }));
        rx
    }
}

thread_local! {
    static WRITERS: RefCell<HashMap<PathBuf, Rc<Writer>>> = RefCell::new(HashMap::new());
}

/// The writer for `store`'s folder (started on first use). When the calling thread ends, its writers end too.
pub fn writer_for(store: &Store) -> Rc<Writer> {
    WRITERS.with(|w| w.borrow_mut().entry(store.dir().to_path_buf()).or_insert_with(|| Rc::new(Writer::start(store.dir().to_path_buf()))).clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn jobs_run_in_order_on_a_thread_of_their_own_with_their_own_connection() {
        let dir = std::env::temp_dir().join(format!("mailsync-writer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = Store::open(dir.to_str().unwrap()).unwrap();
        let w = writer_for(&st);
        let me = std::thread::current().id();
        let a = w.submit(move |s| { s.ingest(b"From: a@x.com\r\nSubject: one\r\n\r\nx\r\n", "t").unwrap(); std::thread::current().id() });
        let b = w.submit(|s| { s.ingest(b"From: a@x.com\r\nSubject: two\r\n\r\ny\r\n", "t").unwrap(); s.count().unwrap() });
        assert_ne!(a.await.unwrap(), me, "not the calling thread");
        assert_eq!(b.await.unwrap(), 2, "the second job saw the first one's write");
        assert_eq!(st.count().unwrap(), 2, "and this connection sees what the writer committed");
        assert!(std::rc::Rc::ptr_eq(&w, &writer_for(&st)), "one writer per store folder");
    }
}
