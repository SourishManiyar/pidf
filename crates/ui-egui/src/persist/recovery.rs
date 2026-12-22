//! Autosave and crash recovery.
//!
//! While documents have unsaved changes, their working file is written every
//! `AUTOSAVE_SECS` to a recovery folder in the user's data directory. Each entry is
//! `<key>.pdf` plus `<key>.json` (name, original path, time). Saving, discarding or closing a
//! document removes its entry. At startup the app offers snapshots even when their metadata is
//! missing or damaged; those recover without an original path, so saving asks for a destination.
//! A recovered document's original path is only a suggestion: the folder is the user's, but
//! anyone who can write it can name any file in a sidecar, so the first Save after recovering
//! asks where, starting at that path, and later saves write where the user chose (#3923).
//!
//! Encrypted documents are stored encrypted (the working file is), so recovery never writes
//! plaintext of a protected document to disk. The web build has no recovery store yet.
//!
//! On Unix the folder is owner-only (`0o700`), so other accounts on the machine can't read the
//! snapshots of documents that aren't encrypted.
//!
//! A running instance holds an exclusively locked `instance-<pid>-<n>.lock` in the folder and
//! names it in the snapshots it writes, so a second instance can tell live autosaves from a
//! crash's leftovers and neither offers nor discards them (#2166). The OS releases the lock
//! when the process dies.
//!
//! The periodic autosave hands its snapshots to a background writer ([`writer`]), so the window
//! doesn't wait for the write. Removing an entry, `autosave_now` and quitting wait for it.

pub(crate) mod writer;

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::PiDFApp;

/// How often unsaved changes are written to the recovery folder.
pub const AUTOSAVE_SECS: f64 = 60.0;

/// What a recovery entry records next to the PDF bytes.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecoveryMeta {
    pub key: String,
    pub name: String,
    /// Where the document was saved before. After recovery the first Save offers it in the
    /// Save As dialog rather than writing it unasked (#3923).
    pub path: Option<String>,
    /// Seconds since the Unix epoch when the snapshot was taken.
    pub saved_at: u64,
    /// The bytes are encrypted; recovering asks for the password.
    pub encrypted: bool,
    /// The lock file of the instance that wrote the snapshot (see the module doc); missing in
    /// snapshots from before it.
    #[serde(default)]
    pub instance: Option<String>,
}

/// The recovery folder.
#[derive(Clone, Debug)]
pub struct RecoveryStore {
    dir: PathBuf,
    /// This instance's lock, held while it runs and shared by the store's clones (one store,
    /// one instance). Unset until [`claim`](Self::claim); `Some(None)` when claiming failed
    /// (the folder can't be written, or the platform has no file locks).
    lock: Arc<OnceLock<Option<InstanceLock>>>,
    /// Tests: holds each write until it is opened, like a slow disk.
    #[cfg(test)]
    gate: Option<Arc<test_gate::Gate>>,
}

