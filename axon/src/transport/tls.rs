use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::DistinguishedName;
use rustls::client::danger::{ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use tokio::sync::broadcast;
use tracing::debug;

use crate::identity::{
    QuicCertificate, extract_mldsa65_pubkey_from_cert_der,
    extract_subject_dn_from_cert_der as extract_subject_dn,
};
use crate::message::{AgentId, Envelope};
use crate::peer_directory::PinningSnapshotHandle;
use crate::transport::PairRequest;

static CRYPTO_PROVIDER: OnceLock<()> = OnceLock::new();

/// Pure post-quantum TLS 1.3 signature verification table containing ONLY
/// RFC 9881 / FIPS 204 `ML-DSA-65` (`0x0905`) backed by `aws-lc-rs`.
static MLDSA65_VERIFY_ALGS: WebPkiSupportedAlgorithms = WebPkiSupportedAlgorithms {
    all: &[webpki::aws_lc_rs::ML_DSA_65],
    mapping: &[(
        rustls::SignatureScheme::ML_DSA_65,
        &[webpki::aws_lc_rs::ML_DSA_65],
    )],
};

/// Build an `aws-lc-rs`-backed TLS 1.3 [`CryptoProvider`] strictly enforcing
/// pure post-quantum `ML-KEM-768` (`0x0201`, FIPS 203) key exchange and
/// `ML-DSA-65` (`0x0905`, FIPS 204) signature verification with no classical
/// fallback.
pub(crate) fn pqc_crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::MLKEM768];
    provider.signature_verification_algorithms = MLDSA65_VERIFY_ALGS;
    Arc::new(provider)
}

fn ensure_crypto_provider() {
    CRYPTO_PROVIDER.get_or_init(|| {
        Arc::unwrap_or_clone(pqc_crypto_provider())
            .install_default()
            .ok();
    });
}

pub(crate) fn build_mldsa65_certified_key(cert: &QuicCertificate) -> Result<Arc<CertifiedKey>> {
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_der.as_slice()));
    let signing_key = rustls::crypto::aws_lc_rs::sign::any_supported_type(&key_der)
        .map_err(|err| anyhow!("failed loading ML-DSA-65 TLS signing key: {err}"))?;
    Ok(Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(cert.cert_der.clone())],
        signing_key,
    )))
}

pub(crate) fn build_endpoint(
    bind_addr: SocketAddr,
    cert: &QuicCertificate,
    expected_peers: PinningSnapshotHandle,
    keepalive: Duration,
    idle_timeout: Duration,
) -> Result<(
    quinn::Endpoint,
    broadcast::Sender<Arc<Envelope>>,
    broadcast::Sender<PairRequest>,
)> {
    ensure_crypto_provider();
    let provider = pqc_crypto_provider();
    let certified_key = build_mldsa65_certified_key(cert)?;

    let (pair_request_tx, _) = broadcast::channel(512);
    let verifier_state = PeerVerifierState {
        expected_peers,
        pair_request_tx: pair_request_tx.clone(),
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };

    let roots = vec![
        extract_subject_dn(&cert.cert_der)
            .context("failed to extract ML-DSA-65 certificate subject for mTLS")?,
    ];

    let mtls_verifier = PqcClientCertVerifier {
        state: verifier_state.clone(),
        roots,
    };

    let mut rustls_server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("failed to configure TLS 1.3 server protocol version")?
        .with_client_cert_verifier(Arc::new(mtls_verifier))
        .with_cert_resolver(Arc::new(SingleCertAndKey::from(certified_key.clone())));
    rustls_server.alpn_protocols = vec![b"axon/2".to_vec()];
    rustls_server.max_early_data_size = 0;

    let quic_server_config = QuicServerConfig::try_from(rustls_server)
        .context("failed to build QUIC server config from rustls")?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_config));

    let transport_config = build_transport_config(keepalive, idle_timeout);
    server_config.transport = transport_config.clone();

    let mut endpoint = quinn::Endpoint::server(server_config, bind_addr)
        .with_context(|| format!("failed to bind QUIC endpoint on {bind_addr}"))?;

    let client_config =
        build_client_config(provider, certified_key, verifier_state, transport_config)?;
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

fn build_client_config(
    provider: Arc<CryptoProvider>,
    certified_key: Arc<CertifiedKey>,
    verifier_state: PeerVerifierState,
    transport_config: Arc<quinn::TransportConfig>,
) -> Result<quinn::ClientConfig> {
    let mut rustls_client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("failed to configure TLS 1.3 client")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PqcServerCertVerifier {
            state: verifier_state,
        }))
        .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(certified_key)));
    rustls_client.alpn_protocols = vec![b"axon/2".to_vec()];
    rustls_client.enable_early_data = false;

    let quic_client_config =
        QuicClientConfig::try_from(rustls_client).context("failed to build QUIC client config")?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_client_config));
    client_config.transport_config(transport_config);
    Ok(client_config)
}

