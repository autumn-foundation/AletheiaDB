use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use rmcp::model::ContentBlock;

use super::*;

/// Upper bound for events that must happen; reached only when a test fails.
const LONG: Duration = Duration::from_secs(60);

fn done() -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text("done")])
}

/// Counts live slots the way the server does.
#[derive(Clone, Default)]
struct Slots(Arc<AtomicUsize>);

impl Slots {
    fn take(&self) -> InFlightGuard {
        self.0.fetch_add(1, Ordering::AcqRel);
        InFlightGuard {
            counter: Arc::clone(&self.0),
        }
    }

    fn held(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

fn submit(
    pool: &WorkerPool,
    slots: &Slots,
    run: impl FnOnce() -> CallToolResult + Send + 'static,
) -> mpsc::Receiver<CallToolResult> {
    let (reply, result) = mpsc::channel();
    pool.submit(Job {
        slot: slots.take(),
        run: Box::new(run),
        reply,
    });
    result
}

/// Run a trivial job and return the thread that ran it.
fn thread_of_next_job(pool: &WorkerPool, slots: &Slots) -> ThreadId {
    let (tx, rx) = mpsc::channel();
    let result = submit(pool, slots, move || {
        tx.send(std::thread::current().id()).expect("test waits");
        done()
    });
    result.recv_timeout(LONG).expect("job completes");
    rx.recv().expect("job sent its thread id")
}

fn parked(pool: &WorkerPool) -> usize {
    pool.parking.workers.lock().len()
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(start.elapsed() < LONG, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Holds jobs open; `open` releases them and waits for their results.
struct Gate {
    release: Vec<mpsc::Sender<()>>,
    results: Vec<mpsc::Receiver<CallToolResult>>,
}

impl Gate {
    fn new(pool: &WorkerPool, slots: &Slots, n: usize) -> Self {
        let (mut release, mut results) = (Vec::new(), Vec::new());
        for _ in 0..n {
            let (tx, rx) = mpsc::channel::<()>();
            release.push(tx);
            results.push(submit(pool, slots, move || {
                let _ = rx.recv();
                done()
            }));
        }
        Self { release, results }
    }

    fn open(self) {
        drop(self.release);
        for result in self.results {
            result.recv_timeout(LONG).expect("blocked job completes");
        }
    }
}

#[test]
fn a_reply_means_the_worker_is_parked_and_the_slot_is_free() {
    let (pool, slots) = (WorkerPool::new(), Slots::default());
    let first = thread_of_next_job(&pool, &slots);
    for _ in 0..200 {
        assert_eq!(parked(&pool), 1);
        assert_eq!(slots.held(), 0);
        assert_eq!(thread_of_next_job(&pool, &slots), first);
    }
}

#[test]
fn a_busy_worker_does_not_delay_the_next_job() {
    let (pool, slots) = (WorkerPool::new(), Slots::default());
    let gate = Gate::new(&pool, &slots, 2);
    thread_of_next_job(&pool, &slots);
    assert_eq!(slots.held(), 2, "the blocked jobs keep their slots");
    gate.open();
    assert_eq!(parked(&pool), 3);
}

/// With at most `CALLERS` slots held, no more than `CALLERS` threads run.
#[test]
fn threads_do_not_exceed_the_slots_held() {
    const CALLERS: usize = 4;
    let (pool, slots) = (WorkerPool::with_keep_alive(LONG), Slots::default());
    let threads = Mutex::new(HashSet::new());
    std::thread::scope(|scope| {
        for _ in 0..CALLERS {
            scope.spawn(|| {
                for _ in 0..500 {
                    let id = thread_of_next_job(&pool, &slots);
                    threads.lock().insert(id);
                }
            });
        }
    });
    let started = threads.lock().len();
    assert!(
        started <= CALLERS,
        "{started} threads for {CALLERS} callers"
    );
    assert_eq!(parked(&pool), started);
}

#[test]
fn a_panic_frees_the_slot_then_closes_the_reply() {
    let (pool, slots) = (WorkerPool::new(), Slots::default());
    let result = submit(&pool, &slots, || panic!("deterministic worker panic"));
    assert_eq!(
        result.recv_timeout(LONG).err(),
        Some(RecvTimeoutError::Disconnected)
    );
    assert_eq!(slots.held(), 0);
    assert_eq!(parked(&pool), 0, "the panicked thread is not reused");
    thread_of_next_job(&pool, &slots);
}

#[test]
fn a_job_whose_caller_left_still_returns_its_worker() {
    let (pool, slots) = (WorkerPool::new(), Slots::default());
    let (release, blocked) = mpsc::channel::<()>();
    drop(submit(&pool, &slots, move || {
        let _ = blocked.recv();
        done()
    }));
    assert_eq!(slots.held(), 1, "an abandoned job keeps its slot");
    drop(release);
    wait_until("slot released", || slots.held() == 0);
    assert_eq!(parked(&pool), 1);
}

#[test]
fn idle_workers_end_after_the_keep_alive() {
    let pool = WorkerPool::with_keep_alive(Duration::from_millis(20));
    let slots = Slots::default();
    Gate::new(&pool, &slots, 3).open();
    wait_until("workers to end", || parked(&pool) == 0);
    thread_of_next_job(&pool, &slots);
}

/// Jobs that arrive as a worker times out are never lost.
#[test]
fn a_job_that_races_the_keep_alive_runs() {
    let pool = WorkerPool::with_keep_alive(Duration::from_micros(50));
    let slots = Slots::default();
    for i in 0..500u64 {
        thread_of_next_job(&pool, &slots);
        std::thread::sleep(Duration::from_micros(i % 100));
    }
    assert_eq!(slots.held(), 0);
}

#[test]
fn dropping_the_pool_ends_parked_workers() {
    /// Reports the end of the thread that owns it.
    struct OnExit(mpsc::Sender<()>);
    impl Drop for OnExit {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }
    thread_local! {
        static ON_EXIT: std::cell::RefCell<Option<OnExit>> =
            const { std::cell::RefCell::new(None) };
    }

    let (pool, slots) = (WorkerPool::with_keep_alive(LONG * 10), Slots::default());
    let (tx, exited) = mpsc::channel();
    submit(&pool, &slots, move || {
        ON_EXIT.with(|cell| *cell.borrow_mut() = Some(OnExit(tx)));
        done()
    })
    .recv_timeout(LONG)
    .expect("job completes");

    drop(pool);
    exited
        .recv_timeout(LONG)
        .expect("the parked thread ends with the pool");
}

/// A job may own the last handle to its pool, as a server clone does.
#[test]
fn a_job_may_drop_the_last_pool_handle() {
    let (pool, slots) = (Arc::new(WorkerPool::new()), Slots::default());
    let owned = Arc::clone(&pool);
    let (release, blocked) = mpsc::channel::<()>();
    let result = submit(&pool, &slots, move || {
        let _ = blocked.recv();
        drop(owned);
        done()
    });
    drop(pool);
    drop(release);
    result.recv_timeout(LONG).expect("job completes");
    wait_until("slot released", || slots.held() == 0);
}
