//! PDF documents for xtask's own tools (the demo PDF, the UI-check and macOS diagnostics), on
//! `pidf-cos`: a document's objects by number, its trailer, its pages, a best-effort text
//! extractor, and a writer. lopdf did this until it left the repository (step 5a); the names
//! follow its API where xtask used it, so the tools read as they did.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
pub use pidf_cos::{Dict as Dictionary, ObjRef as ObjectId, Object, PdfString, Stream};

/// A value written into a dictionary or an array: a `&str` is a name, an [`ObjectId`] a
/// reference, an `f32` the shortest decimal that reads back as it.
pub trait IntoObject {
    fn into_object(self) -> Object;
}

impl IntoObject for Object {
    fn into_object(self) -> Object {
        self
    }
}

impl IntoObject for &str {
    fn into_object(self) -> Object {
        Object::Name(self.as_bytes().to_vec())
    }
}

impl IntoObject for ObjectId {
    fn into_object(self) -> Object {
        Object::Ref(self)
    }
}

macro_rules! into_int {
    ($($t:ty),*) => {$(
        impl IntoObject for $t {
            fn into_object(self) -> Object {
                Object::Int(i64::try_from(self).unwrap_or(i64::MAX))
            }
        }
    )*};
}
into_int!(i32, i64, u32, usize);

impl IntoObject for f32 {
    fn into_object(self) -> Object {
        real(self)
    }
}

impl IntoObject for f64 {
    fn into_object(self) -> Object {
        Object::Real(self)
    }
}

impl IntoObject for bool {
    fn into_object(self) -> Object {
        Object::Bool(self)
    }
}

impl IntoObject for Dictionary {
    fn into_object(self) -> Object {
        Object::Dict(self)
    }
}

impl IntoObject for Stream {
    fn into_object(self) -> Object {
        Object::Stream(self)
    }
}

impl IntoObject for Vec<Object> {
    fn into_object(self) -> Object {
        Object::Array(self)
    }
}

/// `set` with a value [`IntoObject`] converts (a `&str` value is a name).
pub trait Put {
    fn put(&mut self, key: &str, value: impl IntoObject);
}

impl Put for Dictionary {
    fn put(&mut self, key: &str, value: impl IntoObject) {
        self.set(key, value.into_object());
    }
}

/// A dictionary: `dictionary! { "Type" => "Font", "FirstChar" => 32, "Parent" => pages_id }`.
macro_rules! dictionary {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut d = $crate::pdfdoc::Dictionary::new();
        $(d.set($key, $crate::pdfdoc::IntoObject::into_object($value));)*
        d
    }};
}
pub(crate) use dictionary;

/// A real number written as the shortest decimal of the `f32` (`0.1`, not the `f64` nearest it).
pub fn real(v: f32) -> Object {
    Object::Real(v.to_string().parse().unwrap_or(f64::from(v)))
}

/// A literal string object.
pub fn literal(bytes: impl Into<Vec<u8>>) -> Object {
    Object::String(PdfString { bytes: bytes.into(), hex: false })
}

/// A hexadecimal string object.
pub fn hex(bytes: impl Into<Vec<u8>>) -> Object {
    Object::String(PdfString { bytes: bytes.into(), hex: true })
}

/// A stream of `dict` holding `data` compressed with Flate (what lopdf's `compress` did to
/// every new stream before saving).
pub fn stream(dict: Dictionary, data: impl AsRef<[u8]>) -> Stream {
    Stream::flate(dict, data.as_ref())
}

/// A stream of `dict` holding `data` as it is (XMP metadata, which stays readable).
pub fn plain_stream(dict: Dictionary, data: impl Into<Vec<u8>>) -> Stream {
    Stream::from_raw(dict, data.into())
}

/// A document's objects by number, and its trailer.
pub struct Document {
    pub version: String,
    pub objects: BTreeMap<ObjectId, Object>,
    pub trailer: Dictionary,
}

impl Document {
    /// The document at `path`.
    pub fn load(path: &std::path::Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        Self::load_mem(&bytes)
    }

