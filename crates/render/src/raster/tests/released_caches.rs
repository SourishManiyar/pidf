//! A render pool whose document is not on screen lets go of its caches (decoded images, and each
//! worker's fonts, objects and outlines) but keeps its threads and its parse
//! ([`RenderPool::release_caches`], step 5a): showing the document again parses nothing, decodes
//! its images again as pages need them, and draws the same pixels.

use super::shared_render_cache::{document, page_request, scan};
use super::*;

/// Wait until `done`, or fail after 30 s.
fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

fn whole_page(page: usize) -> RenderRequest {
    page_request(page, RequestKind::Pixels)
}

/// The scan's page, drawn by `pool`.
fn draw(pool: &RenderPool, request: RenderRequest) -> RenderedPage {
    pool.set_queue(vec![request]);
    let page = receive_before_deadline(pool);
    assert!(page.error.is_none(), "{:?}", page.error);
    page
}

#[test]
fn released_caches_free_the_decoded_images_and_keep_the_threads_and_the_parse() {
    let pool = RenderPool::new(Arc::new(scan()), 1, RenderConfig::default());
    let first = draw(&pool, whole_page(0));
    assert_eq!(pool.shared.image_decodes.load(Ordering::Relaxed), 1);
    let held = pool.decoded_image_bytes();
    assert!(held >= 1200 * 1200 * 3, "the scan is cached decoded: {held} bytes");
    assert_eq!(pool.stats().parser_builds, 1);

    // The tab is hidden: its queue empties, then its caches go.
    pool.set_queue(Vec::new());
    pool.release_caches();
    assert_eq!(pool.decoded_image_bytes(), 0, "the pool's decoded images are gone");
    // The idle worker is woken to let go of its own cache, which held the old images too.
    until("the worker to let go", || pool.shared.worker_releases.load(Ordering::Relaxed) == 1);
    assert_eq!(pool.threads(), 1, "the thread stays");

    // Shown again: the same pixels, no parse, the image decoded again.
    let again = draw(&pool, whole_page(0));
    assert!(again.rgba == first.rgba, "the same pixels");
    assert_eq!(pool.stats().parser_builds, 1, "nothing is parsed again");
    assert_eq!(pool.shared.image_decodes.load(Ordering::Relaxed), 2, "the image is decoded again, when the page needs it");
    assert!(pool.decoded_image_bytes() >= held);
}

#[test]
fn releasing_again_does_nothing_until_work_is_queued() {
    let pool = RenderPool::new(Arc::new(document(2, false)), 1, RenderConfig::default());
    draw(&pool, whole_page(0));
    pool.set_queue(Vec::new());
    pool.release_caches();
    until("the worker to let go", || pool.shared.worker_releases.load(Ordering::Relaxed) == 1);
    // Every hidden frame calls it.
    for _ in 0..5 {
        pool.release_caches();
    }
    assert_eq!(pool.shared.releases.load(Ordering::Relaxed), 1, "once per hiding");
    draw(&pool, whole_page(1));
    pool.set_queue(Vec::new());
    pool.release_caches();
    assert_eq!(pool.shared.releases.load(Ordering::Relaxed), 2, "hidden again after showing");
    until("the worker to let go again", || pool.shared.worker_releases.load(Ordering::Relaxed) == 2);
}

