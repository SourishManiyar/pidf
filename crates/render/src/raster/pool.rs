use super::{
    Arc, AssertUnwindSafe, AtomicRenderStats, InterpreterSettings, JoinHandle, Mutex, Ordering, PageRenderer, ParsedPdf, Pdf, Pixels, RenderCache,
    RenderConfig, RenderRequest, RenderStats, RenderedPage, RequestFailureKey, RequestKind, ResultReceiver, Stopwatch, SyncSender, WorkQueue,
    catch_unwind, finish, panic_message, parse, render_page, take_warnings, warning_settings,
};
#[cfg(not(target_arch = "wasm32"))]
use super::{AtomicBool, Receiver, sync_channel};
#[cfg(not(target_arch = "wasm32"))]
use hayro::hayro_interpret::DecodedImages;
use pidf_cos::Bytes;

/// How long one page may render before the pool gives up on it (the watchdog).
pub const STUCK_AFTER: std::time::Duration = std::time::Duration::from_secs(20);

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, PartialEq, Eq)]
enum BusyStage {
    /// Parsing the document, shared or private. Not timed: a huge or damaged file is slow to
    /// open, not stuck, and giving up on it would fail every page of the pool. (Parsing has
    /// its own limits.) Rendering is timed from the moment parsing ends.
    Parsing,
    SharedRender,
    Private,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone)]
pub(super) struct Busy {
    pub(super) request: RenderRequest,
    since: std::time::Instant,
    stage: BusyStage,
    pub(super) cancelled: Arc<AtomicBool>,
    valid: Arc<AtomicBool>,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Clone)]
pub(super) struct BusyPublishGate {
    pub(super) request: RenderRequest,
    pub(super) entered: std::sync::mpsc::Sender<()>,
    pub(super) release: Arc<Mutex<Receiver<()>>>,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Clone)]
pub(super) struct RenderGate {
    pub(super) page: usize,
    pub(super) shared_generation: bool,
    pub(super) claimed: Arc<std::sync::atomic::AtomicBool>,
    pub(super) entered: Arc<std::sync::Barrier>,
    pub(super) release: Arc<std::sync::Barrier>,
    pub(super) finished: Arc<std::sync::Barrier>,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[derive(Clone)]
pub(super) struct ParseGate {
    pub(super) entered: Arc<std::sync::Barrier>,
    pub(super) release: Arc<std::sync::Barrier>,
}

/// State shared by the pool and its workers.
#[derive(Default)]
pub(super) struct Shared {
    /// Desired requests, active jobs and bounded completed results share one deduplication key.
    pub(super) queue: Arc<WorkQueue>,
    /// Per worker id: the request it is rendering and since when.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) busy: Mutex<Vec<Option<Busy>>>,
    /// Exact requests the watchdog gave up on: answered with an error at once, so a pathological
    /// request cannot trap every worker in turn while other scales, tiles, or generations remain usable.
    pub(super) stuck: Mutex<std::collections::HashSet<RequestFailureKey>>,
    stats: AtomicRenderStats,
    /// Per worker id: set to stop that worker's render at its next content operator once nobody
    /// can receive its answer (the pool was dropped, or the watchdog gave up on the render).
    /// Lock `busy` first when holding both.
    pub(super) stop: Mutex<Vec<Arc<std::sync::atomic::AtomicBool>>>,
    /// Test hook: hold one worker at the render boundary until the test releases it.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) render_gates: Mutex<Vec<RenderGate>>,
    /// Test hook: hold parser initialization until the test releases it.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) parse_gate: Mutex<Option<ParseGate>>,
    /// Test hook: make rendering this page take this long (cancellable).
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) slow_page: Mutex<Option<(usize, std::time::Duration)>>,
    /// Test hook: make parser initialization take this long.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) slow_parse: Mutex<Option<std::time::Duration>>,
    /// Test hook: count parser initializations, including failed parses.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) parses: std::sync::atomic::AtomicUsize,
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) parser: PoolParser,
    /// How many times [`RenderPool::release_caches`] let go of the pool's caches: a worker that
    /// sees it change starts a fresh cache before its next request, or as soon as it is woken.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) releases: std::sync::atomic::AtomicU64,
    /// Test hook: how many times a worker that had parsed let go of its caches.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) worker_releases: std::sync::atomic::AtomicUsize,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) panic_page: Mutex<Option<usize>>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) render_started: std::sync::atomic::AtomicUsize,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) busy_publish_gate: Mutex<Option<BusyPublishGate>>,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) parser_stage_entries: Mutex<Vec<RenderRequest>>,
    /// The images the workers decoded, together, whichever caches they used
    /// ([`RenderPool::image_decodes`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) image_decodes: std::sync::atomic::AtomicUsize,
    #[cfg(all(test, not(target_arch = "wasm32")))]
    shared_render_delay: Mutex<Option<std::time::Duration>>,
}

pub(super) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn same_request(a: RenderRequest, b: RenderRequest) -> bool {
    // `preview` is excluded on purpose: it names the same work for cancellation, only the
    // detail level of the result differs.
    a.page == b.page && a.kind == b.kind && a.tile == b.tile && a.scale.to_bits() == b.scale.to_bits() && a.tag == b.tag
}

