//! Test documents built object by object, for the renderer's own tests: a document's objects by
//! number, its trailer, and a writer that keeps the numbers it was given (with a classic
//! cross-reference table). The inspector reads one in memory through [`Structure`].
//!
//! lopdf's builder served this until lopdf left the repository (step 5a): `dict!` is its
//! `dictionary!` (a `&str` value is a name, an object id a reference), and [`TestDoc`] keeps
//! the parts of its `Document` the tests used.

use std::collections::BTreeMap;

use pidf_cos::{Dict, ObjRef, Object, PdfString, Stream};

use crate::structure::{ObjectId, Structure};

/// A value a test writes into a dictionary or an array, as `dict!` turns it into an object.
pub(crate) trait IntoObject {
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

impl IntoObject for String {
    fn into_object(self) -> Object {
        Object::Name(self.into_bytes())
    }
}

impl IntoObject for ObjectId {
    fn into_object(self) -> Object {
        refer(self)
    }
}

impl IntoObject for ObjRef {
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
into_int!(i32, i64, u8, u16, u32, u64, usize);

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

impl IntoObject for Dict {
    fn into_object(self) -> Object {
        Object::Dict(self)
    }
}

impl IntoObject for Stream {
    fn into_object(self) -> Object {
        Object::Stream(self)
    }
}

impl IntoObject for PdfString {
    fn into_object(self) -> Object {
        Object::String(self)
    }
}

impl<T: IntoObject> IntoObject for Vec<T> {
    fn into_object(self) -> Object {
        Object::Array(self.into_iter().map(IntoObject::into_object).collect())
    }
}

/// A dictionary: `dict! { "Type" => "Page", "Parent" => pages_id, "Count" => 3 }`.
macro_rules! dict {
    ($($key:expr => $value:expr),* $(,)?) => {{
        #[allow(unused_mut)]
        let mut d = pidf_cos::Dict::new();
        $(d.set($key, $crate::test_doc::IntoObject::into_object($value));)*
        d
    }};
}
pub(crate) use dict;

/// A reference to object `id`.
pub(crate) fn refer(id: ObjectId) -> Object {
    Object::Ref(ObjRef::new(id.0, id.1))
}

/// A name object.
pub(crate) fn name(n: &str) -> Object {
    Object::Name(n.as_bytes().to_vec())
}

/// A literal string object.
pub(crate) fn literal(bytes: impl Into<Vec<u8>>) -> Object {
    Object::String(PdfString { bytes: bytes.into(), hex: false })
}

/// A hexadecimal string object.
pub(crate) fn hex(bytes: impl Into<Vec<u8>>) -> Object {
    Object::String(PdfString { bytes: bytes.into(), hex: true })
}

/// A real number written as its shortest decimal (`0.1`, not the f64 nearest the f32 0.1).
pub(crate) fn real(v: f32) -> Object {
    Object::Real(v.to_string().parse().unwrap_or(f64::from(v)))
}

/// A stream of `dict` holding `data` as stored (its `/Length` is written with it).
pub(crate) fn stream(dict: Dict, data: impl Into<Vec<u8>>) -> Stream {
    Stream::from_raw(dict, data.into())
}

/// A document built object by object.
#[derive(Clone, Debug, Default)]
pub(crate) struct TestDoc {
    pub version: String,
    pub objects: BTreeMap<ObjectId, Object>,
    pub trailer: Dict,
}

impl TestDoc {
    pub fn with_version(version: &str) -> Self {
        Self { version: version.to_owned(), ..Self::default() }
    }

    /// The objects and trailer of `bytes` as `pidf-cos` reads them (repairing what it has to);
    /// objects it can't read are left out.
    pub fn load_mem(bytes: &[u8]) -> Result<Self, String> {
        let cos = pidf_cos::Document::open(std::sync::Arc::new(bytes.to_vec())).map_err(|e| e.to_string())?;
        let objects =
            cos.object_numbers().into_iter().filter_map(|num| cos.try_get(num).ok().map(|o| ((num, cos.generation(num)), (*o).clone()))).collect();
        Ok(Self { version: cos.version().to_owned(), objects, trailer: cos.trailer().clone() })
    }

    /// The next free object number (after every object there is).
    pub fn new_object_id(&mut self) -> ObjectId {
        let next = self.objects.keys().map(|(n, _)| *n).max().unwrap_or(0) + 1;
        // Reserved: a later `add_object` doesn't take it.
        self.objects.insert((next, 0), Object::Null);
        (next, 0)
    }

    pub fn add_object(&mut self, object: impl IntoObject) -> ObjectId {
        let id = self.new_object_id();
        self.objects.insert(id, object.into_object());
        id
    }

    /// The dictionary of object `id` (a stream's dictionary for a stream), to change.
    pub fn get_dictionary_mut(&mut self, id: ObjectId) -> Option<&mut Dict> {
        match self.objects.get_mut(&id)? {
            Object::Dict(d) => Some(d),
            Object::Stream(s) => Some(&mut s.dict),
            _ => None,
        }
    }

    /// The object `id`, as it is (a reference is not followed).
    pub fn get_object(&self, id: ObjectId) -> Option<&Object> {
        self.objects.get(&id)
    }

    /// The document as a file: every object under its own number, a cross-reference table and
    /// the trailer (with `/Size`).
    pub fn save(&self) -> Vec<u8> {
        let mut out = format!("%PDF-{}\n%\u{e2}\u{e3}\n", if self.version.is_empty() { "1.7" } else { &self.version }).into_bytes();
        let size = self.objects.keys().map(|(n, _)| *n).max().unwrap_or(0) + 1;
        let mut offsets: BTreeMap<u32, (usize, u16)> = BTreeMap::new();
        for (&(num, generation), object) in &self.objects {
            offsets.insert(num, (out.len(), generation));
            out.extend(format!("{num} {generation} obj\n").into_bytes());
            pidf_cos::serialize(object, &mut out);
            out.extend(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").into_bytes());
        for num in 1..size {
            match offsets.get(&num) {
                Some((offset, generation)) => out.extend(format!("{offset:010} {generation:05} n \n").into_bytes()),
                None => out.extend(b"0000000000 00001 f \n"),
            }
        }
        let mut trailer = self.trailer.clone();
        trailer.set("Size", Object::Int(i64::from(size)));
        out.extend(b"trailer\n");
        pidf_cos::serialize(&Object::Dict(trailer), &mut out);
        out.extend(format!("\nstartxref\n{xref}\n%%EOF\n").into_bytes());
        out
    }

    /// [`Self::save`], appended to `out`.
    pub fn save_to(&self, out: &mut Vec<u8>) -> Result<(), std::convert::Infallible> {
        out.extend(self.save());
        Ok(())
    }
}

impl Structure for TestDoc {
    fn trailer(&self) -> &Dict {
        &self.trailer
    }
    fn get_object(&self, id: ObjectId) -> Option<&Object> {
        self.objects.get(&id)
    }
    fn encrypted(&self) -> bool {
        self.trailer.contains(b"Encrypt")
    }
}

/// What the tests import, under the names lopdf's builder gave them.
pub(crate) mod prelude {
    pub(crate) use super::{IntoObject, TestDoc as Document, dict, hex, literal, name, refer, stream};
    pub(crate) use pidf_cos::{Dict as Dictionary, Object};
}
