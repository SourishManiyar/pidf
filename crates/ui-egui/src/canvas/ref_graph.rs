//! A document's reference graph for the viewer ([`pidf_engine::references`]): where its text
//! mentions its statements, equations, sections and floats, so the reference preview
//! ([`super::link_peek`]) can open on a mention that has no link annotation.
//!
//! The graph also ties citation links to their bibliography entries, which their previews show.
//!
//! The graph is built off the UI thread, once per edit generation of the document, and only while
//! previews are wanted (Preferences); it is dropped when the document changes and built again for
//! the new state. Nothing waits for it: until it is there, inferred mentions show no
//! preview. On the web build there are no threads, and no graph is built.
//!
//! Builds run on one worker thread per view, spawned the first time a graph is wanted and reused
//! after that. The worker takes jobs from a latest-only slot: a newer job replaces one that has
//! not started, and every job has its own cancel flag, set when its generation is superseded or
//! previews are turned off. The worker checks the flag before and after the build, so a cancelled
//! job never starts, and one that finishes after being cancelled is dropped without waking the UI.
//! Editing quickly therefore runs at most one build at a time and never piles up threads (F-13).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::TryRecvError;

use pidf_engine::references::ReferenceGraph;

/// A build: given the job's cancel flag (to give up early), the graph, or `None` when it failed.
#[cfg(not(target_arch = "wasm32"))]
type Build = Box<dyn FnOnce(&AtomicBool) -> Option<ReferenceGraph> + Send>;

/// A finished build: its job number and the graph (`None`: the build failed).
#[cfg(not(target_arch = "wasm32"))]
type Answer = (u64, Option<ReferenceGraph>);

/// The build under way or waiting for the worker.
struct Job {
    /// Numbers jobs, so an answer of a job given up on is never taken for a later one, even one
    /// of the same generation (previews turned off and on again).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    id: u64,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

/// The viewer's copy of a document's reference graph, and the build under way.
#[derive(Default)]
pub struct RefGraphCache {
    /// The graph of an edit generation.
    ready: Option<(u64, Arc<ReferenceGraph>)>,
    /// The build under way, waiting or running.
    job: Option<Job>,
    /// A generation whose build failed: not tried again.
    failed: Option<u64>,
    /// The number the next job gets.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    next_id: u64,
    /// The worker, once a build was wanted.
    #[cfg(not(target_arch = "wasm32"))]
    worker: Option<worker::Worker>,
    /// How many worker threads this cache has started (tests: one, however many edits).
    #[cfg(not(target_arch = "wasm32"))]
    spawned: usize,
}

impl std::fmt::Debug for RefGraphCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefGraphCache")
            .field("ready", &self.ready.as_ref().map(|(g, r)| (*g, r.mentions.len())))
            .field("building", &self.job.as_ref().map(|j| j.generation))
            .finish()
    }
}

impl RefGraphCache {
    /// The graph of edit generation `generation`, when it has been built.
    pub fn graph(&self, generation: u64) -> Option<&Arc<ReferenceGraph>> {
        self.ready.as_ref().filter(|(g, _)| *g == generation).map(|(_, r)| r)
    }

    /// Whether a build is under way.
    pub fn building(&self) -> bool {
        self.job.is_some()
    }

    /// Once a frame: take a finished build; drop a graph or build of another generation, or a
    /// build no longer wanted; start a build of `doc`'s current state when `wanted` and none is
    /// there. A repaint follows the answer.
    pub(crate) fn update(&mut self, ctx: &egui::Context, doc: &pidf_engine::Document, wanted: bool) {
        let generation = doc.edit_generation();
        if self.settle(generation, wanted) {
            self.start(ctx, doc, generation);
        }
    }

    /// Everything [`Self::update`] does but start a build: whether one should start now.
    fn settle(&mut self, generation: u64, wanted: bool) -> bool {
        if self.ready.as_ref().is_some_and(|(g, _)| *g != generation) {
            self.ready = None;
        }
        self.take_answers(generation);
        // A build of a state that is gone, or that nobody wants any more, is given up: the worker
        // skips it if it has not started and drops its answer if it has.
        if self.job.as_ref().is_some_and(|j| j.generation != generation || !wanted) {
            self.cancel_job();
        }
        wanted && self.ready.is_none() && self.job.is_none() && self.failed != Some(generation)
    }

    /// Give up the build under way, if any.
    fn cancel_job(&mut self) {
        if let Some(job) = self.job.take() {
            job.cancel.store(true, Ordering::Release);
        }
    }

