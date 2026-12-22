use crate::util::hash128;
use crate::{InterpreterWarning, WarningSinkFn};
use hayro_syntax::object::{Array, Dict, MaybeRef, Name, Null, ObjRef, Object, Stream};
use kurbo::Affine;
use std::any::Any;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

type CacheMap = HashMap<u128, Option<Box<dyn Any + Send + Sync>>>;
/// The objects read from a document, by key. PiDF patch (48): the second field counts the
/// ICC profiles read through it ([`Cache::icc_profile_reads`]). PiDF patch (80): the third
/// counts the `/Indexed` lookup tables read ([`Cache::indexed_lookup_reads`]).
#[derive(Clone)]
pub(crate) struct Cache(Arc<Mutex<CacheMap>>, Arc<AtomicUsize>, Arc<AtomicUsize>);
impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Cache {
    pub(crate) fn new() -> Self {
        Self(
            Arc::new(Mutex::new(HashMap::new())),
            Arc::default(),
            Arc::default(),
        )
    }

    /// PiDF patch (48): count one ICC profile read, the colour space of an `/ICCBased`
    /// profile no entry held yet being built from it.
    pub(crate) fn count_icc_profile_read(&self) {
        self.1.fetch_add(1, Ordering::Relaxed);
    }

    /// PiDF patch (48): how many ICC profiles were read through this cache.
    pub(crate) fn icc_profile_reads(&self) -> usize {
        self.1.load(Ordering::Relaxed)
    }

    /// PiDF patch (80): count one `/Indexed` lookup table read (a stream decoded or a
    /// string copied).
    pub(crate) fn count_indexed_lookup_read(&self) {
        self.2.fetch_add(1, Ordering::Relaxed);
    }

    /// PiDF patch (80): how many `/Indexed` lookup tables were read through this cache.
    pub(crate) fn indexed_lookup_reads(&self) -> usize {
        self.2.load(Ordering::Relaxed)
    }

    /// PiDF patch (107): how many objects the cache holds; 0 when its lock is poisoned.
    pub(crate) fn len(&self) -> usize {
        self.0.lock().map(|locked| locked.len()).unwrap_or(0)
    }

    pub(crate) fn get_or_insert_with<T: Clone + Send + Sync + 'static>(
        &self,
        id: u128,
        f: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let mut locked = self.0.lock().unwrap();

        // We can't use `get_or_insert_with` here, because if the closure makes another access to the
        // cache, we end up with a deadlock.
        match locked.entry(id) {
            Entry::Occupied(o) => o
                .get()
                .as_ref()
                .and_then(|val| val.downcast_ref::<T>().cloned()),
            Entry::Vacant(_) => {
                drop(locked);
                let val = f();
                self.0.lock().unwrap().insert(
                    id,
                    val.clone()
                        .map(|val| Box::new(val) as Box<dyn Any + Send + Sync>),
                );

                val
            }
        }
    }
}

/// PiDF patch: a byte-budgeted cache of decoded images, keyed by everything a decode reads
/// ([`DecodedImageKey`]). Image-heavy pages decode thousands of images; without this every tile
/// and every scale decodes them all again. Entries hold owned pixels, so a hit never changes
/// them; when an insert would pass the budget, entries are dropped to make room, which only
/// costs re-decoding, and an image larger than the whole budget is never kept. The budget caps
/// memory per interpreter cache. A poisoned lock decodes without the cache.
///
/// PiDF patch (110): the entries dropped are the least recently used ones, until the new one
/// fits; the whole map was dropped (a fresh epoch), so a page's images, drawn at every tile, went
/// with an image drawn once. Decodes under way ([`DecodedEntry::Pending`]) aren't entries yet:
/// they are never dropped, and keep their waiters.
///
/// PiDF patch (91): a decode that fails is kept too, as the warnings it reported, so an
/// image drawn again and again that doesn't decode (damaged data, a JPX or JBIG2 stream its
/// decoder refuses) isn't decoded again at every draw: a later draw reports the same warnings
/// and gets nothing, as the decode did. A failure counts [`FAILED_DECODE_BYTES`] towards the
/// budget, so failures can't grow the map without bound either. A failure that may come from
/// what the page had left (its JBIG2 allowance, `ContentTruncated`) isn't kept: another page,
/// or the same page drawn again, starts with a fresh allowance. One that left out a JBIG2 mask
/// for a limit its stream reaches by itself is kept, with the image it takes along (patch 73,
/// [`note_stream_limited`]): decoding them again would only refuse them again, and an image of
/// any size under such a mask was decoded again at every draw.
///
/// PiDF patch (108): one cache can serve several threads (`DecodedImages`, which a render
/// pool's workers share): a thread that needs an image another thread is decoding waits for
/// that decode instead of decoding the image as well (see [`DecodedEntry::Pending`]).
///
/// PiDF patch (112): one cache can serve several parses of one document, its bytes before and
/// after an edit, which appends an incremental update and leaves the bytes before it as they
/// were. A handle bound to one parse's bytes ([`Self::for_data`]) keys an image stored in them
/// as an indirect object by its object number and where its dictionary lies in those bytes, not
/// in memory, so the same image of the next parse finds it; each entry keeps the indirect
/// objects its decode could read ([`KeptEntry::deps`]). Before the next parse uses the cache,
/// [`Self::carry_over`] drops every entry that depends on an object the edit changed or added,
/// and every entry kept per parse, and returns a handle of the cache's next epoch: a handle of an
/// earlier epoch (a render of the replaced parse still under way) neither reads nor fills it.
#[derive(Clone)]
pub(crate) struct DecodedImageCache {
    inner: Arc<DecodedImageShared>,
    /// Whether the render this handle serves is a preview (`InterpreterSettings::preview`).
    /// Part of every key, so a preview's entries are never handed to a final render.
    pub(crate) preview: bool,
    /// PiDF patch (112): the epoch of the cache this handle reads and fills (see
    /// [`Self::carry_over`]).
    epoch: u64,
    /// PiDF patch (112): the address and length of the bytes of the parse this handle serves,
    /// once bound to them ([`Self::for_data`]).
    data: Option<(usize, usize)>,
}

