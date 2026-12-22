#[cfg(test)]
use super::Arc;
use super::annotations::{FieldWalk, MAX_LINK_ATTACHMENT_TEXT_BYTES};
use super::model::{Attachment, AttachmentSource, FontInfo, PageInfo, Portfolio, PortfolioView, Xfa};
use super::navigation::text_string;
use super::{
    AssertUnwindSafe, DecryptionError, Dictionary, DocInfo, HashMap, HashSet, LazyStructure, LoadPdfError, Object, ObjectId, OnceCell, OpenError,
    Pdf, Structure, as_bool, as_reference, catch_unwind,
};
use crate::ParsedPdf;
use pidf_cos::Bytes;

/// Check that `bytes` still open as the same document: the parser reads them and the page
/// count matches. Content-only edits skip the full [`inspect`] (seconds on very large files)
/// but must still catch an edit that produced something the viewer cannot display, so the
/// caller can roll it back. Never panics: parser crashes are caught and reported.
pub fn check_pages(bytes: impl Into<Bytes>, password: Option<&str>, expected: usize) -> Result<(), OpenError> {
    let pdf = renderer_parse(&bytes.into(), password)?;
    let pages = catch_unwind(AssertUnwindSafe(|| pdf.pages().len()))
        .map_err(|p| OpenError::Invalid(format!("the page tree could not be read: {}", crate::raster::panic_message(&p))))?;
    if pages != expected {
        return Err(OpenError::Invalid(format!("the edit changed the page count from {expected} to {pages}")));
    }
    Ok(())
}

/// The renderer's parse of `bytes`, or why it can't open them. Never panics: a parser crash is
/// reported.
pub(super) fn renderer_parse(bytes: &Bytes, password: Option<&str>) -> Result<Pdf, OpenError> {
    catch_unwind(AssertUnwindSafe(|| crate::raster::parse_pdf(bytes, password)))
        .map_err(|p| OpenError::Invalid(format!("the parser crashed: {}", crate::raster::panic_message(&p))))?
        .map_err(|e| match e {
            LoadPdfError::Decryption(DecryptionError::PasswordProtected) => {
                if password.is_some() {
                    OpenError::WrongPassword
                } else {
                    OpenError::NeedsPassword
                }
            }
            LoadPdfError::Decryption(other) => OpenError::Unsupported(format!("encryption not supported: {other:?}")),
            LoadPdfError::Invalid => OpenError::Invalid("no readable page tree or cross-reference data was found".into()),
        })
}

/// What the renderer reads of a document of `file_size` bytes: its version and its pages, each
/// numbered from 1, and whether they were found by rebuilding the cross-reference data because
/// the file's last update has no `/Prev` (`pidf-cos` rebuilds it under the same conditions and
/// logs it).
pub(super) fn renderer_pages(pdf: &Pdf, file_size: usize) -> Result<(DocInfo, bool), OpenError> {
    let info = DocInfo { file_size, pdf_version: version_label(&format!("{:?}", pdf.version())), ..Default::default() };
    let pages = catch_unwind(AssertUnwindSafe(|| {
        let mut out = Vec::new();
        for (i, page) in pdf.pages().iter().enumerate() {
            let (w, h) = page.render_dimensions();
            let c = page.intersected_crop_box();
            let rotation = match page.rotation() {
                hayro::hayro_syntax::page::Rotation::None => 0,
                hayro::hayro_syntax::page::Rotation::Horizontal => 90,
                hayro::hayro_syntax::page::Rotation::Flipped => 180,
                hayro::hayro_syntax::page::Rotation::FlippedHorizontal => 270,
            };
            let crop = [c.x0 as f32, c.y0 as f32, c.x1 as f32, c.y1 as f32];
            // Degenerate boxes still get a usable placeholder size so layout never divides by zero.
            let (w, h) = if w.is_finite() && h.is_finite() && w >= 1.0 && h >= 1.0 { (w, h) } else { (612.0, 792.0) };
            out.push(PageInfo { width: w, height: h, label: (i + 1).to_string(), crop, rotation });
        }
        out
    }));
    match pages {
        Ok(pages) => Ok((DocInfo { pages, ..info }, pdf.rebuilt_unlinked_update())),
        Err(p) => Err(OpenError::Invalid(format!("the page tree could not be read: {}", crate::raster::panic_message(&p)))),
    }
}

/// Inspect a document. Fails only if the renderer itself cannot open the file (or needs a
/// password). Never panics: parser crashes are caught and reported.
pub fn inspect(bytes: impl Into<Bytes>, password: Option<&str>) -> Result<DocInfo, OpenError> {
    inspect_with_cos(bytes, None, password)
}

