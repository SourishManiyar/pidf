//! The watcher's OS file events (F-18): the folder of every watched file is watched through
//! `notify` (inotify, FSEvents, ReadDirectoryChangesW), and an event for a watched file tells the
//! worker to look at that file now instead of at its next poll.
//!
//! A folder is watched rather than the file, so that a file replaced by a rename (an editor or a
//! build saving atomically) or deleted and created again is still seen: a watch on the file
//! itself would follow the old inode. A file whose folder can't be watched, a folder on a network
//! filesystem (Linux: NFS, SMB, FUSE mounts such as sshfs, which send no events for changes made
//! elsewhere), and every file once the event source has failed, are polled every
//! [`super::IDLE`] as before.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use notify::Watcher as _;

use super::Watched;

/// What the worker is told: by the UI thread (the files to watch, or to stop) and by the event
/// source.
pub(super) enum Msg {
    /// Watch these files from now on.
    List(Vec<Watched>),
    /// Something happened at these paths.
    Event(Vec<PathBuf>),
    /// Events may have been lost (the OS queue overflowed): look at every file.
    Rescan,
    /// The event source failed: poll every file from now on.
    Failed,
    /// The app is gone.
    Stop,
}

/// Where a watched file's events come from: its folder, as watched, and its name in it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Source {
    pub dir: PathBuf,
    pub name: OsString,
}

/// The worker's event source and the folders it watches.
pub(super) struct Events {
    send: Sender<Msg>,
    /// `None` until a file is watched, and once it failed (`failed`).
    watcher: Option<notify::RecommendedWatcher>,
    failed: bool,
    /// Per folder as a watched path names it: the folder to watch for it, or `None` when it is
    /// polled (it can't be resolved, or it is on a network filesystem).
    resolved: HashMap<PathBuf, Option<PathBuf>>,
    /// Folders watched now.
    watching: HashSet<PathBuf>,
    /// Folders the OS refused to watch: polled, not tried again while they are needed.
    refused: HashSet<PathBuf>,
}

impl Events {
    pub fn new(send: Sender<Msg>) -> Self {
        Self { send, watcher: None, failed: false, resolved: HashMap::new(), watching: HashSet::new(), refused: HashSet::new() }
    }

    /// Stop using events: every file is polled from now on.
    pub fn fail(&mut self) {
        self.failed = true;
        self.watcher = None;
        self.watching.clear();
    }

    /// Watch the folders of `paths`, and stop watching the others. Per path, where its events
    /// come from, or `None` when it is polled.
    pub fn sync<'a>(&mut self, paths: impl Iterator<Item = &'a str>) -> Vec<Option<Source>> {
        let wanted: Vec<(PathBuf, Option<OsString>)> =
            paths.map(|p| (folder_of(Path::new(p)), Path::new(p).file_name().map(OsString::from))).collect();
        if self.failed {
            return vec![None; wanted.len()];
        }
        if self.watcher.is_none() && !wanted.is_empty() {
            let send = self.send.clone();
            match notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                if let Some(msg) = message(event) {
                    // The worker is gone (the app quit): nothing to tell.
                    let _ = send.send(msg);
                }
            }) {
                Ok(w) => self.watcher = Some(w),
                Err(e) => {
                    log::warn!("file events are unavailable, open files are polled: {e}");
                    self.fail();
                    return vec![None; wanted.len()];
                }
            }
        }
        let folders: HashSet<&PathBuf> = wanted.iter().map(|(dir, _)| dir).collect();
        self.resolved.retain(|dir, _| folders.contains(dir));
        for dir in &folders {
            if !self.resolved.contains_key(*dir) {
                self.resolved.insert((*dir).clone(), resolve(dir));
            }
        }
        let needed: HashSet<PathBuf> = self.resolved.values().flatten().cloned().collect();
        self.refused.retain(|dir| needed.contains(dir));
        if let Some(watcher) = &mut self.watcher {
            for dir in self.watching.difference(&needed) {
                // Already gone with its folder, or never there: nothing to undo.
                let _ = watcher.unwatch(dir);
            }
            self.watching.retain(|dir| needed.contains(dir));
            for dir in &needed {
                if self.watching.contains(dir) || self.refused.contains(dir) {
                    continue;
                }
                match watcher.watch(dir, notify::RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        self.watching.insert(dir.clone());
                    }
                    Err(e) => {
                        log::warn!("can't watch a folder for changes, its files are polled: {e}");
                        self.refused.insert(dir.clone());
                    }
                }
            }
        }
        wanted
            .into_iter()
            .map(|(dir, name)| {
                let dir = self.resolved.get(&dir).cloned().flatten().filter(|d| self.watching.contains(d))?;
                Some(Source { dir, name: name? })
            })
            .collect()
    }
}

