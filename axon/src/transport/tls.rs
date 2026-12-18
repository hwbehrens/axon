use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::DistinguishedName;
use rustls::client::danger::{ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use tokio::sync::broadcast;
use tracing::debug;
use webpki::{EndEntityCert, Error as WebpkiError};

use crate::identity::QuicCertificate;
use crate::message::{AgentId, Envelope};
use crate::peer_directory::PinningSnapshotHandle;
use crate::transport::PairRequest;

static CRYPTO_PROVIDER: OnceLock<()> = OnceLock::new();

fn ensure_crypto_provider() {
    CRYPTO_PROVIDER.get_or_init(|| {
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
    });
}

fn canonicalize_agent_id(input: &str) -> Option<String> {
    AgentId::parse(input).ok().map(|id| id.to_string())
}

pub(crate) fn build_endpoint(
    bind_addr: SocketAddr,
    cert: &QuicCertificate,
    expected_pubkeys: PinningSnapshotHandle,
    keepalive: Duration,
    idle_timeout: Duration,
) -> Result<(
    quinn::Endpoint,
    broadcast::Sender<Arc<Envelope>>,
    broadcast::Sender<PairRequest>,
)> {
    ensure_crypto_provider();

    let cert_chain = vec![CertificateDer::from(cert.cert_der.clone())];

    let (pair_request_tx, _) = broadcast::channel(512);
    let pair_request_seen = Arc::new(Mutex::new(PairRequestLimiter::default()));

    let subject_dn = extract_subject_dn_from_cert_der(&cert.cert_der)
        .context("failed to extract certificate subject for mTLS")?;
    let mtls_verifier = PeerClientCertVerifier {
        expected_pubkeys: expected_pubkeys.clone(),
        roots: vec![subject_dn],
        pair_request_tx: pair_request_tx.clone(),
        pair_request_seen: pair_request_seen.clone(),
    };

    // Construct each PrivatePkcs8KeyDer right when consumed by rustls so
    // earlier errors cannot drop an unconsumed DER copy.
    let mut rustls_server = rustls::ServerConfig::builder()
        .with_client_cert_verifier(Arc::new(mtls_verifier))
        .with_single_cert(
            cert_chain.clone(),
            PrivatePkcs8KeyDer::from(cert.key_der.as_slice().to_vec()).into(),
        )
        .context("failed to build rustls server config")?;
    rustls_server.alpn_protocols = vec![b"axon/1".to_vec()];
    rustls_server.max_early_data_size = 0;

    let quic_server_config = QuicServerConfig::try_from(rustls_server)
        .context("failed to build QUIC server config from rustls")?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_config));

    let transport_config = build_transport_config(keepalive, idle_timeout);
    server_config.transport = transport_config.clone();

    let mut endpoint = quinn::Endpoint::server(server_config, bind_addr)
        .with_context(|| format!("failed to bind QUIC endpoint on {bind_addr}"))?;

    let client_config = build_client_config(
        cert_chain,
        cert,
        expected_pubkeys,
        pair_request_tx.clone(),
        pair_request_seen,
        transport_config,
    )?;
    endpoint.set_default_client_config(client_config);

    let (inbound_tx, _) = broadcast::channel(512);
    Ok((endpoint, inbound_tx, pair_request_tx))
}

fn build_transport_config(
    keepalive: Duration,
    idle_timeout: Duration,
) -> Arc<quinn::TransportConfig> {
    let mut config = quinn::TransportConfig::default();
    config.keep_alive_interval(Some(keepalive));
    config.max_concurrent_bidi_streams(8u32.into());
    config.max_concurrent_uni_streams(16u32.into());
    if let Ok(idle) = quinn::IdleTimeout::try_from(idle_timeout) {
        config.max_idle_timeout(Some(idle));
    }
    Arc::new(config)
}

#[allow(clippy::too_many_arguments)]
fn build_client_config(
    cert_chain: Vec<CertificateDer<'static>>,
    cert: &QuicCertificate,
    expected_pubkeys: PinningSnapshotHandle,
    pair_request_tx: broadcast::Sender<PairRequest>,
    pair_request_seen: Arc<Mutex<PairRequestLimiter>>,
    transport_config: Arc<quinn::TransportConfig>,
) -> Result<quinn::ClientConfig> {
    let mut rustls_client = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PeerCertVerifier {
            expected_pubkeys,
            pair_request_tx,
            pair_request_seen,
        }))
        .with_client_auth_cert(
            cert_chain,
            PrivatePkcs8KeyDer::from(cert.key_der.as_slice().to_vec()).into(),
        )
        .context("failed to configure client mTLS certificate")?;
    rustls_client.alpn_protocols = vec![b"axon/1".to_vec()];
    rustls_client.enable_early_data = false;

    let quic_client_config = QuicClientConfig::try_from(rustls_client)
        .context("failed to build QUIC client config from rustls")?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_client_config));
    client_config.transport_config(transport_config);
    Ok(client_config)
}

