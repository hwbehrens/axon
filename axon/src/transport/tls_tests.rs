use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;

use rustls::client::danger::ServerCertVerifier;
use rustls::server::danger::ClientCertVerifier;
use rustls::{NamedGroup, SignatureScheme};
use tempfile::tempdir;
use tokio::sync::broadcast;

use super::*;
use crate::config::AxonPaths;
use crate::identity::{Identity, MLDSA65_SPKI_PREFIX};
use crate::message::MLDSA65_PUBKEY_LEN;

fn gen_identity() -> (tempfile::TempDir, Identity) {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let identity = Identity::load_or_generate(&paths).expect("identity");
    (dir, identity)
}

fn pin_set<const N: usize>(entries: [AgentId; N]) -> PinningSnapshotHandle {
    PinningSnapshotHandle::from_snapshot(Arc::new(BTreeSet::from(entries)))
}

fn make_verifier_state(
    expected_peers: PinningSnapshotHandle,
    pair_request_tx: broadcast::Sender<PairRequest>,
) -> PeerVerifierState {
    PeerVerifierState {
        expected_peers,
        pair_request_tx,
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    }
}

fn make_test_verifier() -> PqcServerCertVerifier {
    let (pair_request_tx, _) = broadcast::channel(8);
    PqcServerCertVerifier {
        state: make_verifier_state(pin_set([]), pair_request_tx),
    }
}

fn make_test_client_verifier() -> PqcClientCertVerifier {
    let (pair_request_tx, _) = broadcast::channel(8);
    PqcClientCertVerifier {
        state: make_verifier_state(pin_set([]), pair_request_tx),
        roots: vec![],
    }
}

#[test]
fn cert_pubkey_extraction_matches_identity() {
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");

    let extracted = extract_mldsa65_pubkey_from_cert_der(&cert.cert_der).expect("extract pubkey");
    assert_eq!(&extracted, identity.public_key_bytes());
    assert_eq!(
        &AgentId::from_mldsa65_pubkey(&extracted).expect("derive id"),
        identity.agent_id()
    );
}

#[test]
fn verifier_supported_schemes_are_mldsa65_only() {
    ensure_crypto_provider();
    let server_verifier = make_test_verifier();
    let client_verifier = make_test_client_verifier();

    assert_eq!(
        server_verifier.supported_verify_schemes(),
        vec![SignatureScheme::ML_DSA_65]
    );
    assert_eq!(
        client_verifier.supported_verify_schemes(),
        vec![SignatureScheme::ML_DSA_65]
    );
}

#[test]
fn pqc_provider_restricts_kx_and_signature_verification_to_pure_pqc() {
    let provider = pqc_crypto_provider();
    let kx_names: Vec<NamedGroup> = provider.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(kx_names, vec![NamedGroup::MLKEM768]);
    assert_eq!(
        provider
            .signature_verification_algorithms
            .supported_schemes(),
        vec![SignatureScheme::ML_DSA_65]
    );
}

#[test]
fn cert_pubkey_extraction_rejects_trailing_bytes_and_noncanonical_spki() {
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");

    let mut with_trailing = cert.cert_der.clone();
    with_trailing.push(0x00);
    let err = extract_mldsa65_pubkey_from_cert_der(&with_trailing)
        .expect_err("trailing DER bytes must be rejected");
    assert!(err.to_string().contains("trailing"), "err={err}");

    // Mutate the BIT STRING unused-bits byte from 0x00 to 0x01.
    let mut mutated_bits = cert.cert_der.clone();
    let spki_pos = mutated_bits
        .windows(MLDSA65_SPKI_PREFIX.len())
        .position(|w| w == MLDSA65_SPKI_PREFIX)
        .expect("locate ML-DSA-65 SPKI prefix in cert DER");
    mutated_bits[spki_pos + MLDSA65_SPKI_PREFIX.len() - 1] = 0x01;
    let err = extract_mldsa65_pubkey_from_cert_der(&mutated_bits)
        .expect_err("non-zero BIT STRING unused bits must be rejected");
    assert!(err.to_string().contains("ML-DSA-65"), "err={err}");

    // Mutate the OID's final arc (0x12 -> 0x11, i.e. ML-DSA-44 OID) and confirm rejection.
    let mut mutated_oid = cert.cert_der.clone();
    mutated_oid[spki_pos + 16] = 0x11;
    let err = extract_mldsa65_pubkey_from_cert_der(&mutated_oid)
        .expect_err("wrong SPKI OID must be rejected");
    assert!(err.to_string().contains("ML-DSA-65"), "err={err}");
}