// ---------------------------------------------------------------------------
// TLS verifiers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PeerVerifierState {
    expected_peers: PinningSnapshotHandle,
    pair_request_tx: broadcast::Sender<PairRequest>,
    pair_request_seen: Arc<Mutex<PairRequestLimiter>>,
}

impl PeerVerifierState {
    fn check_enrolled_pin(
        &self,
        role: &str,
        agent_id: &AgentId,
    ) -> std::result::Result<(), rustls::Error> {
        // Release the pinning snapshot read lock immediately after lookup so
        // rate-limiting and broadcast never block enrollment/revocation writes.
        let enrolled = {
            let expected = self.expected_peers.read().map_err(|_| {
                rustls::Error::General("expected peer table lock poisoned".to_string())
            })?;
            expected.contains(agent_id)
        };
        if enrolled {
            Ok(())
        } else {
            maybe_emit_pair_request(&self.pair_request_tx, &self.pair_request_seen, agent_id);
            Err(rustls::Error::General(format!(
                "rejecting unknown {role} peer {agent_id}: not enrolled. \
                 Inspect candidates and run `axon connect <agent_id-or-token>` before retrying."
            )))
        }
    }
}

/// Strict pure post-quantum server certificate verifier (`axon/2`): accepts
/// ONLY RFC 9881 ML-DSA-65 certificates pinned by 256-bit `pq1.*` Agent ID.
#[derive(Debug)]
struct PqcServerCertVerifier {
    state: PeerVerifierState,
}

/// Strict pure post-quantum client certificate verifier (`axon/2`): accepts
/// ONLY RFC 9881 ML-DSA-65 certificates pinned by 256-bit `pq1.*` Agent ID.
#[derive(Debug)]
struct PqcClientCertVerifier {
    state: PeerVerifierState,
    roots: Vec<DistinguishedName>,
}

const PAIR_REQUEST_LOG_WINDOW: Duration = Duration::from_secs(30);
/// Hard cap on tracked unknown peer IDs for pairing-hint rate limiting.
/// Evicts oldest in O(1) so unauthenticated floods cannot grow memory or
/// drive O(N^2) scans inside synchronous TLS verifier callbacks.
const MAX_PAIR_REQUEST_SEEN: usize = 256;

#[derive(Debug, Default)]
struct PairRequestLimiter {
    entries: HashMap<AgentId, Instant>,
    order: VecDeque<AgentId>,
}

impl PairRequestLimiter {
    fn admit(&mut self, agent_id: &AgentId, now: Instant) -> bool {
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
        self.entries.insert(agent_id.clone(), now);
        self.order.push_back(agent_id.clone());
        true
    }
}

fn maybe_emit_pair_request(
    tx: &broadcast::Sender<PairRequest>,
    seen: &Mutex<PairRequestLimiter>,
    agent_id: &AgentId,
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
            agent_id: agent_id.clone(),
            addr: None,
        });
    }
}

fn verify_mldsa65_tls13_signature(
    message: &[u8],
    cert: &CertificateDer<'_>,
    dss: &rustls::DigitallySignedStruct,
) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
    if dss.scheme != rustls::SignatureScheme::ML_DSA_65 {
        return Err(rustls::Error::General(
            "only ML-DSA-65 TLS 1.3 signatures are accepted".to_string(),
        ));
    }
    rustls::crypto::verify_tls13_signature(message, cert, dss, &MLDSA65_VERIFY_ALGS)
}

impl ServerCertVerifier for PqcServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let expected_raw = server_name.to_str();
        let expected_agent_id = AgentId::parse(&expected_raw).map_err(|_| {
            rustls::Error::General(format!(
                "invalid expected server agent_id in SNI: {expected_raw}"
            ))
        })?;
        let pubkey = extract_mldsa65_pubkey_from_cert_der(end_entity.as_ref()).map_err(|err| {
            rustls::Error::General(format!("failed parsing ML-DSA-65 server cert: {err}"))
        })?;
        let derived = AgentId::from_mldsa65_pubkey(&pubkey)
            .map_err(|err| rustls::Error::General(format!("failed deriving pq1 id: {err}")))?;
        if derived != expected_agent_id {
            return Err(rustls::Error::General(
                "server cert public key does not match expected pq1 agent_id".to_string(),
            ));
        }
        self.state
            .check_enrolled_pin("server", &expected_agent_id)?;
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
        verify_mldsa65_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ML_DSA_65]
    }
}

impl ClientCertVerifier for PqcClientCertVerifier {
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
        let pubkey = extract_mldsa65_pubkey_from_cert_der(end_entity.as_ref()).map_err(|err| {
            rustls::Error::General(format!("failed parsing ML-DSA-65 client cert: {err}"))
        })?;
        let agent_id = AgentId::from_mldsa65_pubkey(&pubkey)
            .map_err(|err| rustls::Error::General(format!("failed deriving pq1 id: {err}")))?;
        self.state.check_enrolled_pin("client", &agent_id)?;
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
        verify_mldsa65_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![rustls::SignatureScheme::ML_DSA_65]
    }
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
