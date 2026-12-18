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
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::{CertifiedKey, SingleCertAndKey};
use tokio::sync::broadcast;
use tracing::debug;
use webpki::{EndEntityCert, Error as WebpkiError};

use crate::config::CryptoPolicy;
use crate::identity::{
    HybridQuicCertificate, QuicCertificate, extract_hybrid_pubkey_from_cert_der,
    extract_subject_dn_from_cert_der as extract_subject_dn,
};
use crate::message::{AgentId, Envelope};
use crate::peer_directory::PinningSnapshotHandle;
use crate::transport::PairRequest;

use super::hybrid_tls::{
    HYBRID_ED25519_MLDSA65_SCHEME, build_hybrid_certified_key, verify_hybrid_tls13_signature,
};
use super::pqc_kx;

static CRYPTO_PROVIDER: OnceLock<()> = OnceLock::new();

fn ensure_crypto_provider() {
    CRYPTO_PROVIDER.get_or_init(|| {
        Arc::unwrap_or_clone(pqc_kx::crypto_provider(CryptoPolicy::Hybrid))
            .install_default()
            .ok();
    });
}

fn canonicalize_agent_id(input: &str) -> Option<String> {
    AgentId::parse(input).ok().map(|id| id.to_string())
}

pub(crate) struct BuiltEndpoint {
    pub(crate) endpoint: quinn::Endpoint,
    pub(crate) hybrid_client_config: quinn::ClientConfig,
    pub(crate) legacy_client_config: Option<quinn::ClientConfig>,
    pub(crate) inbound_tx: broadcast::Sender<Arc<Envelope>>,
    pub(crate) pair_request_tx: broadcast::Sender<PairRequest>,
}

#[derive(Debug)]
struct DualCertResolver {
    hybrid: Arc<CertifiedKey>,
    legacy: Option<Arc<CertifiedKey>>,
}

impl ResolvesServerCert for DualCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if client_hello
            .signature_schemes()
            .contains(&HYBRID_ED25519_MLDSA65_SCHEME)
        {
            return Some(self.hybrid.clone());
        }
        self.legacy.clone()
    }
}

fn build_ed25519_certified_key(cert: &QuicCertificate) -> Result<Arc<CertifiedKey>> {
    let key_der = PrivatePkcs8KeyDer::from(cert.key_der.as_slice());
    let signing_key = rustls::crypto::ring::sign::any_eddsa_type(&key_der)
        .map_err(|err| anyhow!("failed loading Ed25519 TLS signing key: {err}"))?;
    Ok(Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(cert.cert_der.clone())],
        signing_key,
    )))
}

pub(crate) fn build_endpoint(
    bind_addr: SocketAddr,
    cert: &QuicCertificate,
    hybrid_cert: &HybridQuicCertificate,
    expected_pubkeys: PinningSnapshotHandle,
    keepalive: Duration,
    idle_timeout: Duration,
    crypto_policy: CryptoPolicy,
) -> Result<BuiltEndpoint> {
    ensure_crypto_provider();
    let server_provider = pqc_kx::crypto_provider(crypto_policy);
    let pqc_provider = pqc_kx::crypto_provider(CryptoPolicy::PqcOnly);

    let hybrid_key = build_hybrid_certified_key(hybrid_cert);
    let legacy_key = if crypto_policy == CryptoPolicy::Hybrid {
        Some(build_ed25519_certified_key(cert)?)
    } else {
        None
    };

    let (pair_request_tx, _) = broadcast::channel(512);
    let verifier_state = PeerVerifierState {
        expected_pubkeys,
        pair_request_tx: pair_request_tx.clone(),
        pair_request_seen: Arc::new(Mutex::new(PairRequestLimiter::default())),
    };

    let mut roots = vec![
        extract_subject_dn(&hybrid_cert.cert_der)
            .context("failed to extract hybrid certificate subject for mTLS")?,
    ];
    if crypto_policy == CryptoPolicy::Hybrid {
        roots.push(
            extract_subject_dn(&cert.cert_der)
                .context("failed to extract legacy certificate subject for mTLS")?,
        );
    }

    let mtls_verifier = PeerClientCertVerifier {
        state: verifier_state.clone(),
        roots,
        crypto_policy,
    };
    let server_resolver = Arc::new(DualCertResolver {
        hybrid: hybrid_key.clone(),
        legacy: legacy_key.clone(),
    });

    let mut rustls_server = rustls::ServerConfig::builder_with_provider(server_provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("failed to configure TLS 1.3 server protocol version")?
        .with_client_cert_verifier(Arc::new(mtls_verifier))
        .with_cert_resolver(server_resolver);
    rustls_server.alpn_protocols = match crypto_policy {
        CryptoPolicy::Hybrid => vec![b"axon/2".to_vec(), b"axon/1".to_vec()],
        CryptoPolicy::PqcOnly => vec![b"axon/2".to_vec()],
    };
    rustls_server.max_early_data_size = 0;

    let quic_server_config = QuicServerConfig::try_from(rustls_server)
        .context("failed to build QUIC server config from rustls")?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_server_config));

    let transport_config = build_transport_config(keepalive, idle_timeout);
    server_config.transport = transport_config.clone();

    let mut endpoint = quinn::Endpoint::server(server_config, bind_addr)
        .with_context(|| format!("failed to bind QUIC endpoint on {bind_addr}"))?;

    let hybrid_client_config = build_hybrid_client_config(
        pqc_provider,
        hybrid_key,
        verifier_state.clone(),
        transport_config.clone(),
    )?;
    let legacy_client_config = match legacy_key {
        Some(legacy_key) => Some(build_legacy_client_config(
            server_provider,
            legacy_key,
            verifier_state,
            transport_config,
        )?),
        None => None,
    };
    endpoint.set_default_client_config(hybrid_client_config.clone());

    let (inbound_tx, _) = broadcast::channel(512);
    Ok(BuiltEndpoint {
        endpoint,
        hybrid_client_config,
        legacy_client_config,
        inbound_tx,
        pair_request_tx,
    })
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