    /// Every object of `bytes` as `pidf-cos` reads it (repairing what it must); an object it
    /// can't read is an error.
    pub fn load_mem(bytes: &[u8]) -> Result<Self> {
        let cos = pidf_cos::Document::open(Arc::new(bytes.to_vec())).map_err(|e| anyhow!("{e}"))?;
        let mut objects = BTreeMap::new();
        for num in cos.object_numbers() {
            let object = cos.try_get(num).map_err(|e| anyhow!("object {num}: {e}"))?;
            objects.insert(ObjectId::new(num, cos.generation(num)), (*object).clone());
        }
        Ok(Self { version: cos.version().to_owned(), objects, trailer: cos.trailer().clone() })
    }

    /// A new object, under the next free number.
    pub fn add_object(&mut self, object: impl IntoObject) -> ObjectId {
        let id = self.new_object_id();
        self.objects.insert(id, object.into_object());
        id
    }

    /// The next free object number, kept for an object set later (it holds `null` until then).
    pub fn new_object_id(&mut self) -> ObjectId {
        let num = self.objects.keys().map(|r| r.num).max().unwrap_or(0).saturating_add(1);
        let id = ObjectId::new(num, 0);
        self.objects.insert(id, Object::Null);
        id
    }

    pub fn get_object(&self, id: ObjectId) -> Result<&Object> {
        self.objects.get(&id).with_context(|| format!("no object {id}"))
    }

    /// The dictionary of object `id` (a stream's dictionary for a stream).
    pub fn get_dictionary(&self, id: ObjectId) -> Result<&Dictionary> {
        match self.get_object(id)? {
            Object::Dict(d) => Ok(d),
            Object::Stream(s) => Ok(&s.dict),
            other => bail!("object {id} is not a dictionary: {other:?}"),
        }
    }

    pub fn get_dictionary_mut(&mut self, id: ObjectId) -> Result<&mut Dictionary> {
        match self.objects.get_mut(&id).with_context(|| format!("no object {id}"))? {
            Object::Dict(d) => Ok(d),
            Object::Stream(s) => Ok(&mut s.dict),
            other => bail!("object {id} is not a dictionary: {other:?}"),
        }
    }

    /// `object`, or what a chain of references from it ends at (`Null` for a broken one).
    pub fn deref<'a>(&'a self, mut object: &'a Object) -> &'a Object {
        for _ in 0..32 {
            match object {
                Object::Ref(r) => match self.objects.get(r) {
                    Some(o) => object = o,
                    None => return &Object::Null,
                },
                _ => return object,
            }
        }
        &Object::Null
    }

    /// The dictionary `object` is or refers to.
    pub fn dict_of<'a>(&'a self, object: &'a Object) -> Option<&'a Dictionary> {
        match self.deref(object) {
            Object::Dict(d) => Some(d),
            Object::Stream(s) => Some(&s.dict),
            _ => None,
        }
    }

    pub fn catalog_id(&self) -> Result<ObjectId> {
        self.trailer.reference(b"Root").context("the trailer has no /Root")
    }

    pub fn catalog(&self) -> Result<&Dictionary> {
        self.get_dictionary(self.catalog_id()?)
    }

    pub fn catalog_mut(&mut self) -> Result<&mut Dictionary> {
        let id = self.catalog_id()?;
        self.get_dictionary_mut(id)
    }

