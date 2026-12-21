//! The compatibility reader, for tests only: lopdf's eager, tolerant loader, which inspected the
//! files `pidf-cos` had to repair until the inspector read `pidf-cos` objects itself. It stays the
//! oracle of `differential_tests`, and lets tests inspect documents they build with lopdf.
//!
//! Its objects are converted to `pidf-cos` objects once, as loaded: what it shows differs from
//! what it showed through the old lopdf-typed inspector only where reading a value differs, and
//! the inspector reads values the same way from either.

use std::collections::HashMap;

use lopdf::LoadOptions;
use pidf_cos::{Dict, ObjRef, Object, PdfString, Stream};

use crate::structure::{ObjectId, Structure};

/// lopdf decodes object and cross-reference streams while it loads, with no limit unless one is
/// set: a few hundred bytes of nested FlateDecode then inflate to gigabytes. The limit it loaded
/// with as the compatibility reader.
const LOAD_STREAM_LIMIT: usize = 256 << 20;

pub(super) fn load_options(password: Option<&str>) -> LoadOptions {
    LoadOptions { password: password.map(str::to_owned), max_decompressed_size: Some(LOAD_STREAM_LIMIT), ..LoadOptions::default() }
}

/// A lopdf document's objects, as `pidf-cos` objects.
pub(super) struct LopdfStructure {
    trailer: Dict,
    objects: HashMap<ObjectId, Object>,
    encrypted: bool,
}

impl LopdfStructure {
    /// `bytes` as the compatibility reader loaded them; `None` when it couldn't.
    pub(super) fn load(bytes: &[u8], password: Option<&str>) -> Option<Self> {
        lopdf::Document::load_mem_with_options(bytes, load_options(password)).ok().map(|doc| Self::from(&doc))
    }
}

impl From<&lopdf::Document> for LopdfStructure {
    fn from(doc: &lopdf::Document) -> Self {
        Self {
            trailer: convert_dict(&doc.trailer),
            objects: doc.objects.iter().map(|(id, object)| (*id, convert(object))).collect(),
            // lopdf drops /Encrypt from the trailer once it has decrypted the file.
            encrypted: doc.is_encrypted() || doc.was_encrypted() || doc.trailer.has(b"Encrypt"),
        }
    }
}

impl Structure for LopdfStructure {
    fn trailer(&self) -> &Dict {
        &self.trailer
    }
    // lopdf's own `get_object` follows an object that is a reference; the trait's walk does that,
    // reporting the last object of a chain as lopdf's `dereference` did.
    fn get_object(&self, id: ObjectId) -> Option<&Object> {
        self.objects.get(&id)
    }
    fn encrypted(&self) -> bool {
        self.encrypted
    }
}

pub(super) fn convert_dict(dict: &lopdf::Dictionary) -> Dict {
    let mut out = Dict::new();
    for (key, value) in dict.iter() {
        out.set(key.clone(), convert(value));
    }
    out
}

fn convert(object: &lopdf::Object) -> Object {
    match object {
        lopdf::Object::Null => Object::Null,
        lopdf::Object::Boolean(value) => Object::Bool(*value),
        lopdf::Object::Integer(value) => Object::Int(*value),
        lopdf::Object::Real(value) => Object::Real(f64::from(*value)),
        lopdf::Object::Name(value) => Object::Name(value.clone()),
        lopdf::Object::String(bytes, format) => {
            Object::String(PdfString { bytes: bytes.clone(), hex: matches!(format, lopdf::StringFormat::Hexadecimal) })
        }
        lopdf::Object::Array(items) => Object::Array(items.iter().map(convert).collect()),
        lopdf::Object::Dictionary(dict) => Object::Dict(convert_dict(dict)),
        lopdf::Object::Stream(stream) => Object::Stream(Stream::from_raw(convert_dict(&stream.dict), stream.content.clone())),
        lopdf::Object::Reference(id) => Object::Ref(ObjRef::new(id.0, id.1)),
    }
}
