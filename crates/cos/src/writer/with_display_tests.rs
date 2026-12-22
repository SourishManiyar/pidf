//! [`super::write_incremental_with_display`]: the working file is exactly what
//! [`super::write_incremental`] writes, and the whole file reads as the display copy written on
//! its own does.

use std::sync::Arc;

use crate::{Dict, Document, ObjRef, Object, PdfString, SaveOptions, Stream, write_full, write_incremental, write_incremental_with_display};

fn text(s: &str) -> Object {
    Object::String(PdfString { bytes: s.as_bytes().to_vec(), hex: false })
}

/// A classic-table file: a catalog, a page tree with one page, the page's annotation.
fn table_file() -> Vec<u8> {
    crate::document::tests::build(
        &[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Annots [4 0 R] >>",
            "<< /Type /Annot /Subtype /Text /Rect [10 10 30 30] /Contents (old) >>",
        ],
        "/Root 1 0 R",
    )
}

/// The same objects, saved with object streams and a cross-reference stream.
fn stream_file() -> Vec<u8> {
    let doc = Document::open(Arc::new(table_file())).expect("opens");
    write_full(&doc, &SaveOptions::default()).expect("writes")
}

/// The annotation, whichever number a full save gave it.
fn annot(doc: &Document) -> ObjRef {
    let page = doc.get(doc.root().expect("root")).as_dict().and_then(|c| c.reference(b"Pages")).expect("pages");
    let kid = doc
        .get(page)
        .as_dict()
        .and_then(|p| p.get(b"Kids"))
        .and_then(Object::as_array)
        .and_then(|k| k.first())
        .and_then(Object::as_ref)
        .expect("kid");
    doc.get(kid).as_dict().and_then(|p| p.get(b"Annots")).and_then(Object::as_array).and_then(|a| a.first()).and_then(Object::as_ref).expect("annot")
}

/// An edit of the working file, and a display copy that adds an appearance stream to the
/// annotation, as PiDF draws one for a comment that has none.
fn working_and_display(file: Vec<u8>, password: Option<&str>) -> (Document, Document) {
    let mut working = Document::open_with_password(Arc::new(file), password).expect("opens");
    let a = annot(&working);
    working.update_dict(a, |d| d.set(b"Contents".to_vec(), text("edited"))).expect("edits");
    working.add(text("a new object"));
    let mut display = working.clone();
    let mut d = Dict::new();
    d.set(b"Subtype".to_vec(), Object::name("Form"));
    d.set(b"BBox".to_vec(), Object::Array(vec![Object::Int(0), Object::Int(0), Object::Int(20), Object::Int(20)]));
    let ap = display.add(Object::Stream(Stream::flate(d, b"0 0 1 rg 0 0 20 20 re f")));
    let mut normal = Dict::new();
    normal.set(b"N".to_vec(), Object::Ref(ap));
    display.update_dict(a, |d| d.set(b"AP".to_vec(), Object::Dict(normal))).expect("draws");
    (working, display)
}

/// Every object of `a` and `b` reads the same, and so do their trailers but for where the
/// sections are.
fn same_objects(a: &Document, b: &Document) {
    assert!(!a.reconstructed() && !b.reconstructed(), "both read through their cross-reference chain");
    // A cross-reference stream is an object too, numbered where each file put its own.
    let xref = |d: &Document, n: u32| matches!(&*d.get(ObjRef::new(n, d.generation(n))), Object::Stream(s) if s.dict.name(b"Type") == Some(b"XRef"));
    let objects =
        |d: &Document, other: &Document| -> Vec<u32> { d.object_numbers().into_iter().filter(|&n| !xref(d, n) && !xref(other, n)).collect() };
    let numbers = objects(a, b);
    assert_eq!(numbers, objects(b, a));
    assert!(numbers.len() >= 6, "{numbers:?}");
    for n in numbers {
        let r = ObjRef::new(n, a.generation(n));
        assert_eq!(a.get(r), b.get(r), "object {n}");
    }
    let trailer = |d: &Document| {
        let mut t = d.trailer().clone();
        for k in [&b"Prev"[..], b"Size", b"Type", b"W", b"Index", b"Length", b"Filter", b"DecodeParms"] {
            t.remove(k);
        }
        t
    };
    assert_eq!(trailer(a), trailer(b));
}