// ---------------------------------------------------------------------------
// TLS verifiers
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct PeerCertVerifier {
    expected_pubkeys: PinningSnapshotHandle,
    pair_request_tx: broadcast::Sender<PairRequest>,
    pair_request_seen: Arc<Mutex<PairRequestLimiter>>,
}

#[derive(Debug)]
struct PeerClientCertVerifier {
    expected_pubkeys: PinningSnapshotHandle,
    roots: Vec<DistinguishedName>,
    pair_request_tx: broadcast::Sender<PairRequest>,
    pair_request_seen: Arc<Mutex<PairRequestLimiter>>,
}

const PAIR_REQUEST_LOG_WINDOW: Duration = Duration::from_secs(30);
/// Hard cap on tracked unknown peer IDs for pairing-hint rate limiting.
/// Evicts oldest in O(1) so unauthenticated floods cannot grow memory or
/// drive O(N^2) scans inside synchronous TLS verifier callbacks.
const MAX_PAIR_REQUEST_SEEN: usize = 256;

#[derive(Debug, Default)]
struct PairRequestLimiter {
    entries: HashMap<String, Instant>,
    order: VecDeque<String>,
}

impl PairRequestLimiter {
    fn admit(&mut self, agent_id: &str, now: Instant) -> bool {
        // Insertion timestamps are monotonically non-decreasing, so popping
        // expired entries from the front is amortized O(1).
        while let Some(oldest) = self.order.front() {
            let expired = self
                .entries
                .get(oldest)
                .is_none_or(|last| now.duration_since(*last) >= PAIR_REQUEST_LOG_WINDOW);
            if expired {
                let evicted = self.order.pop_front().expect("checked front");
                self.entries.remove(&evicted);
            } else {
                break;
            }
        }
        if self.entries.contains_key(agent_id) {
            return false;
        }
        // Fail closed when every slot is still unexpired: an attacker rotating
        // >= MAX_PAIR_REQUEST_SEEN synthetic certs inside the 30s window must
        // not evict unexpired entries to bypass pairing-hint rate limiting.
        if self.entries.len() >= MAX_PAIR_REQUEST_SEEN {
            return false;
        }
        self.entries.insert(agent_id.to_string(), now);
        self.order.push_back(agent_id.to_string());
        true
    }
}

fn maybe_emit_pair_request(
    tx: &broadcast::Sender<PairRequest>,
    seen: &Mutex<PairRequestLimiter>,
    agent_id: &str,
    pubkey: &str,
) {
    let should_emit = match seen.lock() {
        Ok(mut limiter) => limiter.admit(agent_id, Instant::now()),
        Err(_) => false,
    };

    if should_emit {
        debug!(
            agent_id = %agent_id,
            "rejected unknown peer during TLS verification; emitting pair_request event"
        );
        // Handshake-derived observations intentionally carry `addr: None`:
        // inbound peer source ports are ephemeral UDP ports, not listen ports.
        let _ = tx.send(PairRequest {
            agent_id: agent_id.to_string(),
            pubkey: pubkey.to_string(),
            addr: None,
        });
    }
}

fn verify_ed25519_tls13_signature(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &rustls::DigitallySignedStruct,
) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
    if dss.scheme != rustls::SignatureScheme::ED25519 {
        return Err(rustls::Error::General(
            "only Ed25519 TLS 1.3 signatures are accepted".to_string(),
        ));
    }
    rustls::crypto::verify_tls13_signature(
        message,
        cert,
        dss,
        &rustls::crypto::ring::default_provider().signature_verification_algorithms,
    )
}

impl ServerCertVerifier for PeerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let expected_agent_id_raw = server_name.to_str();
        let expected_agent_id = canonicalize_agent_id(&expected_agent_id_raw).ok_or_else(|| {
            rustls::Error::General(format!(
                "invalid expected server agent_id in SNI: {expected_agent_id_raw}"
            ))
        })?;

        let cert_key =
            extract_ed25519_pubkey_from_cert_der(end_entity.as_ref()).map_err(|err| {
                rustls::Error::General(format!("failed parsing server cert key: {err}"))
            })?;
        let cert_key_b64 = STANDARD.encode(cert_key);
        let derived_agent_id = derive_agent_id_from_pubkey_bytes(&cert_key);

        if derived_agent_id != expected_agent_id {
            return Err(rustls::Error::General(
                "server cert public key does not match expected agent_id".to_string(),
            ));
        }

        // Release the pinning snapshot read lock immediately after lookup so
        // rate-limiting and broadcast never block enrollment/revocation writes.
        let expected_pubkey = {
            let expected = self.expected_pubkeys.read().map_err(|_| {
                rustls::Error::General("expected peer table lock poisoned".to_string())
            })?;
            expected.get(&expected_agent_id).cloned()
        };
        if let Some(expected_pubkey_b64) = expected_pubkey {
            if cert_key_b64 != expected_pubkey_b64 {
                return Err(rustls::Error::General(
                    "server cert public key mismatch against enrolled pin".to_string(),
                ));
            }
        } else {
            maybe_emit_pair_request(
                &self.pair_request_tx,
                &self.pair_request_seen,
                &expected_agent_id,
                &cert_key_b64,
            );
            return Err(rustls::Error::General(format!(
                "rejecting unknown server peer {expected_agent_id}: no enrolled public key. \
                 Inspect candidates and run `axon connect <agent_id-or-token>` before retrying."
            )));
        }

        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 not supported".to_string()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_ed25519_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }
}

