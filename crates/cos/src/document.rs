//! Document: cross-reference data, lazy object loading, and a copy-on-write overlay of edits.
//!
//! `Document` is cheap to clone (the original bytes, xref index and parse caches are shared), so
//! a clone is a snapshot: undo/redo and background jobs hold clones while the UI edits another.
//! Edits never touch the original bytes; the writer appends them (incremental save) or rewrites
//! the file (full save).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use crate::CosError;
use crate::object::{Dict, MAX_DECODED, MAX_JBIG2_GLOBALS, ObjRef, Object, Stream};
use crate::parser::{EndstreamIndex, Lexer, is_whitespace, parse_indirect, parse_indirect_shared};

mod objects;
mod open;
mod reader;
mod state;
mod xref;

pub use objects::DECODE_PARMS_KEYS;
pub(crate) use objects::Held;
#[cfg(test)]
pub(crate) use reader::find;
#[cfg(test)]
use reader::rfind;
use state::{ObjStm, Slot, Unreadable};
pub(crate) use state::{ObjectReader, held_bytes};
pub use state::{ReadState, SourceIdentity};
#[cfg(test)]
use state::{SECTION_READS, objstm_member};
use xref::XrefIndex;
pub use xref::{Revision, XrefEntry};

/// The bytes a document reads: a whole buffer, or the first `len` bytes of a buffer shared with
/// others (an earlier revision of a file, read inside the file's own bytes:
/// [`Document::open_prefix_with_same_credentials`]). As a slice it is only those `len` bytes, so
/// every read of the document (cross-reference data, objects, streams, recovery scans) ends at
/// them: an earlier revision never sees the bytes a later one appended. [`Self::buf`] is the
/// whole buffer, for sharing it (stream data, identity), never for reading.
#[derive(Clone)]
pub(crate) struct Source {
    buf: Arc<Vec<u8>>,
    len: usize,
}

impl Source {
    pub(crate) fn whole(buf: Arc<Vec<u8>>) -> Self {
        let len = buf.len();
        Self { buf, len }
    }

    /// The first `len` bytes of `buf`; `None` past its end.
    pub(crate) fn prefix(buf: Arc<Vec<u8>>, len: usize) -> Option<Self> {
        (len <= buf.len()).then_some(Self { buf, len })
    }

    /// The whole buffer these bytes are (a prefix of): to share, never to read.
    pub(crate) fn buf(&self) -> &Arc<Vec<u8>> {
        &self.buf
    }

    /// What `bytes` are: their buffer when they start it (a whole buffer or a prefix of one, as
    /// a working file inside the buffer of its display copy is), else a copy of them, which no
    /// caller makes (a document's bytes always start their buffer).
    pub(crate) fn of(bytes: crate::Bytes) -> Self {
        let range = bytes.range();
        if range.start == 0 {
            return Self { buf: bytes.buffer().clone(), len: range.end };
        }
        Self::whole(Arc::new(bytes.to_vec()))
    }

    /// These bytes, shared, as the crate's byte view.
    pub(crate) fn bytes(&self) -> crate::Bytes {
        crate::Bytes::prefix(self.buf.clone(), self.len).unwrap_or_default()
    }
}

impl std::ops::Deref for Source {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // `whole` and `prefix` only make in-bounds lengths; an empty slice keeps this panic-free.
        self.buf.get(..self.len).unwrap_or_default()
    }
}

#[derive(Clone)]
pub struct Document {
    data: Source,
    /// Where `endstream` occurs in `data`; see [`EndstreamIndex`].
    endstreams: Arc<EndstreamIndex>,
    source_identity: Arc<()>,
    entries: Arc<XrefIndex>,
    trailer: Dict,
    revisions: Arc<Vec<Revision>>,
    /// See [`Self::xref_oddities`].
    xref_oddities: Arc<Vec<(u64, u32)>>,
    /// Where the file's object headers are, as (offset, generation) of the last header of each
    /// number. Filled only when the cross-reference data proved inconsistent; see
    /// `fill_xref_gaps`.
    located: Arc<BTreeMap<u32, (u64, u16)>>,
    repair_log: Arc<Vec<String>>,
    /// See [`Self::rebuilt_unlinked_update`].
    unlinked_update: bool,
    /// What loading each file object gave, a failure as well: a damaged object is otherwise
    /// loaded again on every read, and a member of an object stream that can't be decoded
    /// decodes the stream again (`Document::load`).
    cache: Arc<Mutex<state::ObjectCache>>,
    objstms: Arc<Mutex<HashMap<u32, Arc<ObjStm>>>>,
    /// See [`Self::unreadable_objects`]. Shared by clones, like the caches: it describes the
    /// source, and is reset wherever they are.
    unreadable: Arc<Mutex<Unreadable>>,
    /// What `/JBIG2Globals` streams of the file decode to, by object number: the images of a scan
    /// share them, and each would otherwise decode them again (see `Document::jbig2_globals`).
    jbig2_globals: Arc<Mutex<HashMap<u32, Arc<Vec<u8>>>>>,
    /// What incremental writes made of edited objects, shared by clones (see
    /// [`crate::writer::Written`]): the next write copies those bytes instead of serializing again.
    written: Arc<Mutex<crate::writer::Written>>,
    stream_limit: usize,
    overlay: BTreeMap<u32, Slot>,
    next_num: u32,
    /// Position of the `%PDF-` header (some files have junk before it).
    header_offset: usize,
    version: String,
    /// The authenticated security handler of an encrypted document.
    security: Option<Arc<pidf_crypt::SecurityHandler>>,
    /// Object number of the `/Encrypt` dictionary (never encrypted itself).
    encrypt_num: Option<u32>,
    /// What that dictionary and `/ID` refer to, which the key comes from, and so is as stored.
    encrypt_members: Arc<HashSet<u32>>,
    /// Object numbers a scan of the file didn't find: the file doesn't change, so it never will.
    unfound: Arc<Mutex<HashSet<u32>>>,
    /// Encryption was added, changed or removed since opening: only a full save can apply it.
    encryption_changed: bool,
    /// Set by edits that must not leave earlier revisions in the file (redaction).
    full_save: bool,
    /// The next full save also gives the file a new identifier (`/ID`), see
    /// [`Document::require_full_save_with_new_id`].
    new_id: bool,
    /// The handler and `/Encrypt` object number that saves use, when encryption changed.
    out_security: Option<Arc<pidf_crypt::SecurityHandler>>,
    out_encrypt_num: Option<u32>,
}

impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document").field("bytes", &self.data.len()).field("xref", &self.entries).field("edits", &self.overlay.len()).finish()
    }
}

#[cfg(test)]
mod prefix_tests;
#[cfg(test)]
pub(crate) mod tests;
