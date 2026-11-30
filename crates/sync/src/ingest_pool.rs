//! The worker pool that prepares messages (hash, parse, compress, write files) so the sync thread does not.
//!
//! One pool for the whole process, shared by every account: a first sync of seventeen accounts would otherwise start seventeen sets of
//! threads. Workers run at utility priority (macOS efficiency cores), their number is capped at the hardware, and work comes through a
//! queue the callers keep short (see the memory budget in `sync.rs`), so neither threads nor memory grow with the number of accounts.
//!
//! Results come back as they finish, tagged with the item's position; the caller puts them in order and writes them on its own thread,
//! because the database has one writer.
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

type Task = Box<dyn FnOnce() + Send>;

pub struct Pool {
    tx: Option<mpsc::Sender<Task>>,
    threads: usize,
    gate: Arc<Gate>,
}

/// Low Power Mode: only worker 0 takes work; the others wait here (no wake-ups) until it is switched off.
struct Gate { low: std::sync::atomic::AtomicBool, lock: Mutex<()>, cv: std::sync::Condvar }

/// How many workers: `MMAIL_INGEST_THREADS` if set (0 = prepare on the calling thread), else one fewer than the cores, at most 8.
pub fn default_threads() -> usize {
    if let Some(n) = std::env::var("MMAIL_INGEST_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) { return n.min(32); }
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).saturating_sub(1).clamp(1, 8)
}

#[cfg(target_os = "macos")]
fn low_priority() {
    // QOS_CLASS_UTILITY: long-running work the user is not waiting on tick by tick; the system prefers the efficiency cores for it.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0); }
}
#[cfg(not(target_os = "macos"))]
fn low_priority() {}

impl Pool {
    pub fn new(threads: usize) -> Pool {
        let gate = Arc::new(Gate { low: Default::default(), lock: Mutex::new(()), cv: std::sync::Condvar::new() });
        if threads == 0 { return Pool { tx: None, threads: 0, gate }; }
        let (tx, rx) = mpsc::channel::<Task>();
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..threads {
            let (rx, gate) = (rx.clone(), gate.clone());
            std::thread::Builder::new().name(format!("mail-ingest-{i}")).spawn(move || {
                low_priority();
                loop {
                    if i >= 1 {
                        let mut g = gate.lock.lock().unwrap();
                        while gate.low.load(std::sync::atomic::Ordering::SeqCst) { g = gate.cv.wait(g).unwrap(); }
                    }
                    let task = { let g = rx.lock().unwrap(); g.recv() };
                    match task { Ok(t) => t(), Err(_) => break } // the pool was dropped
                }
            }).expect("cannot start an ingest thread");
        }
        Pool { tx: Some(tx), threads, gate }
    }

    /// Low Power Mode on or off: on, one worker does all the work (the others sleep until it is off); a task already running finishes.
    pub fn set_low_power(&self, on: bool) {
        let _g = self.gate.lock.lock().unwrap();
        self.gate.low.store(on, std::sync::atomic::Ordering::SeqCst);
        self.gate.cv.notify_all();
    }

    pub fn threads(&self) -> usize { self.threads }

    /// Run `f` on each of `0..n` on the workers. Returns at once; results arrive on the receiver as `(index, result)` in completion
    /// order. With no workers `f` runs here, before this returns.
    pub fn map<R: Send + 'static>(&self, n: usize, f: Arc<dyn Fn(usize) -> R + Send + Sync>) -> UnboundedReceiver<(usize, R)> {
        let (out, rx) = unbounded_channel();
        for i in 0..n {
            let (f, out) = (f.clone(), out.clone());
            match &self.tx {
                Some(tx) => { let _ = tx.send(Box::new(move || { let _ = out.send((i, f(i))); })); }
                None => { let _ = out.send((i, f(i))); }
            }
        }
        rx
    }
}