    /// The pages, numbered from 1, in page-tree order (each node visited once).
    pub fn get_pages(&self) -> BTreeMap<u32, ObjectId> {
        let mut pages = BTreeMap::new();
        let Some(root) = self.catalog().ok().and_then(|c| c.reference(b"Pages")) else { return pages };
        let (mut stack, mut seen) = (vec![root], HashSet::new());
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            let Ok(dict) = self.get_dictionary(node) else { continue };
            match dict.name(b"Type") {
                Some(b"Pages") => {
                    let kids = dict.get(b"Kids").map(|k| self.deref(k));
                    if let Some(Object::Array(kids)) = kids {
                        stack.extend(kids.iter().rev().filter_map(Object::as_ref));
                    }
                }
                _ => {
                    let n = u32::try_from(pages.len()).unwrap_or(u32::MAX).saturating_add(1);
                    pages.insert(n, node);
                }
            }
        }
        pages
    }

    /// The document as a file, written by `pidf-cos` in full (objects nothing refers to left
    /// out, a classic cross-reference table).
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut cos = pidf_cos::Document::new_empty();
        cos.set_version(self.version.clone());
        // `set` adds objects under the numbers given; their order doesn't matter to the writer.
        for (id, object) in &self.objects {
            cos.set(*id, object.clone());
        }
        *cos.trailer_mut() = self.trailer.clone();
        cos.require_full_save();
        pidf_cos::write_full(&cos, &pidf_cos::SaveOptions { object_streams: false, ..Default::default() }).map_err(|e| anyhow!("{e}"))
    }

    pub fn save(&self, path: &std::path::Path) -> Result<()> {
        std::fs::write(path, self.to_bytes()?).with_context(|| format!("writing {}", path.display()))
    }

    /// The text of `pages`, best effort and at most about `limit` bytes: each string a
    /// text-showing operator shows, through its font's `/ToUnicode` map when it has one, as
    /// Latin-1 otherwise; a line per text object.
    pub fn extract_text_with_limit(&self, pages: &[u32], limit: usize) -> Result<String> {
        let all = self.get_pages();
        let mut out = String::new();
        for number in pages {
            let page = *all.get(number).with_context(|| format!("no page {number}"))?;
            self.page_text(page, limit, &mut out);
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }

    fn page_text(&self, page: ObjectId, limit: usize, out: &mut String) {
        let Ok(dict) = self.get_dictionary(page) else { return };
        let fonts = self.inherited(page, b"Resources").and_then(|r| r.get(b"Font")).and_then(|f| self.dict_of(f));
        let mut maps: HashMap<Vec<u8>, ToUnicode> = HashMap::new();
        let mut current: Option<Vec<u8>> = None;
        let contents = dict.get(b"Contents").map(|c| self.deref(c));
        let streams: Vec<&Object> = match contents {
            Some(Object::Array(items)) => items.iter().map(|o| self.deref(o)).collect(),
            Some(other) => vec![other],
            None => Vec::new(),
        };
        let mut data = Vec::new();
        for s in streams {
            if let Object::Stream(s) = s
                && let Ok(bytes) = s.decoded_within(limit.saturating_mul(16))
            {
                data.extend_from_slice(&bytes);
                data.push(b'\n');
            }
        }
        for op in pidf_content::ops(&data) {
            if out.len() >= limit {
                return;
            }
            match op.op.as_slice() {
                b"Tf" => {
                    current = op.operands.first().and_then(Object::as_name).map(<[u8]>::to_vec);
                    if let Some(name) = &current
                        && !maps.contains_key(name)
                    {
                        let font = fonts.and_then(|f| f.get(name)).and_then(|f| self.dict_of(f));
                        maps.insert(name.clone(), ToUnicode::of(self, font));
                    }
                }
                b"Tj" | b"'" | b"\"" => {
                    if let Some(s) = op.operands.last().and_then(Object::as_string) {
                        out.push_str(&decode(current.as_ref().and_then(|n| maps.get(n)), &s.bytes));
                    }
                }
                b"TJ" => {
                    for s in op.operands.last().and_then(Object::as_array).into_iter().flatten().filter_map(Object::as_string) {
                        out.push_str(&decode(current.as_ref().and_then(|n| maps.get(n)), &s.bytes));
                    }
                }
                b"ET" => out.push('\n'),
                _ => {}
            }
        }
    }

    /// `key` of page `page` or of the nearest page-tree node above it that has it.
    fn inherited(&self, page: ObjectId, key: &[u8]) -> Option<&Dictionary> {
        let mut node = self.get_dictionary(page).ok();
        for _ in 0..32 {
            let d = node?;
            if let Some(v) = d.get(key) {
                return self.dict_of(v);
            }
            node = d.reference(b"Parent").and_then(|p| self.get_dictionary(p).ok());
        }
        None
    }
}

/// A font's `/ToUnicode` map: its code length (from its codespace) and its mappings.
#[derive(Default)]
struct ToUnicode {
    code_len: usize,
    map: HashMap<u32, String>,
}

/// The most mappings read from one map (a hostile range could ask for billions).
const MAX_MAPPINGS: u32 = 1 << 16;

