//! Test-only hooks: injected refresh panics and counts of the secondary page scans.

thread_local! {
    static SECONDARY_SCAN_COUNTS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    static REFRESH_PANICS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static BREAK_PAGE_TREE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

thread_local! {
    static REFRESH_WRITE_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Working files an edit's refresh wrote on a thread of its own, in this process.
static REFRESH_WRITES_OFF_THREAD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Make the next refresh on this thread panic while it writes the working file (on whichever
/// thread it writes it).
pub(crate) fn panic_in_next_refresh_write() {
    REFRESH_WRITE_PANIC.with(|b| b.set(true));
}

/// [`panic_in_next_refresh_write`], read once by the refresh on this thread.
pub(crate) fn take_refresh_write_panic() -> bool {
    REFRESH_WRITE_PANIC.with(|b| b.replace(false))
}

pub(crate) fn record_refresh_write_off_thread() {
    REFRESH_WRITES_OFF_THREAD.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// Working files refreshes wrote together with their display copy, as one file, in this process.
static REFRESH_WRITTEN_TOGETHER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn record_refresh_written_together() {
    REFRESH_WRITTEN_TOGETHER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// How many working files refreshes wrote together with their display copy as one file, in this
/// process (other tests running at the same time add theirs: only an increase means something).
pub(crate) fn refresh_written_together() -> usize {
    REFRESH_WRITTEN_TOGETHER.load(std::sync::atomic::Ordering::Relaxed)
}

/// How many working files refreshes wrote on a thread of their own, in this process (other tests
/// running at the same time add theirs: only an increase means something).
pub(crate) fn refresh_writes_off_thread() -> usize {
    REFRESH_WRITES_OFF_THREAD.load(std::sync::atomic::Ordering::Relaxed)
}

/// Make the next edit on this thread leave a catalog without `/Pages`, as a broken edit would.
pub(crate) fn break_page_tree_on_next_edit() {
    BREAK_PAGE_TREE.with(|b| b.set(true));
}

/// Apply [`break_page_tree_on_next_edit`] to an edit's result, once.
pub(crate) fn maybe_break_page_tree(next: &mut pidf_cos::Document) {
    if BREAK_PAGE_TREE.with(|b| b.replace(false))
        && let Some(root) = next.root()
        && let Some(mut catalog) = next.get(root).as_dict().cloned()
    {
        catalog.remove(b"Pages");
        next.set(root, pidf_cos::Object::Dict(catalog));
    }
}

pub(crate) fn panic_on_refresh(count: usize) {
    REFRESH_PANICS.with(|n| n.set(count));
}

pub(crate) fn check_refresh_panic() {
    REFRESH_PANICS.with(|n| {
        let rem = n.get();
        if rem > 0 {
            n.set(rem - 1);
            panic!("injected refresh panic");
        }
    });
}

pub(crate) fn reset_secondary_scan_counts() {
    SECONDARY_SCAN_COUNTS.with(|counts| counts.set((0, 0)));
}

pub(crate) fn secondary_scan_counts() -> (usize, usize) {
    SECONDARY_SCAN_COUNTS.with(std::cell::Cell::get)
}

pub(crate) fn record_marker_scan() {
    SECONDARY_SCAN_COUNTS.with(|counts| {
        let (markers, links) = counts.get();
        counts.set((markers + 1, links));
    });
}

pub(crate) fn record_link_scan() {
    SECONDARY_SCAN_COUNTS.with(|counts| {
        let (markers, links) = counts.get();
        counts.set((markers, links + 1));
    });
}

thread_local! {
    static FULL_REFRESHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A whole-document refresh (re-inspection) ran on this thread.
pub(crate) fn record_full_refresh() {
    FULL_REFRESHES.with(|n| n.set(n.get() + 1));
}

/// How many whole-document refreshes ran on this thread since the last call, and starts over.
pub(crate) fn take_full_refreshes() -> usize {
    FULL_REFRESHES.with(|n| n.replace(0))
}