    /// A job for `generation`, with a fresh number and cancel flag; it becomes the one under way.
    #[cfg(not(target_arch = "wasm32"))]
    fn new_job(&mut self, generation: u64) -> (u64, Arc<AtomicBool>) {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.job = Some(Job { id, generation, cancel: cancel.clone() });
        (id, cancel)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn take_answers(&mut self, generation: u64) {
        let Some(worker) = &self.worker else { return };
        loop {
            match worker.answers.try_recv() {
                Ok((id, graph)) => {
                    // Only the answer of the job under way counts; others were given up.
                    let Some(job) = self.job.as_ref().filter(|j| j.id == id) else { continue };
                    let g = job.generation;
                    self.job = None;
                    match graph {
                        Some(graph) if g == generation => self.ready = Some((g, Arc::new(graph))),
                        Some(_) => {}
                        None => self.failed = Some(g),
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    // The worker is gone (it can only end when told to, or if its thread could
                    // not go on): the build under way failed, and the next one starts a new worker.
                    log::warn!("reference graph worker stopped");
                    if let Some(job) = self.job.take() {
                        self.failed = Some(job.generation);
                    }
                    self.worker = None;
                    break;
                }
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn take_answers(&mut self, _generation: u64) {}

    #[cfg(not(target_arch = "wasm32"))]
    fn start(&mut self, ctx: &egui::Context, doc: &pidf_engine::Document, generation: u64) {
        let source = doc.export_source();
        let links = doc.info.links.clone();
        let pages = doc.info.pages.clone();
        let build: Build = Box::new(move |_cancel: &AtomicBool| pidf_engine::references::reference_graph(source, &links, &pages).ok());
        self.submit(ctx, generation, build);
    }

    /// Hand `build` to the worker as the job for `generation`, starting the worker if there is
    /// none. A job waiting from before is replaced.
    #[cfg(not(target_arch = "wasm32"))]
    fn submit(&mut self, ctx: &egui::Context, generation: u64, build: Build) {
        self.cancel_job();
        if self.worker.is_none() {
            match worker::Worker::spawn() {
                Ok(w) => {
                    self.worker = Some(w);
                    self.spawned = self.spawned.saturating_add(1);
                }
                Err(e) => {
                    log::warn!("reference graph thread: {e}");
                    self.failed = Some(generation);
                    return;
                }
            }
        }
        let (id, cancel) = self.new_job(generation);
        if let Some(w) = &self.worker {
            w.put(worker::Pending { id, cancel, build, ctx: ctx.clone() });
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn start(&mut self, _ctx: &egui::Context, _doc: &pidf_engine::Document, generation: u64) {
        // No threads on the web: building the graph would hold the page; inferred previews are off.
        self.failed = Some(generation);
    }
}

impl Drop for RefGraphCache {
    /// Give up the build under way and tell the worker to stop, without waiting for it: a build
    /// running now finishes on its own and its answer goes nowhere.
    fn drop(&mut self) {
        self.cancel_job();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(w) = &self.worker {
            w.stop();
        }
    }
}

/// The worker thread and the slot it takes jobs from.
#[cfg(not(target_arch = "wasm32"))]
mod worker {
    use super::{Answer, Build};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, Sender};
    use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

    /// A job handed to the worker.
    pub(super) struct Pending {
        pub id: u64,
        pub cancel: Arc<AtomicBool>,
        pub build: Build,
        /// Woken when the answer is there.
        pub ctx: egui::Context,
    }

    /// What the UI and the worker share: the next job (latest only), and whether to stop.
    #[derive(Default)]
    pub(super) struct Slot {
        pub pending: Option<Pending>,
        pub stop: bool,
    }

    pub(super) struct Shared {
        pub slot: Mutex<Slot>,
        pub wake: Condvar,
    }

    impl Shared {
        /// The slot. A panic while it was held (none of the code holding it can panic, but
        /// AGENTS.md §4) leaves it consistent: every write to it is a single assignment.
        pub fn slot(&self) -> MutexGuard<'_, Slot> {
            self.slot.lock().unwrap_or_else(PoisonError::into_inner)
        }
    }

    pub(super) struct Worker {
        pub shared: Arc<Shared>,
        pub answers: Receiver<Answer>,
    }

    impl Worker {
        pub fn spawn() -> std::io::Result<Worker> {
            let shared = Arc::new(Shared { slot: Mutex::new(Slot::default()), wake: Condvar::new() });
            let (send, answers) = std::sync::mpsc::channel();
            let theirs = shared.clone();
            std::thread::Builder::new().name("reference-graph".into()).spawn(move || run(&theirs, &send))?;
            Ok(Worker { shared, answers })
        }

        /// Make `job` the next one, replacing (and cancelling) one that has not started.
        pub fn put(&self, job: Pending) {
            let replaced = self.shared.slot().pending.replace(job);
            if let Some(old) = replaced {
                old.cancel.store(true, Ordering::Release);
            }
            self.shared.wake.notify_one();
        }

        /// Tell the worker to stop once its current build, if any, is over. Doesn't wait.
        pub fn stop(&self) {
            let mut slot = self.shared.slot();
            slot.stop = true;
            if let Some(old) = slot.pending.take() {
                old.cancel.store(true, Ordering::Release);
            }
            drop(slot);
            self.shared.wake.notify_one();
        }
    }

    /// The worker: take the latest job, build it unless it was cancelled, and send the answer
    /// unless it was cancelled meanwhile. Ends when told to stop or when nobody reads answers.
    fn run(shared: &Shared, answers: &Sender<Answer>) {
        loop {
            let job = {
                let mut slot = shared.slot();
                loop {
                    if slot.stop {
                        return;
                    }
                    if let Some(job) = slot.pending.take() {
                        break job;
                    }
                    slot = shared.wake.wait(slot).unwrap_or_else(PoisonError::into_inner);
                }
            };
            if job.cancel.load(Ordering::Acquire) {
                continue;
            }
            // `reference_graph` guards itself; this guard keeps the worker alive whatever a build
            // does (AGENTS.md §4), so one bad build fails only its own job.
            let cancel = job.cancel.clone();
            let graph = pidf_engine::guard(move || (job.build)(&cancel)).ok().flatten();
            // Superseded or no longer wanted while it ran: drop it without a repaint.
            if job.cancel.load(Ordering::Acquire) {
                continue;
            }
            if answers.send((job.id, graph)).is_err() {
                return;
            }
            job.ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests;
