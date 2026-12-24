//! B4 (perf audit): signed revisions are read inside the document's own bytes, not copied.

use super::*;
use pidf_testkit::Pdf;
use std::sync::atomic::Ordering;

fn signer() -> (crate::pkcs12::DigitalId, SignOptions) {
    let p12 = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ec-p256.p12")).unwrap();
    (crate::pkcs12::open(&p12, "test").unwrap(), SignOptions { date: "D:20261027120000Z".into(), ..SignOptions::default() })
}

/// A one-page document signed `n` times, each signature in an update of its own.
fn signed_times(n: usize) -> Vec<u8> {
    let (id, opts) = signer();
    let mut bytes = Pdf::new()
        .obj("<< /Type /Catalog /Pages 2 0 R >>")
        .obj("<< /Type /Pages /Kids [3 0 R] /Count 1 >>")
        .obj("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>")
        .build();
    for _ in 0..n {
        bytes = sign(&Document::open(Arc::new(bytes)).unwrap(), &id, &opts).unwrap();
    }
    bytes
}

/// What listing says, read with revisions shared and read from copies.
fn shared_and_copied(doc: &Document, bytes: &[u8]) -> (String, String, DigestCache) {
    let shared_cache = DigestCache::default();
    let shared = list_cached(doc, bytes, &TrustStore::default(), &shared_cache);
    let copy_cache = DigestCache::default();
    copy_cache.copy_revisions.store(true, Ordering::Relaxed);
    let copied = list_cached(doc, bytes, &TrustStore::default(), &copy_cache);
    assert_eq!(copy_cache.shared_revisions.load(Ordering::Relaxed), 0);
    (format!("{shared:?}"), format!("{copied:?}"), shared_cache)
}

/// Five signatures: each revision kept is the document's own buffer read up to its end (the same
/// allocation, `Arc::ptr_eq`), so memory doesn't grow with the revision count, and what is
/// listed is what copies of the revisions give.
#[test]
fn signed_revisions_share_the_documents_bytes() {
    let doc = Document::open(Arc::new(signed_times(5))).unwrap();
    let (shared, copied, cache) = shared_and_copied(&doc, doc.bytes());
    assert_eq!(shared, copied, "the same results as from copies");
    let listed = list_cached(&doc, doc.bytes(), &TrustStore::default(), &cache);
    assert_eq!(listed.len(), 5);
    assert!(listed.iter().all(|s| s.signed), "{listed:?}");
    let revisions = cache.revisions.lock().unwrap();
    assert!(revisions.len() >= 4, "the earlier revisions were opened: {}", revisions.len());
    assert_eq!(cache.shared_revisions.load(Ordering::Relaxed), revisions.len(), "every one shared");
    for ((end, _), rev) in revisions.iter() {
        assert!(Arc::ptr_eq(rev.bytes(), doc.bytes()), "the document's own buffer, not a copy");
        assert_eq!(rev.source(), &doc.bytes()[..*end], "read only up to the revision's end");
    }
}

/// After an edit the working bytes are a new buffer that extends the file: the signed revisions
/// are read in the file's own bytes, with the same results.
#[test]
fn an_edited_documents_revisions_are_read_in_the_file_it_extends() {
    let doc = Document::open(Arc::new(signed_times(2))).unwrap();
    let mut edited = doc.clone();
    edited.update_dict(ObjRef::new(3, 0), |d| d.set(b"Rotate".to_vec(), Object::Int(90))).unwrap();
    let working = pidf_cos::write_incremental(&edited, &pidf_cos::SaveOptions::default()).unwrap();
    let (shared, copied, cache) = shared_and_copied(&edited, &working);
    assert_eq!(shared, copied);
    assert!(cache.shared_revisions.load(Ordering::Relaxed) >= 1);
    for rev in cache.revisions.lock().unwrap().values() {
        assert!(Arc::ptr_eq(rev.bytes(), doc.bytes()));
    }
}

/// The signed fixtures from other tools list the same, shared or copied.
#[test]
fn signed_fixtures_list_the_same_shared_or_copied() {
    for name in ["openssl-signed.pdf", "x509-rsa-sha1.pdf"] {
        let bytes = std::fs::read(format!("{}/tests/data/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let doc = Document::open(Arc::new(bytes)).unwrap();
        let (shared, copied, _) = shared_and_copied(&doc, doc.bytes());
        assert_eq!(shared, copied, "{name}");
    }
}
