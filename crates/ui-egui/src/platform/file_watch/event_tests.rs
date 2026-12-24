//! The watcher's worker with OS file events (F-18): changes are found through events, files are
//! looked at only every [`BACKSTOP`] while nothing happens, and polling every [`IDLE`] takes
//! over where events are unavailable.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use super::*;

/// A version of a "PDF" the watcher accepts (it only checks for `%%EOF` at the end).
fn version(k: usize) -> Vec<u8> {
    format!("%PDF-1.7\n% version {k}\n{}\n%%EOF\n", "x".repeat(k)).into_bytes()
}

/// A fresh folder, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new(test: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("pidf-watch-events-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// `name` in it, written with `bytes`.
    fn file(&self, name: &str, bytes: &[u8]) -> String {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A worker watching `paths`, with its inbox, what it found and its metadata looks.
struct Worker {
    inbox: mpsc::Sender<Msg>,
    found: Arc<Mutex<Vec<Changed>>>,
    looks: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// With file events, or (`events` false) polling every file as the worker did before F-18.
    fn start(paths: &[&str], events: bool) -> Self {
        let (inbox, rx) = mpsc::channel();
        let watcher = if events { Watcher::with_events(inbox.clone()) } else { Watcher::default() };
        let looks = watcher.looks.clone();
        let found: Arc<Mutex<Vec<Changed>>> = Arc::default();
        let out = found.clone();
        let thread = std::thread::spawn(move || serve(&rx, watcher, &out, &|| {}));
        let list =
            paths.iter().enumerate().map(|(i, p)| Watched { doc: DocId(i as u64), path: (*p).to_owned(), known: Stamp::at(p), epoch: 0 }).collect();
        inbox.send(Msg::List(list)).unwrap();
        Self { inbox, found, looks, thread: Some(thread) }
    }

    fn looks(&self) -> u64 {
        self.looks.load(Ordering::Relaxed)
    }

    /// What it found within `within`, once something is found.
    fn found_within(&self, within: Duration) -> Option<(Vec<Changed>, Duration)> {
        let start = Instant::now();
        while start.elapsed() < within {
            let found = std::mem::take(&mut *self.found.lock().unwrap());
            if !found.is_empty() {
                return Some((found, start.elapsed()));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        None
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.inbox.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

/// Wait until the worker has looked at its `files` once and has been left alone: with events,
/// it looks at nothing more until something happens or the backstop comes.
fn settle_in(worker: &Worker, files: u64) {
    let start = Instant::now();
    while worker.looks() < files {
        assert!(start.elapsed() < Duration::from_secs(5), "the first look");
        std::thread::sleep(Duration::from_millis(5));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(worker.looks(), files, "with events, no look between events");
}

/// Within this, a change is found through its event: the backstop look is 2 s away.
const BY_EVENT: Duration = Duration::from_millis(1200);

#[test]
fn an_outside_change_is_found_through_its_event() {
    let folder = Folder::new("change");
    let path = folder.file("thesis.pdf", &version(1));
    let worker = Worker::start(&[&path], true);
    settle_in(&worker, 1);
    std::fs::write(&path, version(2)).unwrap();
    let (found, after) = worker.found_within(BY_EVENT).expect("found through its event, before the backstop");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].bytes.as_slice(), version(2).as_slice());
    assert!(after >= SETTLE, "read only once it settled");
    // Writes to other files in the folder (a build's .aux and .log) don't make it look.
    let looks = worker.looks();
    folder.file("thesis.aux", b"aux");
    folder.file("thesis.log", b"log");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(worker.looks(), looks, "other files' events cost nothing");
}

#[test]
fn a_file_replaced_by_a_rename_is_found() {
    let folder = Folder::new("rename");
    let path = folder.file("thesis.pdf", &version(1));
    let worker = Worker::start(&[&path], true);
    settle_in(&worker, 1);
    // An editor saving atomically: a new file, renamed over the old one.
    let temp = folder.file(".thesis.pdf.tmp", &version(3));
    std::fs::rename(&temp, &path).unwrap();
    let (found, _) = worker.found_within(BY_EVENT).expect("found through its event");
    assert_eq!(found[0].bytes.as_slice(), version(3).as_slice());
    // And again: the watch follows the name, not the replaced file.
    let temp = folder.file(".thesis.pdf.tmp", &version(4));
    std::fs::rename(&temp, &path).unwrap();
    let (found, _) = worker.found_within(BY_EVENT).expect("found through its event again");
    assert_eq!(found[0].bytes.as_slice(), version(4).as_slice());
}

#[test]
fn a_file_deleted_and_created_again_is_found() {
    let folder = Folder::new("recreate");
    let path = folder.file("thesis.pdf", &version(1));
    let worker = Worker::start(&[&path], true);
    settle_in(&worker, 1);
    std::fs::remove_file(&path).unwrap();
    assert!(worker.found_within(Duration::from_millis(300)).is_none(), "a missing file is no version");
    std::fs::write(&path, version(5)).unwrap();
    let (found, _) = worker.found_within(BY_EVENT).expect("found through its event");
    assert_eq!(found[0].bytes.as_slice(), version(5).as_slice());
}

/// An event for a version seen just before doesn't read it early: a changed file is read only
/// once seen the same [`SETTLE`] apart, however often events make the worker look.
#[test]
fn a_change_is_read_only_once_it_has_settled_however_many_events_come() {
    let folder = Folder::new("settle");
    let path = folder.file("thesis.pdf", &version(1));
    let mut watcher = Watcher::default();
    watcher.set(vec![Watched { doc: DocId(1), path: path.clone(), known: Stamp::at(&path), epoch: 0 }]);
    std::fs::write(&path, version(2)).unwrap();
    let t0 = Instant::now();
    let (found, settling) = watcher.look(t0, false, SETTLE);
    assert!(found.is_empty() && settling, "seen changed: wait for it to settle");
    // Events make it look again, too soon.
    for ms in [1, 10, 39] {
        let at = t0 + Duration::from_millis(ms);
        watcher.files[0].next = at;
        let (found, settling) = watcher.look(at, false, SETTLE);
        assert!(found.is_empty() && settling, "not read {ms} ms after it was seen");
        assert_eq!(watcher.files[0].next, t0 + SETTLE, "looked at again once it can have settled");
    }
    let (found, _) = watcher.look(t0 + SETTLE, false, SETTLE);
    assert_eq!(found.len(), 1, "read once it stayed the same for {SETTLE:?}");
}

/// F-18's measure: metadata looks while nothing changes, with events and with the polling
/// worker it replaced.
#[test]
fn idle_files_are_looked_at_only_by_the_backstop() {
    let folder = Folder::new("idle");
    let paths: Vec<String> = (0..4).map(|k| folder.file(&format!("doc{k}.pdf"), &version(k))).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let window = Duration::from_millis(1500);
    let evented = Worker::start(&paths, true);
    let polled = Worker::start(&paths, false);
    settle_in(&evented, 4);
    let (e0, p0) = (evented.looks(), polled.looks());
    std::thread::sleep(window);
    let (e, p) = (evented.looks() - e0, polled.looks() - p0);
    // Polling: 4 files every 250 ms. Events: nothing within the 2 s backstop.
    assert!(p >= 4 * 4, "polling looked {p} times");
    assert_eq!(e, 0, "with events, idle files aren't looked at");
}

#[test]
fn files_are_polled_once_the_event_source_fails() {
    let folder = Folder::new("failed");
    let path = folder.file("thesis.pdf", &version(1));
    let worker = Worker::start(&[&path], true);
    settle_in(&worker, 1);
    worker.inbox.send(Msg::Failed).unwrap();
    std::thread::sleep(Duration::from_millis(30));
    let before = worker.looks();
    std::thread::sleep(Duration::from_millis(800));
    assert!(worker.looks() - before >= 2, "polled every {IDLE:?}");
    std::fs::write(&path, version(6)).unwrap();
    let (found, _) = worker.found_within(BY_EVENT).expect("found by polling");
    assert_eq!(found[0].bytes.as_slice(), version(6).as_slice());
}

#[test]
fn a_rescan_or_an_event_from_an_unknown_folder_looks_at_every_file() {
    let folder = Folder::new("rescan");
    let a = folder.file("a.pdf", &version(1));
    let b = folder.file("b.pdf", &version(2));
    let (send, _rx) = mpsc::channel();
    let mut watcher = Watcher::with_events(send);
    watcher.set(vec![
        Watched { doc: DocId(1), path: a.clone(), known: Stamp::at(&a), epoch: 0 },
        Watched { doc: DocId(2), path: b.clone(), known: Stamp::at(&b), epoch: 0 },
    ]);
    let now = Instant::now();
    let later = now + BACKSTOP;
    let all_due = |w: &Watcher| w.files.iter().all(|e| e.next <= now);
    if watcher.files.iter().any(|e| e.source.is_none()) {
        // No events here (the OS refused the watch): every file is polled, nothing to test.
        return;
    }
    for e in &mut watcher.files {
        e.next = later;
    }
    // b's event: only b.
    let b_path = watcher.files[1].source.as_ref().map(|s| s.dir.join(&s.name)).unwrap();
    watcher.on_event(Msg::Event(vec![b_path]), now);
    assert_eq!((watcher.files[0].next, watcher.files[1].next), (later, now));
    watcher.files[1].next = later;
    watcher.on_event(Msg::Rescan, now);
    assert!(all_due(&watcher));
    for e in &mut watcher.files {
        e.next = later;
    }
    watcher.on_event(Msg::Event(vec![PathBuf::from("/somewhere/else/a.pdf")]), now);
    assert!(all_due(&watcher), "a path spelt otherwise: look at every file");
}

#[test]
fn mount_types_are_read_from_mountinfo() {
    let mountinfo = "\
22 1 259:3 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p3 rw
40 22 0:36 / /home rw,relatime shared:20 - btrfs /dev/sda1 rw
41 22 0:40 / /mnt/nas rw,relatime shared:21 - nfs4 nas:/export rw
42 22 0:41 / /mnt/my\\040share rw,relatime shared:22 - cifs //srv/share rw
43 22 0:42 / /run/user/1000/doc rw,nosuid shared:23 - fuse.portal portal rw
44 22 0:43 / /mnt/usb rw shared:24 - fuseblk /dev/sdb1 rw
";
    let kind = |p: &str| events::mount_type(mountinfo, Path::new(p));
    assert_eq!(kind("/home/me/thesis.pdf"), Some("btrfs"));
    assert_eq!(kind("/tmp/a.pdf"), Some("ext4"));
    assert_eq!(kind("/mnt/nas/papers/a.pdf"), Some("nfs4"));
    assert_eq!(kind("/mnt/nasty/a.pdf"), Some("ext4"), "a mount point is a whole path component");
    assert_eq!(kind("/mnt/my share/a.pdf"), Some("cifs"));
    assert_eq!(kind("/run/user/1000/doc/1234/a.pdf"), Some("fuse.portal"));
    for (kind, network) in
        [("ext4", false), ("btrfs", false), ("fuseblk", false), ("nfs4", true), ("cifs", true), ("fuse.portal", true), ("fuse.sshfs", true)]
    {
        assert_eq!(events::network_type(kind), network, "{kind}");
    }
}

/// Measurement for the step 5a report (run with `--ignored --nocapture`): metadata looks per
/// second while 5 open files stay unchanged, polling (before F-18) and with events.
#[test]
#[ignore = "measurement; prints numbers"]
fn measure_idle_looks_per_second() {
    let folder = Folder::new("measure");
    let paths: Vec<String> = (0..5).map(|k| folder.file(&format!("doc{k}.pdf"), &version(k))).collect();
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let window = Duration::from_secs(10);
    let evented = Worker::start(&paths, true);
    let polled = Worker::start(&paths, false);
    settle_in(&evented, 5);
    let (e0, p0) = (evented.looks(), polled.looks());
    std::thread::sleep(window);
    let (e, p) = (evented.looks() - e0, polled.looks() - p0);
    let secs = window.as_secs_f64();
    println!("5 idle files over {secs} s: polling {p} looks ({:.1}/s), events {e} looks ({:.1}/s)", p as f64 / secs, e as f64 / secs);
}