/// A worker drawing when the caches are released finishes its page, then lets go of them; the
/// page is the one asked for.
#[test]
fn a_worker_rendering_during_a_release_lets_go_after_its_page() {
    use std::sync::Barrier;
    let pool = RenderPool::new(Arc::new(scan()), 1, RenderConfig::default());
    let first = draw(&pool, whole_page(0));
    let (entered, release) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
    let tile = RenderRequest { tile: Some(Tile { x: 0, y: 0, w: 200, h: 200 }), ..whole_page(0) };
    *lock(&pool.shared.render_gates) = vec![RenderGate {
        page: 0,
        shared_generation: true,
        claimed: Arc::default(),
        entered: entered.clone(),
        release: release.clone(),
        finished: Arc::new(Barrier::new(2)),
    }];
    pool.set_queue(vec![tile]);
    entered.wait();
    pool.release_caches();
    assert_eq!(pool.shared.worker_releases.load(Ordering::Relaxed), 0, "not while it draws");
    release.wait();
    let drawn = receive_before_deadline(&pool);
    assert!(drawn.error.is_none(), "{:?}", drawn.error);
    assert_eq!(drawn.request, tile);
    // Its result went out with the old cache; it lets go before the next request (it is woken
    // by taking the result).
    until("the worker to let go", || pool.shared.worker_releases.load(Ordering::Relaxed) == 1);
    let again = draw(&pool, whole_page(0));
    assert!(again.rgba == first.rgba);
    assert_eq!(pool.stats().parser_builds, 1);
}

/// A pool without threads renders through one renderer on the calling thread: releasing drops
/// that renderer's cache there, and keeps its parse.
#[test]
fn an_inline_pool_lets_go_of_its_renderers_cache() {
    let count = || DOC_CACHES.with(|caches| caches.borrow().len());
    let before = count();
    let pool = RenderPool::new_inline(Arc::new(document(1, false)), RenderConfig::default());
    pool.set_queue(vec![whole_page(0)]);
    let first = pool.try_recv().expect("rendered inline");
    assert_eq!(count(), before + 1);
    pool.release_caches();
    assert_eq!(count(), before, "its cache is gone");
    pool.set_queue(vec![whole_page(0)]);
    let again = pool.try_recv().expect("rendered inline");
    assert!(again.rgba == first.rgba);
    assert_eq!(pool.stats().parser_builds, 1, "nothing is parsed again");
}

/// Measurement for the step 5a report (run with `--ignored --nocapture`): a hidden tab's memory
/// before and after its caches go, and the cost of showing it again.
#[test]
#[ignore = "measurement; prints numbers"]
fn measure_a_hidden_tabs_memory_and_switching_back() {
    fn rss_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS:")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()))
            .unwrap_or(0)
    }
    // One worker, so that "it let go" means every cache of the pool did.
    let pool = RenderPool::new(Arc::new(scan()), 1, RenderConfig::default());
    let t = std::time::Instant::now();
    let first = draw(&pool, whole_page(0));
    let first_ms = t.elapsed().as_secs_f64() * 1e3;
    // Tiles too, as a zoomed-in view keeps.
    for x in [0, 200] {
        draw(&pool, RenderRequest { tile: Some(Tile { x, y: 0, w: 200, h: 200 }), scale: 2.0, ..whole_page(0) });
    }
    // Drawn again with the caches kept: what showing the tab cost before.
    let t = std::time::Instant::now();
    draw(&pool, whole_page(0));
    let warm_ms = t.elapsed().as_secs_f64() * 1e3;
    let (bytes_before, rss_before) = (pool.decoded_image_bytes(), rss_kib());
    pool.set_queue(Vec::new());
    pool.release_caches();
    until("the workers to let go", || pool.shared.worker_releases.load(Ordering::Relaxed) >= 1);
    std::thread::sleep(std::time::Duration::from_millis(100));
    let (bytes_after, rss_after) = (pool.decoded_image_bytes(), rss_kib());
    let t = std::time::Instant::now();
    let again = draw(&pool, whole_page(0));
    let again_ms = t.elapsed().as_secs_f64() * 1e3;
    assert!(again.rgba == first.rgba);
    println!(
        "decoded images: {bytes_before} -> {bytes_after} bytes; VmRSS {rss_before} -> {rss_after} KiB; \
         first draw {first_ms:.1} ms (parse + decode), with caches kept {warm_ms:.1} ms, \
         after showing again {again_ms:.1} ms (decode, no parse); \
         parses {}, image decodes {}",
        pool.stats().parser_builds,
        pool.shared.image_decodes.load(Ordering::Relaxed)
    );
}
