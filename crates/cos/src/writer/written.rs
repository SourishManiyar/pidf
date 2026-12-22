//! What incremental writes have already serialized, so a refresh writes each changed object once
//! (perf audit A3).
//!
//! An edit's refresh writes the document incrementally, and the revision it appends holds every
//! object changed since the file was opened, not only the last edit's. Without this, each refresh
//! serialized (and, in an encrypted file, encrypted) all of them again, so edit *k* cost the work
//! of all *k* edits. Edits replace an object's `Arc` rather than changing it in place, so an
//! entry is keyed by the object's number, generation and `Arc`, and holds that `Arc`: while the
//! entry exists, its address can't be reused by another object.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::object::{Dict, Object};

/// Serialized bytes kept at most: past it, the entries the latest writes used least recently go.
/// Serializing is about as fast as copying for streams, so the cache matters for the many small
/// objects of a long session (annotations, fields, content streams), not for large images.
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// One object as an incremental write put it in the file: `num gen obj … endobj\n`.
struct Entry {
    generation: u16,
    object: Arc<Object>,
    /// The handler it was encrypted with, `None` when written as it is.
    handler: Option<Arc<pidf_crypt::SecurityHandler>>,
    bytes: Arc<[u8]>,
    /// The write that last used it, for eviction.
    used: u64,
}

/// The serialized objects of a document and its clones (undo snapshots, the display copy), by
/// object number.
#[derive(Default)]
pub(crate) struct Written {
    entries: HashMap<u32, Entry>,
    bytes: usize,
    writes: u64,
}

/// How an object is written: as it is, or encrypted with a handler.
pub(crate) type Encryption<'a> = Option<&'a Arc<pidf_crypt::SecurityHandler>>;

impl Written {
    /// Start a write: entries it uses are marked with the number this returns.
    pub(crate) fn begin(cache: &Mutex<Self>) -> u64 {
        cache.lock().map_or(0, |mut c| {
            c.writes = c.writes.wrapping_add(1);
            c.writes
        })
    }

    /// The bytes of `object` as number `num`, generation `generation`, when a write made them.
    pub(crate) fn get(cache: &Mutex<Self>, write: u64, num: u32, generation: u16, object: &Arc<Object>, encryption: Encryption) -> Option<Arc<[u8]>> {
        let mut c = cache.lock().ok()?;
        let e = c.entries.get_mut(&num)?;
        let same_handler = match (&e.handler, encryption) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        (e.generation == generation && Arc::ptr_eq(&e.object, object) && same_handler).then(|| {
            e.used = write;
            e.bytes.clone()
        })
    }

    /// Keep what a write made of `object`, replacing what an earlier state of `num` made.
    pub(crate) fn put(cache: &Mutex<Self>, write: u64, num: u32, generation: u16, object: &Arc<Object>, encryption: Encryption, bytes: Arc<[u8]>) {
        let Ok(mut c) = cache.lock() else { return };
        let len = bytes.len();
        if len > MAX_BYTES / 4 {
            return; // a large stream: copying it is the cost, and a second copy is memory
        }
        let entry = Entry { generation, object: object.clone(), handler: encryption.cloned(), bytes, used: write };
        if let Some(old) = c.entries.insert(num, entry) {
            c.bytes = c.bytes.saturating_sub(old.bytes.len());
        }
        c.bytes = c.bytes.saturating_add(len);
        c.evict();
    }

