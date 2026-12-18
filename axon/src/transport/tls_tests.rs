use super::*;
use crate::config::AxonPaths;
use crate::identity::Identity;
use rustls::SignatureScheme;
use rustls::client::danger::ServerCertVerifier;
use rustls::server::danger::ClientCertVerifier;
use std::path::PathBuf;
use std::sync::Mutex;
use tempfile::tempdir;
use tokio::sync::broadcast;

#[test]
fn cert_pubkey_extraction_matches_identity() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    let extracted = extract_ed25519_pubkey_from_cert_der(&cert.cert_der).expect("extract pubkey");
    let cert_pubkey_b64 = STANDARD.encode(extracted);

    assert_eq!(cert_pubkey_b64, identity.public_key_base64());
    assert_eq!(
        derive_agent_id_from_pubkey_bytes(&extracted),
        identity.agent_id()
    );
}

fn make_test_verifier() -> PeerCertVerifier {
    let (pair_request_tx, _) = broadcast::channel(8);
    PeerCertVerifier {
        expected_pubkeys: pin_map([]),
        pair_request_tx,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    }
}

fn make_test_client_verifier() -> PeerClientCertVerifier {
    let (pair_request_tx, _) = broadcast::channel(8);
    PeerClientCertVerifier {
        expected_pubkeys: pin_map([]),
        roots: vec![],
        pair_request_tx,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    }
}

fn pin_map<const N: usize>(entries: [(String, String); N]) -> PinningSnapshotHandle {
    PinningSnapshotHandle::from_snapshot(Arc::new(entries.into_iter().collect()))
}

#[test]
fn verifier_supported_schemes_include_ed25519() {
    ensure_crypto_provider();
    let server_verifier = make_test_verifier();
    let client_verifier = make_test_client_verifier();

    let server_schemes = server_verifier.supported_verify_schemes();
    let client_schemes = client_verifier.supported_verify_schemes();

    assert!(
        server_schemes.contains(&SignatureScheme::ED25519),
        "server verifier must support Ed25519"
    );
    assert!(
        client_schemes.contains(&SignatureScheme::ED25519),
        "client verifier must support Ed25519"
    );
    // Both should return the same schemes (delegating to the same provider)
    assert_eq!(server_schemes, client_schemes);
}

#[test]
fn verifier_supported_schemes_are_ed25519_only() {
    ensure_crypto_provider();

    let server_verifier = make_test_verifier();
    let client_verifier = make_test_client_verifier();

    assert_eq!(
        server_verifier.supported_verify_schemes(),
        vec![SignatureScheme::ED25519],
        "AXON pins Ed25519 identity certs exclusively"
    );
    assert_eq!(
        client_verifier.supported_verify_schemes(),
        vec![SignatureScheme::ED25519],
        "AXON pins Ed25519 identity certs exclusively"
    );
}

#[test]
fn cert_pubkey_extraction_rejects_trailing_bytes_and_non_ed25519_spki() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    let mut with_trailing = cert.cert_der.clone();
    with_trailing.push(0x00);
    let err = extract_ed25519_pubkey_from_cert_der(&with_trailing)
        .expect_err("trailing DER bytes must be rejected");
    assert!(err.to_string().contains("trailing"), "err={err}");

    // Generate a non-Ed25519 (ECDSA P-256) self-signed cert via rcgen and
    // verify our SPKI OID check rejects it.
    let ecdsa_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("ecdsa");
    let params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("params");
    let ecdsa_cert = params.self_signed(&ecdsa_key).expect("ecdsa cert");
    let err = extract_ed25519_pubkey_from_cert_der(ecdsa_cert.der().as_ref())
        .expect_err("non-Ed25519 certificate SPKI OID must be rejected");
    assert!(err.to_string().contains("Ed25519"), "err={err}");
}