fn build_hybrid_client_config(
    provider: Arc<rustls::crypto::CryptoProvider>,
    hybrid_key: Arc<CertifiedKey>,
    verifier_state: PeerVerifierState,
    transport_config: Arc<quinn::TransportConfig>,
) -> Result<quinn::ClientConfig> {
    let mut rustls_client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("failed to configure TLS 1.3 hybrid client")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(HybridServerCertVerifier {
            state: verifier_state,
        }))
        .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(hybrid_key)));
    rustls_client.alpn_protocols = vec![b"axon/2".to_vec()];
    rustls_client.enable_early_data = false;

    let quic_client_config = QuicClientConfig::try_from(rustls_client)
        .context("failed to build hybrid QUIC client config")?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_client_config));
    client_config.transport_config(transport_config);
    Ok(client_config)
}

fn build_legacy_client_config(
    provider: Arc<rustls::crypto::CryptoProvider>,
    legacy_key: Arc<CertifiedKey>,
    verifier_state: PeerVerifierState,
    transport_config: Arc<quinn::TransportConfig>,
) -> Result<quinn::ClientConfig> {
    let mut rustls_client = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .context("failed to configure TLS 1.3 legacy client")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(PeerCertVerifier {
            state: verifier_state,
        }))
        .with_client_cert_resolver(Arc::new(SingleCertAndKey::from(legacy_key)));
    rustls_client.alpn_protocols = vec![b"axon/1".to_vec()];
    rustls_client.enable_early_data = false;

    let quic_client_config = QuicClientConfig::try_from(rustls_client)
        .context("failed to build legacy QUIC client config")?;
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_client_config));
    client_config.transport_config(transport_config);
    Ok(client_config)
}

// ---------------------------------------------------------------------------
// TLS verifiers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct PeerVerifierState {
    expected_pubkeys: PinningSnapshotHandle,
    pair_request_tx: broadcast::Sender<PairRequest>,
    pair_request_seen: Arc<Mutex<PairRequestLimiter>>,
}

impl PeerVerifierState {
    fn check_enrolled_pin(
        &self,
        role: &str,
        agent_id: &str,
        cert_pubkey_b64: &str,
        allow_fingerprint_only: bool,
    ) -> std::result::Result<(), rustls::Error> {
        // Release the pinning snapshot read lock immediately after lookup so
        // rate-limiting and broadcast never block enrollment/revocation writes.
        let expected_pubkey = {
            let expected = self.expected_pubkeys.read().map_err(|_| {
                rustls::Error::General("expected peer table lock poisoned".to_string())
            })?;
            expected.get(agent_id).cloned()
        };
        if let Some(expected_pubkey_b64) = expected_pubkey {
            if allow_fingerprint_only && expected_pubkey_b64.is_empty() {
                return Ok(());
            }
            if cert_pubkey_b64 != expected_pubkey_b64 {
                return Err(rustls::Error::General(format!(
                    "{role} cert public key mismatch against enrolled pin"
                )));
            }
            Ok(())
        } else {
            maybe_emit_pair_request(
                &self.pair_request_tx,
                &self.pair_request_seen,
                agent_id,
                if allow_fingerprint_only {
                    ""
                } else {
                    cert_pubkey_b64
                },
            );
            Err(rustls::Error::General(format!(
                "rejecting unknown {role} peer {agent_id}: no enrolled public key. \
                 Inspect candidates and run `axon connect <agent_id-or-token>` before retrying."
            )))
        }
    }
}

