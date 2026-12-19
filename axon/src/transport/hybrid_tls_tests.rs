use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;

use rustls::client::danger::{ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::SingleCertAndKey;
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, DistinguishedName, Error, NamedGroup,
    ServerConfig, ServerConnection, SignatureScheme,
};
use tempfile::tempdir;

use super::*;
use crate::config::{AxonPaths, CryptoPolicy};
use crate::identity::{
    HYBRID_SPKI_PREFIX, Identity, extract_hybrid_pubkey_from_cert_der,
    extract_subject_dn_from_cert_der,
};
use crate::message::AgentId;
use crate::transport::pqc_kx;

#[derive(Debug)]
struct PinnedHybridVerifier {
    allowed_pq_ids: BTreeSet<String>,
    roots: Vec<DistinguishedName>,
}

impl PinnedHybridVerifier {
    fn check_cert(
        &self,
        cert: &CertificateDer<'_>,
        expected_id: Option<&str>,
    ) -> Result<String, Error> {
        let pubkeys = extract_hybrid_pubkey_from_cert_der(cert.as_ref())
            .map_err(|err| Error::General(format!("failed parsing hybrid cert: {err}")))?;
        let derived = AgentId::from_hybrid_pubkey_bytes(&pubkeys.ed25519, &pubkeys.mldsa65)
            .map_err(|err| Error::General(format!("failed deriving pq1 agent_id: {err}")))?
            .to_string();
        if let Some(expected) = expected_id
            && derived != expected
        {
            return Err(Error::General("hybrid cert agent_id mismatch".into()));
        }
        if !self.allowed_pq_ids.contains(&derived) {
            return Err(Error::General(format!(
                "hybrid peer {derived} not in pinned set"
            )));
        }
        Ok(derived)
    }
}

impl ServerCertVerifier for PinnedHybridVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let expected = AgentId::parse(&server_name.to_str())
            .map_err(|err| Error::General(format!("invalid SNI: {err}")))?
            .to_string();
        self.check_cert(end_entity, Some(&expected))?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 disabled".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_hybrid_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![HYBRID_ED25519_MLDSA65_SCHEME]
    }
}

impl ClientCertVerifier for PinnedHybridVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.roots
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: rustls::pki_types::UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.check_cert(end_entity, None)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.2 disabled".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_hybrid_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![HYBRID_ED25519_MLDSA65_SCHEME]
    }
}

#[test]
fn hybrid_signature_roundtrip_rejects_tampering_in_either_component() {
    let dir = tempdir().expect("tempdir");
    let identity = Identity::load_or_generate(&AxonPaths::from_root(dir.path().to_path_buf()))
        .expect("identity");
    let cert = identity
        .make_hybrid_quic_certificate()
        .expect("hybrid cert");
    let cert_der = CertificateDer::from(cert.cert_der.clone());

    let sk = HybridSigningKey::from_cert(&cert);
    assert!(
        sk.choose_scheme(&[SignatureScheme::ED25519]).is_none(),
        "hybrid key must refuse non-hybrid signature schemes"
    );
    let signer = sk
        .choose_scheme(&[HYBRID_ED25519_MLDSA65_SCHEME])
        .expect("choose hybrid scheme");
    let message = b"tls13-transcript-hash-test-vector";
    let sig = signer.sign(message).expect("composite sign");
    assert_eq!(sig.len(), HYBRID_SIG_LEN);

    verify_hybrid_signature_parts(HYBRID_ED25519_MLDSA65_SCHEME, &sig, message, &cert_der)
        .expect("valid composite signature must verify");

    // Flip 1 bit in Ed25519 signature component -> must fail.
    let mut bad_ed = sig.clone();
    bad_ed[0] ^= 0x01;
    assert!(
        verify_hybrid_signature_parts(HYBRID_ED25519_MLDSA65_SCHEME, &bad_ed, message, &cert_der)
            .is_err(),
        "tampered Ed25519 component must fail verification"
    );

    // Flip 1 bit in ML-DSA-65 signature component -> must fail.
    let mut bad_mldsa = sig.clone();
    bad_mldsa[ED25519_SIG_LEN + 10] ^= 0x80;
    assert!(
        verify_hybrid_signature_parts(
            HYBRID_ED25519_MLDSA65_SCHEME,
            &bad_mldsa,
            message,
            &cert_der,
        )
        .is_err(),
        "tampered ML-DSA-65 component must fail verification"
    );

    // Wrong message -> must fail.
    assert!(
        verify_hybrid_signature_parts(
            HYBRID_ED25519_MLDSA65_SCHEME,
            &sig,
            b"wrong-transcript",
            &cert_der,
        )
        .is_err()
    );

    // Wrong scheme tag -> must fail.
    assert!(
        verify_hybrid_signature_parts(SignatureScheme::ED25519, &sig, message, &cert_der).is_err()
    );
}