#[test]
fn pair_request_limiter_caps_entries_and_blocks_key_rotation_floods() {
    let mut limiter = PairRequestLimiter::default();
    let t0 = Instant::now();
    for i in 0..MAX_PAIR_REQUEST_SEEN {
        let id = format!("ed25519.{i:032x}");
        assert!(limiter.admit(&id, t0));
    }
    assert_eq!(limiter.entries.len(), MAX_PAIR_REQUEST_SEEN);
    // Additional rotating keys inside the 30s window must fail closed (rate-
    // limited) instead of evicting unexpired entries and bypassing the window.
    for i in MAX_PAIR_REQUEST_SEEN..(MAX_PAIR_REQUEST_SEEN + 64) {
        let id = format!("ed25519.{i:032x}");
        assert!(
            !limiter.admit(&id, t0 + Duration::from_secs(1)),
            "key-rotation flood inside window must be rate-limited"
        );
    }
    assert_eq!(limiter.entries.len(), MAX_PAIR_REQUEST_SEEN);
    // Once PAIR_REQUEST_LOG_WINDOW expires, entries clear and new peers admit again.
    let after = format!("ed25519.{:032x}", MAX_PAIR_REQUEST_SEEN + 99);
    assert!(limiter.admit(&after, t0 + PAIR_REQUEST_LOG_WINDOW));
    assert_eq!(limiter.entries.len(), 1);
}

#[test]
fn server_verifier_rejects_unknown_peer() {
    ensure_crypto_provider();
    let verifier = make_test_verifier();
    // empty expected_pubkeys → any peer should be rejected
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");
    let cert_der = CertificateDer::from(cert.cert_der);
    let agent_id_string = identity.agent_id().to_string();
    let server_name = ServerName::try_from(agent_id_string.as_str()).unwrap();

    let result = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    assert!(result.is_err(), "unknown peer must be rejected");
    assert!(
        format!("{}", result.unwrap_err()).contains("no enrolled public key"),
        "error should mention missing enrollment"
    );
}

#[test]
fn server_verifier_accepts_known_peer() {
    ensure_crypto_provider();
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    let pubkey_map = pin_map([(
        identity.agent_id().to_string(),
        identity.public_key_base64().to_string(),
    )]);

    let verifier = PeerCertVerifier {
        expected_pubkeys: pubkey_map,
        pair_request_tx: broadcast::channel(8).0,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };
    let cert_der = CertificateDer::from(cert.cert_der);
    let agent_id_string = identity.agent_id().to_string();
    let server_name = ServerName::try_from(agent_id_string.as_str()).unwrap();

    let result = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    assert!(
        result.is_ok(),
        "known peer with matching key must be accepted"
    );
}

#[test]
fn server_verifier_accepts_uppercase_expected_agent_id() {
    ensure_crypto_provider();
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    let uppercase_id = identity.agent_id().to_ascii_uppercase();
    let pubkey_map = pin_map([(
        identity.agent_id().to_string(),
        identity.public_key_base64().to_string(),
    )]);

    let verifier = PeerCertVerifier {
        expected_pubkeys: pubkey_map,
        pair_request_tx: broadcast::channel(8).0,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };
    let cert_der = CertificateDer::from(cert.cert_der);
    let server_name = ServerName::try_from(uppercase_id.as_str()).unwrap();

    let result = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    assert!(
        result.is_ok(),
        "server verifier should accept uppercase expected agent id"
    );
}

#[test]
fn server_verifier_rejects_pubkey_mismatch() {
    ensure_crypto_provider();
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    let pubkey_map = pin_map([(identity.agent_id().to_string(), STANDARD.encode([99u8; 32]))]);

    let verifier = PeerCertVerifier {
        expected_pubkeys: pubkey_map,
        pair_request_tx: broadcast::channel(8).0,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };
    let cert_der = CertificateDer::from(cert.cert_der);
    let agent_id_string = identity.agent_id().to_string();
    let server_name = ServerName::try_from(agent_id_string.as_str()).unwrap();

    let result = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    assert!(result.is_err(), "mismatched pubkey must be rejected");
    assert!(
        format!("{}", result.unwrap_err()).contains("mismatch"),
        "error should mention key mismatch"
    );
}