fn check(file: Vec<u8>, password: Option<&str>) {
    let (working, display) = working_and_display(file, password);
    let both = write_incremental_with_display(&working, &display).expect("writes").expect("one file");
    let alone = write_incremental(&working, &SaveOptions::default()).expect("writes");
    assert_eq!(both.file.get(..both.working_len), Some(alone.as_slice()), "the working file is what writing it alone gives");
    let shown = write_incremental(&display, &SaveOptions::default()).expect("writes");
    let read = |bytes: Vec<u8>| Document::open_with_password(Arc::new(bytes), password).expect("reopens");
    same_objects(&read(both.file.clone()), &read(shown));
    // The display copy's update holds only what the working file doesn't: the appearance and the
    // annotation that refers to it, not the working file's edits again.
    let tail = both.file.get(both.working_len..).expect("an update");
    let objects = tail.windows(4).filter(|w| w == b" obj").count();
    let expected = if working.revisions().last().is_some_and(|r| r.is_stream) { 3 } else { 2 }; // + its cross-reference stream
    assert_eq!(objects, expected, "{}", String::from_utf8_lossy(tail));
}

#[test]
fn one_file_holds_the_working_file_then_the_display_copy() {
    check(table_file(), None);
}

#[test]
fn a_file_with_a_cross_reference_stream_takes_one_too() {
    let file = stream_file();
    assert!(Document::open(Arc::new(file.clone())).expect("opens").revisions().last().is_some_and(|r| r.is_stream));
    check(file, None);
}

#[test]
fn an_encrypted_file_is_written_encrypted_both_times() {
    let mut plain = Document::open(Arc::new(table_file())).expect("opens");
    plain
        .set_encryption(&pidf_crypt::NewEncryption {
            algorithm: pidf_crypt::Algorithm::Aes128,
            user_password: "user",
            owner_password: "owner",
            permissions: -4,
            encrypt_metadata: true,
            seed: [5; 32],
        })
        .expect("encrypts");
    let opts = SaveOptions { object_streams: false, ..SaveOptions::default() };
    let file = write_full(&plain, &opts).expect("writes");
    check(file, Some("user"));
}

#[test]
fn offsets_counted_from_a_late_header_stay_counted_from_it() {
    let mut file = b"junk before the header\n".to_vec();
    file.extend_from_slice(&table_file());
    let doc = Document::open(Arc::new(file.clone())).expect("opens");
    assert!(doc.revisions().last().is_some_and(|r| r.header_relative));
    check(file, None);
}

#[test]
fn what_cant_be_written_as_one_file_is_left_to_two_writes() {
    let (working, display) = working_and_display(table_file(), None);
    // Unchanged working file: nothing to put first.
    let unchanged = Document::open(Arc::new(table_file())).expect("opens");
    assert!(write_incremental_with_display(&unchanged, &display).expect("checks").is_none());
    // Not the same original.
    let (_, other) = working_and_display(table_file(), None);
    assert!(write_incremental_with_display(&working, &other).expect("checks").is_none());
    // A display copy that needs a full save.
    let mut full = display.clone();
    full.require_full_save();
    assert!(write_incremental_with_display(&working, &full).expect("checks").is_none());
    // One that leaves out one of the working file's changes: a copy of the same original, edited
    // otherwise.
    let base = Document::open(Arc::new(table_file())).expect("opens");
    let mut edited = base.clone();
    edited.set(ObjRef::new(4, 0), text("edited"));
    let mut elsewhere = base.clone();
    elsewhere.set(ObjRef::new(3, 0), text("elsewhere"));
    assert!(write_incremental_with_display(&edited, &elsewhere).expect("checks").is_none());
    assert!(write_incremental_with_display(&working, &display).expect("writes").is_some());
}