static GLOBAL: OnceLock<Pool> = OnceLock::new();
thread_local! {
    /// Tests give the thread they run on a pool of their own (`None` = the global one).
    static OVERRIDE: std::cell::RefCell<Option<Arc<Pool>>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with the pool for this thread: the test override if there is one, else the process-wide pool.
pub fn with_pool<T>(f: impl FnOnce(&Pool) -> T) -> T {
    let local = OVERRIDE.with(|o| o.borrow().clone());
    match local { Some(p) => f(&p), None => f(GLOBAL.get_or_init(|| Pool::new(default_threads()))) }
}

/// The app tells the shared pool when macOS Low Power Mode changes.
pub fn set_low_power(on: bool) { with_global(|p| p.set_low_power(on)); }
fn with_global<T>(f: impl FnOnce(&Pool) -> T) -> T { f(GLOBAL.get_or_init(|| Pool::new(default_threads()))) }

/// Use `pool` for everything this thread syncs from now on (tests).
pub fn set_for_this_thread(pool: Option<Arc<Pool>>) { OVERRIDE.with(|o| *o.borrow_mut() = pool); }

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[tokio::test(flavor = "current_thread")]
    async fn work_runs_in_parallel_and_the_caller_is_not_blocked() {
        let pool = Pool::new(4);
        let t = Instant::now();
        let mut rx = pool.map(8, Arc::new(|i| { std::thread::sleep(Duration::from_millis(100)); i * 2 }));
        assert!(t.elapsed() < Duration::from_millis(40), "map returns at once: {:?}", t.elapsed());
        let mut got = vec![];
        for _ in 0..8 { got.push(rx.recv().await.unwrap()); }
        let took = t.elapsed();
        got.sort();
        assert_eq!(got, (0..8).map(|i| (i, i * 2)).collect::<Vec<_>>());
        assert!(took < Duration::from_millis(650), "8 x 100 ms on 4 workers: about 200 ms (more when the machine is busy), never the 800 of one worker: {took:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_caller_keeps_running_while_workers_work() {
        let pool = Pool::new(2);
        let mut rx = pool.map(2, Arc::new(|_| { std::thread::sleep(Duration::from_millis(150)); }));
        // this very thread ticks while the workers sleep: the async runtime is free
        let mut ticks = 0;
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(120) { tokio::time::sleep(Duration::from_millis(10)).await; ticks += 1; }
        assert!(ticks >= 8, "{ticks} ticks");
        rx.recv().await.unwrap(); rx.recv().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn no_workers_means_it_runs_on_the_calling_thread_with_the_same_answers() {
        let pool = Pool::new(0);
        let me = std::thread::current().id();
        let mut rx = pool.map(5, Arc::new(move |i| (i + 1, std::thread::current().id() == me)));
        let mut got: Vec<_> = (0..5).map(|_| rx.try_recv().expect("already there")).collect();
        got.sort();
        assert_eq!(got, (0..5).map(|i| (i, (i + 1, true))).collect::<Vec<_>>());
    }

    #[test]
    fn in_low_power_mode_one_worker_does_the_work_and_all_of_them_come_back_after() {
        let names = |pool: &Pool, n: usize| -> std::collections::BTreeSet<String> {
            let mut rx = pool.map(n, Arc::new(|_| { std::thread::sleep(std::time::Duration::from_millis(40)); std::thread::current().name().unwrap_or("").to_string() }));
            let mut out = std::collections::BTreeSet::new();
            for _ in 0..n { out.insert(rx.blocking_recv().unwrap().1); }
            out
        };
        let pool = Pool::new(4);
        assert!(names(&pool, 12).len() > 1, "normally the work is spread over the workers");
        pool.set_low_power(true);
        std::thread::sleep(std::time::Duration::from_millis(100)); // workers that were waiting for a task take at most one more, then park
        let _ = names(&pool, 8);
        let low = names(&pool, 8);
        assert_eq!(low.into_iter().collect::<Vec<_>>(), ["mail-ingest-0"], "low power: a single worker");
        pool.set_low_power(false);
        assert!(names(&pool, 12).len() > 1, "and all of them are back");
    }
}