/// [`inspect`], reading the structure through `cos`, these bytes already open as a
/// [`pidf_cos::Document`] (the editor's), instead of opening them again: nothing is parsed twice,
/// and the objects inspection reads are the editor's own, shared. Inspection still decodes no
/// more than its own limit from any object stream ([`crate::structure::INSPECT_STREAM_LIMIT`]).
pub fn inspect_with_cos(bytes: impl Into<Bytes>, cos: Option<&pidf_cos::Document>, password: Option<&str>) -> Result<DocInfo, OpenError> {
    let bytes = bytes.into();
    let pdf = renderer_parse(&bytes, password)?;
    let (mut info, unlinked) = renderer_pages(&pdf, bytes.len())?;
    // Geometry no longer needs the renderer parser. Do not overlap its allocations with
    // structural inspection.
    drop(pdf);
    inspect_structure(&mut info, |tmp| read_structure(tmp, cos, &bytes, password));
    finish(info, unlinked)
}

/// [`inspect_with_cos`] for a document about to be shown: also the renderer's parse of `bytes`,
/// to hand to the render pool that shows them ([`crate::RenderPool::with_parsed`]), so they are
/// parsed once for inspection and display together.
///
/// The parse is not held while the structure is read, unless it is sure to be handed on. With
/// `cos` (the editor's document) the structure is read first, then the renderer parses; a page
/// tree that disagrees with the renderer's is read again against its pages. Without `cos` there
/// is no editor, so nothing is drawn into a display copy and these very bytes are shown: the
/// parse comes first, as in [`inspect`], and is kept.
pub fn inspect_for_rendering(
    bytes: impl Into<Bytes>,
    cos: Option<&pidf_cos::Document>,
    password: Option<&str>,
) -> Result<(DocInfo, ParsedPdf), OpenError> {
    let bytes = bytes.into();
    let mut structure = DocInfo::default();
    if cos.is_some() {
        // With no pages yet, the structure labels one placeholder for each page it reads.
        inspect_structure(&mut structure, |tmp| read_structure(tmp, cos, &bytes, password));
    }
    let pdf = renderer_parse(&bytes, password)?;
    let (mut info, unlinked) = renderer_pages(&pdf, bytes.len())?;
    if cos.is_some() && structure.pages.len() == info.pages.len() {
        for (page, read) in info.pages.iter_mut().zip(&mut structure.pages) {
            page.label = std::mem::take(&mut read.label);
        }
        structure.pages = std::mem::take(&mut info.pages);
        structure.file_size = info.file_size;
        structure.pdf_version = std::mem::take(&mut info.pdf_version);
        info = structure;
    } else {
        // Without `cos`, or when the two page trees disagree (a damaged file): read against the
        // renderer's pages, as `inspect` does.
        inspect_structure(&mut info, |tmp| read_structure(tmp, cos, &bytes, password));
    }
    let info = finish(info, unlinked)?;
    Ok((info, ParsedPdf::new(pdf, bytes, password)))
}

/// `info` as inspection returns it: an error when the renderer found no pages, and the note on a
/// file whose pages were found by rebuilding its cross-reference data.
pub(super) fn finish(mut info: DocInfo, unlinked: bool) -> Result<DocInfo, OpenError> {
    if info.pages.is_empty() {
        return Err(OpenError::Invalid("the document has no pages".into()));
    }
    if unlinked {
        info.warnings.push(UNLINKED_UPDATE.into());
    }
    Ok(info)
}

/// Fill `info` from the document's structure: through `cos` when the document is open, else
/// opening `bytes`. When `info` has no pages yet, it gets one placeholder for each page of the
/// page tree, to label. Whatever can be read is read, as the eager reader it replaces did: an
/// unreadable catalog leaves the document information, and a page tree that disagrees with the
/// renderer's still gives bookmarks, fields and attachments. What can't be read is a warning.
pub(super) fn read_structure(info: &mut DocInfo, cos: Option<&pidf_cos::Document>, bytes: &Bytes, password: Option<&str>) -> Result<(), String> {
    let doc = match cos {
        Some(cos) => LazyStructure::from_document(cos),
        None => LazyStructure::new(bytes.clone(), password)?,
    };
    let inspector = Inspector::new(&doc);
    if info.pages.is_empty() {
        info.pages =
            (1..=inspector.page_ids.len()).map(|n| PageInfo { width: 0.0, height: 0.0, label: n.to_string(), crop: [0.0; 4], rotation: 0 }).collect();
    }
    inspector.fill(info);
    if let Some(why) = doc.unreadable_root() {
        info.warnings.push(format!("Some document structure (bookmarks, comments, fields) could not be read: {why}."));
    }
    if doc.failed() {
        let unreadable = doc.unreadable_objects();
        let first = unreadable.first().map_or_else(|| "an object could not be read".to_owned(), Clone::clone);
        let more = match unreadable.len() {
            0 | 1 => String::new(),
            n => format!(" (and {} more)", n - 1),
        };
        info.warnings.push(format!("Some document structure is missing from the panels: {first}{more}."));
    }
    Ok(())
}

