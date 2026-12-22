//! The shipped CLI signs with RSA keys through aws-lc (ADR-0009). pidf-sign leaves that out by
//! default so development builds skip the aws-lc C build; this package turns it on through
//! `pidf-engine/sign-rsa-native`, and this test fails to build if that line goes.

#![cfg(not(target_arch = "wasm32"))]

use pidf_engine::sign::{DigestAlg, PrivateKey, RSA_NATIVE};

#[test]
fn the_cli_is_built_with_native_rsa_signing() {
    const { assert!(RSA_NATIVE, "apps/pidf-cli/Cargo.toml must enable pidf-engine's `sign-rsa-native`") };
    let key = PrivateKey::generate_rsa(2048).unwrap();
    assert_eq!(key.sign(DigestAlg::Sha256, b"PiDF").unwrap().len(), 256);
}
