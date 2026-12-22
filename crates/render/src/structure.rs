//! Read-only structure inspection over the lazy `pidf-cos` reader: the objects inspection asks
//! for are read once and shared (`Arc<Object>`, stream data included), never converted or copied.

use std::collections::HashSet;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use pidf_cos::{Dict, Document, ObjRef, Object, Stream};

/// An object's number and generation.
pub(crate) type ObjectId = (u32, u16);

/// The most inspection decodes from one object stream, and, opening a file itself, from one
/// cross-reference stream: real ones are far below it, and a few hundred bytes of nested
/// FlateDecode would otherwise inflate to gigabytes. Inspection keeps this limit when it reads
/// through a document opened for editing, whose own is higher ([`pidf_cos::MAX_DECODED`]).
pub(crate) const INSPECT_STREAM_LIMIT: usize = 256 << 20;

/// A number, integer or real.
pub(crate) fn as_f32(o: &Object) -> Option<f32> {
    match o {
        Object::Int(i) => Some(*i as f32),
        Object::Real(r) => Some(*r as f32),
        _ => None,
    }
}

/// An integer: unlike [`Object::as_int`], a whole real is not read as one.
pub(crate) fn as_i64(o: &Object) -> Option<i64> {
    match o {
        Object::Int(i) => Some(*i),
        _ => None,
    }
}

pub(crate) fn as_bool(o: &Object) -> Option<bool> {
    match o {
        Object::Bool(b) => Some(*b),
        _ => None,
    }
}

pub(crate) fn as_reference(o: &Object) -> Option<ObjectId> {
    match o {
        Object::Ref(r) => Some((r.num, r.generation)),
        _ => None,
    }
}

/// A dictionary: unlike [`Object::as_dict`], a stream's is not read as one.
pub(crate) fn as_dict(o: &Object) -> Option<&Dict> {
    match o {
        Object::Dict(d) => Some(d),
        _ => None,
    }
}

pub(crate) fn as_stream(o: &Object) -> Option<&Stream> {
    match o {
        Object::Stream(s) => Some(s),
        _ => None,
    }
}

/// The objects inspection reads, by reference.
pub(crate) trait Structure {
    fn trailer(&self) -> &Dict;
    /// The object `id`, or `None` when the document has none (or it can't be read).
    fn get_object(&self, id: ObjectId) -> Option<&Object>;
    fn encrypted(&self) -> bool;

    /// `object`, or the object a chain of references from it ends at, with the last reference
    /// followed; `None` for a broken or overlong chain.
    fn dereference<'a>(&'a self, mut object: &'a Object) -> Option<(Option<ObjectId>, &'a Object)> {
        let mut id = None;
        for _ in 0..128 {
            match object {
                Object::Ref(r) => {
                    id = Some((r.num, r.generation));
                    object = self.get_object((r.num, r.generation))?;
                }
                _ => return Some((id, object)),
            }
        }
        None
    }

    /// `stream`'s data, decoded within `max` bytes as viewers decode it (what decoded before
    /// damage).
    fn decoded(&self, stream: &Stream, max: usize) -> Result<Vec<u8>, String> {
        stream.decoded_within(max).map_err(|e| e.to_string())
    }

    fn get_dictionary(&self, id: ObjectId) -> Option<&Dict> {
        self.get_object(id).and_then(|o| self.dereference(o)).and_then(|(_, o)| as_dict(o))
    }

    fn catalog(&self) -> Option<&Dict> {
        self.trailer().get(b"Root").and_then(as_reference).and_then(|id| self.get_dictionary(id))
    }

    /// The pages of the page tree, in order, each once. Bounded by depth and by the real pages,
    /// never by `/Count`: a hostile `/Count` (a fuzz finding: 4294967295) once made a reader
    /// allocate 48 GiB.
    fn page_ids(&self) -> Vec<ObjectId> {
        let mut pages = Vec::new();
        let Some(root) = self.catalog().and_then(|c| c.get(b"Pages")).and_then(as_reference) else { return pages };
        let mut pending = vec![(root, 0usize)];
        let mut seen = HashSet::new();
        while let Some((id, depth)) = pending.pop() {
            if depth > 256 || !seen.insert(id) {
                continue;
            }
            let Some(dict) = self.get_dictionary(id) else { continue };
            match dict.name(b"Type") {
                Some(b"Page") => {
                    // Keep the effective u32 page-count bound without trusting /Count.
                    if u32::try_from(pages.len()).ok().and_then(|n| n.checked_add(1)).is_none() {
                        return pages;
                    }
                    pages.push(id);
                }
                Some(b"Pages") => {
                    if let Some(kids) = dict.get(b"Kids").and_then(|o| self.dereference(o)).and_then(|(_, o)| o.as_array()) {
                        pending.extend(kids.iter().rev().filter_map(as_reference).map(|id| (id, depth + 1)));
                    }
                }
                _ => {}
            }
        }
        pages
    }
}