/// PiDF patch: what a decoded image depends on. Two images share an entry only when all of
/// it is equal:
/// - where the stream's dictionary lies in the document's data (`dict_at`, `dict_len`): a
///   stream's data follows its dictionary, so this tells apart streams whose dictionaries are
///   byte for byte the same (two uncompressed images of one size), which `dict_hash` alone
///   would not; the data stays put for as long as the document (and so this cache) lives;
///   PiDF patch (112): with `in_file`, `dict_at` is where it lies in the bytes of the parse
///   (`DecodedImageCache::for_data`), the same in the next parse of an edited document for an
///   object the edit left alone, else its address in memory, which only this parse has;
/// - the dictionary's bytes (`dict_hash`: `/Decode`, `/ColorSpace`, `/SMask`, `/Mask`,
///   `/BitsPerComponent`, filters, …) and its object (`obj`: the decryption key depends on it);
/// - whether it is decoded as a mask, a stencil mask, raster or mask output, interpolation,
///   the decode target size (only for an image a JPX stream decodes, which is the only
///   decode that reads it: PiDF patch 32), and preview or final quality;
/// - the default colour space drawn in place of the image's device space, if any (the cache
///   key of its object, PiDF patch 38): the same image can be drawn by resources with a
///   `/DefaultRGB` and by resources without one.
///
/// A transfer function (graphics state `/TR`) also changes the pixels and has no cheap key, so
/// an image drawn under one is not cached; neither is an inline image, whose dictionary lives in
/// a content stream and whose colour space can be a name resolved through the resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DecodedImageKey {
    pub(crate) mask_output: bool,
    /// PiDF patch (112): `dict_at` is an offset into the parse's bytes, for an indirect object.
    pub(crate) in_file: bool,
    pub(crate) dict_at: usize,
    pub(crate) dict_len: usize,
    pub(crate) dict_hash: u128,
    pub(crate) obj: Option<(i32, i32)>,
    pub(crate) is_mask: bool,
    pub(crate) is_stencil_mask: bool,
    pub(crate) interpolate: bool,
    pub(crate) default_space: Option<u128>,
    pub(crate) target: Option<(u32, u32)>,
    pub(crate) preview: bool,
    /// PiDF patch (82): the size a soft mask far larger than where it is drawn was averaged
    /// down to (`ImageXObject::decoded_soft_mask`), `None` for a mask kept at its own size.
    pub(crate) shrunk_to: Option<(u32, u32)>,
}

/// PiDF patch (91): what the budget charges for a failed decode, about what its key and
/// entry take in the map.
const FAILED_DECODE_BYTES: usize = 128;

/// PiDF patch (91): with the warnings of a failure kept, that it left out a JBIG2 mask for a
/// limit its stream reaches by itself ([`note_stream_limited`]); no warning's flag.
const STREAM_LIMITED: u8 = 128;

