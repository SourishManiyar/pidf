//! The autosave writer (perf audit A2). One background thread writes recovery snapshots, so a
//! large document's write and fsync no longer stall the window once a minute.
//!
//! - **Queue.** Writes run in the order they were handed in. A newer snapshot for a key whose write
//!   is still waiting takes its place, so a document has at most one snapshot waiting and one being
//!   written.
//! - **Removal.** Removals don't queue. [`AutosaveWriter::cancel`] drops the key's waiting write
//!   and waits, for a bounded time, for the one being written. The caller then removes the files
//!   itself, and nothing is left that could write them again. Removal is what takes redacted
//!   content off the disk (`renew_recovery`), so it happens before the caller goes on, as it did
//!   before this writer. If the wait runs out, the key is marked, and the writer removes what it
//!   wrote as soon as the write ends.
//! - **Results.** Failures come back on a channel that the frame drains, and the document stays
//!   due. A failure isn't reported when a newer snapshot of the key is waiting (that one is the
//!   retry), or when the key was removed meanwhile.
//! - **Flush.** [`AutosaveWriter::flush`] waits, for a bounded time, until everything handed in is
//!   written: in `autosave_now` (the panic path, renewing an entry), when quitting, and when the
//!   writer is dropped.
//! - **Never crash (AGENTS.md §4).** A panic in a write is caught and reported as a failure. If the
//!   thread is gone anyway, snapshots are written on the caller's thread, as before this writer.

use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use pidf_engine::DocId;
use web_time::Instant;

use super::{RecoveryMeta, RecoveryStore};

/// The longest that removing an entry waits for the same entry's write in progress.
const CANCEL_WAIT: Duration = Duration::from_secs(10);

/// The longest that a flush waits for the writes handed in before it.
pub(crate) const FLUSH_WAIT: Duration = Duration::from_secs(10);

/// How often a wait checks that the thread is still there.
const POLL: Duration = Duration::from_millis(50);

/// A snapshot to write: one recovery entry.
pub(crate) struct Job {
    pub(crate) doc: DocId,
    pub(crate) store: RecoveryStore,
    pub(crate) meta: RecoveryMeta,
    pub(crate) bytes: pidf_cos::Bytes,
}

impl Job {
    fn key(&self) -> &str {
        &self.meta.key
    }

    /// Write the entry. A panic in the write is an error, not the end of the thread or the app.
    pub(crate) fn write(&self) -> Result<(), String> {
        match pidf_engine::guard(|| self.store.write(&self.meta, &self.bytes)) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(panic) => Err(format!("the write panicked: {panic}")),
        }
    }
}

/// A snapshot that could not be written.
pub(crate) struct Failed {
    pub(crate) doc: DocId,
    pub(crate) key: String,
    pub(crate) error: String,
}

#[derive(Default)]
struct Queue {
    /// Snapshots not yet started, oldest first, at most one per key.
    waiting: VecDeque<Job>,
    /// The key whose snapshot is being written.
    writing: Option<String>,
    /// Keys removed while their snapshot was being written: the writer removes them once it ends.
    removed: HashSet<String>,
    /// The writer is being dropped: the thread ends once nothing is waiting.
    stop: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    changed: Condvar,
}

impl Shared {
    /// The queue. A poisoned lock is used anyway: nothing that can panic runs while it is held
    /// (writes run outside it, under `guard`), and every section leaves the queue consistent.
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a change to the queue, for at most `limit`.
    fn wait<'a>(&self, queue: MutexGuard<'a, Queue>, limit: Duration) -> MutexGuard<'a, Queue> {
        match self.changed.wait_timeout(queue, limit) {
            Ok((queue, _)) => queue,
            Err(poisoned) => poisoned.into_inner().0,
        }
    }
}

/// The background autosave writer, owned by the app. Dropping it flushes it.
pub(crate) struct AutosaveWriter {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// Failures of snapshots written on the caller's thread go the same way as the thread's.
    report: Sender<Failed>,
    failures: Receiver<Failed>,
}

impl AutosaveWriter {
    /// Start the thread. A failure reported by it repaints `ctx`, so the frame takes it in even
    /// when the window is idle.
    pub(crate) fn start(ctx: egui::Context) -> std::io::Result<Self> {
        let shared = Arc::new(Shared { queue: Mutex::default(), changed: Condvar::new() });
        let (report, failures) = channel();
        let thread = spawn(shared.clone(), report.clone(), ctx)?;
        Ok(Self { shared, thread: Some(thread), report, failures })
    }