type Slot = (u32, OnceLock<Option<Arc<Object>>>);

/// A document's objects as inspection reads them: each loaded from `pidf-cos` on first use and
/// kept, shared, for the inspection's lifetime.
pub(crate) struct LazyStructure {
    source: Document,
    /// The trailer without `/PieceInfo`, when it has one; else the source's is used.
    stripped_trailer: Option<Dict>,
    // Sorted slots keep returned references stable, without allocating by the largest
    // input object number (which can be sparse or hostile). Only queried objects fill slots.
    objects: Vec<Slot>,
    failed: AtomicBool,
}

impl LazyStructure {
    /// Open `bytes` for inspection, within [`INSPECT_STREAM_LIMIT`].
    pub(crate) fn new(bytes: impl Into<pidf_cos::Bytes>, password: Option<&str>) -> Result<Self, String> {
        Document::open_with_stream_limit(bytes, password, INSPECT_STREAM_LIMIT).map(Self::over).map_err(|e| e.to_string())
    }

    /// Inspect `doc`, an open document (the editor's, edits included), without parsing its
    /// file again, within [`INSPECT_STREAM_LIMIT`]: objects are read through a view of it with
    /// that limit and caches of its own ([`Document::with_stream_limit`]).
    pub(crate) fn from_document(doc: &Document) -> Self {
        Self::over(doc.with_stream_limit(INSPECT_STREAM_LIMIT))
    }

    fn over(source: Document) -> Self {
        let trailer = source.trailer();
        let stripped_trailer = has_private_data_dict(trailer, 0).then(|| strip_private_data_dict(trailer, 0));
        let objects = source.object_numbers().into_iter().map(|n| (n, OnceLock::new())).collect();
        Self { source, stripped_trailer, objects, failed: AtomicBool::new(false) }
    }

    /// Some object asked for could not be read (see [`Self::unreadable_objects`]).
    pub(crate) fn failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// The objects asked for that could not be read, as `pidf-cos` reports them.
    pub(crate) fn unreadable_objects(&self) -> Vec<String> {
        self.source.unreadable_objects()
    }

    /// Why the catalog or its page tree can't be read, which leaves inspection with little but
    /// the document information to show; `None` when both can.
    pub(crate) fn unreadable_root(&self) -> Option<&'static str> {
        let Some(root) = self.trailer().get(b"Root") else { return Some("the document has no catalog (/Root)") };
        let Some((_, catalog)) = self.dereference(root) else { return Some("the document catalog could not be read") };
        let Some(catalog) = as_dict(catalog) else { return Some("the document catalog is not a dictionary") };
        let Some(pages) = catalog.get(b"Pages") else { return Some("the document catalog has no page tree (/Pages)") };
        match self.dereference(pages) {
            None => Some("the page tree could not be read"),
            Some((_, pages)) if as_dict(pages).is_none() => Some("the page tree is not a dictionary"),
            Some(_) => None,
        }
    }

    /// The document opened without the password its embedded files need (`/AuthEvent /EFOpen`):
    /// their data reads as stored, encrypted.
    pub(crate) fn embedded_files_locked(&self) -> bool {
        self.source.embedded_files_locked()
    }

    /// `stream`'s data, decoded within `max` bytes; damage is an error, so a damaged stream
    /// never passes for a shorter one. For data that is copied out, such as an attachment.
    pub(crate) fn decoded_strict(&self, stream: &Stream, max: usize) -> Result<Vec<u8>, String> {
        self.source.with_direct_parms(stream).decoded_strict_within(max).map_err(|e| e.to_string())
    }
}