#[test]
fn pair_request_limiter_caps_entries_and_blocks_key_rotation_floods() {
    let mut limiter = PairRequestLimiter::default();
    let t0 = Instant::now();
    let make_id = |i: usize| {
        let mut key = [0u8; MLDSA65_PUBKEY_LEN];
        key[..8].copy_from_slice(&(i as u64).to_be_bytes());
        AgentId::from_mldsa65_pubkey(&key).unwrap()
    };
    for i in 0..MAX_PAIR_REQUEST_SEEN {
        assert!(limiter.admit(&make_id(i), t0));
    }
    assert_eq!(limiter.entries.len(), MAX_PAIR_REQUEST_SEEN);
    for i in MAX_PAIR_REQUEST_SEEN..(MAX_PAIR_REQUEST_SEEN + 64) {
        assert!(
            !limiter.admit(&make_id(i), t0 + Duration::from_secs(1)),
            "key-rotation flood inside window must be rate-limited"
        );
    }
    assert_eq!(limiter.entries.len(), MAX_PAIR_REQUEST_SEEN);
    let after = make_id(MAX_PAIR_REQUEST_SEEN + 99);
    assert!(limiter.admit(&after, t0 + PAIR_REQUEST_LOG_WINDOW));
    assert_eq!(limiter.entries.len(), 1);
}

#[test]
fn server_verifier_rejects_unknown_peer() {
    ensure_crypto_provider();
    let verifier = make_test_verifier();
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");
    let cert_der = CertificateDer::from(cert.cert_der);
    let server_name = ServerName::try_from(identity.agent_id().as_str()).unwrap();

    let result = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    assert!(result.is_err(), "unknown peer must be rejected");
    assert!(
        format!("{}", result.unwrap_err()).contains("not enrolled"),
        "error should mention missing enrollment"
    );
}

#[test]
fn server_verifier_accepts_known_peer() {
    ensure_crypto_provider();
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");

    let verifier = PqcServerCertVerifier {
        state: make_verifier_state(
            pin_set([identity.agent_id().clone()]),
            broadcast::channel(8).0,
        ),
    };
    let cert_der = CertificateDer::from(cert.cert_der);
    let server_name = ServerName::try_from(identity.agent_id().as_str()).unwrap();

    let result = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    assert!(result.is_ok(), "known peer must be accepted");
}

