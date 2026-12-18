#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(pubkeys) = axon::identity::extract_hybrid_pubkey_from_cert_der(data) {
        let derived = axon::message::AgentId::from_hybrid_pubkey_bytes(
            &pubkeys.ed25519,
            &pubkeys.mldsa65,
        )
        .expect("extracted composite keys have exact FIPS 204 / RFC 8032 lengths");
        assert!(derived.is_pqc());
    }
});