/// Strict hybrid PQC server certificate verifier (`axon/2`): accepts ONLY
/// composite Ed25519 + ML-DSA-65 certificates pinned by 256-bit `pq1.*` ID.
#[derive(Debug)]
struct HybridServerCertVerifier {
    state: PeerVerifierState,
}

/// Legacy classical Ed25519 server certificate verifier (`axon/1`).
#[derive(Debug)]
struct PeerCertVerifier {
    state: PeerVerifierState,
}

#[derive(Debug)]
struct PeerClientCertVerifier {
    state: PeerVerifierState,
    roots: Vec<DistinguishedName>,
    crypto_policy: CryptoPolicy,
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

impl ServerCertVerifier for HybridServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let expected_raw = server_name.to_str();
        let expected_agent_id = canonicalize_agent_id(&expected_raw).ok_or_else(|| {
            rustls::Error::General(format!(
                "invalid expected server agent_id in SNI: {expected_raw}"
            ))
        })?;
        let pubkeys = extract_hybrid_pubkey_from_cert_der(end_entity.as_ref()).map_err(|err| {
            rustls::Error::General(format!("failed parsing hybrid server cert: {err}"))
        })?;
        let derived = AgentId::from_hybrid_pubkey_bytes(&pubkeys.ed25519, &pubkeys.mldsa65)
            .map_err(|err| rustls::Error::General(format!("failed deriving pq1 id: {err}")))?
            .to_string();
        if derived != expected_agent_id {
            return Err(rustls::Error::General(
                "hybrid server cert public key does not match expected pq1 agent_id".to_string(),
            ));
        }
        let pubkey_b64 = STANDARD.encode(pubkeys.to_blob());
        self.state
            .check_enrolled_pin("server", &expected_agent_id, &pubkey_b64, true)?;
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
        verify_hybrid_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![HYBRID_ED25519_MLDSA65_SCHEME]
    }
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

        self.state
            .check_enrolled_pin("server", &expected_agent_id, &cert_key_b64, false)?;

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
        if let Ok(pubkeys) = extract_hybrid_pubkey_from_cert_der(end_entity.as_ref()) {
            let agent_id = AgentId::from_hybrid_pubkey_bytes(&pubkeys.ed25519, &pubkeys.mldsa65)
                .map_err(|err| rustls::Error::General(format!("failed deriving pq1 id: {err}")))?
                .to_string();
            let pubkey_b64 = STANDARD.encode(pubkeys.to_blob());
            self.state
                .check_enrolled_pin("client", &agent_id, &pubkey_b64, true)?;
            return Ok(ClientCertVerified::assertion());
        }

        if self.crypto_policy == CryptoPolicy::PqcOnly {
            return Err(rustls::Error::General(
                "classical client certificate rejected under crypto_policy=pqc_only".to_string(),
            ));
        }

        let cert_key =
            extract_ed25519_pubkey_from_cert_der(end_entity.as_ref()).map_err(|err| {
                rustls::Error::General(format!("failed parsing client cert key: {err}"))
            })?;
        let cert_pubkey_b64 = STANDARD.encode(cert_key);
        let agent_id = derive_agent_id_from_pubkey_bytes(&cert_key);

        self.state
            .check_enrolled_pin("client", &agent_id, &cert_pubkey_b64, false)?;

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
        if dss.scheme == HYBRID_ED25519_MLDSA65_SCHEME {
            return verify_hybrid_tls13_signature(message, cert, dss);
        }
        if self.crypto_policy == CryptoPolicy::PqcOnly {
            return Err(rustls::Error::General(
                "classical TLS 1.3 signature rejected under crypto_policy=pqc_only".to_string(),
            ));
        }
        verify_ed25519_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        match self.crypto_policy {
            CryptoPolicy::Hybrid => vec![
                HYBRID_ED25519_MLDSA65_SCHEME,
                rustls::SignatureScheme::ED25519,
            ],
            CryptoPolicy::PqcOnly => vec![HYBRID_ED25519_MLDSA65_SCHEME],
        }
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

pub(crate) fn derive_agent_id_from_pubkey_bytes(pubkey: &[u8]) -> String {
    AgentId::from_pubkey_bytes(pubkey)
        .expect("certificate verifier requires a 32-byte Ed25519 public key")
        .to_string()
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