/// The fonts of `doc`, an open document (the editor's, with its edits), as [`inspect`] lists
/// them, without parsing the file again or reading the rest of the structure. Never panics.
pub fn inspect_fonts(doc: &pidf_cos::Document) -> Result<Vec<FontInfo>, OpenError> {
    catch_unwind(AssertUnwindSafe(|| {
        let structure = LazyStructure::from_document(doc);
        let mut fonts = Vec::new();
        Inspector::without_destinations(&structure).fonts(&mut fonts);
        fonts
    }))
    .map_err(|p| OpenError::Invalid(format!("font inspection crashed: {}", crate::raster::panic_message(&p))))
}

/// The warning for a file whose pages were found by rebuilding its cross-reference data because its
/// last update has no `/Prev` (ISO 32000-2 §7.5.6, §7.5.8.2).
const UNLINKED_UPDATE: &str =
    "This file's last update has no link (/Prev) to its earlier revisions; its pages were found by rebuilding the cross-reference data.";

/// Read the structure into `info` with `fill`, committed only if all of it succeeds: on an error
/// or a crash `info` keeps the renderer's pages, numbered from 1, and says why the rest is
/// missing. `fill` gets `info`'s pages (moved, not copied) and may label them, nothing else.
pub(super) fn inspect_structure(info: &mut DocInfo, fill: impl FnOnce(&mut DocInfo) -> Result<(), String>) {
    let mut tmp = DocInfo { pages: std::mem::take(&mut info.pages), ..Default::default() };
    let structure = catch_unwind(AssertUnwindSafe(|| fill(&mut tmp)));
    let failed = match structure {
        Ok(Ok(())) => {
            tmp.file_size = info.file_size;
            tmp.pdf_version = std::mem::take(&mut info.pdf_version);
            *info = tmp;
            return;
        }
        Ok(Err(e)) => format!("Some document structure (bookmarks, comments, fields) could not be read: {e}"),
        Err(p) => format!("Document structure inspection crashed and was skipped: {}", crate::raster::panic_message(&p)),
    };
    info.pages = std::mem::take(&mut tmp.pages);
    for (i, page) in info.pages.iter_mut().enumerate() {
        page.label = (i + 1).to_string();
    }
    info.warnings.push(failed);
}

pub(super) struct Inspector<'a> {
    pub(super) doc: &'a dyn Structure,
    pub(super) page_ids: Vec<ObjectId>,
    pub(super) page_index: HashMap<ObjectId, usize>,
    /// Named destinations (`/Names /Dests` tree), keyed by raw string bytes, built once.
    /// Looking each name up by walking the tree was O(links × names): minutes on manuals.
    pub(super) named: HashMap<Vec<u8>, &'a Object>,
    /// The page of each annotation (the first page that lists it), built when a field's widget
    /// has no `/P`. Searching every page's `/Annots` for each such field was O(fields ×
    /// annotations): a second on a form of 8,000 fields.
    pub(super) annotation_pages: OnceCell<HashMap<ObjectId, usize>>,
    /// What is left of [`MAX_FIELD_TEXT_BYTES`]: names, values and tooltips of form fields and
    /// layer names, which many entries can share one string of.
    pub(super) field_text: std::cell::Cell<usize>,
    /// Set when a field with an action went unlisted because the text allowance was spent, so the
    /// document still reports JavaScript.
    pub(super) field_actions: std::cell::Cell<bool>,
    /// The first page widget naming each field as its `/Parent`, built when a field has no widget
    /// among its `/Kids`.
    pub(super) parent_widgets: OnceCell<HashMap<ObjectId, ObjectId>>,
}

/// Bytes of field and layer text one inspection reads and keeps together.
pub(super) const MAX_FIELD_TEXT_BYTES: usize = 64 << 20;

