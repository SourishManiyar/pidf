//! A document opened as a prefix of a shared buffer (an earlier revision, perf audit B4) reads
//! exactly what a copy of those bytes reads, and never a byte past them.

use super::*;
use crate::{PdfString, SaveOptions, write_incremental};

/// Revision 1: objects 1-4, object 3 the string `(first)`, object 4 a stream; and revision 2,
/// which appends object 3 again as `(second)` and object 4's stream as `two`.
fn two_revisions() -> (Vec<u8>, Vec<u8>) {
    let objects: [&[u8]; 4] =
        [b"<< /Type /Catalog /Pages 2 0 R >>", b"<< /Type /Pages /Kids [] /Count 0 >>", b"(first)", b"<< /Length 3 >>\nstream\none\nendstream"];
    let mut rev1 = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objects.iter().enumerate() {
        offsets.push(rev1.len());
        rev1.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        rev1.extend_from_slice(o);
        rev1.extend_from_slice(b"\nendobj\n");
    }
    let xref = rev1.len();
    rev1.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
    for o in offsets {
        rev1.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    rev1.extend_from_slice(format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
    let mut doc = Document::open(Arc::new(rev1.clone())).unwrap();
    doc.set(ObjRef::new(3, 0), Object::String(PdfString::literal("second")));
    doc.set(ObjRef::new(4, 0), Object::Stream(crate::Stream::from_raw(Dict::new(), b"two".to_vec())));
    let rev2 = write_incremental(&doc, &SaveOptions::default()).unwrap();
    assert!(rev2.starts_with(&rev1));
    (rev1, rev2)
}

/// Everything `doc` reads: whether it opened, its trailer, and each object (streams with their
/// data), as text to compare.
fn reading(doc: Result<Document, CosError>) -> String {
    let Ok(doc) = doc else { return format!("{:?}", doc.err()) };
    let mut out = format!("{:?}\n{:?}\n", doc.trailer(), doc.revisions().len());
    for (r, o) in doc.scan_objects_checked() {
        let data = match o.as_deref() {
            Ok(Object::Stream(s)) => format!(" data {:?}", &*s.raw),
            _ => String::new(),
        };
        out.push_str(&format!("{r:?} {o:?}{data}\n"));
    }
    out
}

/// `buf` read to `len` as a prefix reads as a copy of its first `len` bytes does.
fn assert_reads_as_copy(whole: &Document, buf: &Arc<Vec<u8>>, len: usize) {
    let prefix = whole.open_prefix_with_same_credentials(buf.clone(), len);
    if let Ok(p) = &prefix {
        assert!(Arc::ptr_eq(p.bytes(), buf), "{len}: shared, not copied");
        assert_eq!(p.source(), &buf[..len]);
    }
    let copy = whole.open_with_same_credentials(Arc::new(buf[..len].to_vec()));
    assert_eq!(reading(prefix), reading(copy), "a prefix of {len} bytes reads as a copy of them");
}

#[test]
fn a_prefix_reads_its_own_revision_not_the_one_after_it() {
    let (rev1, rev2) = two_revisions();
    let buf = Arc::new(rev2);
    let whole = Document::open(buf.clone()).unwrap();
    assert_eq!(*whole.get(ObjRef::new(3, 0)), Object::String(PdfString::literal("second")));
    let first = whole.open_prefix_with_same_credentials(buf.clone(), rev1.len()).unwrap();
    assert_eq!(*first.get(ObjRef::new(3, 0)), Object::String(PdfString::literal("first")), "revision 2 overwrote it");
    let Object::Stream(s) = &*first.get(ObjRef::new(4, 0)) else { panic!("a stream") };
    assert_eq!(&*s.raw, b"one");
    assert_eq!(first.revisions().len(), 1);
    assert!(Arc::ptr_eq(first.bytes(), whole.bytes()) && first.source() == rev1.as_slice());
    assert_reads_as_copy(&whole, &buf, rev1.len());
    assert!(whole.open_prefix_with_same_credentials(buf.clone(), buf.len() + 1).is_err(), "no prefix past the end");
}

/// Cut anywhere (inside revision 2's objects, its cross-reference section or trailer, and
/// inside revision 1), a prefix reads as a copy of the bytes before the cut: recovery included.
#[test]
fn a_prefix_cut_anywhere_reads_as_a_copy_of_its_bytes() {
    let (rev1, rev2) = two_revisions();
    let buf = Arc::new(rev2);
    let whole = Document::open(buf.clone()).unwrap();
    let step = (buf.len() / 97).max(1);
    let mut cuts: Vec<usize> = (0..=buf.len()).step_by(step).collect();
    cuts.extend([rev1.len() - 1, rev1.len(), rev1.len() + 1, buf.len() - 1, buf.len()]);
    for len in cuts {
        assert_reads_as_copy(&whole, &buf, len);
    }
}

/// Revision 1's last stream says it is longer than what is left of the revision: read as a
/// prefix, it ends where the revision ends, as in a copy, never in revision 2's bytes.
#[test]
fn a_stream_that_runs_past_its_revision_stays_inside_it() {
    let rev1 = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n\
3 0 obj\n<< /Length 40 >>\nstream\nshort"
        .to_vec();
    let mut buf = rev1.clone();
    buf.extend_from_slice(b"SECRET OF REVISION TWO\nendstream\nendobj\n");
    let buf = Arc::new(buf);
    // Opened by recovery (no cross-reference data in either), as a copy of revision 1 would be.
    let whole = Document::open(buf.clone()).unwrap();
    let prefix = whole.open_prefix_with_same_credentials(buf.clone(), rev1.len());
    let read = reading(prefix);
    assert!(!read.contains("SECRET"), "{read}");
    assert_reads_as_copy(&whole, &buf, rev1.len());
}
