//! Signing with an RSA key needs native RSA signing (pidf-sign's `rsa-native`, aws-lc,
//! ADR-0009), which this crate's `sign-rsa-native` turns on and development builds leave off.
//! Without it the RSA operations fail with an error that says why, and everything else about
//! signatures works: reading RSA IDs, validating RSA signatures, signing with P-256.

use std::sync::Arc;

use pidf_cos::Document;
use pidf_engine::sign::{self, DigestAlg, PrivateKey, SignOptions, Status, TrustStore, pkcs12};

fn data(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/../sign/tests/data/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn rsa_signatures_validate_and_p256_signs_with_or_without_native_rsa() {
    let pdf = data("openssl-signed.pdf");
    let doc = Document::open(Arc::new(pdf.clone())).unwrap();
    let s = sign::signatures(&doc, &pdf, &TrustStore::default()).into_iter().next().unwrap();
    assert_eq!(s.status, Status::Unknown, "an intact RSA signature from an untrusted signer: {:?}", s.details);
    assert_eq!(s.signer.as_deref(), Some("Test Signer RSA"));

    let id = pkcs12::open(&data("ec-p256.p12"), "test").unwrap();
    let opts = SignOptions { page: 0, rect: None, date: "D:20260601120000Z".into(), ..SignOptions::default() };
    let signed = sign::sign(&doc, &id, &opts).unwrap();
    let again = Document::open(Arc::new(signed.clone())).unwrap();
    assert_eq!(sign::signatures(&again, &signed, &TrustStore::default()).len(), 2);
}

#[cfg(not(feature = "sign-rsa-native"))]
#[test]
fn without_native_rsa_rsa_keys_are_read_but_fail_clearly_to_sign() {
    const { assert!(!sign::RSA_NATIVE) };
    let says_why = |e: sign::SignError| {
        let text = e.to_string();
        assert!(matches!(e, sign::SignError::Unsupported(_)), "{text}");
        assert!(text.contains("built without pidf-sign's `rsa-native` feature"), "{text}");
    };
    says_why(PrivateKey::generate_rsa(2048).unwrap_err());

    // The RSA ID opens, with its certificate, and only signing with it fails.
    let id = pkcs12::open(&data("rsa-aes.p12"), "test").unwrap();
    assert_eq!(id.friendly_name.as_deref(), Some("Test Signer RSA"));
    says_why(id.key.sign(DigestAlg::Sha256, b"PiDF").unwrap_err());
    let pdf = data("openssl-signed.pdf");
    let doc = Document::open(Arc::new(pdf)).unwrap();
    let opts = SignOptions { page: 0, rect: None, date: "D:20260601120000Z".into(), ..SignOptions::default() };
    says_why(sign::sign(&doc, &id, &opts).unwrap_err());
}

#[cfg(feature = "sign-rsa-native")]
#[test]
fn with_native_rsa_rsa_keys_sign() {
    const { assert!(sign::RSA_NATIVE) };
    let key = PrivateKey::generate_rsa(2048).unwrap();
    assert_eq!(key.sign(DigestAlg::Sha256, b"PiDF").unwrap().len(), 256);
}