impl Structure for LazyStructure {
    fn trailer(&self) -> &Dict {
        self.stripped_trailer.as_ref().unwrap_or_else(|| self.source.trailer())
    }
    /// Whether the document is encrypted as written: through an edited document (the editor's),
    /// the protection its next save writes, which is what reading the written file shows; the
    /// protection it was opened with otherwise.
    fn encrypted(&self) -> bool {
        self.source.output_handler().is_some() || self.trailer().contains(b"Encrypt")
    }
    /// Read as [`Structure::decoded`] reads it, with `/DecodeParms` followed through references.
    fn decoded(&self, stream: &Stream, max: usize) -> Result<Vec<u8>, String> {
        self.source.with_direct_parms(stream).decoded_within(max).map_err(|e| e.to_string())
    }
    /// The object `id`, read from the source once and kept. A reference resolves as `pidf-cos`
    /// resolves it: at the slot's generation, or at its object header's when a damaged
    /// cross-reference row disagrees. An object that can't be read marks the structure.
    fn get_object(&self, id: ObjectId) -> Option<&Object> {
        let slot = self.objects.binary_search_by_key(&id.0, |(n, _)| *n).ok().and_then(|i| self.objects.get(i))?;
        if !self.source.reference_matches(ObjRef::new(id.0, id.1)) {
            return None;
        }
        slot.1
            .get_or_init(|| match self.source.try_get(id.0) {
                Ok(object) => Some(without_private_data(object)),
                Err(_) => {
                    self.failed.store(true, Ordering::Relaxed);
                    None
                }
            })
            .as_deref()
    }
}

/// How deep `/PieceInfo` is looked for: `pidf-cos`'s parser nesting limit (each array or
/// dictionary one level), so every object it parsed is searched whole.
const PRIVATE_DATA_DEPTH: usize = 128;

/// `/PieceInfo`: an application's private data about a page, form or document (ISO 32000-1
/// §14.5), left out of what inspection keeps. Nothing here reads it, and every object read is
/// kept for the inspection's lifetime: InDesign writes kilobytes of it into every page, and a
/// 1,412-page book held over a gigabyte of it (#5873). The file and the editing document are
/// untouched; this is the read-only view inspection walks.
const PRIVATE_DATA: &[u8] = b"PieceInfo";

/// `object` as inspection keeps it: the same allocation unless it holds `/PieceInfo`, and
/// otherwise a copy without it whose streams still share their data.
fn without_private_data(object: Arc<Object>) -> Arc<Object> {
    if has_private_data(&object, 0) { Arc::new(strip_private_data(&object, 0)) } else { object }
}

fn has_private_data(object: &Object, depth: usize) -> bool {
    match object {
        _ if depth > PRIVATE_DATA_DEPTH => false,
        Object::Dict(dict) => has_private_data_dict(dict, depth),
        Object::Stream(stream) => has_private_data_dict(&stream.dict, depth),
        Object::Array(items) => items.iter().any(|item| has_private_data(item, depth + 1)),
        _ => false,
    }
}

fn has_private_data_dict(dict: &Dict, depth: usize) -> bool {
    depth <= PRIVATE_DATA_DEPTH && dict.iter().any(|(key, value)| key.as_slice() == PRIVATE_DATA || has_private_data(value, depth + 1))
}

fn strip_private_data_dict(dict: &Dict, depth: usize) -> Dict {
    let mut out = Dict::new();
    for (key, value) in dict.iter().filter(|(key, _)| key.as_slice() != PRIVATE_DATA) {
        out.set(key.clone(), strip_private_data(value, depth + 1));
    }
    out
}