std::thread_local! {
    static LEFT_OUT_BY_STREAM_LIMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // PiDF patch (107): how many keyed decodes this thread ran.
    static IMAGE_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// PiDF patch (107): how many images this thread decoded for a [`DecodedImageCache`] (its
/// misses, whichever cache they were for) since it started, for tests: what one pass over a
/// document, or one render thread, decoded, however many caches it used.
#[doc(hidden)]
pub fn image_decodes_on_this_thread() -> usize {
    IMAGE_DECODES.with(std::cell::Cell::get)
}

/// PiDF patch (73): note, wherever a decode reports `ContentTruncated` for an image or a kept
/// failure replays it, whether that left out a JBIG2 mask for a limit its stream reaches by itself
/// (`hayro_syntax::jbig2_limited_by_stream`): its failure, and the failure of the image it takes
/// along, is then the stream's to keep, since decoding it again refuses it again.
pub(crate) fn note_stream_limited(limited: bool) {
    LEFT_OUT_BY_STREAM_LIMIT.with(|left_out| left_out.set(limited));
}

fn stream_limited() -> bool {
    LEFT_OUT_BY_STREAM_LIMIT.with(std::cell::Cell::get)
}

/// PiDF patch (91): what a [`DecodedImageCache`] keeps for a key.
enum DecodedEntry {
    /// The decoded image.
    Decoded(Box<dyn Any + Send + Sync>),
    /// The decode failed, reporting these warnings ([`warning_bit`] flags).
    Failed(u8),
    /// PiDF patch (108): a thread is decoding it ([`PendingDecode`]); another thread that needs
    /// it waits for the result. A thread that is itself decoding an image (a mask within its
    /// image's decode) never waits, and decodes on its own instead: a waiting thread then holds
    /// no decode another one could be waiting for, so no two threads ever wait for each other.
    Pending,
}

/// PiDF patch (108): the entries of a [`DecodedImageCache`], and what wakes the threads that
/// wait for a decode under way when it ends.
#[derive(Default)]
struct DecodedImageShared {
    state: Mutex<DecodedImageCacheInner>,
    ended: Condvar,
}

std::thread_local! {
    // PiDF patch (108): how many decodes for a `DecodedImageCache` are under way on this thread.
    static DECODING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// PiDF patch (108): a decode under way on this thread, for as long as it lives.
struct Decoding;

impl Decoding {
    fn start() -> Self {
        DECODING.with(|decoding| decoding.set(decoding.get().saturating_add(1)));
        Self
    }
}

impl Drop for Decoding {
    fn drop(&mut self) {
        DECODING.with(|decoding| decoding.set(decoding.get().saturating_sub(1)));
    }
}

/// PiDF patch (108): the decode of `key` this thread marked [`DecodedEntry::Pending`]. However
/// the decode ends (kept, not kept, or in a panic), dropping this removes the mark if it is still
/// there and wakes the threads waiting for it, which then find the image or decode it themselves.
/// It takes the cache's lock: drop it only with the lock released.
struct PendingDecode<'c> {
    shared: &'c DecodedImageShared,
    key: DecodedImageKey,
}

impl Drop for PendingDecode<'_> {
    fn drop(&mut self) {
        if let Ok(mut locked) = self.shared.state.lock()
            && matches!(locked.map.get(&self.key), Some(DecodedEntry::Pending))
        {
            locked.map.remove(&self.key);
        }
        self.shared.ended.notify_all();
    }
}

/// PiDF patch (91): `warning` as a flag in a set of warnings.
fn warning_bit(warning: InterpreterWarning) -> u8 {
    match warning {
        InterpreterWarning::UnsupportedFont => 1,
        InterpreterWarning::ImageDecodeFailure => 2,
        InterpreterWarning::ContentTruncated => 4,
        InterpreterWarning::ColorFallback => 8,
        InterpreterWarning::Type3WidthsMissing => 16,
        InterpreterWarning::MalformedIndexedImage => 32,
    }
}

/// PiDF patch (91): the warnings in a set of [`warning_bit`] flags.
fn warnings_in(bits: u8) -> impl Iterator<Item = InterpreterWarning> {
    [
        InterpreterWarning::UnsupportedFont,
        InterpreterWarning::ImageDecodeFailure,
        InterpreterWarning::ContentTruncated,
        InterpreterWarning::ColorFallback,
        InterpreterWarning::Type3WidthsMissing,
        InterpreterWarning::MalformedIndexedImage,
    ]
    .into_iter()
    .filter(move |warning| bits & warning_bit(*warning) != 0)
}

#[derive(Default)]
struct DecodedImageCacheInner {
    map: HashMap<DecodedImageKey, DecodedEntry>,
    /// PiDF patch (110): the entries kept in `map` (decoded or failed, never `Pending`), with
    /// when each was last used and the bytes it counts. `bytes` is the sum of those.
    kept: HashMap<DecodedImageKey, KeptEntry>,
    /// PiDF patch (110): the keys of `kept` by last use, oldest first.
    by_use: BTreeMap<u64, DecodedImageKey>,
    /// PiDF patch (110): the tick of the next use.
    clock: u64,
    bytes: usize,
    /// PiDF patch (32): how many keyed decodes ran (cache misses).
    decodes: usize,
    /// PiDF patch (112): the epoch handles must be of to read and fill the cache
    /// (`DecodedImageCache::carry_over`).
    epoch: u64,
    /// PiDF patch (82): how many of `decodes` were of masks (keys with `mask_output`).
    mask_decodes: usize,
}

