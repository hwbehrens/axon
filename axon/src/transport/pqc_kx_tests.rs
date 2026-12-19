use std::io;
use std::sync::Arc;

use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, NamedGroup, ServerConfig, ServerConnection};
use tempfile::tempdir;

use super::*;
use crate::config::AxonPaths;
use crate::identity::Identity;

#[test]
fn x25519_mlkem768_roundtrip_matches_ietf_wire_lengths() {
    let client_kx = X25519MLKEM768_HYBRID.start().expect("client start");
    assert_eq!(client_kx.group(), NamedGroup::X25519MLKEM768);
    assert_eq!(
        client_kx.pub_key().len(),
        MLKEM768_ENCAP_LEN + X25519_LEN,
        "client share must be 1184 (ML-KEM-768 ek) + 32 (X25519 pk) = 1216 bytes"
    );
    let (component_group, component_share) = client_kx
        .hybrid_component()
        .expect("hybrid group exposes X25519 fallback component");
    assert_eq!(component_group, NamedGroup::X25519);
    assert_eq!(component_share.len(), X25519_LEN);

    let server = X25519MLKEM768_HYBRID
        .start_and_complete(client_kx.pub_key())
        .expect("server start_and_complete");
    assert_eq!(server.group, NamedGroup::X25519MLKEM768);
    assert_eq!(
        server.pub_key.len(),
        MLKEM768_CIPHERTEXT_LEN + X25519_LEN,
        "server share must be 1088 (ML-KEM-768 ct) + 32 (X25519 pk) = 1120 bytes"
    );
    assert_eq!(
        server.secret.secret_bytes().len(),
        64,
        "combined shared secret must be 32 (ML-KEM-768) + 32 (X25519) = 64 bytes"
    );

    let client_secret = client_kx
        .complete(&server.pub_key)
        .expect("client complete");
    assert_eq!(
        client_secret.secret_bytes(),
        server.secret.secret_bytes(),
        "client and server must derive identical hybrid shared secrets"
    );
}

#[test]
fn x25519_mlkem768_strict_disables_classical_fallback_component() {
    let client_kx = X25519MLKEM768_STRICT.start().expect("strict start");
    assert!(
        client_kx.hybrid_component().is_none(),
        "strict PQC group must not advertise a classical fallback share"
    );
    assert!(
        client_kx.complete_hybrid_component(&[0u8; 32]).is_err(),
        "strict PQC group must refuse classical component completion"
    );
}

#[test]
fn x25519_mlkem768_rejects_malformed_shares() {
    assert!(X25519MLKEM768_HYBRID.start_and_complete(&[]).is_err());
    assert!(
        X25519MLKEM768_HYBRID
            .start_and_complete(&[0u8; 1215])
            .is_err()
    );
    assert!(
        X25519MLKEM768_HYBRID
            .start_and_complete(&[0u8; 1217])
            .is_err()
    );

    // Non-canonical ML-KEM-768 encapsulation key (all 0xFF violates mod q=3329).
    let invalid_ek = vec![0xffu8; MLKEM768_ENCAP_LEN + X25519_LEN];
    assert!(
        X25519MLKEM768_HYBRID
            .start_and_complete(&invalid_ek)
            .is_err(),
        "non-canonical ML-KEM encapsulation keys must fail FIPS 203 validation"
    );

    let client_kx = X25519MLKEM768_HYBRID.start().expect("start");
    assert!(
        client_kx.complete(&[0u8; 1119]).is_err(),
        "truncated server share must fail"
    );
}

#[derive(Debug)]
struct AcceptAnyCertForKxTest;

impl rustls::client::danger::ServerCertVerifier for AcceptAnyCertForKxTest {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 disabled".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::ring::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }
}

fn drive_tls13_handshake(
    client_provider: Arc<CryptoProvider>,
    server_provider: Arc<CryptoProvider>,
) -> Result<NamedGroup, Error> {
    let dir = tempdir().expect("tempdir");
    let paths = AxonPaths::from_root(dir.path().to_path_buf());
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let cert = identity.make_quic_certificate().expect("cert");

    let server_cfg = ServerConfig::builder_with_provider(server_provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert.cert_der)],
            PrivatePkcs8KeyDer::from(cert.key_der.as_slice().to_vec()).into(),
        )
        .expect("server config");

    let client_cfg = ClientConfig::builder_with_provider(client_provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCertForKxTest))
        .with_no_client_auth();

    let mut client = ClientConnection::new(
        Arc::new(client_cfg),
        ServerName::try_from("localhost").unwrap(),
    )
    .expect("client conn");
    let mut server = ServerConnection::new(Arc::new(server_cfg)).expect("server conn");

    let mut buf = Vec::new();
    while client.is_handshaking() || server.is_handshaking() {
        buf.clear();
        client.write_tls(&mut buf).expect("client write");
        if !buf.is_empty() {
            let mut slice = io::Cursor::new(&buf);
            server.read_tls(&mut slice).expect("server read");
            server.process_new_packets()?;
        }
        buf.clear();
        server.write_tls(&mut buf).expect("server write");
        if !buf.is_empty() {
            let mut slice = io::Cursor::new(&buf);
            client.read_tls(&mut slice).expect("client read");
            client.process_new_packets()?;
        }
    }

    let client_group = client
        .negotiated_key_exchange_group()
        .expect("client negotiated kx")
        .name();
    let server_group = server
        .negotiated_key_exchange_group()
        .expect("server negotiated kx")
        .name();
    assert_eq!(client_group, server_group);
    Ok(client_group)
}

#[test]
fn tls13_negotiates_x25519_mlkem768_under_hybrid_and_pqc_only() {
    let group = drive_tls13_handshake(
        crypto_provider(CryptoPolicy::Hybrid),
        crypto_provider(CryptoPolicy::Hybrid),
    )
    .expect("hybrid <-> hybrid handshake");
    assert_eq!(group, NamedGroup::X25519MLKEM768);

    let group = drive_tls13_handshake(
        crypto_provider(CryptoPolicy::PqcOnly),
        crypto_provider(CryptoPolicy::PqcOnly),
    )
    .expect("pqc_only <-> pqc_only handshake");
    assert_eq!(group, NamedGroup::X25519MLKEM768);

    let group = drive_tls13_handshake(
        crypto_provider(CryptoPolicy::PqcOnly),
        crypto_provider(CryptoPolicy::Hybrid),
    )
    .expect("pqc_only <-> hybrid handshake");
    assert_eq!(group, NamedGroup::X25519MLKEM768);
}

#[test]
fn tls13_hybrid_falls_back_to_x25519_while_pqc_only_rejects_classical_peers() {
    let fallback = drive_tls13_handshake(
        crypto_provider(CryptoPolicy::Hybrid),
        classical_only_crypto_provider(),
    )
    .expect("hybrid client falls back to classical X25519 server");
    assert_eq!(fallback, NamedGroup::X25519);

    let fallback_rev = drive_tls13_handshake(
        classical_only_crypto_provider(),
        crypto_provider(CryptoPolicy::Hybrid),
    )
    .expect("hybrid server accepts classical X25519 client");
    assert_eq!(fallback_rev, NamedGroup::X25519);

    assert!(
        drive_tls13_handshake(
            crypto_provider(CryptoPolicy::PqcOnly),
            classical_only_crypto_provider(),
        )
        .is_err(),
        "pqc_only client MUST reject classical-only server"
    );
    assert!(
        drive_tls13_handshake(
            classical_only_crypto_provider(),
            crypto_provider(CryptoPolicy::PqcOnly),
        )
        .is_err(),
        "pqc_only server MUST reject classical-only client"
    );
}