/// An open, exclusively locked `instance-<pid>-<n>.lock` in the folder, released and removed
/// with the last clone of its store.
#[derive(Debug)]
struct InstanceLock {
    name: String,
    path: PathBuf,
    file: File,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Tells this process's stores apart: tests make several, and a dropped one's lock is free.
static CLAIMS: AtomicU64 = AtomicU64::new(0);

impl RecoveryStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            lock: Arc::default(),
            #[cfg(test)]
            gate: None,
        }
    }

    /// Create the folder if it is missing. On Unix only the owner may open it: snapshots are
    /// unsaved copies of open documents, and with the default mode other accounts on the
    /// machine could read them. A folder an earlier version made is tightened too. A volume
    /// that can't change modes (FAT, some network shares) works as before, with one warning in
    /// the log.
    fn create_dir(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let open_to_others = std::fs::metadata(&self.dir).is_ok_and(|m| m.permissions().mode() & 0o077 != 0);
            if open_to_others && let Err(e) = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700)) {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| log::warn!("recovery folder {} can't be made owner-only: {e}", self.dir.display()));
            }
        }
        Ok(())
    }

    /// Mark the folder as in use by a running instance (see the module doc). Without a lock
    /// (the folder can't be written, or the platform has no file locks) snapshots are written
    /// and offered as before.
    pub fn claim(&self) {
        self.lock.get_or_init(|| {
            if let Err(e) = self.create_dir() {
                log::warn!("recovery folder {} can't be made: {e}", self.dir.display());
                return None;
            }
            let name = format!("instance-{}-{}.lock", std::process::id(), CLAIMS.fetch_add(1, Ordering::Relaxed));
            let path = self.dir.join(&name);
            let locked = File::options().read(true).write(true).create(true).truncate(false).open(&path).and_then(|file| match file.try_lock() {
                Ok(()) => Ok(file),
                Err(TryLockError::WouldBlock) => Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "held by another instance")),
                Err(TryLockError::Error(e)) => Err(e),
            });
            match locked {
                Ok(file) => Some(InstanceLock { name, path, file }),
                Err(e) => {
                    let _ = std::fs::remove_file(&path);
                    log::warn!("recovery folder {} can't be claimed: {e}", self.dir.display());
                    None
                }
            }
        });
    }

    fn own_lock(&self) -> Option<&InstanceLock> {
        self.lock.get().and_then(Option::as_ref)
    }

    /// The name of this instance's lock file, for the snapshots it writes.
    pub fn instance(&self) -> Option<String> {
        self.own_lock().map(|l| l.name.clone())
    }

    /// Whether `meta` was written by another instance that is still running. A lock file that
    /// is no longer held is a crash's leftover and is removed. The name comes from the sidecar,
    /// which is untrusted, so only a plain `instance-….lock` name in the folder is looked at.
    fn written_by_a_live_instance(&self, meta: &RecoveryMeta) -> bool {
        let Some(name) = meta.instance.as_deref() else { return false };
        if self.own_lock().is_some_and(|l| l.name == name) {
            return false;
        }
        let plain = name.starts_with("instance-")
            && name.ends_with(".lock")
            && !name.contains("..")
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        if !plain {
            return false;
        }
        let path = self.dir.join(name);
        let Ok(file) = File::options().read(true).write(true).open(&path) else { return false };
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => true,
            Ok(()) => {
                let _ = file.unlock();
                drop(file);
                let _ = std::fs::remove_file(&path);
                false
            }
            // Can't tell (no file locks here): offered, as before.
            Err(TryLockError::Error(_)) => false,
        }
    }

    /// `Recovery` in the portable data folder in portable mode ([`crate::portable`]), otherwise
    /// the platform's per-user data folder: `~/Library/Application Support/PiDF/Recovery`
    /// (macOS), `%LOCALAPPDATA%\PiDF\Recovery` (Windows), or
    /// `$XDG_DATA_HOME/pidf/recovery` / `~/.local/share/pidf/recovery` (others).
    pub fn default_dir() -> Option<PathBuf> {
        if let Some(dir) = crate::portable::data_dir() {
            return Some(dir.join("Recovery"));
        }
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        if cfg!(target_os = "macos") {
            env("HOME").map(|h| h.join("Library/Application Support/PiDF/Recovery"))
        } else if cfg!(windows) {
            env("LOCALAPPDATA").map(|d| d.join("PiDF").join("Recovery"))
        } else {
            env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share"))).map(|d| d.join("pidf/recovery"))
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// The OCR Verify screen's per-language user dictionary folder, next to the recovery store:
/// the portable data folder's `Dictionary` in portable mode ([`crate::portable`]), otherwise
/// `…/PiDF/Dictionary` in the platform's per-user data folder. `None` where files are not
/// kept (the web build).
pub fn default_dictionary_dir() -> Option<PathBuf> {
    if let Some(dir) = crate::portable::data_dir() {
        return Some(dir.join("Dictionary"));
    }
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    if cfg!(target_os = "macos") {
        env("HOME").map(|h| h.join("Library/Application Support/PiDF/Dictionary"))
    } else if cfg!(windows) {
        env("LOCALAPPDATA").map(|d| d.join("PiDF").join("Dictionary"))
    } else {
        env("XDG_DATA_HOME").or_else(|| env("HOME").map(|h| h.join(".local/share"))).map(|d| d.join("pidf/dictionary"))
    }
}

impl RecoveryStore {
    /// Write (or replace) an entry. The PDF is written before its metadata, both atomically, so
    /// a listed entry always has complete bytes.
    pub fn write(&self, meta: &RecoveryMeta, bytes: &[u8]) -> std::io::Result<()> {
        #[cfg(test)]
        if let Some(gate) = &self.gate {
            gate.pass();
        }
        self.create_dir()?;
        crate::editing::write_atomically(&self.dir.join(format!("{}.pdf", meta.key)).to_string_lossy(), bytes)?;
        let json = serde_json::to_vec_pretty(meta).map_err(std::io::Error::other)?;
        crate::editing::write_atomically(&self.dir.join(format!("{}.json", meta.key)).to_string_lossy(), &json)
    }

    pub fn remove(&self, key: &str) {
        let _ = std::fs::remove_file(self.dir.join(format!("{key}.json")));
        let _ = std::fs::remove_file(self.dir.join(format!("{key}.pdf")));
    }

    /// Snapshots, newest first, leaving out what another running instance is autosaving.
    /// Listing never removes a snapshot; missing metadata uses the file name.
    pub fn list(&self) -> Vec<RecoveryMeta> {
        let Ok(dir) = std::fs::read_dir(&self.dir) else { return Vec::new() };
        let mut out = Vec::new();
        for entry in dir.flatten() {
            let path = entry.path();
            if path.extension().and_then(std::ffi::OsStr::to_str) != Some("pdf") || !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let Some(key) = path.file_stem().and_then(std::ffi::OsStr::to_str) else { continue };
            let meta = read_meta(&path.with_extension("json"))
                .and_then(|m| if m.key == key { Ok(m) } else { Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "snapshot key mismatch")) });
            out.push(meta.unwrap_or_else(|e| {
                log::warn!("recovering snapshot without metadata: {}: {e}", path.display());
                let saved_at = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                RecoveryMeta {
                    key: key.to_string(),
                    name: format!("{key}.pdf"),
                    path: None,
                    saved_at,
                    // This is only a display hint; opening the PDF still detects encryption.
                    encrypted: false,
                    instance: None,
                }
            }));
        }
        out.retain(|m| !self.written_by_a_live_instance(m));
        out.sort_by_key(|m| std::cmp::Reverse(m.saved_at));
        out
    }

    /// Rewrite `meta`'s sidecar when it is missing, unreadable or names another key (a snapshot
    /// recovered without metadata), so damaged metadata doesn't stay behind. The PDF is untouched.
    pub fn repair_meta(&self, meta: &RecoveryMeta) {
        let path = self.dir.join(format!("{}.json", meta.key));
        let readable = read_meta(&path).is_ok_and(|m| m.key == meta.key);
        if readable {
            return;
        }
        let written = serde_json::to_vec_pretty(meta)
            .map_err(std::io::Error::other)
            .and_then(|json| crate::editing::write_atomically(&path.to_string_lossy(), &json));
        if let Err(e) = written {
            log::warn!("couldn't replace recovery metadata {}: {e}", path.display());
        }
    }

    ///
    /// Only a regular file is read, and no more than it held when it was opened: anyone who can
    /// write the recovery folder can put a FIFO there, which would hold the read forever, or a
    /// link to a device such as `/dev/zero`, which never ends (#3923). Snapshots have no size
    /// limit of their own, as autosave writes whatever the document holds.
    pub fn read(&self, key: &str) -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        let path = self.dir.join(format!("{key}.pdf"));
        let meta = std::fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the recovery snapshot is not a regular file"));
        }
        let len = meta.len();
        let mut bytes = Vec::new();
        File::open(&path)?.take(len.saturating_add(1)).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > len {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "the recovery snapshot grew while it was read"));
        }
        Ok(bytes)
    }

    /// Remove every entry (clean quit, or "Discard all"), and metadata left without a snapshot.
    pub fn clear(&self) {
        for m in self.list() {
            self.remove(&m.key);
        }
        let Ok(dir) = std::fs::read_dir(&self.dir) else { return };
        for entry in dir.flatten() {
            let path = entry.path();
            // Only sidecars whose PDF is gone: they hold no document content.
            if path.extension().and_then(std::ffi::OsStr::to_str) == Some("json")
                && entry.file_type().is_ok_and(|t| t.is_file())
                && !path.with_extension("pdf").exists()
            {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

/// The most a sidecar may hold. One PiDF writes is a name, a path and a few fields, well under
/// this; anything longer is not one of ours (#3923).
const MAX_META_BYTES: u64 = 64 * 1024;

/// A sidecar's metadata, read through [`MAX_META_BYTES`] so a planted file can't make the start-up
/// listing read gigabytes. A longer file is refused, and its snapshot recovers without metadata.
fn read_meta(path: &Path) -> std::io::Result<RecoveryMeta> {
    use std::io::Read;
    let mut bytes = Vec::new();
    File::open(path)?.take(MAX_META_BYTES.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_META_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "recovery metadata is too large"));
    }
    serde_json::from_slice(&bytes).map_err(std::io::Error::other)
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl PiDFApp {
    /// Turn on autosave into `store`, and look for documents a previous session left behind.
    pub fn enable_recovery(&mut self, store: RecoveryStore) {
        store.claim();
        self.recoverable = store.list();
        if !self.recoverable.is_empty() {
            self.dialog = Some(crate::Dialog::Recovery);
        }
        self.recovery = Some(store);
    }

    /// Write snapshots of documents changed since the last autosave, and wait until they, and
    /// every snapshot the background writer still holds, are on disk (for at most
    /// [`writer::FLUSH_WAIT`]). For what must be on disk before going on: the snapshot after a
    /// frame panic, a renewed entry, and tests.
    pub fn autosave_now(&mut self) {
        self.autosave(false);
        self.flush_autosaves();
    }

    /// Snapshot documents changed since the last autosave. With `in_background` the snapshots go
    /// to the background writer, which is started if needed, and the frame doesn't wait for them.
    /// Once the writer runs, every snapshot goes through it, so an older one never lands after a
    /// newer one. Without a writer (jobs that run inline, no window yet, no threads, or the OS
    /// refused one), they are written here.
    fn autosave(&mut self, in_background: bool) {
        let Some(store) = self.recovery.clone() else { return };
        if in_background {
            self.start_autosave_writer();
        }
        for snap in self.session.autosave_snapshots() {
            let key = self.recovery_keys.entry(snap.doc).or_insert_with(|| format!("{}-{}-{}", now_secs(), std::process::id(), snap.doc.0)).clone();
            let meta =
                RecoveryMeta { key, name: snap.name, path: snap.path, saved_at: now_secs(), encrypted: snap.encrypted, instance: store.instance() };
            let job = writer::Job { doc: snap.doc, store: store.clone(), meta, bytes: snap.bytes };
            match &self.autosave_writer {
                Some(w) => w.submit(job),
                None => {
                    if let Err(e) = job.write() {
                        log::warn!("autosave failed: {e}");
                        // Still due: the next autosave writes it. After `renew_recovery` there is no
                        // older snapshot to fall back on.
                        self.session.autosave_failed(snap.doc);
                    }
                }
            }
        }
        self.take_autosave_failures();
    }

    /// Start the background writer, as other background jobs start: with a window to wake, and
    /// not when jobs run inline.
    fn start_autosave_writer(&mut self) {
        if self.autosave_writer.is_some() || self.run_inline {
            return;
        }
        let Some(ctx) = self.ctx.clone() else { return };
        match writer::AutosaveWriter::start(ctx) {
            Ok(w) => self.autosave_writer = Some(w),
            Err(e) => log::warn!("autosave writes on the app's thread: no background writer ({e})"),
        }
    }

    /// Take in the background writer's failures. The document is due again, so the next autosave
    /// retries it, as when a write here fails. A result for a document closed, saved or renewed
    /// meanwhile no longer matches its key and is dropped.
    fn take_autosave_failures(&mut self) {
        let Some(w) = &self.autosave_writer else { return };
        for failed in w.take_failures() {
            log::warn!("autosave failed: {}", failed.error);
            if self.recovery_keys.get(&failed.doc) == Some(&failed.key) {
                self.session.autosave_failed(failed.doc);
            }
        }
    }

    /// Wait (for at most [`writer::FLUSH_WAIT`]) until the snapshots handed to the background
    /// writer are on disk: in `autosave_now` and when quitting.
    pub(crate) fn flush_autosaves(&mut self) {
        if let Some(w) = &self.autosave_writer {
            w.flush(writer::FLUSH_WAIT);
        }
        self.take_autosave_failures();
    }

    /// Drop a document's recovery entry (it was saved, discarded or closed).
    pub(crate) fn forget_recovery(&mut self, doc: pidf_engine::DocId) {
        // Saved (to a destination the user chose), closed or reloaded from its file: the path is
        // no longer only what the sidecar said.
        self.recovered_paths.remove(&doc);
        if let (Some(store), Some(key)) = (&self.recovery, self.recovery_keys.remove(&doc)) {
            remove_entry(store, self.autosave_writer.as_ref(), &key);
        }
    }

    /// Replace a document's recovery snapshot with its current state now. After an edit that takes
    /// content out (Apply Redactions, Sanitize, Remove Hidden Information), the last snapshot still
    /// holds what went, until the next autosave, and for good if the app is killed before then.
    /// The old entry is off the disk, and the new one on it, before this returns.
    pub(crate) fn renew_recovery(&mut self, doc: pidf_engine::DocId) {
        self.forget_recovery(doc);
        self.autosave_now();
    }

    /// Autosave when the interval has passed (called by `logic`, which also runs while hidden).
    ///
    /// The deadline is monotonic (`web_time::Instant`): egui's input clock does not advance
    /// during a hidden `run_logic`, so using it would stall autosave or restart its interval.
    pub(crate) fn autosave_tick(&mut self, ctx: &egui::Context, now: web_time::Instant) {
        if self.recovery.is_none() {
            return;
        }
        // A background write that failed makes its document due again before the deadline is
        // looked at.
        self.take_autosave_failures();
        // The first tick starts the interval, as the old zero clock did: it does not snapshot
        // immediately just because no deadline had been recorded yet.
        let Some(last) = self.last_autosave else {
            self.last_autosave = Some(now);
            if self.session.has_pending_autosave() {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(AUTOSAVE_SECS));
            }
            return;
        };
        if now.duration_since(last).as_secs_f64() >= AUTOSAVE_SECS {
            self.last_autosave = Some(now);
            self.autosave(true);
        }
        // An idle native window has no input-driven frames. Wake it at the existing
        // autosave deadline, without keeping clean or already-snapshotted documents awake.
        if self.session.has_pending_autosave() {
            let next = self.last_autosave.unwrap_or(now) + std::time::Duration::from_secs_f64(AUTOSAVE_SECS);
            ctx.request_repaint_after(next.saturating_duration_since(now));
        }
    }

    /// Reopen recovered documents (`keys`), as unsaved changes at their original paths.
    pub fn recover(&mut self, keys: &[String]) {
        let Some(store) = self.recovery.clone() else { return };
        for key in keys {
            let Some(meta) = self.recoverable.iter().find(|m| &m.key == key).cloned() else { continue };
            #[cfg(not(target_arch = "wasm32"))]
            if self.ctx.is_some() && !self.run_inline {
                self.startup_superseded = true;
                let result = self.schedule_open(crate::OpenRequest {
                    name: meta.name.clone(),
                    path: None,
                    stamp: None,
                    input: crate::open_worker::Input::Recovery(store.clone(), key.clone()),
                    password: None,
                    activate: true,
                    after_open: None,
                    recovered: Some(meta.clone()),
                    then: None,
                    from_attachment: None,
                    from_portfolio: false,
                });
                if let Err(error) = result {
                    self.notify_fmt("Couldn't recover {name}: {e}", &[("name", &meta.name), ("e", &error)]);
                }
                continue;
            }
            let bytes = match store.read(key) {
                Ok(b) => b,
                Err(e) => {
                    self.notify_fmt("Couldn't recover {name}: {e}", &[("name", &meta.name), ("e", &e.to_string())]);
                    continue;
                }
            };
            match self.open_bytes(&meta.name, None, bytes) {
                Ok(()) if self.password_prompt.is_none() => self.finish_recovery(&meta),
                // Encrypted: the password prompt opens it, and finishes its recovery once it
                // does. The association travels with the prompt, so cancelling it cannot hand
                // this snapshot's path to the next document that is unlocked (#813).
                Ok(()) => {
                    if let Some(prompt) = self.password_prompt.as_mut() {
                        prompt.recovered = Some(meta.clone());
                    }
                }
                Err(e) => self.notify_fmt("Couldn't recover {name}: {e}", &[("name", &meta.name), ("e", &e.to_string())]),
            }
        }
        self.recoverable.retain(|m| !keys.contains(&m.key));
    }

    /// The most recently opened tab came from `meta`: keep its recovery entry and path.
    pub(crate) fn finish_recovery(&mut self, meta: &RecoveryMeta) {
        let Some(id) = self.views.last().map(|v| v.id) else { return };
        self.session.mark_recovered(id, meta.path.clone());
        if meta.path.is_some() {
            self.recovered_paths.insert(id);
        }
        self.recovery_keys.insert(id, meta.key.clone());
        // A snapshot recovered without readable metadata gets a fresh sidecar now, so the
        // damaged one doesn't linger until the next autosave (or forever, if none comes).
        if let Some(store) = &self.recovery {
            let mut meta = meta.clone();
            if let Some(doc) = self.session.get(id) {
                meta.encrypted = doc.info.encrypted;
            }
            store.repair_meta(&meta);
        }
    }

    /// Delete recovery entries the user chose not to recover.
    pub fn discard_recovered(&mut self, keys: &[String]) {
        if let Some(store) = &self.recovery {
            for k in keys {
                remove_entry(store, self.autosave_writer.as_ref(), k);
            }
        }
        self.recoverable.retain(|m| !keys.contains(&m.key));
    }

    /// Clean shutdown: documents were saved or discarded, so nothing needs recovering.
    pub fn shutdown_recovery(&mut self) {
        if self.first_dirty().is_none()
            && let Some(store) = &self.recovery
        {
            for key in self.recovery_keys.values() {
                remove_entry(store, self.autosave_writer.as_ref(), key);
            }
            self.recovery_keys.clear();
        }
    }
}

/// Remove `key`'s entry now. Its snapshot still waiting in the background writer is dropped, and
/// one being written ends first, so no write brings the entry back afterwards ([`writer`]).
fn remove_entry(store: &RecoveryStore, writer: Option<&writer::AutosaveWriter>, key: &str) {
    if let Some(w) = writer {
        w.cancel(key);
    }
    store.remove(key);
}

/// Tests: a gate that holds the store's writes, like a slow disk.
#[cfg(test)]
pub(crate) mod test_gate {
    use std::sync::{Condvar, Mutex, PoisonError};
    use std::time::Duration;

    /// Writes wait at the gate until it opens, or for [`Gate::HOLD`] at most, so a test that
    /// fails can't hang.
    #[derive(Debug, Default)]
    pub(crate) struct Gate {
        /// Whether it is open, and how many writes have reached it.
        state: Mutex<(bool, usize)>,
        changed: Condvar,
    }

    impl Gate {
        pub(crate) const HOLD: Duration = Duration::from_secs(5);

        pub(super) fn pass(&self) {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.1 += 1;
            self.changed.notify_all();
            let deadline = std::time::Instant::now() + Self::HOLD;
            while !state.0 {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return;
                }
                state = self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
            }
        }

        pub(crate) fn open(&self) {
            self.state.lock().unwrap_or_else(PoisonError::into_inner).0 = true;
            self.changed.notify_all();
        }

        /// Wait until `n` writes have reached the gate.
        pub(crate) fn reached(&self, n: usize) -> bool {
            let deadline = std::time::Instant::now() + Self::HOLD;
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            while state.1 < n {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() {
                    return false;
                }
                state = self.changed.wait_timeout(state, left).unwrap_or_else(PoisonError::into_inner).0;
            }
            true
        }
    }

    impl super::RecoveryStore {
        /// This store with its writes held at `gate`.
        pub(crate) fn gated(mut self, gate: &std::sync::Arc<Gate>) -> Self {
            self.gate = Some(gate.clone());
            self
        }
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;
    use std::time::Duration;

    pub(super) struct TestDir(PathBuf);

    impl TestDir {
        /// A new folder of this test's own. The tests run on parallel threads of one process, and
        /// two can read the same clock time (it moves in microseconds on macOS), so a counter
        /// tells their folders apart; the time keeps runs of the process apart.
        pub(super) fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let path = std::env::temp_dir().join(format!("pidf-idle-recovery-{}-{nonce}-{n}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        /// The folder.
        pub(super) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        /// Remove the folder and what the test left in it.
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Folders made at the same moment on parallel threads, as the tests make theirs, are each
    /// their own: none fails because another test's folder took its name.
    #[test]
    fn test_folders_made_at_once_on_parallel_threads_are_each_their_own() {
        let start = std::sync::Barrier::new(8);
        let dirs: Vec<PathBuf> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        (0..25).map(|_| TestDir::new()).collect::<Vec<_>>()
                    })
                })
                .collect();
            threads.into_iter().flat_map(|t| t.join().unwrap()).map(|d| d.path().to_path_buf()).collect()
        });
        let distinct: std::collections::HashSet<&PathBuf> = dirs.iter().collect();
        assert_eq!(distinct.len(), 200);
    }

    fn frame(app: &mut PiDFApp, ctx: &egui::Context, now: web_time::Instant) -> Duration {
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.autosave_tick(ui.ctx(), now);
        });
        // Headless timer test: acknowledge texture uploads without a GPU backend.
        out.textures_delta.clear();
        out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
    }

    /// #3923 (review on #4327): a snapshot that is not a regular file is refused before it is
    /// opened. A FIFO in the recovery folder would otherwise hold the read, and the recovery with
    /// it, until something wrote to it.
    #[cfg(unix)]
    #[test]
    fn a_snapshot_that_is_not_a_regular_file_is_refused_at_once() {
        let dir = TestDir::new();
        let store = RecoveryStore::new(dir.path());
        let fifo = dir.path().join("planted.pdf");
        match std::process::Command::new("mkfifo").arg(&fifo).status() {
            Ok(s) if s.success() => {}
            _ => return, // No mkfifo here: nothing to plant.
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = store.clone();
        std::thread::spawn(move || {
            let _ = tx.send(reader.read("planted").map(|b| b.len()));
        });
        let read = rx.recv_timeout(Duration::from_secs(5)).expect("the read returned instead of waiting on the FIFO");
        assert_eq!(read.map_err(|e| e.kind()), Err(std::io::ErrorKind::InvalidInput));
        // A directory under the name is refused the same way.
        std::fs::create_dir(dir.path().join("folder.pdf")).unwrap();
        assert_eq!(store.read("folder").map_err(|e| e.kind()), Err(std::io::ErrorKind::InvalidInput));
    }

    /// Check that an idle dirty document schedules a bounded write and autosaves without input, then stops
    /// waking the window.
    #[test]
    fn idle_dirty_document_requests_its_deadline_and_writes_without_input() {
        let dir = TestDir::new();
        let store = RecoveryStore::new(dir.path());
        let mut app = PiDFApp::new();
        app.enable_recovery(store.clone());
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        let id = app.session.open_new("Untitled.pdf", bytes).unwrap();
        let ctx = egui::Context::default();
        let base = web_time::Instant::now();
        frame(&mut app, &ctx, base);
        let mut delay = Duration::ZERO;
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(15));
        }
        assert!(delay > Duration::ZERO && delay <= Duration::from_secs(45), "idle deadline: {delay:?}");
        assert!(store.list().is_empty());
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        assert_eq!(store.list().len(), 1, "timer frame writes the snapshot without input");
        assert!(app.session.get(id).unwrap().dirty, "autosave does not mark the document saved");
        assert!(!app.session.has_pending_autosave());
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(61));
        }
        assert_eq!(delay, Duration::MAX, "unchanged snapshot needs no periodic wake");
    }

    /// Check that an edit after autosave schedules the next deadline, keeps the old snapshot until then, and
    /// replaces it on time.
    #[test]
    fn second_edit_after_autosave_schedules_next_deadline_and_updates_snapshot() {
        let dir = TestDir::new();
        let store = RecoveryStore::new(dir.path());
        let mut app = PiDFApp::new();
        app.enable_recovery(store.clone());
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        let id = app.session.open_new("Untitled.pdf", bytes).unwrap();
        let ctx = egui::Context::default();
        let base = web_time::Instant::now();
        frame(&mut app, &ctx, base);
        frame(&mut app, &ctx, base + Duration::from_secs(60));
        let entries = store.list();
        assert_eq!(entries.len(), 1);
        let key = entries[0].key.clone();
        let first = store.read(&key).unwrap();
        assert!(!app.session.has_pending_autosave());
        let mut delay = Duration::ZERO;
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(61));
        }
        assert_eq!(delay, Duration::MAX);

        app.session.apply(id, pidf_engine::Edit::SetInfo { key: "Title".into(), value: "Second edit".into() }).unwrap();
        assert!(app.session.has_pending_autosave());
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(75));
        }
        assert!(delay > Duration::ZERO && delay <= Duration::from_secs(45), "second edit wakes by 120 seconds: {delay:?}");
        assert_eq!(store.read(&key).unwrap(), first, "editing does not overwrite the snapshot before its deadline");
        frame(&mut app, &ctx, base + Duration::from_secs(119));
        assert_eq!(store.read(&key).unwrap(), first);
        frame(&mut app, &ctx, base + Duration::from_secs(120));
        let entries = store.list();
        assert_eq!(entries.len(), 1, "the same document replaces its existing snapshot");
        assert_eq!(entries[0].key, key);
        let second = store.read(&key).unwrap();
        assert_ne!(second, first);
        let mut recovered = pidf_engine::Session::new();
        let restored = recovered.open("Snapshot.pdf", None, second.into(), None).unwrap();
        assert_eq!(recovered.get(restored).unwrap().info_value("Title"), Some("Second edit".into()));
        assert!(app.session.get(id).unwrap().dirty);
        assert!(!app.session.has_pending_autosave());
        for _ in 0..4 {
            delay = frame(&mut app, &ctx, base + Duration::from_secs(121));
        }
        assert_eq!(delay, Duration::MAX, "the second snapshot also lets the window sleep");
    }

    /// Check that a clean document and a document with recovery disabled never schedule an autosave.
    #[test]
    fn clean_documents_and_disabled_recovery_do_not_schedule_autosave() {
        for recovery_enabled in [false, true] {
            let dir = TestDir::new();
            let mut app = PiDFApp::new();
            if recovery_enabled {
                app.enable_recovery(RecoveryStore::new(dir.path()));
            }
            let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
            if recovery_enabled {
                app.session.open("Clean.pdf", None, bytes, None).unwrap();
            } else {
                app.session.open_new("Unsaved.pdf", bytes).unwrap();
            }
            let ctx = egui::Context::default();
            let base = web_time::Instant::now();
            let mut delay = Duration::ZERO;
            for _ in 0..4 {
                delay = frame(&mut app, &ctx, base + Duration::from_secs(15));
            }
            assert_eq!(delay, Duration::MAX);
        }
    }
}