/// PiDF patch (110): when a kept entry was last used ([`DecodedImageCacheInner::by_use`]), and
/// what it counts towards the budget.
#[derive(Clone)]
struct KeptEntry {
    used: u64,
    size: usize,
    /// PiDF patch (112): the indirect objects (number, generation) the decode could read, the
    /// image's own first; `None` for an entry of this parse only (not `in_file`, or its objects
    /// couldn't all be found), which the next epoch never uses.
    deps: Option<Arc<[(i32, i32)]>>,
}

impl DecodedImageCacheInner {
    /// PiDF patch (110): `key`'s entry is used now, if it is kept.
    fn touch(&mut self, key: &DecodedImageKey) {
        let now = self.clock;
        if let Some(kept) = self.kept.get_mut(key) {
            self.by_use.remove(&kept.used);
            kept.used = now;
            self.by_use.insert(now, *key);
            self.clock = now.wrapping_add(1);
        }
    }

    /// PiDF patch (110): drop `key`'s kept entry, giving its bytes back. A decode under way for
    /// it (`Pending`, never kept) is left alone.
    fn forget(&mut self, key: &DecodedImageKey) {
        if let Some(kept) = self.kept.remove(key) {
            self.by_use.remove(&kept.used);
            self.bytes = self.bytes.saturating_sub(kept.size);
            if !matches!(self.map.get(key), Some(DecodedEntry::Pending)) {
                self.map.remove(key);
            }
        }
    }

    /// PiDF patch (110): keep `entry` for `key`, counting `size` bytes, in place of any entry it
    /// had, dropping the least recently used entries until it fits in `budget`.
    fn keep(&mut self, key: DecodedImageKey, entry: DecodedEntry, size: usize, budget: usize, deps: Option<Arc<[(i32, i32)]>>) {
        self.forget(&key);
        while self.bytes.saturating_add(size) > budget {
            let Some((_, oldest)) = self.by_use.pop_first() else {
                // Nothing kept left, so nothing is counted either.
                self.bytes = 0;
                break;
            };
            if let Some(kept) = self.kept.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(kept.size);
                self.map.remove(&oldest);
            }
        }
        let now = self.clock;
        self.clock = now.wrapping_add(1);
        self.by_use.insert(now, key);
        self.kept.insert(key, KeptEntry { used: now, size, deps });
        self.bytes = self.bytes.saturating_add(size);
        self.map.insert(key, entry);
    }
}