impl<'a> Inspector<'a> {
    /// An inspector without the named destinations, which [`Self::new`] reads: for a reader
    /// that follows no destination (the font list, attachments).
    pub(super) fn without_destinations(doc: &'a dyn Structure) -> Self {
        let page_ids = doc.page_ids();
        let page_index = page_ids.iter().copied().enumerate().map(|(index, id)| (id, index)).collect();
        Self {
            doc,
            page_ids,
            page_index,
            named: HashMap::new(),
            annotation_pages: OnceCell::new(),
            field_text: MAX_FIELD_TEXT_BYTES.into(),
            field_actions: false.into(),
            parent_widgets: OnceCell::new(),
        }
    }

    pub(super) fn new(doc: &'a dyn Structure) -> Self {
        let mut me = Self::without_destinations(doc);
        let mut named = HashMap::new();
        if let Some(tree) =
            doc.catalog().and_then(|c| c.get(b"Names")).and_then(|o| me.dict(o)).and_then(|n| n.get(b"Dests")).and_then(|o| me.dict(o))
        {
            let mut key_budget = MAX_LINK_ATTACHMENT_TEXT_BYTES;
            me.name_tree_raw(tree, &mut HashSet::new(), 0, &mut named, &mut key_budget);
        }
        me.named = named;
        me
    }

