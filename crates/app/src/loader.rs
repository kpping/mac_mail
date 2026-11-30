//! Background reads for the window. The window thread never runs a query over the message store: it asks a lane here and gets the
//! answer back on the main queue. A lane is one thread with its own SQLite connection (WAL: it reads while the sync engine writes).
//!
//! Latest wins: every request carries a generation. Switching folders quickly makes the older requests obsolete, and a lane skips an
//! obsolete job before running it and the window drops an obsolete answer, so a burst of clicks costs one query, not one per click.
//!
//! Tests and snapshots use `Mode::Inline`: the same code runs on the calling thread so a check can look at the result right away.
//! `MMAIL_ASYNC=1` makes a self-test run through the real threads instead (the check helpers then wait for the answers).
use crate::{sync_bridge::on_main, ui::Controller};
use mail_core::Store;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

/// Which thread a job runs on. Kept apart so reading a big message never delays the folder list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lane { View, Message }

/// "The newest request of this kind" counter. A job is current while `mine == counter`.
#[derive(Clone, Default)]
pub struct Gen(pub Arc<AtomicU64>);
impl Gen {
    /// Start a new request: everything older becomes obsolete.
    pub fn next(&self) -> u64 { self.0.fetch_add(1, Ordering::SeqCst) + 1 }
    pub fn current(&self) -> u64 { self.0.load(Ordering::SeqCst) }
}

type Job = Box<dyn FnOnce(&Store) + Send>;

/// How one lane runs its jobs.
enum Exec {
    /// On the calling thread, on this connection.
    Inline(Store),
    Thread(mpsc::Sender<Job>),
}

pub struct Loader {
    view: Exec,
    message: Exec,
    /// Test runs (`MMAIL_ASYNC`) read messages inline unless this is switched on: most checks look at a message the moment they open it.
    message_threads: Option<mpsc::Sender<Job>>,
    message_on_threads: AtomicBool,
    /// Jobs submitted and not yet applied or dropped (tests wait for zero).
    pub outstanding: Arc<AtomicUsize>,
}

/// How many jobs actually ran their query (obsolete ones are skipped and not counted). Tests compare before and after.
pub static RAN: AtomicUsize = AtomicUsize::new(0);

/// Window-thread time spent applying answers (nanoseconds, total) and the longest single apply: what a read costs the window after it is read.
pub static APPLY_NS: AtomicU64 = AtomicU64::new(0);
pub static APPLY_MAX_NS: AtomicU64 = AtomicU64::new(0);
fn timed_apply<R>(c: &Controller, r: Option<R>, apply: impl FnOnce(&Controller, Option<R>)) {
    let t = std::time::Instant::now();
    apply(c, r);
    let ns = t.elapsed().as_nanos() as u64;
    APPLY_NS.fetch_add(ns, Ordering::Relaxed);
    APPLY_MAX_NS.fetch_max(ns, Ordering::Relaxed);
}

/// Tests set this to make every lane job wait first, proving the window does not wait for the data.
pub static TEST_DELAY_MS: AtomicU64 = AtomicU64::new(0);

fn lane_thread(dir: String, name: &str) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    std::thread::Builder::new().name(name.into()).spawn(move || {
        // a lane that cannot open the store answers nothing; the window then simply shows nothing new
        let Ok(store) = Store::open(&dir) else { return };
        while let Ok(job) = rx.recv() { job(&store); }
    }).expect("cannot start a loader thread");
    tx
}

impl Loader {
    /// Everything inline: tests and snapshots that look at the result right away.
    pub fn inline(dir: &str) -> Self {
        let open = || Store::open(dir).expect("cannot open the mail store");
        Loader { view: Exec::Inline(open()), message: Exec::Inline(open()), message_threads: None, message_on_threads: AtomicBool::new(false), outstanding: Arc::default() }
    }
    /// The real thing: each lane is a thread.
    pub fn threads(dir: &str) -> Self {
        Loader { view: Exec::Thread(lane_thread(dir.into(), "mail-view")), message: Exec::Thread(lane_thread(dir.into(), "mail-message")), message_threads: None, message_on_threads: AtomicBool::new(false), outstanding: Arc::default() }
    }
    /// Test runs through the real list/sidebar threads; messages stay inline until `message_on_threads(true)`.
    pub fn threads_for_test(dir: &str) -> Self {
        let open = || Store::open(dir).expect("cannot open the mail store");
        Loader { view: Exec::Thread(lane_thread(dir.into(), "mail-view")), message: Exec::Inline(open()), message_threads: Some(lane_thread(dir.into(), "mail-message")), message_on_threads: AtomicBool::new(false), outstanding: Arc::default() }
    }
    /// True when the list/sidebar lane runs inline (answers are there when a call returns).
    pub fn is_inline(&self) -> bool { matches!(self.view, Exec::Inline(_)) }
    /// True when message reads are inline.
    pub fn message_is_inline(&self) -> bool { self.exec(Lane::Message).is_none() }
    pub fn message_on_threads(&self, on: bool) { self.message_on_threads.store(on, Ordering::SeqCst); }

    /// The channel of a lane, or None when it runs inline.
    fn exec(&self, lane: Lane) -> Option<&mpsc::Sender<Job>> {
        match (lane, &self.view, &self.message) {
            (Lane::View, Exec::Thread(t), _) => Some(t),
            (Lane::Message, _, Exec::Thread(t)) => Some(t),
            (Lane::Message, _, Exec::Inline(_)) if self.message_on_threads.load(Ordering::SeqCst) => self.message_threads.as_ref(),
            _ => None,
        }
    }
    fn inline_store(&self, lane: Lane) -> &Store {
        match (lane, &self.view, &self.message) { (Lane::View, Exec::Inline(s), _) | (Lane::Message, _, Exec::Inline(s)) => s, _ => unreachable!("not an inline lane") }
    }

    /// Run `work` against the store (on the lane's thread, or inline), unless `gen` has moved on, then run `apply` on the window thread
    /// with the answer (`None` = the request was obsolete and nothing was read). `outstanding` drops only after `apply` has run.
    pub fn submit<R: Send + 'static>(
        &self, ctl: &Controller, lane: Lane, gen: &Gen, mine: u64,
        work: impl FnOnce(&Store) -> R + Send + 'static,
        apply: impl FnOnce(&Controller, Option<R>) + Send + 'static,
    ) {
        self.outstanding.fetch_add(1, Ordering::SeqCst);
        let (g, done) = (gen.clone(), self.outstanding.clone());
        match self.exec(lane) {
            None => {
                let r = (g.current() == mine).then(|| { RAN.fetch_add(1, Ordering::SeqCst); work(self.inline_store(lane)) });
                timed_apply(ctl, r, apply);
                done.fetch_sub(1, Ordering::SeqCst);
            }
            Some(tx) => {
                let job: Job = Box::new(move |store: &Store| {
                    let d = TEST_DELAY_MS.load(Ordering::Relaxed);
                    if d > 0 { std::thread::sleep(Duration::from_millis(d)); }
                    // obsolete before it started: skip the query and say so
                    let r = (g.current() == mine).then(|| { RAN.fetch_add(1, Ordering::SeqCst); work(store) });
                    on_main(move |c| { timed_apply(c, r, apply); done.fetch_sub(1, Ordering::SeqCst); });
                });
                if tx.send(job).is_err() { self.outstanding.fetch_sub(1, Ordering::SeqCst); }
            }
        }
    }
}