impl DecodedImageCache {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::default(),
            preview: false,
            epoch: 0,
            data: None,
        }
    }

    /// PiDF patch (112): this handle, for a parse whose bytes are `data`: images stored in them
    /// as indirect objects get keys the next parse of the document, after an edit, shares.
    pub(crate) fn for_data(&self, data: &[u8]) -> Self {
        Self {
            data: Some((data.as_ptr() as usize, data.len())),
            ..self.clone()
        }
    }

    /// PiDF patch (112): where the dictionary `dict` lies in the bytes of this handle's parse,
    /// `None` when it isn't in them or the handle isn't bound to them.
    pub(crate) fn offset_in_data(&self, dict: &[u8]) -> Option<usize> {
        let (start, len) = self.data?;
        let at = (dict.as_ptr() as usize).checked_sub(start)?;
        (at.checked_add(dict.len())? <= len).then_some(at)
    }

    /// PiDF patch (112): the cache for the next parse of the document, whose objects numbered
    /// so that `changed` holds are the ones an edit changed or added (or removed): every entry
    /// that depends on one of them is dropped, and so is every entry of the last parse only.
    /// Handles of earlier epochs stop reading and filling it, so a render of the last parse
    /// still under way can't put an image of the old bytes back. The handle returned is of the
    /// new epoch, bound to no bytes yet ([`Self::for_data`]). A poisoned lock gives a new, empty
    /// cache.
    pub(crate) fn carry_over(&self, changed: impl Fn(u32) -> bool) -> Self {
        let Ok(mut locked) = self.inner.state.lock() else {
            return Self::new();
        };
        locked.epoch = locked.epoch.wrapping_add(1);
        let gone: Vec<DecodedImageKey> = locked
            .kept
            .iter()
            .filter(|(_, kept)| {
                kept.deps.as_ref().is_none_or(|deps| {
                    // A negative number can't be an object an edit wrote; kept to be safe.
                    deps.iter().any(|&(num, _)| u32::try_from(num).map_or(true, &changed))
                })
            })
            .map(|(key, _)| *key)
            .collect();
        for key in &gone {
            locked.forget(key);
        }
        Self {
            inner: self.inner.clone(),
            preview: false,
            epoch: locked.epoch,
            data: None,
        }
    }

    /// PiDF patch (112): how many images (and kept failures) the cache holds, for tests.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.state.lock().map(|locked| locked.kept.len()).unwrap_or(0)
    }

    /// PiDF patch (32): how many decodes the cache was asked to keep (its misses), for
    /// diagnostics and tests. 0 when the lock is poisoned.
    pub(crate) fn decodes(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|locked| locked.decodes)
            .unwrap_or(0)
    }

    /// PiDF patch (111): how many bytes the decoded images (and kept failures) hold, as counted
    /// against the budget, for diagnostics. 0 when the lock is poisoned.
    pub(crate) fn bytes(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|locked| locked.bytes)
            .unwrap_or(0)
    }

    /// PiDF patch (82): how many of [`Self::decodes`] were of soft masks and `/Mask` images,
    /// for tests. 0 when the lock is poisoned.
    pub(crate) fn mask_decodes(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|locked| locked.mask_decodes)
            .unwrap_or(0)
    }

    /// The same cache, for a preview (`true`) or a final render.
    pub(crate) fn for_render(&self, preview: bool) -> Self {
        Self {
            preview,
            ..self.clone()
        }
    }

    /// The decoded image for `key`, from the cache or from `f`, which decodes reporting its
    /// warnings to the sink it is handed. `None` as the key decodes without the cache.
    /// PiDF patch (91): `sink` gets the warnings of the decode, or those of the failed
    /// decode kept for `key`. PiDF patch (112): `deps` gives the indirect objects the decode
    /// could read, asked for only when a decode of an `in_file` key is kept.
    pub(crate) fn get_or_insert_with<T: Clone + Send + Sync + 'static>(
        &self,
        key: Option<DecodedImageKey>,
        budget: usize,
        size_of: impl FnOnce(&T) -> usize,
        sink: &WarningSinkFn,
        deps: impl FnOnce() -> Option<Vec<(i32, i32)>>,
        f: impl FnOnce(&WarningSinkFn) -> Option<T>,
    ) -> Option<T> {
        let Some(key) = key else { return f(sink) };
        // A thread panicked while holding the lock: decode without the cache.
        let Ok(mut locked) = self.inner.state.lock() else {
            return f(sink);
        };
        // PiDF patch (112): a handle of an earlier epoch serves a parse the cache was carried
        // over from: what it would read may have changed, and what it decodes may be stale.
        if locked.epoch != self.epoch {
            drop(locked);
            return f(sink);
        }
        // Fast path: a hit clones the pixels without decoding, and a kept failure reports its
        // warnings again without decoding. PiDF patch (108): an image another thread is
        // decoding is waited for (see `DecodedEntry::Pending`), and a miss marks the decode
        // this thread starts.
        let claimed = loop {
            match locked.map.get(&key) {
                Some(DecodedEntry::Decoded(val)) => match val.downcast_ref::<T>() {
                    Some(hit) => {
                        let hit = hit.clone();
                        locked.touch(&key);
                        return Some(hit);
                    }
                    None => break false,
                },
                Some(DecodedEntry::Failed(bits)) => {
                    let bits = *bits;
                    locked.touch(&key);
                    drop(locked);
                    note_stream_limited(bits & STREAM_LIMITED != 0);
                    warnings_in(bits).for_each(|warning| sink(warning));
                    return None;
                }
                Some(DecodedEntry::Pending) if DECODING.with(std::cell::Cell::get) == 0 => {
                    match self.inner.ended.wait(locked) {
                        // PiDF patch (112): carried over meanwhile, as above.
                        Ok(relocked) if relocked.epoch != self.epoch => {
                            drop(relocked);
                            return f(sink);
                        }
                        Ok(relocked) => locked = relocked,
                        Err(_) => return f(sink),
                    }
                }
                Some(DecodedEntry::Pending) => break false,
                None => {
                    locked.map.insert(key, DecodedEntry::Pending);
                    break true;
                }
            }
        };
        drop(locked);
        // Declared before the lock taken again below, so that it is dropped after it.
        let _pending = claimed.then_some(PendingDecode {
            shared: &self.inner,
            key,
        });
        // Miss: decode without holding the lock (decoding must never deadlock the cache),
        // noting the warnings it reports.
        let reported = Arc::new(AtomicU8::new(0));
        let recording: WarningSinkFn = {
            let (reported, sink) = (reported.clone(), sink.clone());
            Arc::new(move |warning| {
                reported.fetch_or(warning_bit(warning), Ordering::Relaxed);
                sink(warning);
            })
        };
        let val = {
            let _decoding = Decoding::start();
            f(&recording)
        };
        IMAGE_DECODES.with(|decodes| decodes.set(decodes.get().saturating_add(1)));
        let reported = reported.load(Ordering::Relaxed);
        // PiDF patch (112): found before the lock is taken, reading objects of the document.
        let deps: Option<Arc<[(i32, i32)]>> = if key.in_file { deps().map(Into::into) } else { None };
        let Ok(mut locked) = self.inner.state.lock() else {
            return val;
        };
        // PiDF patch (112): carried over while decoding: this decode may be of the old bytes.
        if locked.epoch != self.epoch {
            return val;
        }
        locked.decodes = locked.decodes.saturating_add(1);
        if key.mask_output {
            locked.mask_decodes = locked.mask_decodes.saturating_add(1);
        }
        // Another thread may have decoded it meanwhile: keep the first copy.
        match locked.map.get(&key) {
            Some(DecodedEntry::Decoded(existing)) => {
                if let Some(existing) = existing.downcast_ref::<T>() {
                    let existing = existing.clone();
                    locked.touch(&key);
                    return Some(existing);
                }
            }
            Some(DecodedEntry::Failed(_)) if val.is_none() => return None,
            _ => {}
        }
        let truncated = reported & warning_bit(InterpreterWarning::ContentTruncated) != 0;
        let size = match &val {
            Some(v) => size_of(v),
            // A failure the page's JBIG2 allowance may have caused isn't the image's to keep, nor
            // one a JBIG2 decode's work did, which may be the page's too.
            None if hayro_syntax::page_jbig2_work_spent() || (truncated && !stream_limited()) => {
                return None;
            }
            None => FAILED_DECODE_BYTES,
        };
        if size > budget {
            return val;
        }
        let entry = match &val {
            Some(val) => DecodedEntry::Decoded(Box::new(val.clone())),
            // Here only when a limit of its stream refused the mask that left it out (above).
            None if truncated => DecodedEntry::Failed(reported | STREAM_LIMITED),
            None => DecodedEntry::Failed(reported),
        };
        // PiDF patch (110): the least recently used entries make room; an entry replaced (a
        // failure another thread kept) gives its bytes back, and decodes under way keep their
        // marks (108).
        locked.keep(key, entry, size, budget, deps);
        val
    }
}