    /// Drop entries no document holds any more (only this cache keeps their object), then the
    /// least recently used, until the cache is within its budget.
    fn evict(&mut self) {
        if self.bytes <= MAX_BYTES {
            return;
        }
        let mut freed = 0usize;
        self.entries.retain(|_, e| {
            let keep = Arc::strong_count(&e.object) > 1;
            if !keep {
                freed = freed.saturating_add(e.bytes.len());
            }
            keep
        });
        self.bytes = self.bytes.saturating_sub(freed);
        if self.bytes <= MAX_BYTES {
            return;
        }
        let mut by_use: Vec<(u64, u32)> = self.entries.iter().map(|(n, e)| (e.used, *n)).collect();
        by_use.sort_unstable();
        for (_, num) in by_use {
            if self.bytes <= MAX_BYTES / 2 {
                break;
            }
            if let Some(e) = self.entries.remove(&num) {
                self.bytes = self.bytes.saturating_sub(e.bytes.len());
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(cache: &Mutex<Self>) -> usize {
        cache.lock().map_or(0, |c| c.entries.len())
    }
}

/// Whether encrypting `o` reads only `o`. The transform follows references for a few entries (a
/// stream's `/Type`, `/Filter` and `/DecodeParms`; a signature dictionary's `/Type`, `/Subtype`
/// and `/ByteRange`), and what they refer to can change while `o` does not: such an object is
/// encrypted again on every write rather than cached.
pub(crate) fn encrypts_on_its_own(o: &Object) -> bool {
    fn has_ref(o: &Object) -> bool {
        match o {
            Object::Ref(_) => true,
            Object::Array(a) => a.iter().any(has_ref),
            Object::Dict(d) => d.iter().any(|(_, v)| has_ref(v)),
            _ => false,
        }
    }
    let any_ref = |d: &Dict, keys: &[&[u8]]| keys.iter().any(|k| d.get(k).is_some_and(has_ref));
    match o {
        Object::Stream(s) => !any_ref(&s.dict, &[b"Type", b"Filter", b"DecodeParms"]),
        Object::Dict(d) => !matches!(d.get(b"Contents"), Some(Object::String(_))) || !any_ref(d, &[b"Type", b"Subtype", b"ByteRange"]),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::writer::SERIALIZED;
    use crate::{Dict, Document, ObjRef, Object, SaveOptions, Stream, write_incremental};

    fn serialized() -> u64 {
        SERIALIZED.with(std::cell::Cell::get)
    }

    /// Write `doc` incrementally; also returns how many edited objects were serialized for it.
    fn write(doc: &Document) -> (Vec<u8>, u64) {
        let before = serialized();
        let out = write_incremental(doc, &SaveOptions::default()).expect("writes");
        (out, serialized() - before)
    }

    /// What a write with nothing cached gives.
    fn uncached(doc: &Document) -> Vec<u8> {
        let mut fresh = doc.clone();
        fresh.forget_written();
        write_incremental(&fresh, &SaveOptions::default()).expect("writes")
    }

    fn file() -> Arc<Vec<u8>> {
        Arc::new(crate::document::tests::build(
            &["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [] /Count 0 >>", "(three)"],
            "/Root 1 0 R",
        ))
    }

    fn name(n: &[u8]) -> Object {
        Object::Name(n.to_vec())
    }

    fn stream(text: &str) -> Object {
        let mut d = Dict::new();
        d.set(b"Type".to_vec(), name(b"XObject"));
        Object::Stream(Stream::flate(d, text.as_bytes()))
    }

    /// The edits of a session: object 3 changed, a stream and a dictionary added.
    fn edited(mut doc: Document) -> (Document, ObjRef) {
        doc.set(ObjRef::new(3, 0), Object::String(crate::PdfString { bytes: b"changed".to_vec(), hex: false }));
        doc.add(stream("q 1 0 0 1 0 0 cm Q"));
        let mut annot = Dict::new();
        annot.set(b"Contents".to_vec(), Object::String(crate::PdfString { bytes: b"a note".to_vec(), hex: false }));
        let annot = doc.add(Object::Dict(annot));
        (doc, annot)
    }

    #[test]
    fn a_refresh_serializes_only_what_changed_since_the_last_write() {
        let (mut doc, annot) = edited(Document::open(file()).expect("opens"));
        let (first, n) = write(&doc);
        assert_eq!(n, 3, "the first write serializes each edited object");
        let (again, n) = write(&doc);
        assert_eq!(n, 0, "a second write of the same edits serializes nothing");
        assert_eq!(again, first);
        // An undo snapshot, then one more edit: only that object is new.
        let snapshot = doc.clone();
        doc.add(Object::Int(7));
        let (next, n) = write(&doc);
        assert_eq!(n, 1);
        assert_eq!(next, uncached(&doc), "the bytes are what serializing everything gives");
        let (undone, n) = write(&snapshot);
        assert_eq!((undone, n), (first, 0), "undo writes the snapshot's objects from the cache");
        // The same value set again is another object: it is serialized again.
        let value = doc.get(annot);
        doc.set(annot, (*value).clone());
        assert_eq!(write(&doc).1, 1);
        // A clone that adds objects (the display copy) shares what was serialized.
        let mut display = doc.clone();
        display.add(stream("appearance"));
        let (shown, n) = write(&display);
        assert_eq!(n, 1);
        assert_eq!(shown, uncached(&display));
        // A file opened again (as after a save) starts afresh.
        let reopened = Document::open(Arc::new(next)).expect("opens");
        let (reopened, _) = edited(reopened);
        assert_eq!(write(&reopened).1, 3);
    }

    #[test]
    fn a_freed_or_renumbered_generation_is_written_as_it_is_now() {
        let mut doc = Document::open(file()).expect("opens");
        let added = doc.add(Object::Int(1));
        let (_, n) = write(&doc);
        assert_eq!(n, 1);
        doc.free(added);
        let (freed, n) = write(&doc);
        assert_eq!(n, 0);
        assert_eq!(freed, uncached(&doc));
        let reused = doc.add(Object::Int(2));
        let (reused_bytes, _) = write(&doc);
        assert_eq!(reused_bytes, uncached(&doc), "number {} again: {:?}", reused.num, reused);
    }

    /// An encrypted file: objects are cached encrypted, and the bytes are those of a write that
    /// encrypts everything again; an object whose encryption reads another object is not cached.
    #[test]
    fn encrypted_objects_are_encrypted_once_and_read_back() {
        let mut plain = Document::open(file()).expect("opens");
        plain
            .set_encryption(&pidf_crypt::NewEncryption {
                algorithm: pidf_crypt::Algorithm::Aes256,
                user_password: "user",
                owner_password: "owner",
                permissions: -4,
                encrypt_metadata: true,
                seed: [3; 32],
            })
            .expect("encrypts");
        let bytes = crate::write_full(&plain, &SaveOptions::default()).expect("writes");
        let doc = Document::open_with_password(Arc::new(bytes), Some("user")).expect("opens");
        assert!(doc.output_handler().is_some());
        let (mut doc, annot) = edited(doc);
        // Its /Filter is a reference: encrypting it looks it up.
        let filter = doc.add(name(b"FlateDecode"));
        let mut d = Dict::new();
        d.set(b"Filter".to_vec(), Object::Ref(filter));
        doc.add(Object::Stream(Stream { dict: d, raw: pidf_filters::encode_flate(b"0 0 m").into() }));
        let (first, n) = write(&doc);
        assert_eq!(n, 5);
        assert_eq!(first, uncached(&doc));
        let (again, n) = write(&doc);
        assert_eq!(n, 1, "only the stream with an indirect /Filter is encrypted again");
        assert_eq!(again, first);
        let reread = Document::open_with_password(Arc::new(again), Some("user")).expect("opens");
        assert_eq!(
            reread.get(annot).as_dict().and_then(|d| d.get(b"Contents")).and_then(Object::as_string).map(|s| s.bytes.clone()),
            Some(b"a note".to_vec())
        );
        assert_eq!(reread.get(ObjRef::new(3, 0)).as_string().map(|s| s.bytes.clone()), Some(b"changed".to_vec()));
    }

    #[test]
    fn encryption_that_reads_other_objects_is_recognized() {
        let reference = Object::Ref(ObjRef::new(9, 0));
        let mut d = Dict::new();
        assert!(super::encrypts_on_its_own(&Object::Dict(d.clone())));
        d.set(b"Contents".to_vec(), Object::String(crate::PdfString { bytes: vec![1], hex: true }));
        assert!(super::encrypts_on_its_own(&Object::Dict(d.clone())));
        d.set(b"Type".to_vec(), reference.clone());
        assert!(!super::encrypts_on_its_own(&Object::Dict(d)), "a signature dictionary's /Type by reference");
        let mut s = Dict::new();
        s.set(
            b"DecodeParms".to_vec(),
            Object::Array(vec![Object::Dict({
                let mut p = Dict::new();
                p.set(b"Name".to_vec(), reference);
                p
            })]),
        );
        assert!(!super::encrypts_on_its_own(&Object::Stream(Stream::from_raw(s, Vec::new()))));
        assert!(super::encrypts_on_its_own(&stream("q Q")));
    }

    #[test]
    fn the_cache_lets_go_of_objects_nothing_holds_past_its_budget() {
        let cache = std::sync::Mutex::new(super::Written::default());
        let big: Arc<[u8]> = Arc::from(vec![0u8; super::MAX_BYTES / 8]);
        let held: Vec<Arc<Object>> = (0..4).map(|i| Arc::new(Object::Int(i))).collect();
        for (n, o) in held.iter().enumerate() {
            super::Written::put(&cache, 1, n as u32, 0, o, None, big.clone());
        }
        // Nine more that only the cache holds: past the budget, they go first.
        for n in 4..13u32 {
            super::Written::put(&cache, 2, n, 0, &Arc::new(Object::Int(0)), None, big.clone());
        }
        assert!(super::Written::len(&cache) <= 8);
        for (n, o) in held.iter().enumerate() {
            assert!(super::Written::get(&cache, 3, n as u32, 0, o, None).is_some(), "object {n} is still held, so kept");
        }
        // Too large to keep at all.
        let huge: Arc<[u8]> = Arc::from(vec![0u8; super::MAX_BYTES / 2]);
        super::Written::put(&cache, 4, 99, 0, &held[0], None, huge);
        assert!(super::Written::get(&cache, 4, 99, 0, &held[0], None).is_none());
    }
}