#[test]
fn server_verifier_accepts_uppercase_expected_agent_id() {
    ensure_crypto_provider();
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");

    let uppercase_id = identity.agent_id().to_ascii_uppercase();
    let verifier = PqcServerCertVerifier {
        state: make_verifier_state(
            pin_set([identity.agent_id().clone()]),
            broadcast::channel(8).0,
        ),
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
fn server_verifier_rejects_mismatched_sni_agent_id() {
    ensure_crypto_provider();
    let (_dir_a, id_a) = gen_identity();
    let (_dir_b, id_b) = gen_identity();
    let cert_a = id_a.make_quic_certificate().expect("cert");

    let verifier = PqcServerCertVerifier {
        state: make_verifier_state(pin_set([id_b.agent_id().clone()]), broadcast::channel(8).0),
    };
    let cert_der = CertificateDer::from(cert_a.cert_der);
    let server_name = ServerName::try_from(id_b.agent_id().as_str()).unwrap();

    let result = verifier.verify_server_cert(
        &cert_der,
        &[],
        &server_name,
        &[],
        rustls::pki_types::UnixTime::now(),
    );
    assert!(result.is_err(), "cert presented for wrong SNI must fail");
    assert!(format!("{}", result.unwrap_err()).contains("does not match"));
}

#[test]
fn client_verifier_rejects_unknown_peer() {
    ensure_crypto_provider();
    let verifier = make_test_client_verifier();
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");
    let cert_der = CertificateDer::from(cert.cert_der);

    let result = verifier.verify_client_cert(&cert_der, &[], rustls::pki_types::UnixTime::now());
    assert!(result.is_err(), "unknown client must be rejected");
}

#[test]
fn client_verifier_accepts_known_peer() {
    ensure_crypto_provider();
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");

    let verifier = PqcClientCertVerifier {
        state: make_verifier_state(
            pin_set([identity.agent_id().clone()]),
            broadcast::channel(8).0,
        ),
        roots: vec![],
    };
    let cert_der = CertificateDer::from(cert.cert_der);

    let result = verifier.verify_client_cert(&cert_der, &[], rustls::pki_types::UnixTime::now());
    assert!(result.is_ok(), "enrolled client must be accepted");
}

#[test]
fn unknown_peer_pair_request_is_rate_limited_and_emits_none_addr() {
    ensure_crypto_provider();
    let (_dir, identity) = gen_identity();
    let cert = identity.make_quic_certificate().expect("cert");
    let cert_der = CertificateDer::from(cert.cert_der);
    let server_name = ServerName::try_from(identity.agent_id().as_str()).unwrap();

    let (pair_request_tx, mut pair_request_rx) = broadcast::channel(8);
    let verifier = PqcServerCertVerifier {
        state: make_verifier_state(pin_set([]), pair_request_tx),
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
    assert_eq!(&first.agent_id, identity.agent_id());
    assert_eq!(first.addr, None);
    assert!(pair_request_rx.try_recv().is_err());
}

fn drive_tls13_handshake(
    client_provider: Arc<CryptoProvider>,
    server_provider: Arc<CryptoProvider>,
) -> std::result::Result<Option<NamedGroup>, rustls::Error> {
    let (_dir_c, id_c) = gen_identity();
    let (_dir_s, id_s) = gen_identity();
    let cert_c = id_c.make_quic_certificate().expect("client cert");
    let cert_s = id_s.make_quic_certificate().expect("server cert");

    let key_c = build_mldsa65_certified_key(&cert_c).expect("client key");
    let key_s = build_mldsa65_certified_key(&cert_s).expect("server key");

    let server_verifier = PqcClientCertVerifier {
        state: make_verifier_state(pin_set([id_c.agent_id().clone()]), broadcast::channel(8).0),
        roots: vec![extract_subject_dn(&cert_s.cert_der).expect("dn")],
    };
    let client_verifier = PqcServerCertVerifier {
        state: make_verifier_state(pin_set([id_s.agent_id().clone()]), broadcast::channel(8).0),
    };

    let server_cfg = rustls::ServerConfig::builder_with_provider(server_provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(Arc::new(server_verifier))
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(key_s)));

    let client_cfg = rustls::ClientConfig::builder_with_provider(client_provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(client_verifier))
        .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(key_c)));

    let sni = ServerName::try_from(id_s.agent_id().as_str().to_string()).unwrap();
    let mut client = rustls::ClientConnection::new(Arc::new(client_cfg), sni).unwrap();
    let mut server = rustls::ServerConnection::new(Arc::new(server_cfg)).unwrap();

    let mut c2s = Vec::new();
    let mut s2c = Vec::new();
    for _ in 0..32 {
        c2s.clear();
        while client.wants_write() {
            client.write_tls(&mut c2s).unwrap();
        }
        let mut c2s_slice = c2s.as_slice();
        while !c2s_slice.is_empty() {
            server.read_tls(&mut c2s_slice).unwrap();
            server.process_new_packets()?;
        }
        s2c.clear();
        while server.wants_write() {
            server.write_tls(&mut s2c).unwrap();
        }
        let mut s2c_slice = s2c.as_slice();
        while !s2c_slice.is_empty() {
            client.read_tls(&mut s2c_slice).unwrap();
            client.process_new_packets()?;
        }
        if !client.is_handshaking() && !server.is_handshaking() {
            break;
        }
    }

    assert!(!client.is_handshaking());
    assert!(!server.is_handshaking());

    client.writer().write_all(b"ping-pqc").unwrap();
    c2s.clear();
    client.write_tls(&mut c2s).unwrap();
    server.read_tls(&mut c2s.as_slice()).unwrap();
    server.process_new_packets()?;
    let mut buf = [0u8; 8];
    server.reader().read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ping-pqc");

    Ok(server.negotiated_key_exchange_group().map(|g| g.name()))
}

#[test]
fn mtls13_pure_pqc_negotiates_mlkem768_and_mldsa65_and_rejects_classical_kx() {
    let pqc = pqc_crypto_provider();
    let negotiated = drive_tls13_handshake(pqc.clone(), pqc.clone())
        .expect("pure PQC mTLS 1.3 handshake must succeed");
    assert_eq!(negotiated, Some(NamedGroup::MLKEM768));

    let mut classical = rustls::crypto::aws_lc_rs::default_provider();
    classical.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
    let classical = Arc::new(classical);

    assert!(
        drive_tls13_handshake(classical.clone(), pqc.clone()).is_err(),
        "pure PQC server must reject classical X25519 client"
    );
    assert!(
        drive_tls13_handshake(pqc, classical).is_err(),
        "pure PQC client must reject classical X25519 server"
    );
}
