use crate::*;

/// Certificate contains ML-DSA-65 public key that matches identity.
#[test]
fn cert_pubkey_matches_identity() {
    let (id, _dir) = make_identity();
    let cert = id.make_quic_certificate().unwrap();

    let extracted = axon::identity::extract_mldsa65_pubkey_from_cert_der(&cert.cert_der).unwrap();
    assert_eq!(&extracted, id.public_key_bytes());
}