    /// Reads what `info` holds beyond the page list: encryption, document information, tagging,
    /// page labels, bookmarks, annotations, transitions, form fields, layers, fonts, attachments
    /// (and, for a PDF portfolio, how it presents them), JavaScript and the opening destination.
    pub(super) fn fill(&self, info: &mut DocInfo) {
        info.encrypted = self.doc.encrypted();
        if let Some(d) = self.doc.trailer().get(b"Info").and_then(|o| self.dict(o)) {
            info.title = self.text(d, b"Title");
            info.author = self.text(d, b"Author");
            info.subject = self.text(d, b"Subject");
            info.keywords = self.text(d, b"Keywords");
            info.creator = self.text(d, b"Creator");
            info.producer = self.text(d, b"Producer");
            const STANDARD: [&[u8]; 9] =
                [b"Title", b"Author", b"Subject", b"Keywords", b"Creator", b"Producer", b"CreationDate", b"ModDate", b"Trapped"];
            // The same rule as the engine's list after an edit (`pidf_organize::custom_info`,
            // trimmed and without empty values): text strings only, so a name value is not a
            // custom property, and the cap counts listed entries.
            info.custom = d
                .iter()
                .filter(|(k, _)| !STANDARD.contains(&k.as_slice()))
                .filter_map(|(k, v)| match self.resolve(v) {
                    Object::String(s) => {
                        let v = text_string(&s.bytes).trim_matches(|c: char| c == '\0' || c.is_whitespace()).to_string();
                        (!v.is_empty()).then(|| (String::from_utf8_lossy(k).into_owned(), v))
                    }
                    _ => None,
                })
                .take(256)
                .collect();
        }
        let Some(catalog) = self.doc.catalog() else { return };
        info.tagged = catalog
            .get(b"MarkInfo")
            .and_then(|o| self.dict(o))
            .and_then(|m| m.get(b"Marked"))
            // Any value may be written as an indirect reference, `/Marked 9 0 R` included, so the
            // flag is resolved before it is read as a boolean (#3671).
            .map(|o| self.resolve(o))
            .and_then(as_bool)
            .unwrap_or(false);
        match self.page_labels(catalog, &mut info.pages) {
            Ok(notes) => info.warnings.extend(notes.into_iter().map(|note| format!("Page labels: {note}."))),
            Err(reason) => info.warnings.push(format!("Page labels were skipped: {reason}; using physical page numbers.")),
        }
        info.uri_base = catalog.get(b"URI").and_then(|o| self.dict(o)).and_then(|d| match d.get(b"Base").map(|o| self.resolve(o)) {
            Some(Object::String(s)) if s.bytes.len() <= crate::MAX_URI_BASE_BYTES => std::str::from_utf8(&s.bytes).ok().map(str::to_owned),
            _ => None,
        });
        let mut text_budget = MAX_LINK_ATTACHMENT_TEXT_BYTES;
        if let Some(first) = catalog.get(b"Outlines").and_then(|o| self.dict(o)).and_then(|d| d.get(b"First")) {
            (info.outline, info.outline_more) = self.outline_window(first, &mut text_budget);
        }
        self.annotations(info, &mut text_budget);
        self.transitions(info);
        let mut walk = FieldWalk::default();
        if let Some(form) = catalog.get(b"AcroForm").and_then(|o| self.dict(o))
            && let Some(fields) = form.get(b"Fields").and_then(|o| self.resolve(o).as_array())
        {
            walk.roots = fields.iter().filter_map(as_reference).collect();
            for f in fields {
                self.field(f, None, &mut info.fields, &mut walk, 0);
            }
        }
        // Widgets no `/Fields` entry reaches are fields too (Acrobat and the browsers fill them);
        // each is adopted through its topmost unlisted `/Parent`, so a split field stays one.
        for &pid in &self.page_ids {
            let Some(page_dict) = self.doc.get_dictionary(pid) else { continue };
            let Some(Object::Array(annots)) = page_dict.get(b"Annots").map(|o| self.resolve(o)) else { continue };
            for a in annots {
                let Some(d) = self.dict(a) else { continue };
                if self.name(d, b"Subtype").as_deref() != Some("Widget") || (!d.contains(b"FT") && !d.contains(b"T") && !d.contains(b"Parent")) {
                    continue;
                }
                if let Some(id) = as_reference(a)
                    && let Some(root) = self.unlisted_field(id, &walk.seen)
                {
                    let root_obj = Object::Ref(pidf_cos::ObjRef::new(root.0, root.1));
                    self.field(&root_obj, None, &mut info.fields, &mut walk, 0);
                }
            }
        }
        info.has_javascript |= info.fields.iter().any(|f| f.has_actions) || self.field_actions.get();
        let needs_rendering = catalog.get(b"NeedsRendering").and_then(|o| as_bool(self.resolve(o))).unwrap_or(false);
        if let Some(xfa) = catalog.get(b"AcroForm").and_then(|o| self.dict(o)).and_then(|form| form.get(b"XFA")) {
            // A form with no fields is taken to be laid out from its template, unless its
            // configuration says it is a static form (#3180): Designer writes
            // `<dynamicRender>forbidden</dynamicRender>` for one, whose pages are the form.
            let static_form = self.xfa_dynamic_render(xfa).as_deref() == Some("forbidden");
            info.xfa = Some(if needs_rendering || (info.fields.is_empty() && !static_form) { Xfa::Dynamic } else { Xfa::Static });
        }
        self.layers(catalog, &mut info.layers);
        info.layer_groups = self.layer_groups(catalog);
        info.layer_order = self.layer_order(catalog, &info.layers);
        self.fonts(&mut info.fonts);
        if let Some(names) = catalog.get(b"Names").and_then(|o| self.dict(o)) {
            if let Some(ef) = names.get(b"EmbeddedFiles").and_then(|o| self.dict(o)) {
                let mut seen = HashSet::new();
                for (name, spec) in self.name_tree(ef, &mut seen, 0, &mut text_budget) {
                    // The key is kept a second time when it is also the name.
                    let fallback = |budget: &mut usize| spend(name.as_bytes(), budget, |_| name.clone());
                    info.attachments.push(self.attachment(spec, AttachmentSource::Document { key: name.clone() }, &mut text_budget, fallback));
                }
            }
            info.has_javascript |= names.contains(b"JavaScript");
        }
        info.portfolio = catalog.get(b"Collection").and_then(|o| self.dict(o)).map(|c| self.portfolio(c, &info.attachments));
        if let Some(action) = catalog.get(b"OpenAction")
            && let Some(dict) = self.dict(action)
            && dict.get(b"S").and_then(|o| self.resolve(o).as_name()) == Some(&b"JavaScript"[..])
        {
            info.has_javascript = true;
        }
        info.open_dest = catalog.get(b"OpenAction").and_then(|o| self.open_dest(o));
    }

    /// A portfolio's collection dictionary (Table 153). `/D` names the initial document's key in
    /// the `/EmbeddedFiles` name tree, decoded as the keys are.
    fn portfolio(&self, collection: &Dictionary, attachments: &[Attachment]) -> Portfolio {
        let view = match self.name(collection, b"View").as_deref() {
            Some("T") => PortfolioView::Tile,
            Some("H") => PortfolioView::Hidden,
            Some("C") => PortfolioView::Custom,
            _ => PortfolioView::Details,
        };
        let initial = match collection.get(b"D").map(|o| self.resolve(o)) {
            Some(Object::String(s)) => {
                let name = text_string(&s.bytes);
                attachments.iter().position(|a| matches!(&a.source, AttachmentSource::Document { key } if *key == name))
            }
            _ => None,
        };
        Portfolio { initial, view }
    }