impl ToUnicode {
    fn of(doc: &Document, font: Option<&Dictionary>) -> Self {
        let Some(Object::Stream(s)) = font.and_then(|f| f.get(b"ToUnicode")).map(|t| doc.deref(t)) else { return Self::default() };
        let Ok(data) = s.decoded_within(1 << 20) else { return Self::default() };
        let mut out = Self { code_len: 1, map: HashMap::new() };
        let words: Vec<&[u8]> = data.split(|b| b.is_ascii_whitespace()).filter(|w| !w.is_empty()).collect();
        let hex = |w: &[u8]| -> Option<Vec<u8>> {
            let w = w.strip_prefix(b"<")?.strip_suffix(b">")?;
            let digits: Vec<u8> = w.iter().filter_map(|c| (*c as char).to_digit(16).and_then(|d| u8::try_from(d).ok())).collect();
            Some(digits.chunks(2).map(|p| p.iter().fold(0u8, |a, d| (a << 4) | d)).collect())
        };
        let utf16 = |b: &[u8]| {
            let units: Vec<u16> = b.chunks(2).map(|p| u16::from_be_bytes([p[0], *p.get(1).unwrap_or(&0)])).collect();
            String::from_utf16_lossy(&units)
        };
        let code = |b: &[u8]| b.iter().fold(0u32, |a, d| (a << 8) | u32::from(*d));
        let mut i = 0;
        while let Some(&w) = words.get(i) {
            i += 1;
            match w {
                b"begincodespacerange" => {
                    if let Some(lo) = words.get(i).and_then(|w| hex(w)) {
                        out.code_len = lo.len().clamp(1, 4);
                    }
                }
                b"beginbfchar" => {
                    while let (Some(src), Some(dst)) = (words.get(i).and_then(|w| hex(w)), words.get(i + 1).and_then(|w| hex(w))) {
                        out.map.insert(code(&src), utf16(&dst));
                        i += 2;
                    }
                }
                b"beginbfrange" => {
                    while let (Some(lo), Some(hi), Some(dst)) =
                        (words.get(i).and_then(|w| hex(w)), words.get(i + 1).and_then(|w| hex(w)), words.get(i + 2).and_then(|w| hex(w)))
                    {
                        let (lo, hi) = (code(&lo), code(&hi));
                        let mut dst = dst;
                        for c in lo..=hi.min(lo.saturating_add(MAX_MAPPINGS)) {
                            out.map.insert(c, utf16(&dst));
                            if let Some(last) = dst.last_mut() {
                                *last = last.wrapping_add(1);
                            }
                        }
                        i += 3;
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// `bytes` shown in a font with `map`: its mapped text, else each byte as Latin-1.
fn decode(map: Option<&ToUnicode>, bytes: &[u8]) -> String {
    match map.filter(|m| !m.map.is_empty()) {
        Some(m) => bytes
            .chunks(m.code_len.max(1))
            .map(|c| m.map.get(&c.iter().fold(0u32, |a, d| (a << 8) | u32::from(*d))).cloned().unwrap_or_default())
            .collect(),
        None => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-page document whose text is in a font with a two-byte `/ToUnicode` map, written and
    /// read back.
    #[test]
    fn a_document_round_trips_and_its_text_reads_through_to_unicode() {
        let mut doc = Document { version: "1.7".into(), objects: BTreeMap::new(), trailer: Dictionary::new() };
        let cmap = b"/CIDInit /ProcSet findresource begin 1 begincodespacerange <0000> <FFFF> endcodespacerange \
            1 beginbfchar <0001> <0048> endbfchar 1 beginbfrange <0002> <0003> <0069> endbfrange end";
        let to_unicode = doc.add_object(stream(Dictionary::new(), cmap));
        let font = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type0", "BaseFont" => "X", "ToUnicode" => to_unicode });
        let simple = doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" });
        let content = doc.add_object(stream(Dictionary::new(), b"BT /F1 12 Tf <00010002> Tj ET BT /F2 12 Tf [(Pi) 10 (DF)] TJ ET"));
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
            "Resources" => dictionary! { "Font" => dictionary! { "F1" => font, "F2" => simple } },
        });
        doc.objects.insert(pages, Object::Dict(dictionary! { "Type" => "Pages", "Kids" => vec![Object::Ref(page)], "Count" => 1 }));
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.put("Root", catalog);
        let read = Document::load_mem(&doc.to_bytes().unwrap()).unwrap();
        assert_eq!(read.get_pages().len(), 1);
        assert_eq!(read.extract_text_with_limit(&[1], 1024).unwrap(), "Hi\nPiDF\n");
        assert!(read.extract_text_with_limit(&[2], 1024).is_err());
    }
}