#[test]
fn hybrid_cert_spki_extraction_rejects_trailing_der_and_noncanonical_spki() {
    let dir = tempdir().expect("tempdir");
    let identity = Identity::load_or_generate(&AxonPaths::from_root(dir.path().to_path_buf()))
        .expect("identity");
    let cert = identity
        .make_hybrid_quic_certificate()
        .expect("hybrid cert");

    let extracted = extract_hybrid_pubkey_from_cert_der(&cert.cert_der).expect("extract hybrid");
    assert_eq!(extracted.ed25519, identity.public_key_bytes());
    assert_eq!(&extracted.mldsa65, identity.mldsa65_public_key_bytes());

    let mut with_trailing = cert.cert_der.clone();
    with_trailing.push(0x00);
    assert!(extract_hybrid_pubkey_from_cert_der(&with_trailing).is_err());

    let mut mutated = cert.cert_der.clone();
    let pos = mutated
        .windows(HYBRID_SPKI_PREFIX.len())
        .position(|w| w == HYBRID_SPKI_PREFIX)
        .expect("locate composite SPKI prefix");
    mutated[pos + HYBRID_SPKI_PREFIX.len() - 1] = 0x01; // non-zero unused bits
    assert!(extract_hybrid_pubkey_from_cert_der(&mutated).is_err());
}

#[test]
fn mtls13_full_pqc_handshake_negotiates_x25519_mlkem768_and_composite_ed25519_mldsa65() {
    let dir_a = tempdir().expect("tempdir a");
    let dir_b = tempdir().expect("tempdir b");
    let id_a = Identity::load_or_generate(&AxonPaths::from_root(dir_a.path().to_path_buf()))
        .expect("id_a");
    let id_b = Identity::load_or_generate(&AxonPaths::from_root(dir_b.path().to_path_buf()))
        .expect("id_b");
    let cert_a = id_a.make_hybrid_quic_certificate().expect("cert_a");
    let cert_b = id_b.make_hybrid_quic_certificate().expect("cert_b");

    let server_verifier = Arc::new(PinnedHybridVerifier {
        allowed_pq_ids: BTreeSet::from([id_a.pq_agent_id().to_string()]),
        roots: vec![extract_subject_dn_from_cert_der(&cert_b.cert_der).expect("dn")],
    });
    let client_verifier = Arc::new(PinnedHybridVerifier {
        allowed_pq_ids: BTreeSet::from([id_b.pq_agent_id().to_string()]),
        roots: vec![],
    });

    let provider = pqc_kx::crypto_provider(CryptoPolicy::PqcOnly);
    let server_cfg = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .with_client_cert_verifier(server_verifier)
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(
            build_hybrid_certified_key(&cert_b),
        )));
    let client_cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .dangerous()
        .with_custom_certificate_verifier(client_verifier)
        .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(
            build_hybrid_certified_key(&cert_a),
        )));

    let sni = ServerName::try_from(id_b.pq_agent_id().to_string())
        .expect("pq1.<52b32> must be a valid DNS SNI label");
    let mut client = ClientConnection::new(Arc::new(client_cfg), sni).expect("client conn");
    let mut server = ServerConnection::new(Arc::new(server_cfg)).expect("server conn");

    let mut buf = Vec::new();
    for step in 0..64 {
        if !client.is_handshaking() && !server.is_handshaking() {
            break;
        }
        let mut progressed = false;
        while client.wants_write() {
            buf.clear();
            client.write_tls(&mut buf).expect("client write");
            if !buf.is_empty() {
                progressed = true;
                let mut slice = io::Cursor::new(&buf);
                while (slice.position() as usize) < buf.len() {
                    server.read_tls(&mut slice).expect("server read");
                    server.process_new_packets().expect("server process");
                }
            }
        }
        while server.wants_write() {
            buf.clear();
            server.write_tls(&mut buf).expect("server write");
            if !buf.is_empty() {
                progressed = true;
                let mut slice = io::Cursor::new(&buf);
                while (slice.position() as usize) < buf.len() {
                    client.read_tls(&mut slice).expect("client read");
                    client.process_new_packets().expect("client process");
                }
            }
        }
        assert!(
            progressed,
            "handshake stalled at step {step}: client_hs={} server_hs={}",
            client.is_handshaking(),
            server.is_handshaking()
        );
    }
    assert!(!client.is_handshaking() && !server.is_handshaking());

    assert_eq!(
        client.negotiated_key_exchange_group().map(|g| g.name()),
        Some(NamedGroup::X25519MLKEM768)
    );
    assert_eq!(
        server.negotiated_key_exchange_group().map(|g| g.name()),
        Some(NamedGroup::X25519MLKEM768)
    );
    assert!(server.peer_certificates().is_some());
    assert!(client.peer_certificates().is_some());
}