    /// The object a reference points at, or `o` itself for a direct object or a broken reference.
    pub(super) fn resolve<'b>(&self, o: &'b Object) -> &'b Object
    where
        'a: 'b,
    {
        self.doc.dereference(o).map(|(_, o)| o).unwrap_or(o)
    }

    /// The object a reference ends at after following any chain of references; `None` for a
    /// direct object or a broken reference.
    pub(super) fn resolved_id(&self, o: &Object) -> Option<ObjectId> {
        self.doc.dereference(o).and_then(|(id, _)| id)
    }

    pub(super) fn dict<'b>(&self, o: &'b Object) -> Option<&'b Dictionary>
    where
        'a: 'b,
    {
        self.resolve(o).as_dict()
    }

    pub(super) fn text(&self, d: &Dictionary, key: &[u8]) -> Option<String> {
        // Typewriter outer whitespace belongs to the text (keep in step with annot's summaries).
        let s = if key == b"Contents"
            && self.name(d, b"Subtype").as_deref() == Some("FreeText")
            && self.name(d, b"IT").as_deref() == Some("FreeTextTypeWriter")
        {
            match self.resolve(d.get(key)?) {
                Object::String(s) => text_string(&s.bytes).trim_matches('\0').to_owned(),
                Object::Name(bytes) => String::from_utf8_lossy(bytes).trim_matches('\0').to_owned(),
                _ => return None,
            }
        } else {
            trimmed_text(self.resolve(d.get(key)?))?
        };
        (!s.trim().is_empty()).then_some(s)
    }

    /// Whitespace-trimmed metadata, spent from `budget` as [`spend`] does, so text that trims
    /// short or to nothing still spends its raw length.
    /// [`Self::budgeted_text`] against the shared field and layer text allowance.
    pub(super) fn field_text(&self, d: &Dictionary, key: &[u8]) -> Option<String> {
        let mut left = self.field_text.get();
        let text = self.budgeted_text(d, key, &mut left);
        self.field_text.set(left);
        text
    }

    /// Converts `bytes` against the field and layer text allowance, as [`spend`] does.
    pub(super) fn field_spend(&self, bytes: &[u8], convert: impl FnOnce(&[u8]) -> String) -> Option<String> {
        let mut left = self.field_text.get();
        let text = spend(bytes, &mut left, convert);
        self.field_text.set(left);
        text
    }

    /// Spends `n` bytes of the field and layer text allowance; `false` when too few are left.
    pub(super) fn field_charge(&self, n: usize) -> bool {
        let left = self.field_text.get();
        self.field_text.set(left.saturating_sub(n));
        n <= left
    }

    pub(super) fn budgeted_text(&self, d: &Dictionary, key: &[u8], budget: &mut usize) -> Option<String> {
        self.budgeted_text_within(d, key, budget).ok().flatten()
    }

    /// [`Self::budgeted_text`], but `Err` when the text is there and does not fit `budget`
    /// (against `Ok(None)`: no text, or none that trims to anything).
    pub(super) fn budgeted_text_within(&self, d: &Dictionary, key: &[u8], budget: &mut usize) -> Result<Option<String>, ()> {
        let Some(o) = d.get(key) else { return Ok(None) };
        let o = self.resolve(o);
        let bytes = match o {
            Object::String(s) => s.bytes.as_slice(),
            Object::Name(n) => n.as_slice(),
            _ => return Ok(None),
        };
        let text = spend(bytes, budget, |_| trimmed_text(o).unwrap_or_default()).ok_or(())?;
        Ok((!text.is_empty()).then_some(text))
    }

    /// [`Self::field_text`], but `Err` when the text does not fit the allowance.
    pub(super) fn field_text_within(&self, d: &Dictionary, key: &[u8]) -> Result<Option<String>, ()> {
        let mut left = self.field_text.get();
        let text = self.budgeted_text_within(d, key, &mut left);
        self.field_text.set(left);
        text
    }

    pub(super) fn name(&self, d: &Dictionary, key: &[u8]) -> Option<String> {
        self.resolve(d.get(key)?).as_name().map(|n| String::from_utf8_lossy(n).into_owned())
    }
}

/// A string or name value as text, without surrounding NULs and white space.
fn trimmed_text(o: &Object) -> Option<String> {
    let s = match o {
        Object::String(s) => text_string(&s.bytes),
        Object::Name(n) => String::from_utf8_lossy(n).into_owned(),
        _ => return None,
    };
    Some(s.trim_matches('\0').trim().to_string())
}