/// The folder a path names its file in (`.` for a bare file name).
fn folder_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// The folder to watch for `dir`: its canonical path (FSEvents reports canonical paths, and
/// inotify reports paths under the one watched), or `None` when it is polled.
fn resolve(dir: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(dir).ok()?;
    #[cfg(target_os = "linux")]
    if let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo")
        && mount_type(&mounts, &canonical).is_some_and(network_type)
    {
        return None;
    }
    Some(canonical)
}

/// What the worker makes of an event: the paths of a change, a rescan, or a failure. `None`
/// for events that change nothing (a file opened or read, closed without writing).
fn message(event: notify::Result<notify::Event>) -> Option<Msg> {
    use notify::EventKind;
    use notify::event::{AccessKind, AccessMode};
    match event {
        Ok(event) if event.need_rescan() => Some(Msg::Rescan),
        Ok(event) => match event.kind {
            EventKind::Access(AccessKind::Close(AccessMode::Write)) => Some(Msg::Event(event.paths)),
            EventKind::Access(_) => None,
            _ => Some(Msg::Event(event.paths)),
        },
        Err(e) => {
            log::warn!("file events failed, open files are polled: {e}");
            Some(Msg::Failed)
        }
    }
}

/// The filesystem type of the mount holding `path`, from `/proc/self/mountinfo` text: the mount
/// whose mount point is the longest ancestor of `path`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn mount_type<'a>(mountinfo: &'a str, path: &Path) -> Option<&'a str> {
    let mut best: Option<(usize, &str)> = None;
    for line in mountinfo.lines() {
        // "36 35 98:0 /root /mnt rw,noatime master:1 - ext3 /dev/root rw": the mount point is
        // the fifth field; the type follows the " - " separator.
        let Some((fields, rest)) = line.split_once(" - ") else { continue };
        let Some(point) = fields.split(' ').nth(4) else { continue };
        let Some(kind) = rest.split(' ').next() else { continue };
        let point = unescape(point);
        let depth = Path::new(&point).components().count();
        if path.starts_with(&point) && best.is_none_or(|(d, _)| depth >= d) {
            best = Some((depth, kind));
        }
    }
    best.map(|(_, kind)| kind)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
/// A mount point as mountinfo writes it, with `\040`-style octal escapes (space, tab, newline,
/// backslash) undone.
fn unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        let octal = bytes.get(i + 1..i + 4).filter(|d| b == b'\\' && d.iter().all(|c| (b'0'..=b'7').contains(c)));
        match octal.and_then(|d| u8::from_str_radix(std::str::from_utf8(d).ok()?, 8).ok()) {
            Some(c) => {
                out.push(c);
                i += 4;
            }
            None => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Filesystems whose files change without the kernel seeing it (network and FUSE mounts):
/// inotify reports nothing for changes made on another machine, so their files are polled.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn network_type(kind: &str) -> bool {
    matches!(
        kind,
        "nfs"
            | "nfs4"
            | "cifs"
            | "smb3"
            | "smbfs"
            | "ncpfs"
            | "afs"
            | "9p"
            | "ceph"
            | "glusterfs"
            | "lustre"
            | "gpfs"
            | "ocfs2"
            | "gfs2"
            | "davfs"
            | "fuse"
    ) || kind.starts_with("fuse.")
}
