//! Physical QUIC/TLS transport, connection-slot ownership, and reconnects.
//!
//! # Load-bearing invariants
//! - **Single slot & generation safety:** each peer has at most one active
//!   QUIC slot in `ConnectionRegistry` with a monotonic [`ConnectionId`].
//!   Stale attempt/teardown outcomes never clear a newer generation.
//! - **Revocation & epochs:** revocations must go through
//!   [`ConnectionManager::revoke_peer`], which spawns a detached tracked task
//!   (ignoring shutdown cancellation) to commit directory removal before
//!   tearing down transport. `EnrollmentEpochs` entries are never pruned (to
//!   prevent ABA reuse after re-enrollment) and lock poisoning fails closed.
//! - **Admission & bounds:** `handshake_semaphore` bounds pre-auth handshakes
//!   (each bounded to `DIAL_TIMEOUT`) off the accept loop;
//!   `connection_semaphore` enforces the post-mTLS peer limit. Admission checks
//!   the published pinning snapshot (the same oracle TLS reads), never live
//!   directory state under the registry lock.
//! - **Whole-exchange deadlines:** every send-path await recomputes remaining
//!   budget from one caller deadline (dial lock, DNS resolution, QUIC
//!   handshake, write, response read) and preserves `timeout` classification
//!   end to end (`spec/IPC.md` §5).

mod connection;
mod connection_registry;
mod dialer;
mod epochs;
mod hybrid_tls;
mod pqc_kx;
mod quic_transport;
mod reconnect;
mod tls;

use std::time::Duration;

use crate::message::{AgentId, MAX_MESSAGE_SIZE};

pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time a single outbound QUIC dial (handshake included) may take.
pub(crate) const DIAL_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) const MAX_MESSAGE_SIZE_USIZE: usize = MAX_MESSAGE_SIZE as usize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DialPeer {
    pub agent_id: AgentId,
    pub addr: std::net::SocketAddr,
}

#[derive(Debug, Clone)]
pub struct PairRequest {
    pub agent_id: String,
    pub pubkey: String,
    pub addr: Option<String>,
}

pub use connection::{SendError, default_error_response};
pub use connection_registry::ConnectionId;
pub use hybrid_tls::{
    HYBRID_ED25519_MLDSA65_SCHEME, build_hybrid_certified_key, verify_hybrid_tls13_signature,
};
pub use quic_transport::{ConnectionManager, InboundReceiver, ResponseHandlerFn, TransportConfig};
pub use tls::extract_ed25519_pubkey_from_cert_der;
