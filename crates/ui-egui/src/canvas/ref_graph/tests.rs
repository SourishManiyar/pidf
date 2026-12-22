// Threads: not on the web.
#![cfg(not(target_arch = "wasm32"))]

use super::*;

use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

/// The graph is built off the UI thread, kept for its generation, and dropped when the
/// document changes.
#[test]
fn the_graph_is_built_in_the_background_and_dropped_on_change() {
    let mut app = crate::PiDFApp::new();
    app.open_bytes("notes.txt", None, b"Lemma 1. Every set is small.".to_vec()).expect("opens");
    let (_, d) = app.active_ids().expect("a document");
    let ctx = egui::Context::default();
    let mut cache = RefGraphCache::default();
    let doc = app.session.get(d).expect("open");
    cache.update(&ctx, doc, false);
    assert!(!cache.building(), "not wanted, not built");
    cache.update(&ctx, doc, true);
    for _ in 0..1000 {
        if cache.graph(doc.edit_generation()).is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        cache.update(&ctx, doc, true);
    }
    assert!(cache.graph(doc.edit_generation()).is_some(), "built");
    assert!(cache.graph(doc.edit_generation() + 1).is_none());
    // Another generation: the old graph is gone.
    cache.ready = cache.ready.take().map(|(g, r)| (g.wrapping_add(7), r));
    cache.update(&ctx, doc, false);
    assert!(cache.ready.is_none());
}

/// What the test builds report, shared with the test.
#[derive(Default)]
struct Log {
    /// The generations whose build ran, in order.
    ran: Mutex<Vec<u64>>,
    /// The threads they ran on.
    threads: Mutex<Vec<std::thread::ThreadId>>,
}

impl Log {
    fn ran(&self) -> Vec<u64> {
        self.ran.lock().expect("log").clone()
    }
}

/// How a test build ends: a graph whose `pages_read` is the generation, nothing (a failure), or
/// a panic.
#[derive(Clone, Copy, PartialEq)]
enum Outcome {
    Graph,
    Fail,
    Panic,
}

/// A build of `generation` that records itself in `log`, then, when `gate` is given, tells it
/// that it began and waits to be released, then ends as `outcome` says.
fn build(generation: u64, log: &Arc<Log>, gate: Option<Held>, outcome: Outcome) -> Build {
    let log = log.clone();
    Box::new(move |_cancel: &AtomicBool| {
        log.ran.lock().expect("log").push(generation);
        log.threads.lock().expect("log").push(std::thread::current().id());
        if let Some((started, release)) = gate {
            let _ = started.send(());
            let _ = release.recv_timeout(Duration::from_secs(10));
        }
        match outcome {
            Outcome::Graph => {
                let mut graph = ReferenceGraph::default();
                graph.pages_read = usize::try_from(generation).unwrap_or(0);
                Some(graph)
            }
            Outcome::Fail => None,
            Outcome::Panic => panic!("a build that panics"),
        }
    })
}

/// What a held build keeps: where it says it started, and where it is released.
type Held = (Sender<()>, Receiver<()>);

/// A gate for one build: (what the build holds, started, release).
fn gate() -> (Held, Receiver<()>, Sender<()>) {
    let (started_tx, started_rx) = channel();
    let (release_tx, release_rx) = channel();
    ((started_tx, release_rx), started_rx, release_tx)
}

/// One frame of the cache for `generation`, starting `make()` when a build should start.
fn frame(cache: &mut RefGraphCache, ctx: &egui::Context, generation: u64, wanted: bool, make: impl FnOnce() -> Build) -> bool {
    let start = cache.settle(generation, wanted);
    if start {
        cache.submit(ctx, generation, make());
    }
    start
}