impl ClientCertVerifier for PeerClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.roots
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        let cert_key =
            extract_ed25519_pubkey_from_cert_der(end_entity.as_ref()).map_err(|err| {
                rustls::Error::General(format!("failed parsing client cert key: {err}"))
            })?;
        let cert_pubkey_b64 = STANDARD.encode(cert_key);
        let agent_id = derive_agent_id_from_pubkey_bytes(&cert_key);

        // Release the pinning snapshot read lock before emitting hints.
        let expected_pubkey = {
            let expected = self.expected_pubkeys.read().map_err(|_| {
                rustls::Error::General("expected peer table lock poisoned".to_string())
            })?;
            expected.get(&agent_id).cloned()
        };
        if let Some(expected_pubkey_b64) = expected_pubkey {
            if cert_pubkey_b64 != expected_pubkey_b64 {
                return Err(rustls::Error::General(
                    "client cert public key does not match enrolled pin".to_string(),
                ));
            }
        } else {
            maybe_emit_pair_request(
                &self.pair_request_tx,
                &self.pair_request_seen,
                &agent_id,
                &cert_pubkey_b64,
            );
            return Err(rustls::Error::General(format!(
                "rejecting unknown client peer {agent_id}: no enrolled public key. \
                 Inspect candidates and run `axon connect <agent_id-or-token>` before retrying."
            )));
        }

        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 not supported".to_string()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        verify_ed25519_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ED25519]
    }
}

// ---------------------------------------------------------------------------
// Certificate helpers
// ---------------------------------------------------------------------------

/// Canonical RFC 8410 §4 DER prefix for an Ed25519 `SubjectPublicKeyInfo`:
/// OID `1.3.101.112` (id-Ed25519), absent algorithm parameters, 0 unused bits,
/// and a 32-byte raw public key (`12 + 32 = 44` bytes total).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, // SEQUENCE (42 bytes)
    0x30, 0x05, // SEQUENCE (5 bytes) AlgorithmIdentifier (no parameters)
    0x06, 0x03, 0x2b, 0x65, 0x70, // OID 1.3.101.112 (id-Ed25519)
    0x03, 0x21, 0x00, // BIT STRING (33 bytes: 0 unused bits + 32-byte key)
];

pub fn extract_ed25519_pubkey_from_cert_der(cert_der: &[u8]) -> Result<[u8; 32]> {
    let der = CertificateDer::from(cert_der);
    let cert = EndEntityCert::try_from(&der).map_err(|err| match err {
        WebpkiError::TrailingData(_) => {
            anyhow!("certificate DER contains unexpected trailing bytes")
        }
        other => anyhow!("failed to parse certificate DER: {other:?}"),
    })?;

    let spki = cert.subject_public_key_info();
    let spki_bytes = spki.as_ref();
    if spki_bytes.len() != ED25519_SPKI_PREFIX.len() + 32
        || !spki_bytes.starts_with(&ED25519_SPKI_PREFIX)
    {
        return Err(anyhow!(
            "unsupported or non-canonical certificate SPKI; expected RFC 8410 Ed25519 (OID 1.3.101.112, absent parameters, 0 unused bits, 32-byte key)"
        ));
    }

    let mut out = [0u8; 32];
    out.copy_from_slice(&spki_bytes[ED25519_SPKI_PREFIX.len()..]);
    Ok(out)
}

fn extract_subject_dn_from_cert_der(cert_der: &[u8]) -> Result<DistinguishedName> {
    let der = CertificateDer::from(cert_der);
    let cert = EndEntityCert::try_from(&der)
        .map_err(|err| anyhow!("failed to parse certificate DER: {err:?}"))?;
    Ok(DistinguishedName::in_sequence(cert.subject()))
}

pub(crate) fn derive_agent_id_from_pubkey_bytes(pubkey: &[u8]) -> String {
    AgentId::from_pubkey_bytes(pubkey)
        .expect("certificate verifier requires a 32-byte Ed25519 public key")
        .to_string()
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