/// `convert(bytes)` when the result fits in `budget`, which it then spends by the longer of the raw
/// and converted lengths. Bytes longer than the budget are not converted. A conversion that comes
/// out too long spends the raw length, so a string many entries share is converted only until the
/// budget runs out.
pub(super) fn spend(bytes: &[u8], budget: &mut usize, convert: impl FnOnce(&[u8]) -> String) -> Option<String> {
    if bytes.len() > *budget {
        return None;
    }
    let text = convert(bytes);
    if text.len() > *budget {
        *budget = budget.saturating_sub(bytes.len());
        return None;
    }
    // The conversion's work follows the raw length, even when the text it keeps is shorter.
    *budget = budget.saturating_sub(text.len().max(bytes.len()));
    Some(text)
}

pub(super) fn limited_pdf_string(bytes: &[u8], max_bytes: usize) -> Option<String> {
    if bytes.len() > max_bytes {
        return None;
    }
    let text = text_string(bytes);
    (text.len() <= max_bytes).then_some(text)
}

/// `D:20260930104512-04'00'` → `2026-09-30 10:45`.
/// A PDF date (`D:20261001123000Z`) as "2026-10-01 12:30"; other strings unchanged.
pub fn pretty_date(s: &str) -> String {
    let d = s.trim_start_matches("D:");
    if let Some(d) = d.get(..12).filter(|d| d.bytes().all(|b| b.is_ascii_digit())) {
        // Twelve ASCII digits make every slice below a UTF-8 character boundary.
        format!("{}-{}-{} {}:{}", &d[0..4], &d[4..6], &d[6..8], &d[8..10], &d[10..12])
    } else {
        s.to_string()
    }
}

/// "1.7" from the parser's version name ("Pdf17", "V1_7", …).
fn version_label(name: &str) -> String {
    let digits: Vec<char> = name.chars().filter(char::is_ascii_digit).collect();
    match digits[..] {
        [a, b] => format!("{a}.{b}"),
        _ => name.to_owned(),
    }
}

#[cfg(test)]
mod version_tests {
    #[test]
    fn version_labels_read_as_numbers() {
        assert_eq!(super::version_label("Pdf17"), "1.7");
        assert_eq!(super::version_label("V2_0"), "2.0");
        assert_eq!(super::version_label("Unknown"), "Unknown");
    }
}

#[cfg(test)]
mod open_action_javascript_tests {
    use std::sync::Arc;

    use super::inspect;

    /// One-page PDF whose catalog points its /OpenAction at object 4 (written by the caller).
    fn pdf_with_open_action(action: &[u8]) -> Vec<u8> {
        let objs: Vec<&[u8]> = vec![
            b"<< /Type /Catalog /Pages 2 0 R /OpenAction 4 0 R >>",
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>",
            action,
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(o);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes());
        out
    }

    #[test]
    fn open_action_javascript_sets_has_javascript() {
        let bytes = pdf_with_open_action(b"<< /S /JavaScript /JS (app.alert('hi')) >>");
        let info = inspect(Arc::new(bytes), None).expect("inspects");
        assert!(info.has_javascript, "an /OpenAction /JavaScript is JavaScript");
    }

    #[test]
    fn open_action_goto_does_not_set_has_javascript() {
        let bytes = pdf_with_open_action(b"<< /S /GoTo /D [3 0 R /Fit] >>");
        let info = inspect(Arc::new(bytes), None).expect("inspects");
        assert!(!info.has_javascript, "a /GoTo /OpenAction is not JavaScript");
    }
}

#[cfg(test)]
mod unlinked_update_tests {
    use super::*;

    /// An update without `/Prev` cuts the page tree off the chain; the pages come from the
    /// rebuilt table, the page tree's pages in its order, and the file says it was rebuilt.
    #[test]
    fn an_update_without_prev_shows_the_page_tree_and_says_it_was_rebuilt() {
        let info = inspect(Arc::new(pidf_testkit::update_without_prev(false)), None).expect("the unlinked file opens");
        assert_eq!(info.pages.len(), 3, "{:?}", info.pages);
        assert_eq!(info.pages.iter().map(|p| p.width).collect::<Vec<_>>(), [200.0, 300.0, 400.0]);
        assert_eq!(info.warnings, [UNLINKED_UPDATE]);
        // The structure is read from the rebuilt table as well: the second page's link.
        assert_eq!(info.links.len(), 1, "{:?}", info.links);
        let linked = inspect(Arc::new(pidf_testkit::update_without_prev(true)), None).expect("the linked file opens");
        assert_eq!(linked.pages.len(), 3);
        assert!(linked.warnings.is_empty(), "{:?}", linked.warnings);
        assert_eq!(linked.links.len(), 1);
    }