/// A trait for objects that can generate a unique cache key.
pub trait CacheKey {
    /// Returns the cache key for this object.
    fn cache_key(&self) -> u128;
}

impl<T: CacheKey, U: CacheKey> CacheKey for (T, U) {
    fn cache_key(&self) -> u128 {
        hash128(&(self.0.cache_key(), self.1.cache_key()))
    }
}

impl CacheKey for Dict<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self.data())
    }
}

impl CacheKey for Stream<'_> {
    fn cache_key(&self) -> u128 {
        self.dict().cache_key()
    }
}

impl CacheKey for Null {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl CacheKey for bool {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl CacheKey for hayro_syntax::object::Number {
    fn cache_key(&self) -> u128 {
        hash128(&self.as_f64().to_bits())
    }
}

impl CacheKey for hayro_syntax::object::String<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self.as_ref())
    }
}

impl CacheKey for Name<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl CacheKey for Array<'_> {
    fn cache_key(&self) -> u128 {
        hash128(self.data())
    }
}

impl CacheKey for Object<'_> {
    fn cache_key(&self) -> u128 {
        match self {
            Object::Null(n) => n.cache_key(),
            Object::Boolean(b) => b.cache_key(),
            Object::Number(n) => n.cache_key(),
            Object::String(s) => s.cache_key(),
            Object::Name(n) => n.cache_key(),
            Object::Dict(d) => d.cache_key(),
            Object::Array(a) => a.cache_key(),
            Object::Stream(s) => s.cache_key(),
        }
    }
}

impl CacheKey for ObjRef {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

impl<T: CacheKey> CacheKey for MaybeRef<T> {
    fn cache_key(&self) -> u128 {
        match self {
            Self::Ref(r) => r.cache_key(),
            Self::NotRef(o) => o.cache_key(),
        }
    }
}

impl CacheKey for Affine {
    fn cache_key(&self) -> u128 {
        let c = self.as_coeffs();
        hash128(&[
            c[0].to_bits(),
            c[1].to_bits(),
            c[2].to_bits(),
            c[3].to_bits(),
            c[4].to_bits(),
            c[5].to_bits(),
        ])
    }
}

impl CacheKey for u128 {
    fn cache_key(&self) -> u128 {
        hash128(self)
    }
}

#[cfg(test)]
mod decoded_image_cache_tests {
    use super::*;
    use std::sync::Barrier;

    fn key() -> DecodedImageKey {
        DecodedImageKey {
            mask_output: false,
            in_file: false,
            dict_at: 1,
            dict_len: 1,
            dict_hash: 1,
            obj: None,
            is_mask: false,
            is_stencil_mask: false,
            interpolate: false,
            default_space: None,
            target: None,
            preview: false,
            shrunk_to: None,
        }
    }