fn strip_private_data(object: &Object, depth: usize) -> Object {
    match object {
        _ if depth > PRIVATE_DATA_DEPTH => object.clone(),
        Object::Dict(dict) => Object::Dict(strip_private_data_dict(dict, depth)),
        // The data is shared (`pidf_cos::Bytes`), not copied.
        Object::Stream(stream) => Object::Stream(Stream { dict: strip_private_data_dict(&stream.dict, depth), raw: stream.raw.clone() }),
        Object::Array(items) => Object::Array(items.iter().map(|item| strip_private_data(item, depth + 1)).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hostile page-tree /Count must not abort the process: the bounded walk counts the real
    /// pages instead (fuzz finding: /Count 4294967295 made lopdf allocate 48 GiB).
    #[test]
    fn a_hostile_page_count_does_not_abort_inspection() {
        let pdf = b"%PDF-1.7
1 0 obj
<< /Type /Catalog /Pages 2 0 R >>
endobj
2 0 obj
<< /Type /Pages /Kids [3 0 R] /Count 4294967295 >>
endobj
3 0 obj
<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>
endobj
trailer
<< /Size 4 /Root 1 0 R >>
%%EOF";
        let lazy = LazyStructure::new(Arc::new(pdf.to_vec()), None).unwrap();
        assert_eq!(lazy.page_ids(), [(3, 0)], "the walk counts the one real page, not /Count");
    }

    fn nested_sparse_page_tree(repeated_and_cyclic: bool) -> Vec<u8> {
        let mut doc = lopdf::Document::with_version("1.7");
        let page_tree = |kids: Vec<u32>, count: i64, parent: Option<u32>| {
            let mut d = lopdf::dictionary! { "Type" => "Pages", "Count" => count };
            d.set("Kids", kids.into_iter().map(|k| lopdf::Object::Reference((k, 0))).collect::<Vec<_>>());
            if let Some(p) = parent {
                d.set("Parent", lopdf::Object::Reference((p, 0)));
            }
            lopdf::Object::Dictionary(d)
        };
        doc.objects.insert((17, 0), lopdf::Object::Dictionary(lopdf::dictionary! { "Type" => "Catalog", "Pages" => (5, 0) }));
        doc.objects.insert((5, 0), page_tree(vec![31, 88], if repeated_and_cyclic { 5 } else { 3 }, None));
        let nested = if repeated_and_cyclic { vec![12, 5, 31, 42] } else { vec![12, 42] };
        doc.objects.insert((88, 0), page_tree(nested, if repeated_and_cyclic { 4 } else { 2 }, Some(5)));
        for (id, parent) in [(31, 5), (12, 88), (42, 88)] {
            doc.objects.insert((id, 0), lopdf::Object::Dictionary(lopdf::dictionary! { "Type" => "Page", "Parent" => (parent, 0) }));
        }
        doc.max_id = 88;
        doc.trailer.set("Root", lopdf::Object::Reference((17, 0)));
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    /// Pages in tree order, each once: a kid repeated, or a cycle back to the root, adds none.
    #[test]
    fn page_walk_keeps_nested_sparse_order_and_first_visit_semantics() {
        for repeated_and_cyclic in [true, false] {
            let lazy = LazyStructure::new(Arc::new(nested_sparse_page_tree(repeated_and_cyclic)), None).unwrap();
            assert_eq!(lazy.page_ids(), [(31, 0), (12, 0), (42, 0)], "repeated and cyclic: {repeated_and_cyclic}");
        }
    }

    /// A reference whose generation is the object header's resolves, as `pidf-cos` resolves
    /// it, though the damaged cross-reference row says otherwise; any other generation doesn't.
    #[test]
    fn a_reference_resolves_at_the_generation_its_object_header_carries() {
        let good = pidf_testkit::Pdf::new()
            .obj("<< /Type /Catalog /Pages 2 0 R >>")
            .obj("<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
            .obj("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>")
            .build();
        let table = good.windows(6).position(|w| w == b"\nxref\n").unwrap();
        let mut bad = good.clone();
        for i in table..bad.len() - 9 {
            if &bad[i..i + 9] == b" 00000 n " {
                bad[i..i + 9].copy_from_slice(b" 00003 n ");
            }
        }
        let lazy = LazyStructure::new(Arc::new(bad), None).unwrap();
        assert_eq!(lazy.page_ids(), [(3, 0)]);
        assert!(lazy.get_object((3, 3)).is_some(), "the row's generation resolves too");
        assert!(lazy.get_object((3, 1)).is_none());
        assert!(!lazy.failed());
    }

    #[test]
    fn inspection_loads_only_requested_objects_in_a_compressed_document() {
        let mut source = lopdf::Document::with_version("1.7");
        let catalog = source.add_object(lopdf::dictionary! { "Type" => "Catalog", "Pages" => (2, 0) });
        source.add_object(lopdf::dictionary! { "Type" => "Pages", "Kids" => vec![lopdf::Object::Reference((3, 0))], "Count" => 1 });
        source
            .add_object(lopdf::dictionary! { "Type" => "Page", "Parent" => (2, 0), "MediaBox" => vec![0.into(), 0.into(), 100.into(), 100.into()] });
        source.trailer.set("Root", catalog);
        let unused: Vec<_> = (0..300).map(|i| lopdf::Object::Reference(source.add_object(lopdf::dictionary! { "Unused" => i }))).collect();
        // Keep these objects reachable when the full writer removes orphan objects,
        // through a catalog extension that the panel inspector has no reason to read.
        source.get_dictionary_mut(catalog).unwrap().set("Uninspected", unused);
        let mut bytes = Vec::new();
        source.save_to(&mut bytes).unwrap();
        let cos = Document::open(Arc::new(bytes)).unwrap();
        let compressed = pidf_cos::write_full(&cos, &pidf_cos::SaveOptions::default()).unwrap();
        let view = LazyStructure::new(Arc::new(compressed), None).unwrap();
        assert_eq!(view.page_ids().len(), 1);
        assert!(!view.failed());
        assert!(
            view.objects.iter().filter(|(_, slot)| slot.get().is_some()).count() <= 3,
            "unused objects must not be materialized to inspect a page tree"
        );
        let unused = view.catalog().unwrap().get(b"Uninspected").and_then(Object::as_array).unwrap();
        let last = unused.last().and_then(as_reference).unwrap();
        assert!(matches!(view.get_dictionary(last).unwrap().get(b"Unused"), Some(Object::Int(299))));
    }

    /// An object read for inspection is the one `pidf-cos` holds, stream data and all: nothing is
    /// converted or copied, unless `/PieceInfo` has to go.
    #[test]
    fn objects_are_shared_unless_private_data_is_left_out() {
        let stream = Arc::new(Object::Stream(Stream::from_raw(Dict::new(), b"raw-bytes".to_vec())));
        assert!(Arc::ptr_eq(&stream, &without_private_data(stream.clone())));

        let mut dict = Dict::new();
        dict.set(b"MediaBox".to_vec(), Object::Int(1));
        dict.set(b"PieceInfo".to_vec(), Object::Dict(Dict::new()));
        let raw = pidf_cos::Bytes::from(b"stream-payload".to_vec());
        let data = raw.as_ptr();
        let out = without_private_data(Arc::new(Object::Stream(Stream { dict, raw })));
        let Some(stream) = as_stream(&out) else { panic!("a stream stays a stream") };
        assert!(!stream.dict.contains(b"PieceInfo"));
        assert!(stream.dict.contains(b"MediaBox"));
        assert_eq!(stream.raw.as_ptr(), data, "the stream's data is shared, not copied");
    }

    /// Inspected through the editor's document, a file is encrypted as its next save writes it:
    /// not once its protection is removed, and so once protection is added.
    #[test]
    fn encryption_is_as_the_document_will_be_written() {
        let plain = pidf_testkit::Pdf::new()
            .obj("<< /Type /Catalog /Pages 2 0 R >>")
            .obj("<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
            .obj("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>")
            .build();
        let mut doc = Document::open(Arc::new(plain)).unwrap();
        assert!(!LazyStructure::from_document(&doc).encrypted());
        let params = pidf_cos::NewEncryption {
            algorithm: pidf_cos::Algorithm::Aes256,
            user_password: "",
            owner_password: "owner",
            permissions: -4,
            encrypt_metadata: true,
            seed: [3; 32],
        };
        doc.set_encryption(&params).unwrap();
        assert!(LazyStructure::from_document(&doc).encrypted(), "protection added");
        let protected = pidf_cos::write_full(&doc, &pidf_cos::SaveOptions::default()).unwrap();
        let mut doc = Document::open(Arc::new(protected)).unwrap();
        assert!(LazyStructure::from_document(&doc).encrypted(), "opened protected");
        doc.remove_encryption();
        assert!(!LazyStructure::from_document(&doc).encrypted(), "protection removed");
    }

    /// Inspecting through an open document reads within inspection's own limit, through caches
    /// of its own, and parses nothing again.
    #[test]
    fn a_structure_over_an_open_document_keeps_the_inspection_limit() {
        let bytes = pidf_testkit::Pdf::new()
            .obj("<< /Type /Catalog /Pages 2 0 R >>")
            .obj("<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
            .obj("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>")
            .build();
        let editor = Document::open(Arc::new(bytes)).unwrap();
        let lazy = LazyStructure::from_document(&editor);
        assert_eq!(lazy.page_ids(), [(3, 0)]);
        assert!(Arc::ptr_eq(lazy.source.bytes(), editor.bytes()), "the file's bytes are shared");
        assert!(
            matches!(pidf_cos::write_incremental(&lazy.source, &pidf_cos::SaveOptions::default()), Err(pidf_cos::CosError::ReadOnlyLimit)),
            "the view reads within the inspection limit, below the editor's"
        );
    }
}
