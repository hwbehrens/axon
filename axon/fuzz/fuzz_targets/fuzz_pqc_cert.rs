#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(pubkey) = axon::identity::extract_mldsa65_pubkey_from_cert_der(data) {
        let derived = axon::message::AgentId::from_mldsa65_pubkey(&pubkey)
            .expect("extracted ML-DSA-65 key has exact FIPS 204 length");
        assert!(derived.as_str().starts_with("pq1."));
    }
});