#[cfg(test)]
mod sidecar_tests {
    use super::idle_tests::TestDir;
    use super::*;
    use crate::SaveTarget;

    /// #3923: a sidecar names a file the user can write (here, one that is not the document's).
    /// After Recover, Save asks where instead of writing that file; the file the user picks is
    /// the document's file from then on.
    #[test]
    fn the_first_save_after_recovering_asks_instead_of_writing_the_sidecars_path() {
        let dir = TestDir::new();
        let store = RecoveryStore::new(dir.path().join("recovery"));
        let named = dir.path().join("named.pdf");
        std::fs::write(&named, b"someone else's file").unwrap();
        {
            let mut crashed = PiDFApp::new();
            crashed.enable_recovery(store.clone());
            let bytes = crashed.session.create_blank(200.0, 300.0, 1).unwrap();
            crashed.open_bytes("work.pdf", Some(named.to_string_lossy().into_owned()), bytes.to_vec()).unwrap();
            assert!(crashed.apply_edit(pidf_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
            crashed.autosave_now();
        }

        let mut app = PiDFApp::new();
        app.set_option("language", "en").unwrap();
        app.enable_recovery(store.clone());
        let keys: Vec<String> = app.recoverable.iter().map(|m| m.key.clone()).collect();
        assert_eq!(keys.len(), 1);
        app.recover(&keys);
        assert_eq!(app.views.len(), 1);
        let chosen = dir.path().join("chosen.pdf");
        app.pick_override = Some(vec![chosen.to_string_lossy().into_owned()]);

        assert!(!app.save_active(SaveTarget::InPlace), "Save asks instead of writing the sidecar's path");
        app.process_picked();
        assert_eq!(std::fs::read(&named).unwrap(), b"someone else's file", "the named file is untouched");
        assert!(std::fs::read(&chosen).unwrap().starts_with(b"%PDF"), "the document went where the user chose");

        // The chosen file is the document's file now: the next Save writes it without asking.
        app.pick_override = None;
        assert!(app.apply_edit(pidf_engine::Edit::RotatePages { pages: vec![0], degrees: 90 }));
        assert!(app.save_active(SaveTarget::InPlace));
    }

    /// #3923: a sidecar longer than any PiDF writes is not read whole; its snapshot is
    /// offered without metadata, so it has no path to save to.
    #[test]
    fn an_oversized_sidecar_is_not_read() {
        let dir = TestDir::new();
        let store = RecoveryStore::new(dir.path());
        let meta = RecoveryMeta {
            key: "planted".into(),
            // Over 64 KiB, and still valid metadata that names a file.
            name: "x".repeat(70_000),
            path: Some(dir.path().join("named.pdf").to_string_lossy().into_owned()),
            saved_at: 1,
            encrypted: false,
            instance: None,
        };
        store.write(&meta, b"%PDF-1.7\n").unwrap();
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!((listed[0].name.as_str(), listed[0].path.as_deref()), ("planted.pdf", None));
        // A sidecar of ordinary size is still read.
        store.write(&RecoveryMeta { name: "work.pdf".into(), ..meta.clone() }, b"%PDF-1.7\n").unwrap();
        assert_eq!(store.list()[0].path, meta.path);
    }
}

#[cfg(test)]
mod writer_tests {
    use super::idle_tests::TestDir;
    use super::test_gate::Gate;
    use super::writer::{AutosaveWriter, Job};
    use super::*;
    use pidf_engine::{DocId, Edit};
    use std::time::Duration;

    /// An app with a window to wake, so its periodic autosave runs in the background, autosaving
    /// into `store`, with one unsaved document.
    fn app_with_window(store: &RecoveryStore) -> (PiDFApp, DocId, egui::Context) {
        let mut app = PiDFApp::new();
        let ctx = egui::Context::default();
        app.ctx = Some(ctx.clone());
        app.enable_recovery(store.clone());
        let bytes = app.session.create_blank(200.0, 300.0, 1).unwrap();
        let id = app.session.open_new("Untitled.pdf", bytes).unwrap();
        (app, id, ctx)
    }

    /// A frame whose autosave interval has just passed.
    fn periodic(app: &mut PiDFApp, ctx: &egui::Context) {
        let now = web_time::Instant::now();
        app.last_autosave = Some(now.checked_sub(Duration::from_secs_f64(AUTOSAVE_SECS)).unwrap());
        app.autosave_tick(ctx, now);
    }

    /// A frame before the next deadline.
    fn frame(app: &mut PiDFApp, ctx: &egui::Context) {
        app.autosave_tick(ctx, web_time::Instant::now());
    }

    /// Open `gate` in a moment, from another thread, while this one waits.
    fn open_soon(gate: &Arc<Gate>) -> std::thread::JoinHandle<()> {
        let gate = gate.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            gate.open();
        })
    }