#[cfg(not(target_arch = "wasm32"))]
impl Shared {
    fn cancel_in_flight(&self, obsolete: &[RenderRequest]) {
        let busy = lock(&self.busy);
        for busy in busy.iter().flatten() {
            if obsolete.iter().copied().any(|request| same_request(request, busy.request)) {
                busy.cancelled.store(true, Ordering::Release);
                busy.valid.store(false, Ordering::Release);
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn set_busy_stage(shared: &Shared, id: usize, stage: BusyStage) -> bool {
    let mut slots = lock(&shared.busy);
    let Some(Some(busy)) = slots.get_mut(id) else { return false };
    if busy.stage != stage {
        busy.stage = stage;
        busy.since = std::time::Instant::now();
    }
    true
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub(super) enum ParserState {
    #[default]
    Empty,
    Loading,
    Ready(Option<Arc<Pdf>>),
    /// A page failed after initialization: isolate subsequent work per worker.
    Private,
    /// Retired before it became ready (defensive: parsing is not timed, and only a shared
    /// render retires the parser). Retrying it on every worker cannot help.
    Failed,
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) struct PoolParser {
    pub(super) state: Mutex<ParserState>,
    ready: std::sync::Condvar,
    pub(super) valid: Arc<AtomicBool>,
    /// The decoded images the workers rendering with the shared parse share (see
    /// [`WorkerCache`]): one cache, and one budget, for the pool, where each worker had its
    /// own. `None` once the shared parse is retired; its workers' copies go with their caches.
    /// Lock after `state` when holding both.
    images: Mutex<Option<DecodedImages>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for PoolParser {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            ready: std::sync::Condvar::new(),
            valid: Arc::new(AtomicBool::new(true)),
            images: Mutex::new(Some(DecodedImages::new())),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl PoolParser {
    /// `None` means use a private parser. `Some(None)` is a terminal parse failure.
    pub(super) fn acquire(&self, load: impl FnOnce() -> Option<Pdf>, cancelled: impl Fn() -> bool) -> Option<Option<Arc<Pdf>>> {
        let mut state = lock(&self.state);
        loop {
            if cancelled() {
                return Some(None);
            }
            match &*state {
                ParserState::Ready(pdf) => return Some(pdf.clone()),
                ParserState::Private => return None,
                ParserState::Failed => return Some(None),
                ParserState::Loading => {
                    // Drop never joins a parser. A waiting worker must still notice
                    // its pool's disconnected wake channel while another thread is
                    // stuck in initialization and cannot signal this condition.
                    state = self.ready.wait_timeout(state, std::time::Duration::from_millis(50)).unwrap_or_else(std::sync::PoisonError::into_inner).0;
                }
                ParserState::Empty => {
                    *state = ParserState::Loading;
                    break;
                }
            }
        }
        drop(state);
        // Parsing cannot hold the lifecycle mutex: watchdog/drop must remain nonblocking.
        // Even a panic in initialization publishes one terminal failure and wakes waiters.
        let pdf = catch_unwind(AssertUnwindSafe(load)).ok().flatten().map(Arc::new);
        let mut state = lock(&self.state);
        let result = match &*state {
            ParserState::Loading => {
                *state = ParserState::Ready(pdf.clone());
                Some(pdf)
            }
            ParserState::Private => None,
            _ => Some(None), // the watchdog retired initialization while it ran
        };
        self.ready.notify_all();
        result
    }

    pub(super) fn abandon(&self) {
        self.retire();
    }

    /// The decoded images of the shared parse, for a worker rendering with it (`pdf`): bound to
    /// its bytes, so images keep their keys in the next pool's parse after an edit (see
    /// [`KeptImages`]).
    pub(super) fn shared_images(&self, pdf: Option<&Pdf>) -> Option<DecodedImages> {
        let images = lock(&self.images).clone()?;
        Some(match pdf {
            Some(pdf) => images.for_data(pdf.data().as_ref()),
            None => images,
        })
    }

    /// The decoded images of the shared parse, as the next pool of the document may keep them:
    /// `None` once the shared parse is retired (its workers then parse and decode on their own).
    /// A pool that never parsed (edits and undos in quick succession, nothing drawn between
    /// them) hands on the images it was given, which are as valid for its bytes as they were.
    fn kept_images(&self) -> Option<DecodedImages> {
        lock(&self.images).clone()
    }

    /// Start an empty decoded-image cache for the shared parse; the old one goes once the
    /// workers holding it let go of it (each does at its next look at the pool,
    /// [`RenderPool::release_caches`]). Nothing changes once the shared parse is retired.
    fn release_images(&self) {
        let mut images = lock(&self.images);
        if images.is_some() {
            *images = Some(DecodedImages::new());
        }
    }

    /// How many bytes the shared parse's decoded images hold.
    fn image_bytes(&self) -> usize {
        lock(&self.images).as_ref().map_or(0, DecodedImages::bytes)
    }

    /// After a shared render failed or timed out: later work parses privately, per worker
    /// (for the rest of the pool's life: the old one-parser-per-worker memory use). A parser
    /// that never became ready stays failed.
    fn retire(&self) {
        let mut state = lock(&self.state);
        self.valid.store(false, Ordering::Release);
        *state = match &*state {
            ParserState::Loading | ParserState::Empty | ParserState::Failed => ParserState::Failed,
            _ => ParserState::Private,
        };
        // No worker renders with the shared parse from now on.
        *lock(&self.images) = None;
        self.ready.notify_all();
    }
}

/// Renders pages on worker threads, most urgent request first.
///
/// **Watchdog:** a render running longer than `stuck_after` (default [`STUCK_AFTER`]) is given
/// up on. A timed-out *shared* render retires that parser and retries still-desired work
/// privately: the page may only have been waiting behind another page's decode. A private
/// timeout is reported as an error for that page and the page is not attempted again. Threads
/// cannot be killed: the stuck worker is told to stop at its next content operator, exits when
/// its render returns, and its late result is dropped; a single long operator, such as decoding
/// a huge image, still runs to its end. At most `threads` replacements are started per pool, so
/// a document full of pathological pages cannot spawn threads without bound. If every worker is
/// retired after that budget is spent, pending and future requests fail explicitly instead of
/// waiting forever.
pub struct RenderPool {
    pub(super) shared: Arc<Shared>,
    /// One channel per worker; dropping them (with the pool) tells the workers to exit. Shared
    /// only weakly with the queue's retry notification, so it never keeps a worker alive.
    wake: Arc<Mutex<Vec<SyncSender<()>>>>,
    pub(super) results: ResultReceiver,
    pub(super) results_tx: Arc<WorkQueue>,
    bytes: Bytes,
    pub(super) config: RenderConfig,
    pub(super) _workers: Mutex<Vec<JoinHandle<()>>>,
    stuck_after: std::time::Duration,
    replacements_left: Mutex<usize>,
    pub(super) retired_workers: Mutex<usize>,
    /// Used when threads are unavailable (wasm32 without atomics, or spawn failure): requests are
    /// rendered on the calling thread inside `try_recv`, one per call.
    inline: Option<std::cell::RefCell<PageRenderer>>,
    /// [`Self::release_caches`] ran and no work was queued since: calling it again does nothing.
    caches_released: std::sync::atomic::AtomicBool,
    /// The document `bytes` were written from, for a pool made by [`Self::with_basis`]: what the
    /// next pool compares its own with to keep this one's decoded images ([`KeptImages`]).
    basis: Option<pidf_cos::Document>,
}

/// The decoded images of a render pool, for the next pool of the same document after an edit
/// (perf audit A1 step 1): [`RenderPool::kept_images`], then [`RenderPool::with_basis`]. The next
/// pool keeps every image whose decode read no object the edit changed, so redrawing a page the
/// edit left alone, or a page around a changed comment, decodes nothing again.
///
/// Invalidation is by object (hayro-interpret patch 112): every kept image records the indirect
/// objects its decode could read, and the objects that differ between the two documents the
/// pools' bytes were written from ([`pidf_cos::Document::changed_since`]: changed, added or
/// removed, by an edit, an undo or a redo) drop every image that read one of them. An incremental
/// update keeps a rewritten object's number and generation, so the key alone couldn't tell. Where
/// what changed can't be known (another source, a full rewrite, a repaired file, an encrypted
/// file, other decode limits), nothing is kept.
#[derive(Clone)]
pub struct KeptImages {
    // Only pools with worker threads keep images, so the web build (no threads) has none.
    #[cfg(not(target_arch = "wasm32"))]
    images: DecodedImages,
    #[cfg(not(target_arch = "wasm32"))]
    basis: pidf_cos::Document,
    #[cfg(not(target_arch = "wasm32"))]
    password: Option<Arc<str>>,
    #[cfg(not(target_arch = "wasm32"))]
    jbig2_work: Option<u64>,
}

impl KeptImages {
    /// The images for a pool of the bytes written from `basis` with `config`: those `basis`
    /// leaves valid, or `None` when that can't be known.
    #[cfg(not(target_arch = "wasm32"))]
    fn carried_to(&self, basis: &pidf_cos::Document, config: &RenderConfig) -> Option<DecodedImages> {
        // Decrypting with other keys, or under another JBIG2 allowance, decodes differently. An
        // encrypted document keeps nothing at all: what its images decode to depends on keys the
        // pool is handed apart from the document (`config.password`), which edits of its
        // protection change, so no stale decryption is ever risked for a saving on rare files.
        if self.password != config.password
            || self.jbig2_work != config.jbig2_work
            || self.password.is_some()
            || basis.security().is_some()
            || self.basis.security().is_some()
        {
            return None;
        }
        let changed = basis.changed_since(&self.basis)?;
        Some(self.images.carry_over(|num| changed.contains(&num)))
    }
}

impl RenderPool {
    pub fn new(bytes: impl Into<Bytes>, threads: usize, config: RenderConfig) -> Self {
        Self::with_mode(bytes.into(), threads, config, false, None)
    }

    /// [`Self::with_parsed`] for `bytes` written from `basis` (an incremental update of the file
    /// it reads, or that file itself), starting from the decoded images `kept` from the
    /// document's previous pool that `basis` leaves valid ([`KeptImages`]). Its own images can be
    /// kept in turn ([`Self::kept_images`]). The caller vouches that `bytes` are what `basis`
    /// writes: anything else could show an image of other bytes.
    pub fn with_basis(
        bytes: impl Into<Bytes>,
        threads: usize,
        config: RenderConfig,
        parsed: Option<ParsedPdf>,
        basis: pidf_cos::Document,
        kept: Option<KeptImages>,
    ) -> Self {
        let mut pool = Self::with_mode(bytes.into(), threads, config, false, parsed);
        #[cfg(not(target_arch = "wasm32"))]
        if !pool.is_inline()
            && let Some(images) = kept.and_then(|kept| kept.carried_to(&basis, &pool.config))
        {
            // No worker has asked for the images yet: they do once the shared parse is ready.
            *lock(&pool.shared.parser.images) = Some(images);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = kept;
        pool.basis = Some(basis);
        pool
    }

    /// This pool's decoded images, for the next pool of the document ([`Self::with_basis`]):
    /// `None` for a pool not made by it, an inline pool (whose renderer keeps its own), and a
    /// pool whose shared parse was retired.
    pub fn kept_images(&self) -> Option<KeptImages> {
        let basis = self.basis.clone()?;
        if self.is_inline() {
            return None;
        }
        #[cfg(not(target_arch = "wasm32"))]
        return Some(KeptImages {
            images: self.shared.parser.kept_images()?,
            basis,
            password: self.config.password.clone(),
            jbig2_work: self.config.jbig2_work,
        });
        #[cfg(target_arch = "wasm32")]
        {
            let _ = basis;
            None
        }
    }

    /// [`Self::new`], starting from `parsed` when it is of these bytes with this configuration's
    /// password (see [`ParsedPdf`]): its workers then share that parse, and none parses the
    /// document again. Otherwise `parsed` is dropped and the pool parses as [`Self::new`] does.
    pub fn with_parsed(bytes: impl Into<Bytes>, threads: usize, config: RenderConfig, parsed: Option<ParsedPdf>) -> Self {
        Self::with_mode(bytes.into(), threads, config, false, parsed)
    }

    fn with_mode(bytes: Bytes, threads: usize, config: RenderConfig, inline: bool, parsed: Option<ParsedPdf>) -> Self {
        let threads = if inline || cfg!(target_arch = "wasm32") { 0 } else { threads.max(1) };
        let shared = Arc::new(Shared::default());
        // The shared parse, ready before any worker asks for it.
        #[cfg(not(target_arch = "wasm32"))]
        if threads > 0
            && let Some(pdf) = parsed.as_ref().and_then(|p| p.of(&bytes, config.password.as_deref()))
        {
            *lock(&shared.parser.state) = ParserState::Ready(Some(pdf));
        }
        let wake: Arc<Mutex<Vec<SyncSender<()>>>> = Arc::default();
        // Work a worker puts back wakes its peers at once (`WorkQueue::on_retry`): the UI no
        // longer polls every 30 ms to do it.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let wake = Arc::downgrade(&wake);
            shared.queue.set_on_retry(Arc::new(move || {
                if let Some(wake) = wake.upgrade() {
                    for w in lock(&wake).iter() {
                        let _ = w.try_send(());
                    }
                }
            }));
        }
        let results_tx = shared.queue.clone();
        let results = ResultReceiver(shared.queue.clone());
        let mut pool = Self {
            shared,
            wake,
            results,
            results_tx,
            bytes: bytes.clone(),
            config: config.clone(),
            _workers: Mutex::new(Vec::new()),
            stuck_after: STUCK_AFTER,
            replacements_left: Mutex::new(threads),
            retired_workers: Mutex::new(0),
            inline: None,
            caches_released: std::sync::atomic::AtomicBool::new(false),
            basis: None,
        };
        for _ in 0..threads {
            pool.spawn_worker();
        }
        if lock(&pool._workers).is_empty() {
            pool.inline = Some(std::cell::RefCell::new(PageRenderer::with_parsed(bytes, config, parsed.as_ref())));
        }
        pool
    }

    /// Start one worker thread; returns whether it started.
    fn spawn_worker(&self) -> bool {
        #[cfg(target_arch = "wasm32")]
        return false;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (id, stop) = {
                let mut busy = lock(&self.shared.busy);
                busy.push(None);
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                lock(&self.shared.stop).push(stop.clone());
                (busy.len() - 1, stop)
            };
            let (wtx, wrx) = sync_channel::<()>(1);
            let (shared, out, bytes, config) = (self.shared.clone(), self.results_tx.clone(), self.bytes.clone(), self.config.clone());
            match std::thread::Builder::new().name(format!("pidf-render-{id}")).spawn(move || worker(id, bytes, config, shared, wrx, out, stop)) {
                Ok(h) => {
                    lock(&self.wake).push(wtx);
                    lock(&self._workers).push(h);
                    true
                }
                Err(e) => {
                    log::error!("could not spawn render worker {id}: {e}");
                    false
                }
            }
        }
    }

    /// A pool without worker threads: renders inside `try_recv` (the web path; also used in tests).
    pub fn new_inline(bytes: impl Into<Bytes>, config: RenderConfig) -> Self {
        Self::with_mode(bytes.into(), 0, config, true, None)
    }

    /// A pool of one thread, without replacements, that renders the same document with the same
    /// configuration (reading colours, password, installed-font fallback): for a side render, such
    /// as a link's preview, that must look like the page and must not join this pool's queue,
    /// which its owner replaces whole. Inline when this pool is.
    pub fn companion(&self) -> RenderPool {
        if self.is_inline() {
            return Self::new_inline(self.bytes.clone(), self.config.clone());
        }
        Self::new(self.bytes.clone(), 1, self.config.clone()).without_replacements()
    }

    /// A watch on this pool's threads that outlives the pool: [`PoolWatch::stopped`] once the
    /// pool is dropped and every thread it started has exited, and so has let go of the
    /// document's bytes, its parser and its caches.
    pub fn watch(&self) -> PoolWatch {
        PoolWatch(Arc::downgrade(&self.shared))
    }

    /// `true` when rendering happens on the caller's thread (no worker threads available).
    pub fn is_inline(&self) -> bool {
        self.inline.is_some()
    }

    /// Snapshot the work counters collected by this pool.
    pub fn stats(&self) -> RenderStats {
        self.inline.as_ref().map_or_else(|| self.shared.stats.snapshot(), |renderer| renderer.borrow().stats())
    }

    /// Has `make`'s notification called whenever a result (or a watchdog error) becomes ready to
    /// take with [`Self::try_recv`], so the owner need not poll for results (F-07). Made and
    /// installed once per pool; later calls do nothing. It runs on a worker thread (for a watchdog
    /// error, on the thread calling `try_recv`), with none of the pool's locks held, and never after the pool is dropped (a worker that already took it
    /// may still call it once, as the pool drops). An inline pool renders inside `try_recv` and
    /// never calls it.
    pub fn ensure_on_ready(&self, make: impl FnOnce() -> Arc<dyn Fn() + Send + Sync>) {
        self.shared.queue.ensure_on_ready(make);
    }

    /// Change the watchdog limit (tests and benchmarks).
    pub fn set_stuck_after(&mut self, limit: std::time::Duration) {
        self.stuck_after = limit;
    }

    /// Replace desired work (most urgent first), retaining matching in-flight/completed jobs.
    /// Obsolete results are released before they reach the caller, and active obsolete renders
    /// are asked to stop at their next cancellation point.
    ///
    /// The contract: a result is delivered only while its request is in the latest queue.
    /// A caller still waiting for a page (or text, or a thumbnail) must keep listing it in
    /// every call, or the finished result is dropped to save memory.
    pub fn set_queue(&self, requests: Vec<RenderRequest>) {
        if !requests.is_empty() {
            self.caches_released.store(false, Ordering::Release);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let obsolete = self.shared.queue.replace(requests);
        #[cfg(target_arch = "wasm32")]
        let _ = self.shared.queue.replace(requests);
        #[cfg(not(target_arch = "wasm32"))]
        self.shared.cancel_in_flight(&obsolete);
        self.wake_workers();
    }

    /// Let go of what the pool keeps to draw faster, for a document that is not on screen (a
    /// hidden tab): the decoded images, and the fonts, objects and glyph outlines each worker
    /// keeps. The threads and the parse stay, so showing the document again parses nothing; its
    /// images are decoded again as pages need them. A worker rendering now lets go once that
    /// render ends, an idle one at once (it is woken for it). Cheap to call every frame: it
    /// does nothing again until work is queued ([`Self::set_queue`]).
    pub fn release_caches(&self) {
        if self.caches_released.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(r) = &self.inline {
            r.borrow().release_caches();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.shared.parser.release_images();
            self.shared.releases.fetch_add(1, Ordering::AcqRel);
            self.wake_workers();
        }
    }

    /// How many images this pool's workers decoded (the decoded-image cache's misses), for
    /// diagnostics and tests: after an edit, what drawing the pages again decoded that the
    /// pool before it had decoded already ([`KeptImages`]). 0 for an inline pool.
    pub fn image_decodes(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        return self.shared.image_decodes.load(Ordering::Relaxed);
        #[cfg(target_arch = "wasm32")]
        0
    }

    /// How many bytes the decoded images shared by the pool's workers hold (diagnostics; a
    /// worker that parsed on its own after a failure keeps a cache this doesn't count).
    pub fn decoded_image_bytes(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        return self.shared.parser.image_bytes();
        #[cfg(target_arch = "wasm32")]
        0
    }

    fn wake_workers(&self) {
        for w in lock(&self.wake).iter() {
            // One pending wakeup is sufficient; UI polling must not grow wake channels.
            let _ = w.try_send(());
        }
    }

    pub fn try_recv(&self) -> Option<RenderedPage> {
        if let Some(r) = &self.inline {
            let req = self.shared.queue.pop()?;
            let page = r.borrow_mut().render(req);
            self.shared.queue.finish_inline(req);
            return Some(page);
        }
        self.watchdog();
        let page = self.results.try_recv().ok();
        // Consuming a result releases byte/count capacity. An invalid parser generation
        // can also requeue work without returning a page, so wake in both cases.
        self.wake_workers();
        page.or_else(|| {
            let workers = lock(&self._workers).len();
            if workers == 0 || *lock(&self.retired_workers) < workers {
                return None;
            }
            // Count successful handles, not reserved busy slots: thread spawning
            // can fail. No worker remains able to service these pending requests.
            let request = self.shared.queue.pop()?;
            self.shared.queue.finish_inline(request);
            Some(RenderedPage {
                request,
                width: 0,
                height: 0,
                rgba: Pixels::default(),
                error: Some("all render workers exceeded their time limits; close and reopen the document to try again".into()),
                text: None,
                glyphs: None,
                warnings: Vec::new(),
                millis: 0,
            })
        })
    }

    /// Give up on renders that exceeded `stuck_after` (see the type docs).
    pub(super) fn watchdog(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut gave_up = Vec::new();
            {
                let mut busy = lock(&self.shared.busy);
                // Lock order: `busy`, then `stop`.
                let stop = lock(&self.shared.stop);
                for (id, slot) in busy.iter_mut().enumerate() {
                    if let Some(busy) = slot.clone()
                        && busy.stage != BusyStage::Parsing
                        && busy.since.elapsed() > self.stuck_after
                    {
                        *slot = None; // the worker sees this and exits when it returns
                        // Told to stop at its next operator; its replacement retries the page.
                        busy.cancelled.store(true, Ordering::Release);
                        busy.valid.store(false, Ordering::Release);
                        if let Some(s) = stop.get(id) {
                            s.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                        gave_up.push(busy);
                    }
                }
            }
            {
                let mut retired = lock(&self.retired_workers);
                *retired = retired.saturating_add(gave_up.len());
            }
            for busy in gave_up {
                let req = busy.request;
                self.shared.parser.retire();
                if busy.stage == BusyStage::SharedRender {
                    // The shared cold-decode gate can make a healthy page wait
                    // behind another page. Only its private retry can attribute
                    // the timeout to this page; do not blacklist it here.
                    self.shared.queue.retry(req);
                } else {
                    lock(&self.shared.stuck).insert(req.into());
                    let what = match req.kind {
                        RequestKind::Text => "text extraction for page",
                        RequestKind::Glyphs => "glyph extraction for page",
                        RequestKind::Pixels => "page",
                    };
                    let error = format!(
                        "{what} {} took longer than {:.0} s and was skipped; the page may be damaged or extremely complex",
                        req.page + 1,
                        self.stuck_after.as_secs_f32().max(1.0)
                    );
                    self.shared.queue.abandon(RenderedPage {
                        request: req,
                        width: 0,
                        height: 0,
                        rgba: Pixels::default(),
                        error: Some(error),
                        text: None,
                        glyphs: None,
                        warnings: Vec::new(),
                        millis: 0,
                    });
                }
                let mut left = lock(&self.replacements_left);
                if *left > 0 && self.spawn_worker() {
                    *left -= 1;
                }
            }
        }
    }
}

/// See [`RenderPool::watch`]. Only the pool and its threads hold its shared state, so it is
/// gone exactly when they all are.
#[derive(Clone, Debug)]
pub struct PoolWatch(std::sync::Weak<Shared>);

impl PoolWatch {
    /// Whether the pool is dropped and all its threads have exited.
    pub fn stopped(&self) -> bool {
        self.0.strong_count() == 0
    }
}

/// A pool's threads after [`RenderPool::retire`]. Idle ones exit at once; one still rendering is
/// told to stop at its next drawing operator and exits when its render returns, which a single
/// long operator (such as decoding a huge image) can delay.
pub struct Retiring(pub(crate) Vec<JoinHandle<()>>);

impl Retiring {
    /// The threads that haven't exited yet.
    pub fn running(&mut self) -> usize {
        self.0.retain(|h| !h.is_finished());
        self.0.len()
    }

    /// Whether every thread has exited.
    pub fn exited(&self) -> bool {
        self.0.iter().all(JoinHandle::is_finished)
    }
}

impl RenderPool {
    /// No replacement threads: when the watchdog gives up on a render, the request (and any
    /// later one) is answered with an error instead of starting another thread. For a caller that
    /// bounds how many render threads exist at once: the stuck thread keeps running until its
    /// operator returns, and a replacement would run beside it.
    pub fn without_replacements(self) -> Self {
        *lock(&self.replacements_left) = 0;
        self
    }

    /// This pool's threads that haven't exited (workers and replacements; 0 when rendering inline).
    pub fn threads(&self) -> usize {
        lock(&self._workers).iter().filter(|h| !h.is_finished()).count()
    }

    /// Drop the pool but keep its threads' handles, for a caller that bounds how many render
    /// threads run at once: a render the watchdog gave up on can outlive its pool.
    pub fn retire(self) -> Retiring {
        let handles = std::mem::take(&mut *lock(&self._workers));
        drop(self);
        Retiring(handles)
    }
}

impl Drop for RenderPool {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        for busy in lock(&self.shared.busy).iter().flatten() {
            busy.cancelled.store(true, Ordering::Release);
            busy.valid.store(false, Ordering::Release);
        }
        for s in lock(&self.shared.stop).iter() {
            s.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// A worker's render cache, kept from request to request (text requests included). A worker
/// rendering with the shared parse shares its decoded images with the pool's other workers on
/// it (`PoolParser::shared_images`): tiles of one page on several workers decode its images
/// once, within one budget. A private parse's cache is its own: decoded images are keyed by
/// where their dictionaries lie in one parse's memory.
#[cfg(not(target_arch = "wasm32"))]
struct WorkerCache<'a> {
    images: std::cell::RefCell<Option<DecodedImages>>,
    cache: std::cell::RefCell<RenderCache<'a>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl<'a> WorkerCache<'a> {
    fn new(images: Option<DecodedImages>) -> Self {
        let cache = std::cell::RefCell::new(Self::fresh(images.as_ref()));
        Self { images: std::cell::RefCell::new(images), cache }
    }

    fn fresh(images: Option<&DecodedImages>) -> RenderCache<'a> {
        images.map_or_else(RenderCache::new, RenderCache::with_decoded_images)
    }

    /// Start a fresh cache once this one holds too much (`cache_is_full`); shared images stay.
    fn refresh_if_full(&self) {
        let full = super::cache_is_full(&self.cache.borrow());
        if full {
            *self.cache.borrow_mut() = Self::fresh(self.images.borrow().as_ref());
        }
    }

    /// Let go of everything cached ([`RenderPool::release_caches`]): a fresh cache, reading
    /// through `images` (the pool's new shared images; `None` for a private parse, whose
    /// fresh cache decodes into its own).
    fn release(&self, images: Option<DecodedImages>) {
        *self.cache.borrow_mut() = Self::fresh(images.as_ref());
        *self.images.borrow_mut() = images;
    }
}

/// When the pool's caches were released since the worker last looked ([`RenderPool::release_caches`]:
/// the document went out of sight), let go of the worker's own, keeping its parse. With the
/// shared parse, the worker's fresh cache reads through the pool's new, empty images.
#[cfg(not(target_arch = "wasm32"))]
fn release_if_asked(shared: &Shared, seen: &mut u64, parsed: Option<&(Option<Arc<Pdf>>, WorkerCache<'_>, bool)>) {
    let now = shared.releases.load(Ordering::Acquire);
    if now == *seen {
        return;
    }
    *seen = now;
    if let Some((pdf, cache, shared_generation)) = parsed {
        cache.release(shared.parser.shared_images(pdf.as_deref()).filter(|_| *shared_generation));
        #[cfg(test)]
        shared.worker_releases.fetch_add(1, Ordering::Relaxed);
    }
}

/// A worker's interpreter settings: the document's, stopping once the request is cancelled.
#[cfg(not(target_arch = "wasm32"))]
pub(super) fn worker_settings(config: &RenderConfig, stop: &Arc<std::sync::atomic::AtomicBool>) -> InterpreterSettings {
    InterpreterSettings { cancelled: Some(stop.clone()), ..config.settings() }
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn worker(
    id: usize,
    bytes: Bytes,
    config: RenderConfig,
    shared: Arc<Shared>,
    wake: Receiver<()>,
    out: Arc<WorkQueue>,
    stop: Arc<std::sync::atomic::AtomicBool>,
) {
    let warnings = Arc::new(Mutex::new(Vec::new()));
    // The pool's caches as this worker last let go of them (`RenderPool::release_caches`).
    let mut releases = shared.releases.load(Ordering::Acquire);
    // A local cell keeps Pdf borrows used by RenderCache stable. Drop both on an
    // epoch change/panic before publishing an error or taking another request.
    loop {
        let reset_result = {
            let parsed: std::cell::OnceCell<(Option<Arc<Pdf>>, WorkerCache<'_>, bool)> = std::cell::OnceCell::new();
            loop {
                if parsed.get().is_some_and(|(_, _, shared_generation)| *shared_generation) && !shared.parser.valid.load(Ordering::Acquire) {
                    break None;
                }
                release_if_asked(&shared, &mut releases, parsed.get());
                let next = shared.queue.pop();
                let Some(req) = next else {
                    if wake.recv().is_err() {
                        return; // pool dropped
                    }
                    continue;
                };
                if shared.queue.cancel_obsolete(req) {
                    continue;
                }
                #[cfg(all(test, not(target_arch = "wasm32")))]
                if let Some(gate) = lock(&shared.busy_publish_gate).clone().filter(|gate| same_request(gate.request, req)) {
                    let _ = gate.entered.send(());
                    let _ = lock(&gate.release).recv();
                }
                let request_cancelled = Arc::new(AtomicBool::new(false));
                let request_valid = Arc::new(AtomicBool::new(true));
                if lock(&shared.stuck).contains(&req.into()) {
                    let error = format!("page {} was skipped earlier because rendering failed or took too long", req.page + 1);
                    let page = RenderedPage {
                        request: req,
                        width: 0,
                        height: 0,
                        rgba: Pixels::default(),
                        error: Some(error),
                        text: None,
                        glyphs: None,
                        warnings: Vec::new(),
                        millis: 0,
                    };
                    if out.send_valid(page, None).is_err() {
                        return;
                    }
                    continue;
                }
                let start = Stopwatch::start();
                shared.stats.record_request(req);
                let stage = parsed.get().map_or(
                    BusyStage::Parsing,
                    |(_, _, shared_generation)| {
                        if *shared_generation { BusyStage::SharedRender } else { BusyStage::Private }
                    },
                );
                if let Some(slot) = lock(&shared.busy).get_mut(id) {
                    *slot = Some(Busy {
                        request: req,
                        since: std::time::Instant::now(),
                        stage,
                        cancelled: request_cancelled.clone(),
                        valid: request_valid.clone(),
                    });
                }
                if shared.queue.cancel_obsolete(req) {
                    if lock(&shared.busy).get_mut(id).is_none_or(|slot| slot.take().is_none()) {
                        return;
                    }
                    continue;
                }
                #[cfg(all(test, not(target_arch = "wasm32")))]
                lock(&shared.parser_stage_entries).push(req);
                // A request cancelled while it waited for the parser must not leave its abort
                // behind as this worker's parse: every later request would then fail as unparsable.
                let aborted = || request_cancelled.load(Ordering::Acquire) || stop.load(Ordering::Acquire);
                if parsed.get().is_none() {
                    let init = {
                        let load = || {
                            #[cfg(test)]
                            {
                                shared.parses.fetch_add(1, Ordering::Relaxed);
                                if let Some(gate) = lock(&shared.parse_gate).clone() {
                                    gate.entered.wait();
                                    gate.release.wait();
                                }
                                let delay = *lock(&shared.slow_parse);
                                if let Some(delay) = delay {
                                    std::thread::sleep(delay);
                                }
                            }
                            shared.stats.parser_builds.fetch_add(1, Ordering::Relaxed);
                            parse(&bytes, config.password.as_deref())
                        };
                        match shared.parser.acquire(load, || {
                            request_cancelled.load(Ordering::Acquire)
                                || stop.load(Ordering::Acquire)
                                || matches!(wake.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected))
                        }) {
                            Some(pdf) => {
                                let shared_generation = pdf.is_some();
                                let images = shared.parser.shared_images(pdf.as_deref()).filter(|_| shared_generation);
                                (pdf, WorkerCache::new(images), shared_generation)
                            }
                            None => {
                                let pdf = if !request_cancelled.load(Ordering::Acquire)
                                    && !stop.load(Ordering::Acquire)
                                    && set_busy_stage(&shared, id, BusyStage::Parsing)
                                {
                                    load().map(Arc::new)
                                } else {
                                    None
                                };
                                (pdf, WorkerCache::new(None), false)
                            }
                        }
                    };
                    if aborted() {
                        if lock(&shared.busy).get_mut(id).is_none_or(|slot| slot.take().is_none()) {
                            return;
                        }
                        // Release the active key, retrying if demand returned during parsing.
                        shared.queue.retry(req);
                        continue;
                    }
                    let _ = parsed.set(init);
                }
                // Set just above when it was empty.
                let Some((pdf, cache, shared_generation)) = parsed.get() else {
                    if lock(&shared.busy).get_mut(id).is_none_or(|slot| slot.take().is_none()) {
                        return;
                    }
                    continue;
                };
                // Acquisition may have waited or parsed privately after shared
                // fallback. Retire before any render work if the watchdog gave
                // this request to a replacement while initialization ran.
                let stage = if *shared_generation { BusyStage::SharedRender } else { BusyStage::Private };
                if !set_busy_stage(&shared, id, stage) {
                    return;
                }
                if shared.queue.cancel_obsolete(req) {
                    if lock(&shared.busy).get_mut(id).is_none_or(|slot| slot.take().is_none()) {
                        return;
                    }
                    continue;
                }
                if *shared_generation && !shared.parser.valid.load(Ordering::Acquire) {
                    if lock(&shared.busy).get_mut(id).is_none_or(|slot| slot.take().is_none()) {
                        return;
                    }
                    break Some((
                        finish(req, start, Err(("the shared parser was retired".into(), false)), Vec::new()),
                        vec![request_valid, shared.parser.valid.clone()],
                    ));
                }
                #[cfg(test)]
                {
                    shared.render_started.fetch_add(1, Ordering::Relaxed);
                    let shared_delay = *lock(&shared.shared_render_delay);
                    if *shared_generation && let Some(delay) = shared_delay {
                        std::thread::sleep(delay);
                    }
                    // Copy out first: a guard held in the `if let` would block the other workers.
                    let slow = *lock(&shared.slow_page);
                    if let Some((page, delay)) = slow
                        && page == req.page
                    {
                        let deadline = std::time::Instant::now() + delay;
                        while std::time::Instant::now() < deadline && !request_cancelled.load(Ordering::Acquire) {
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                    }
                }
                #[cfg(all(test, not(target_arch = "wasm32")))]
                let render_gate = lock(&shared.render_gates)
                    .iter()
                    .find(|gate| {
                        gate.page == req.page
                            && gate.shared_generation == *shared_generation
                            && gate.claimed.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_ok()
                    })
                    .cloned();
                #[cfg(all(test, not(target_arch = "wasm32")))]
                if let Some(gate) = &render_gate {
                    gate.entered.wait();
                    gate.release.wait();
                }
                cache.refresh_if_full();
                let settings = warning_settings(&worker_settings(&config, &request_cancelled), warnings.clone());
                lock(&warnings).clear();
                let decodes = hayro::hayro_interpret::image_decodes_on_this_thread();
                let r = catch_unwind(AssertUnwindSafe(|| {
                    #[cfg(test)]
                    if *lock(&shared.panic_page) == Some(req.page) {
                        panic!("injected page panic");
                    }
                    match pdf {
                        Some(pdf) => render_page(pdf, &cache.cache.borrow(), &settings, &config, req),
                        None => Err(("the document could not be parsed".into(), false)),
                    }
                }))
                .unwrap_or_else(|panic| Err((format!("renderer crashed on page {}: {}", req.page + 1, panic_message(&panic)), true)));
                shared.image_decodes.fetch_add(hayro::hayro_interpret::image_decodes_on_this_thread().saturating_sub(decodes), Ordering::Relaxed);
                let request_warnings = take_warnings(&warnings);
                // If the watchdog cleared our slot meanwhile, it already answered for this request
                // and started a replacement: drop the late result and retire.
                let abandoned = lock(&shared.busy).get_mut(id).is_none_or(|slot| slot.take().is_none());
                if abandoned {
                    #[cfg(all(test, not(target_arch = "wasm32")))]
                    if let Some(gate) = render_gate {
                        gate.finished.wait();
                    }
                    return;
                }
                let panicked = matches!(r, Err((_, true)));
                if panicked {
                    shared.parser.abandon();
                    lock(&shared.stuck).insert(req.into());
                    break Some((finish(req, start, r, request_warnings), vec![request_valid]));
                }
                let mut valid = vec![request_valid];
                if *shared_generation {
                    valid.push(shared.parser.valid.clone());
                }
                if *shared_generation && !shared.parser.valid.load(Ordering::Acquire) {
                    break Some((finish(req, start, r, request_warnings), valid));
                }
                if out.send_valid_with_tokens(finish(req, start, r, request_warnings), valid).is_err() {
                    return;
                }
            }
        }; // drop the parser and its borrowing cache before delivering reset_result
        if let Some((page, valid)) = reset_result
            && out.send_valid_with_tokens(page, valid).is_err()
        {
            return;
        }
    }
}