    /// A hybrid update's `/XRefStm` stream is part of that update, not an earlier section: without
    /// `/Prev` the file is rebuilt as the document model rebuilds it, and with it, it isn't.
    #[test]
    fn a_hybrid_update_without_prev_is_rebuilt_as_the_document_model_rebuilds_it() {
        let bytes = Arc::new(pidf_testkit::hybrid_update_without_prev(false));
        let info = inspect(bytes.clone(), None).expect("the unlinked hybrid file opens");
        assert_eq!(info.pages.iter().map(|p| p.width).collect::<Vec<_>>(), [200.0, 300.0, 400.0]);
        assert_eq!(info.warnings, [UNLINKED_UPDATE]);
        assert!(pidf_cos::Document::open(bytes).expect("cos opens it").rebuilt_unlinked_update());
        let bytes = Arc::new(pidf_testkit::hybrid_update_without_prev(true));
        let linked = inspect(bytes.clone(), None).expect("the linked hybrid file opens");
        assert_eq!(linked.pages.len(), 3);
        assert!(linked.warnings.is_empty(), "{:?}", linked.warnings);
        assert!(!pidf_cos::Document::open(bytes).expect("cos opens it").rebuilt_unlinked_update());
    }
}

#[cfg(test)]
mod for_rendering_tests {
    use super::super::tests::ATTACHMENTS;
    use super::*;
    use crate::{RenderConfig, RenderPool, RenderRequest};

    /// Inspecting for display shows what `inspect` shows, through an open document or without
    /// one, for every damaged file of the fixture regression test: among them one whose page trees
    /// disagree (read again against the renderer's pages) and one whose catalog can't be read.
    #[test]
    fn inspecting_for_rendering_shows_what_inspect_shows() {
        for f in super::super::fixture_regression::fixtures() {
            let bytes = Arc::new(f.bytes);
            let expected = format!("{:?}", inspect(bytes.clone(), f.password).expect("inspects"));
            let cos = pidf_cos::Document::open_with_password(bytes.clone(), f.password).ok();
            for cos in [cos.as_ref(), None] {
                let (info, _) = inspect_for_rendering(bytes.clone(), cos, f.password).expect("inspects");
                assert_eq!(format!("{info:?}"), expected, "{}, through an open document: {}", f.name, cos.is_some());
            }
        }
    }

    /// The renderer's parse made while inspecting is the render pool's when the pool shows the
    /// same bytes with the same password, and only then.
    #[test]
    fn the_inspection_parse_starts_a_pool_of_the_same_bytes() {
        let bytes = Arc::new(ATTACHMENTS.to_vec());
        let cos = pidf_cos::Document::open(bytes.clone()).expect("opens");
        let (_, parsed) = inspect_for_rendering(bytes.clone(), Some(&cos), None).expect("inspects");
        let render = |pool: &RenderPool| {
            pool.set_queue(vec![RenderRequest { page: 0, scale: 1.0, ..Default::default() }]);
            let start = std::time::Instant::now();
            loop {
                if let Some(page) = pool.try_recv() {
                    assert!(page.error.is_none(), "{:?}", page.error);
                    return page.rgba;
                }
                assert!(start.elapsed() < std::time::Duration::from_secs(30), "the page never rendered");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        let handed = RenderPool::with_parsed(bytes.clone(), 2, RenderConfig::default(), Some(parsed.clone()));
        let pixels = render(&handed);
        assert_eq!(handed.stats().parser_builds, 0, "the pool parses nothing");
        // Equal bytes in another allocation, or another password, are not what was parsed.
        let other_bytes = RenderPool::with_parsed(Arc::new(ATTACHMENTS.to_vec()), 2, RenderConfig::default(), Some(parsed.clone()));
        assert_eq!(render(&other_bytes), pixels);
        assert_eq!(other_bytes.stats().parser_builds, 1);
        let config = RenderConfig { password: Some(Arc::from("other")), ..RenderConfig::default() };
        let other_password = RenderPool::with_parsed(bytes.clone(), 2, config, Some(parsed.clone()));
        assert_eq!(render(&other_password), pixels);
        assert_eq!(other_password.stats().parser_builds, 1);
        let inline = crate::PageRenderer::with_parsed(bytes.clone(), RenderConfig::default(), Some(&parsed));
        assert_eq!(inline.stats().parser_builds, 0);
        assert_eq!(render(&RenderPool::new(bytes, 2, RenderConfig::default())), pixels, "a pool that parses draws the same");
    }
}