    /// Snapshot files (PDFs and sidecars) in the folder, not the instance's lock file.
    fn snapshot_files(dir: &Path) -> usize {
        std::fs::read_dir(dir).map(|d| d.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "pdf" || x == "json")).count()).unwrap_or(0)
    }

    fn title_of(bytes: Vec<u8>) -> Option<String> {
        let mut session = pidf_engine::Session::new();
        let id = session.open("Snapshot.pdf", None, bytes.into(), None).unwrap();
        session.get(id).unwrap().info_value("Title")
    }

    /// A slow disk no longer holds up the frame: the periodic autosave hands the snapshot over and
    /// returns, and the snapshot is on disk once the writer is flushed.
    #[test]
    fn the_periodic_autosave_does_not_wait_for_a_slow_write() {
        let dir = TestDir::new();
        let gate = Arc::new(Gate::default());
        let store = RecoveryStore::new(dir.path()).gated(&gate);
        let (mut app, _, ctx) = app_with_window(&store);
        let started = std::time::Instant::now();
        periodic(&mut app, &ctx);
        let took = started.elapsed();
        assert!(took < Duration::from_secs(2), "the frame waited {took:?} for the write");
        assert!(gate.reached(1), "the write started in the background");
        assert!(store.list().is_empty(), "the write is still held");
        assert!(!app.session.has_pending_autosave(), "the snapshot was handed over");
        gate.open();
        app.flush_autosaves();
        assert_eq!(store.list().len(), 1);
    }

    /// Save, close or reload while the document's snapshot is being written: the write ends
    /// before the entry is removed, so it can't bring the entry back.
    #[test]
    fn a_write_in_progress_does_not_bring_back_an_entry_removed_after_it() {
        let dir = TestDir::new();
        let gate = Arc::new(Gate::default());
        let store = RecoveryStore::new(dir.path()).gated(&gate);
        let (mut app, id, ctx) = app_with_window(&store);
        periodic(&mut app, &ctx);
        assert!(gate.reached(1));
        let opener = open_soon(&gate);
        app.forget_recovery(id);
        opener.join().unwrap();
        app.flush_autosaves();
        assert_eq!(snapshot_files(dir.path()), 0, "the removed entry stays removed");
    }

    /// When the write outlasts the removal's wait, the writer removes the entry as soon as it ends,
    /// and reports nothing for it.
    #[test]
    fn an_entry_removed_while_a_long_write_runs_is_removed_when_the_write_ends() {
        let dir = TestDir::new();
        let gate = Arc::new(Gate::default());
        let store = RecoveryStore::new(dir.path()).gated(&gate);
        let writer = AutosaveWriter::start(egui::Context::default()).unwrap();
        let meta = RecoveryMeta { key: "k".into(), name: "k.pdf".into(), path: None, saved_at: 1, encrypted: false, instance: None };
        writer.submit(Job { doc: DocId(1), store: store.clone(), meta, bytes: b"%PDF-1.7\n".to_vec().into() });
        assert!(gate.reached(1));
        writer.cancel_within("k", Duration::from_millis(50));
        store.remove("k");
        gate.open();
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(snapshot_files(dir.path()), 0);
        assert!(writer.take_failures().is_empty());
    }

    /// Apply Redactions and the like: the snapshot being written when the entry is renewed (it
    /// still holds what was taken out) doesn't survive, and only the new one is on disk.
    #[test]
    fn renewing_an_entry_while_its_snapshot_is_written_leaves_only_the_new_snapshot() {
        let dir = TestDir::new();
        let gate = Arc::new(Gate::default());
        let store = RecoveryStore::new(dir.path()).gated(&gate);
        let (mut app, id, ctx) = app_with_window(&store);
        // A key from an earlier second (keys are `<seconds>-<process>-<document>`), so the renewed
        // entry gets a key of its own, as it does unless both fall in the same second.
        let old_key = format!("1-{}-{}", std::process::id(), id.0);
        app.recovery_keys.insert(id, old_key.clone());
        app.session.apply(id, Edit::SetInfo { key: "Title".into(), value: "Before".into() }).unwrap();
        periodic(&mut app, &ctx);
        assert!(gate.reached(1));
        app.session.apply(id, Edit::SetInfo { key: "Title".into(), value: "After".into() }).unwrap();
        let opener = open_soon(&gate);
        app.renew_recovery(id);
        opener.join().unwrap();
        let entries = store.list();
        assert_eq!(entries.len(), 1, "only the new snapshot: {entries:?}");
        assert_ne!(entries[0].key, old_key);
        assert!(!dir.path().join(format!("{old_key}.pdf")).exists());
        assert_eq!(title_of(store.read(&entries[0].key).unwrap()).as_deref(), Some("After"));
    }

    /// While a snapshot is written, newer ones of the same document don't pile up: the newest
    /// waits in the place of the one before, and is what ends up on disk.
    #[test]
    fn a_newer_snapshot_takes_the_place_of_one_still_waiting() {
        let dir = TestDir::new();
        let gate = Arc::new(Gate::default());
        let store = RecoveryStore::new(dir.path()).gated(&gate);
        let (mut app, id, ctx) = app_with_window(&store);
        periodic(&mut app, &ctx);
        assert!(gate.reached(1));
        for title in ["Second", "Third"] {
            app.session.apply(id, Edit::SetInfo { key: "Title".into(), value: title.into() }).unwrap();
            periodic(&mut app, &ctx);
        }
        assert_eq!(app.autosave_writer.as_ref().map(AutosaveWriter::waiting), Some(1));
        gate.open();
        app.flush_autosaves();
        let entries = store.list();
        assert_eq!(entries.len(), 1);
        assert_eq!(title_of(store.read(&entries[0].key).unwrap()).as_deref(), Some("Third"));
    }

    /// A background write that fails leaves its document due once a frame takes the result in,
    /// and the next autosave writes it.
    #[test]
    fn a_failed_background_write_leaves_the_document_due_and_the_next_autosave_retries() {
        let dir = TestDir::new();
        let folder = dir.path().join("recovery");
        // A file where the folder belongs: the folder can't be made, so nothing can be written.
        std::fs::write(&folder, b"").unwrap();
        let store = RecoveryStore::new(&folder);
        let (mut app, _, ctx) = app_with_window(&store);
        periodic(&mut app, &ctx);
        let writer = app.autosave_writer.as_ref().expect("the write went to the background");
        assert!(writer.flush(Duration::from_secs(5)));
        assert!(!app.session.has_pending_autosave(), "not taken in before a frame");
        frame(&mut app, &ctx);
        assert!(app.session.has_pending_autosave(), "the failure leaves the document due");
        std::fs::remove_file(&folder).unwrap();
        periodic(&mut app, &ctx);
        app.flush_autosaves();
        assert_eq!(store.list().len(), 1, "the next autosave wrote it");
        assert!(!app.session.has_pending_autosave());
    }

    /// A failure that arrives after its document was closed is dropped without harm.
    #[test]
    fn a_failure_for_a_document_closed_meanwhile_is_dropped() {
        let dir = TestDir::new();
        let folder = dir.path().join("recovery");
        std::fs::write(&folder, b"").unwrap();
        let store = RecoveryStore::new(&folder);
        let (mut app, id, ctx) = app_with_window(&store);
        periodic(&mut app, &ctx);
        assert!(app.autosave_writer.as_ref().unwrap().flush(Duration::from_secs(5)));
        app.forget_recovery(id);
        app.session.close(id);
        frame(&mut app, &ctx);
        assert!(app.session.get(id).is_none());
        assert!(!app.session.has_pending_autosave());
    }

    /// Quitting: a snapshot handed to the writer is on disk when `on_exit` returns.
    #[test]
    fn quitting_writes_the_snapshot_still_queued() {
        let dir = TestDir::new();
        let gate = Arc::new(Gate::default());
        let store = RecoveryStore::new(dir.path()).gated(&gate);
        let (mut app, _, ctx) = app_with_window(&store);
        periodic(&mut app, &ctx);
        let opener = open_soon(&gate);
        eframe::App::on_exit(&mut app, None);
        assert_eq!(store.list().len(), 1, "on disk when on_exit returns");
        opener.join().unwrap();
    }

    /// The app going away without `on_exit` (eframe skipped it, or a test's app is dropped) still
    /// writes a snapshot handed to the writer.
    #[test]
    fn dropping_the_app_writes_the_snapshot_still_queued() {
        let dir = TestDir::new();
        let gate = Arc::new(Gate::default());
        let store = RecoveryStore::new(dir.path()).gated(&gate);
        let (mut app, _, ctx) = app_with_window(&store);
        periodic(&mut app, &ctx);
        let opener = open_soon(&gate);
        drop(app);
        assert_eq!(snapshot_files(dir.path()), 2, "the PDF and its sidecar are on disk once the app is gone");
        opener.join().unwrap();
    }
}