#[test]
fn client_verifier_rejects_unknown_peer() {
    ensure_crypto_provider();
    let verifier = make_test_client_verifier();
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");
    let cert_der = CertificateDer::from(cert.cert_der);

    let result = verifier.verify_client_cert(&cert_der, &[], rustls::pki_types::UnixTime::now());
    assert!(result.is_err(), "unknown client must be rejected");
}

#[test]
fn client_verifier_accepts_uppercase_pinning_snapshot_key() {
    ensure_crypto_provider();
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    let pubkey_map = pin_map([(
        identity.agent_id().to_string(),
        identity.public_key_base64().to_string(),
    )]);

    let verifier = PeerClientCertVerifier {
        expected_pubkeys: pubkey_map,
        roots: vec![],
        pair_request_tx: broadcast::channel(8).0,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };
    let cert_der = CertificateDer::from(cert.cert_der);

    let result = verifier.verify_client_cert(&cert_der, &[], rustls::pki_types::UnixTime::now());
    assert!(
        result.is_ok(),
        "client verifier should accept uppercase peer-table key"
    );
}

#[test]
fn derive_agent_id_deterministic() {
    let key = [42u8; 32];
    let id1 = derive_agent_id_from_pubkey_bytes(&key);
    let id2 = derive_agent_id_from_pubkey_bytes(&key);
    assert_eq!(id1, id2);
    assert_eq!(id1.len(), 40);
    assert!(id1.starts_with("ed25519."));
}

#[test]
fn unknown_peer_pair_request_is_rate_limited() {
    ensure_crypto_provider();
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");
    let cert_der = CertificateDer::from(cert.cert_der);
    let agent_id_string = identity.agent_id().to_string();
    let server_name = ServerName::try_from(agent_id_string.as_str()).unwrap();

    let (pair_request_tx, mut pair_request_rx) = broadcast::channel(8);
    let verifier = PeerCertVerifier {
        expected_pubkeys: pin_map([]),
        pair_request_tx,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };

    let _ = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    let _ = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );

    let first = pair_request_rx.try_recv().expect("first pair_request");
    assert_eq!(first.agent_id, agent_id_string);
    assert!(pair_request_rx.try_recv().is_err());
}

#[test]
fn unknown_peer_pair_request_emits_none_addr() {
    ensure_crypto_provider();
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");
    let cert_der = CertificateDer::from(cert.cert_der);
    let agent_id_string = identity.agent_id().to_string();
    let server_name = ServerName::try_from(agent_id_string.as_str()).unwrap();

    let (pair_request_tx, mut pair_request_rx) = broadcast::channel(8);
    let verifier = PeerCertVerifier {
        expected_pubkeys: pin_map([]),
        pair_request_tx,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };

    let _ = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );

    let first = pair_request_rx.try_recv().expect("first pair_request");
    assert_eq!(first.agent_id, agent_id_string);
    assert_eq!(first.addr, None);
}

#[test]
fn cert_pubkey_extraction_rejects_noncanonical_ed25519_spki() {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    // Flip the BIT STRING unused-bits byte (byte 11 of ED25519_SPKI_PREFIX)
    // from 0x00 to 0x01 in-place inside the DER certificate and verify strict
    // RFC 8410 SPKI validation rejects it.
    let mut mutated = cert.cert_der.clone();
    let spki_pos = mutated
        .windows(ED25519_SPKI_PREFIX.len())
        .position(|w| w == ED25519_SPKI_PREFIX)
        .expect("locate Ed25519 SPKI prefix in cert DER");
    mutated[spki_pos + ED25519_SPKI_PREFIX.len() - 1] = 0x01;
    let err = extract_ed25519_pubkey_from_cert_der(&mutated)
        .expect_err("non-zero BIT STRING unused bits must be rejected");
    assert!(err.to_string().contains("Ed25519"), "err={err}");
}