    fn alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }

    /// Hand `job` to the thread. It takes the place of a waiting snapshot with the same key. If
    /// the thread is gone, it is written here, after any snapshots the thread left.
    pub(crate) fn submit(&self, job: Job) {
        if !self.alive() {
            self.write_left_behind();
            self.write_here(&job);
            return;
        }
        let mut queue = self.shared.lock();
        match queue.waiting.iter_mut().find(|waiting| waiting.key() == job.key()) {
            Some(waiting) => *waiting = job,
            None => queue.waiting.push_back(job),
        }
        drop(queue);
        self.shared.changed.notify_all();
    }

    fn write_here(&self, job: &Job) {
        if let Err(error) = job.write() {
            let _ = self.report.send(Failed { doc: job.doc, key: job.meta.key.clone(), error });
        }
    }

    /// The thread is gone: write here what it hadn't started.
    fn write_left_behind(&self) {
        let left: Vec<Job> = self.shared.lock().waiting.drain(..).collect();
        if !left.is_empty() {
            log::warn!("the autosave writer stopped; writing {} snapshot(s) on the app's thread", left.len());
        }
        for job in &left {
            self.write_here(job);
        }
    }

    /// Before the caller removes `key`'s entry: drop its waiting snapshot, and wait for the one
    /// being written, so that no write brings the entry back after it is removed.
    pub(crate) fn cancel(&self, key: &str) {
        self.cancel_within(key, CANCEL_WAIT);
    }

    pub(crate) fn cancel_within(&self, key: &str, limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut queue = self.shared.lock();
        queue.waiting.retain(|job| job.key() != key);
        while queue.writing.as_deref() == Some(key) && self.alive() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::warn!("a recovery entry was removed while it was still being written; the writer removes it when the write ends");
                queue.removed.insert(key.to_string());
                return;
            }
            queue = self.shared.wait(queue, left.min(POLL));
        }
    }

    /// Wait until every snapshot handed in has been written, for at most `limit`. False (and a
    /// warning in the log) if the time ran out.
    pub(crate) fn flush(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let mut queue = self.shared.lock();
        while !queue.waiting.is_empty() || queue.writing.is_some() {
            if !self.alive() {
                drop(queue);
                self.write_left_behind();
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let pending = queue.waiting.len() + usize::from(queue.writing.is_some());
                log::warn!("{pending} autosave snapshot(s) not written after waiting {limit:?}; going on without them");
                return false;
            }
            queue = self.shared.wait(queue, left.min(POLL));
        }
        true
    }

    /// The failures reported since the last call.
    pub(crate) fn take_failures(&self) -> Vec<Failed> {
        self.failures.try_iter().collect()
    }

    /// Tests: snapshots waiting to be written (not counting the one being written).
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.shared.lock().waiting.len()
    }
}

impl Drop for AutosaveWriter {
    /// The app is going away (quitting, or a test's app): what was handed in reaches the disk
    /// first, within [`FLUSH_WAIT`]. Then the thread ends.
    fn drop(&mut self) {
        let flushed = self.flush(FLUSH_WAIT);
        self.shared.lock().stop = true;
        self.shared.changed.notify_all();
        // A write still running after the wait is left to finish on its own.
        if flushed && let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn(shared: Arc<Shared>, report: Sender<Failed>, ctx: egui::Context) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("pidf-autosave".into()).spawn(move || run(&shared, &report, &ctx))
}

/// The web build has no threads (nor a recovery store yet): snapshots are written in place.
#[cfg(target_arch = "wasm32")]
fn spawn(_: Arc<Shared>, _: Sender<Failed>, _: egui::Context) -> std::io::Result<JoinHandle<()>> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no threads on the web"))
}

/// The thread: write each snapshot in turn until the writer is dropped.
#[cfg(not(target_arch = "wasm32"))]
fn run(shared: &Shared, report: &Sender<Failed>, ctx: &egui::Context) {
    loop {
        let job = {
            let mut queue = shared.lock();
            loop {
                if let Some(job) = queue.waiting.pop_front() {
                    queue.writing = Some(job.meta.key.clone());
                    break job;
                }
                if queue.stop {
                    return;
                }
                queue = shared.changed.wait(queue).unwrap_or_else(PoisonError::into_inner);
            }
        };
        let written = job.write();
        let mut queue = shared.lock();
        // Removed while it was written: remove it again, before anyone can see the write ended.
        let removed = queue.removed.remove(job.key());
        if removed {
            job.store.remove(job.key());
        }
        let superseded = queue.waiting.iter().any(|waiting| waiting.key() == job.key());
        let failed = match written {
            Err(error) if !removed && !superseded => report.send(Failed { doc: job.doc, key: job.meta.key.clone(), error }).is_ok(),
            _ => false,
        };
        // Only now is the write over: a flush that sees it end finds its failure reported.
        queue.writing = None;
        drop(queue);
        shared.changed.notify_all();
        if failed {
            ctx.request_repaint();
        }
    }
}