/// Frames until `done`, or panics after 10 s.
fn frames_until(cache: &mut RefGraphCache, generation: u64, wanted: bool, done: impl Fn(&RefGraphCache) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(cache) {
        assert!(Instant::now() < deadline, "timed out");
        let _ = cache.settle(generation, wanted);
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A context that counts its repaint requests.
fn counted_ctx() -> (egui::Context, Arc<AtomicUsize>) {
    let ctx = egui::Context::default();
    let count = Arc::new(AtomicUsize::new(0));
    let c = count.clone();
    ctx.set_repaint_observer(move |_| {
        c.fetch_add(1, Ordering::Relaxed);
    });
    (ctx, count)
}

/// Editing quickly while a build runs: the running build is cancelled and its answer dropped
/// without a repaint, the builds of the generations in between never start, only the latest
/// runs, and every build runs on the one worker the cache started.
#[test]
fn superseded_jobs_are_cancelled_and_reuse_single_worker() {
    let log = Arc::new(Log::default());
    let mut cache = RefGraphCache::default();
    let (first_ctx, first_repaints) = counted_ctx();
    let (later_ctx, later_repaints) = counted_ctx();

    let (held, started, release) = gate();
    assert!(frame(&mut cache, &first_ctx, 1, true, || build(1, &log, Some(held), Outcome::Graph)));
    started.recv_timeout(Duration::from_secs(10)).expect("generation 1 starts");
    let first_cancel = cache.job.as_ref().map(|j| j.cancel.clone()).expect("a job");

    // Three edits while generation 1 is building.
    for generation in 2..=4 {
        assert!(frame(&mut cache, &later_ctx, generation, true, || build(generation, &log, None, Outcome::Graph)));
    }
    assert!(first_cancel.load(Ordering::Acquire), "the running build was cancelled");
    let _ = release.send(());
    frames_until(&mut cache, 4, true, |c| c.graph(4).is_some());

    assert_eq!(log.ran(), vec![1, 4], "the builds in between never ran");
    assert_eq!(cache.graph(4).map(|g| g.pages_read), Some(4));
    assert_eq!(cache.spawned, 1, "one worker, reused");
    let threads = log.threads.lock().expect("log").clone();
    assert!(threads.windows(2).all(|w| w[0] == w[1]), "on one thread");
    assert_eq!(first_repaints.load(Ordering::Relaxed), 0, "the cancelled answer woke nobody");
    assert!(later_repaints.load(Ordering::Relaxed) >= 1, "the latest answer repaints");

    // A later edit reuses the worker too.
    assert!(frame(&mut cache, &later_ctx, 5, true, || build(5, &log, None, Outcome::Graph)));
    frames_until(&mut cache, 5, true, |c| c.graph(5).is_some());
    assert_eq!(cache.spawned, 1);
}

/// A build that fails (or panics) after being cancelled marks nothing failed: the next
/// generation builds, and so does the same generation when previews come back on.
#[test]
fn a_failure_in_a_cancelled_job_never_poisons_the_next_generation() {
    let log = Arc::new(Log::default());
    let ctx = egui::Context::default();
    let mut cache = RefGraphCache::default();

    for outcome in [Outcome::Fail, Outcome::Panic] {
        // Superseded by an edit.
        let (held, started, release) = gate();
        assert!(frame(&mut cache, &ctx, 10, true, || build(10, &log, Some(held), outcome)));
        started.recv_timeout(Duration::from_secs(10)).expect("starts");
        assert!(frame(&mut cache, &ctx, 11, true, || build(11, &log, None, Outcome::Graph)));
        let _ = release.send(());
        frames_until(&mut cache, 11, true, |c| c.graph(11).is_some());
        assert_eq!(cache.failed, None);

        // Turned off and on again, same generation.
        let (held, started, release) = gate();
        assert!(frame(&mut cache, &ctx, 12, true, || build(12, &log, Some(held), outcome)));
        started.recv_timeout(Duration::from_secs(10)).expect("starts");
        assert!(!frame(&mut cache, &ctx, 12, false, || panic!("not wanted")));
        let _ = release.send(());
        assert!(frame(&mut cache, &ctx, 12, true, || build(12, &log, None, Outcome::Graph)), "built again");
        frames_until(&mut cache, 12, true, |c| c.graph(12).is_some());
        assert_eq!(cache.failed, None);
        cache.ready = None;
    }

    // A failure that wasn't cancelled is kept for its generation only, and the worker lives on.
    for outcome in [Outcome::Fail, Outcome::Panic] {
        let generation = if outcome == Outcome::Fail { 20 } else { 22 };
        assert!(frame(&mut cache, &ctx, generation, true, || build(generation, &log, None, outcome)));
        frames_until(&mut cache, generation, true, |c| !c.building());
        assert_eq!(cache.failed, Some(generation));
        assert!(!frame(&mut cache, &ctx, generation, true, || panic!("not tried again")));
        assert!(frame(&mut cache, &ctx, generation + 1, true, || build(generation + 1, &log, None, Outcome::Graph)));
        frames_until(&mut cache, generation + 1, true, |c| c.graph(generation + 1).is_some());
    }
    assert_eq!(cache.spawned, 1, "a panicking build doesn't end the worker");
}

/// Turning previews off cancels the build under way, and one waiting never starts.
#[test]
fn turning_previews_off_cancels_the_job() {
    let log = Arc::new(Log::default());
    let (ctx, repaints) = counted_ctx();
    let mut cache = RefGraphCache::default();

    let (held, started, release) = gate();
    assert!(frame(&mut cache, &ctx, 1, true, || build(1, &log, Some(held), Outcome::Graph)));
    started.recv_timeout(Duration::from_secs(10)).expect("starts");
    let running = cache.job.as_ref().map(|j| j.cancel.clone()).expect("a job");
    // A second job waits behind it.
    assert!(frame(&mut cache, &ctx, 2, true, || build(2, &log, None, Outcome::Graph)));
    let waiting = cache.job.as_ref().map(|j| j.cancel.clone()).expect("a job");

    assert!(!frame(&mut cache, &ctx, 2, false, || panic!("not wanted")));
    assert!(!cache.building());
    assert!(running.load(Ordering::Acquire) && waiting.load(Ordering::Acquire), "both cancelled");
    let _ = release.send(());
    // Give the worker time to finish the running build and look at the slot.
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let _ = cache.settle(2, false);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(log.ran(), vec![1], "the waiting build never started");
    assert!(cache.graph(1).is_none() && cache.graph(2).is_none());
    assert_eq!(repaints.load(Ordering::Relaxed), 0);
}

/// A poisoned slot lock (a panic while it was held) doesn't stop the worker or the UI.
#[test]
fn a_poisoned_slot_lock_is_handled() {
    let log = Arc::new(Log::default());
    let ctx = egui::Context::default();
    let mut cache = RefGraphCache::default();
    assert!(frame(&mut cache, &ctx, 1, true, || build(1, &log, None, Outcome::Graph)));
    frames_until(&mut cache, 1, true, |c| c.graph(1).is_some());

    let shared = cache.worker.as_ref().map(|w| w.shared.clone()).expect("a worker");
    let poisoner = shared.clone();
    let _ = std::thread::spawn(move || {
        let _held = poisoner.slot.lock();
        panic!("poison the slot");
    })
    .join();
    assert!(shared.slot.is_poisoned());

    assert!(frame(&mut cache, &ctx, 2, true, || build(2, &log, None, Outcome::Graph)));
    frames_until(&mut cache, 2, true, |c| c.graph(2).is_some());
    assert_eq!(cache.spawned, 1);
}

/// Dropping the cache doesn't wait for a running build, and the worker ends after it.
#[test]
fn drop_stops_the_worker_without_blocking() {
    let log = Arc::new(Log::default());
    let ctx = egui::Context::default();
    let mut cache = RefGraphCache::default();
    let (held, started, release) = gate();
    assert!(frame(&mut cache, &ctx, 1, true, || build(1, &log, Some(held), Outcome::Graph)));
    started.recv_timeout(Duration::from_secs(10)).expect("starts");
    let shared = Arc::downgrade(&cache.worker.as_ref().map(|w| w.shared.clone()).expect("a worker"));

    let t = Instant::now();
    drop(cache);
    assert!(t.elapsed() < Duration::from_secs(1), "drop didn't wait for the build");
    assert!(shared.upgrade().is_some(), "the build is still running");
    let _ = release.send(());
    let deadline = Instant::now() + Duration::from_secs(10);
    while shared.upgrade().is_some() {
        assert!(Instant::now() < deadline, "the worker ended");
        std::thread::sleep(Duration::from_millis(5));
    }
}