    /// PiDF patch (108): a thread that needs an image another thread is decoding waits for
    /// that decode and gets its pixels; when the decode panics, the waiting thread decodes the
    /// image itself instead of waiting forever.
    #[test]
    fn a_decode_under_way_is_waited_for_and_a_panicking_one_releases_its_waiters() {
        for panics in [false, true] {
            let cache = DecodedImageCache::new();
            let sink: WarningSinkFn = Arc::new(|_| {});
            let started = Arc::new(Barrier::new(2));
            let decoder = {
                let (cache, sink, started) = (cache.clone(), sink.clone(), started.clone());
                std::thread::spawn(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        cache.get_or_insert_with(Some(key()), 1 << 20, Vec::len, &sink, || None, |_| {
                            started.wait();
                            std::thread::sleep(std::time::Duration::from_millis(50));
                            assert!(!panics, "injected decode panic");
                            Some(vec![1_u8, 2, 3])
                        })
                    }))
                    .ok()
                    .flatten()
                })
            };
            // The other thread's decode is under way: this one waits for it.
            started.wait();
            let mut decoded_here = false;
            let got = cache.get_or_insert_with(Some(key()), 1 << 20, Vec::len, &sink, || None, |_| {
                decoded_here = true;
                Some(vec![9_u8])
            });
            let theirs = decoder.join().expect("the decoding thread ends");
            if panics {
                assert_eq!((theirs, got, decoded_here), (None, Some(vec![9]), true));
            } else {
                let pixels = Some(vec![1, 2, 3]);
                assert_eq!((theirs, got, decoded_here), (pixels.clone(), pixels, false));
            }
            assert_eq!(cache.decodes(), 1);
        }
    }

    /// The key of image `n`.
    fn key_of(n: usize) -> DecodedImageKey {
        DecodedImageKey { dict_at: n, ..key() }
    }

    /// Image `n` from `cache` within a 30-byte budget, 10 bytes of `n`; whether it was decoded.
    fn draw(cache: &DecodedImageCache, n: usize) -> bool {
        let sink: WarningSinkFn = Arc::new(|_| {});
        let mut decoded = false;
        let got = cache.get_or_insert_with(Some(key_of(n)), 30, Vec::len, &sink, || None, |_| {
            decoded = true;
            Some(vec![n as u8; 10])
        });
        assert_eq!(got, Some(vec![n as u8; 10]));
        decoded
    }

    /// PiDF patch (110): past its budget the cache drops the least recently used images, not
    /// all of them: with room for three, using the first again and then adding a fourth drops
    /// the second, and keeps the first, the third and the fourth.
    #[test]
    fn past_its_budget_the_least_recently_used_image_goes() {
        let cache = DecodedImageCache::new();
        assert!(draw(&cache, 1) && draw(&cache, 2) && draw(&cache, 3), "each decoded once");
        assert!(!draw(&cache, 1), "kept");
        assert!(draw(&cache, 4), "a fourth: the second, least recently used, makes room");
        assert!(!draw(&cache, 1), "the first stays");
        assert!(!draw(&cache, 3), "the third stays");
        assert!(!draw(&cache, 4), "the fourth stays");
        assert!(draw(&cache, 2), "the second went");
        assert_eq!(cache.decodes(), 5);
        let locked = cache.inner.state.lock().expect("not poisoned");
        assert_eq!((locked.bytes, locked.kept.len(), locked.by_use.len(), locked.map.len()), (30, 3, 3, 3));
    }

    /// PiDF patch (110): a failure kept for an image counts as an entry too, and a hit on it
    /// keeps it: its warnings are reported again without decoding.
    #[test]
    fn a_kept_failure_is_used_and_aged_like_an_image() {
        let cache = DecodedImageCache::new();
        let reported = Arc::new(AtomicUsize::new(0));
        let sink: WarningSinkFn = {
            let reported = reported.clone();
            Arc::new(move |_| {
                reported.fetch_add(1, Ordering::Relaxed);
            })
        };
        let fail = |cache: &DecodedImageCache| {
            let mut decoded = false;
            let got: Option<Vec<u8>> = cache.get_or_insert_with(Some(key_of(9)), 400, Vec::len, &sink, || None, |sink| {
                decoded = true;
                sink(InterpreterWarning::ImageDecodeFailure);
                None
            });
            assert_eq!(got, None);
            decoded
        };
        let image = |cache: &DecodedImageCache, n: usize| {
            let sink: WarningSinkFn = Arc::new(|_| {});
            let mut decoded = false;
            cache.get_or_insert_with(Some(key_of(n)), 400, Vec::len, &sink, || None, |_| {
                decoded = true;
                Some(vec![0_u8; 100])
            });
            decoded
        };
        assert!(fail(&cache));
        assert!(image(&cache, 1) && image(&cache, 2));
        assert!(!fail(&cache), "the failure is kept, and now used most recently");
        assert!(image(&cache, 3), "the first image makes room, not the failure");
        assert!(!fail(&cache), "the failure stays");
        assert!(image(&cache, 1), "the first image went");
        assert_eq!(reported.load(Ordering::Relaxed), 3, "every draw of the failure reports it");
    }

    /// PiDF patch (110): an image being decoded is never dropped to make room, so a thread that
    /// asks for it while the cache overflows still waits for that decode instead of decoding it
    /// again; it is kept once its decode ends.
    #[test]
    fn a_decode_under_way_is_never_dropped_to_make_room() {
        let cache = DecodedImageCache::new();
        let sink: WarningSinkFn = Arc::new(|_| {});
        let (started, finish) = (Arc::new(Barrier::new(2)), Arc::new(Barrier::new(2)));
        let decoder = {
            let (cache, sink, started, finish) = (cache.clone(), sink.clone(), started.clone(), finish.clone());
            std::thread::spawn(move || {
                cache.get_or_insert_with(Some(key_of(0)), 30, Vec::len, &sink, || None, |_| {
                    started.wait();
                    finish.wait();
                    Some(vec![7_u8; 10])
                })
            })
        };
        started.wait();
        // Far past the budget while image 0 is being decoded.
        for n in 1..=10 {
            assert!(draw(&cache, n));
        }
        {
            let locked = cache.inner.state.lock().expect("not poisoned");
            assert!(matches!(locked.map.get(&key_of(0)), Some(DecodedEntry::Pending)), "still marked");
            assert!(!locked.kept.contains_key(&key_of(0)), "not an entry to drop");
            assert_eq!(locked.bytes, 30);
        }
        // A thread asking for it now waits for the decode under way.
        let waiter = {
            let (cache, sink) = (cache.clone(), sink.clone());
            std::thread::spawn(move || {
                let mut decoded = false;
                let got = cache.get_or_insert_with(Some(key_of(0)), 30, Vec::len, &sink, || None, |_| {
                    decoded = true;
                    Some(vec![1_u8; 10])
                });
                (got, decoded)
            })
        };
        finish.wait();
        assert_eq!(decoder.join().expect("the decoder ends"), Some(vec![7; 10]));
        assert_eq!(waiter.join().expect("the waiter ends"), (Some(vec![7; 10]), false), "waited, not decoded again");
        let locked = cache.inner.state.lock().expect("not poisoned");
        assert!(matches!(locked.map.get(&key_of(0)), Some(DecodedEntry::Decoded(_))), "kept once decoded");
        assert_eq!((locked.bytes, locked.kept.len()), (30, 3));
    }

    /// PiDF patch (112): image `n` keyed in the file, depending on objects `deps`.
    fn in_file(n: usize) -> DecodedImageKey {
        DecodedImageKey { in_file: true, ..key_of(n) }
    }

    fn keep(cache: &DecodedImageCache, key: DecodedImageKey, deps: Option<Vec<(i32, i32)>>, pixels: u8) -> Option<Vec<u8>> {
        let sink: WarningSinkFn = Arc::new(|_| {});
        cache.get_or_insert_with(Some(key), 1 << 20, Vec::len, &sink, || deps, |_| Some(vec![pixels]))
    }

    /// PiDF patch (112): carried over to the next parse, the cache keeps the images whose
    /// dependencies the edit left alone, and drops those that read a changed object, those with
    /// no dependencies (this parse's only) and those not keyed in the file.
    #[test]
    fn carrying_over_keeps_only_images_that_read_no_changed_object() {
        let cache = DecodedImageCache::new();
        keep(&cache, in_file(1), Some(vec![(10, 0), (11, 0)]), 1);
        keep(&cache, in_file(2), Some(vec![(20, 0), (21, 0)]), 2);
        keep(&cache, in_file(3), None, 3);
        keep(&cache, key_of(4), Some(vec![(40, 0)]), 4);
        assert_eq!(cache.len(), 4);
        let next = cache.carry_over(|num| num == 21);
        assert_eq!(next.len(), 1);
        // The kept image is a hit; the others are decoded again.
        assert_eq!(keep(&next, in_file(1), None, 9), Some(vec![1]));
        assert_eq!(keep(&next, in_file(2), None, 9), Some(vec![9]));
        assert_eq!(next.decodes(), 4 + 1);
    }

    /// PiDF patch (112): a handle of an earlier epoch (a render of the parse the cache was
    /// carried over from) neither reads the cache nor fills it, even with a decode it began
    /// before the carry-over.
    #[test]
    fn a_handle_of_an_earlier_epoch_neither_reads_nor_fills() {
        let old = DecodedImageCache::new();
        keep(&old, in_file(1), Some(vec![(10, 0)]), 1);
        let next = old.carry_over(|_| false);
        assert_eq!(keep(&old, in_file(1), Some(vec![(10, 0)]), 7), Some(vec![7]), "decoded, not read");
        assert_eq!(keep(&old, in_file(2), Some(vec![(20, 0)]), 2), Some(vec![2]));
        assert_eq!(next.len(), 1, "nothing put in");
        // A decode of the old epoch under way while the cache is carried over isn't kept.
        let sink: WarningSinkFn = Arc::new(|_| {});
        let got = old.get_or_insert_with(Some(in_file(3)), 1 << 20, Vec::len, &sink, || Some(vec![(30, 0)]), |_| {
            let _ = next.carry_over(|_| false);
            Some(vec![3])
        });
        assert_eq!(got, Some(vec![3]));
        assert_eq!(next.len(), 1);
        assert_eq!(keep(&next, in_file(1), None, 9), Some(vec![9]), "a stale handle of the last epoch can't read either");
    }
}
