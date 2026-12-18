//! Physical QUIC connection manager: accept loop, outbound dialing,
//! generation-checked slot admission, reconnect maintenance, and paired
//! revocation teardown.

use std::collections::{HashMap, HashSet};
use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, broadcast};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

#[cfg(test)]
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use tokio::sync::Notify;

use crate::config::CryptoPolicy;
use crate::identity::Identity;
use crate::message::{AgentId, Envelope};
use crate::peer_directory::{DirectoryError, PeerDirectory, PeerIdentity};
use crate::transport::{DialPeer, PairRequest};

use super::DIAL_TIMEOUT;
use super::connection::{
    ConnectionContext, SendError, derive_peer_id_from_connection, remaining_budget,
    retry_permitted, run_connection, send_request, send_unidirectional,
};
use super::connection_registry::{Admission, ConnectionId, ConnectionRegistry, Direction};
use super::dialer::{
    acquire_dial_lock, fair_share_deadline, handshake_outbound, resolve_dial_addresses,
};
use super::epochs::{EnrollmentEpochs, EpochSnapshot};
use super::reconnect::ReconnectBook;
use super::tls::{BuiltEndpoint, build_endpoint};

pub type ResponseHandlerFn = Arc<
    dyn Fn(Arc<Envelope>) -> Pin<Box<dyn Future<Output = Option<Envelope>> + Send>> + Send + Sync,
>;

/// Configuration knobs for [`ConnectionManager::bind_cancellable`].
pub struct TransportConfig {
    pub cancel: CancellationToken,
    pub max_connections: usize,
    pub keepalive: Duration,
    pub idle_timeout: Duration,
    pub response_handler: Option<ResponseHandlerFn>,
    pub inbound_read_timeout: Duration,
    pub crypto_policy: CryptoPolicy,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            cancel: CancellationToken::new(),
            max_connections: 128,
            keepalive: Duration::from_secs(15),
            idle_timeout: Duration::from_secs(60),
            response_handler: None,
            inbound_read_timeout: Duration::from_secs(10),
            crypto_policy: CryptoPolicy::Hybrid,
        }
    }
}

/// Inbound-envelope receiver that records broadcast gaps into the manager's
/// cumulative gap counter while keeping the standard [`broadcast::Receiver`]
/// contract via `Deref`.
pub struct InboundReceiver {
    rx: broadcast::Receiver<Arc<Envelope>>,
    gaps: Arc<AtomicU64>,
}

impl InboundReceiver {
    pub async fn recv(&mut self) -> Result<Arc<Envelope>, broadcast::error::RecvError> {
        match self.rx.recv().await {
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                self.gaps.fetch_add(missed, Ordering::Relaxed);
                Err(broadcast::error::RecvError::Lagged(missed))
            }
            other => other,
        }
    }
}

impl std::ops::Deref for InboundReceiver {
    type Target = broadcast::Receiver<Arc<Envelope>>;

    fn deref(&self) -> &Self::Target {
        &self.rx
    }
}

impl std::ops::DerefMut for InboundReceiver {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rx
    }
}

#[cfg(test)]
#[derive(Default)]
struct RevocationPause {
    armed: AtomicBool,
    release: Notify,
}

struct WireFrame<'a> {
    envelope: &'a Envelope,
    bytes: &'a [u8],
}

struct AcceptedSlot {
    peer: AgentId,
    generation: u64,
    connection: quinn::Connection,
    permit: OwnedSemaphorePermit,
}

#[derive(Clone)]
pub struct ConnectionManager {
    endpoint: quinn::Endpoint,
    hybrid_client_config: quinn::ClientConfig,
    legacy_client_config: Option<quinn::ClientConfig>,
    local_agent_id: AgentId,
    local_pq_agent_id: AgentId,
    max_connections: usize,
    registry: ConnectionRegistry,
    connecting_locks: Arc<Mutex<HashMap<AgentId, Arc<Mutex<()>>>>>,
    dial_cancels: Arc<Mutex<HashMap<AgentId, CancellationToken>>>,
    inbound_tx: broadcast::Sender<Arc<Envelope>>,
    pair_request_tx: broadcast::Sender<PairRequest>,
    connection_semaphore: Arc<Semaphore>,
    handshake_semaphore: Arc<Semaphore>,
    inbound_gaps: Arc<AtomicU64>,
    cancel: CancellationToken,
    response_handler: Option<ResponseHandlerFn>,
    inbound_read_timeout: Duration,
    crypto_policy: CryptoPolicy,
    tasks: TaskTracker,
    reconnect: ReconnectBook,
    directory: PeerDirectory,
    enrollment_epochs: EnrollmentEpochs,
    #[cfg(test)]
    revocation_pause: Arc<RevocationPause>,
}

impl ConnectionManager {
    // -----------------------------------------------------------------------
    // Construction & public queries
    // -----------------------------------------------------------------------

    pub async fn bind(
        bind_addr: SocketAddr,
        identity: &Identity,
        max_connections: usize,
        directory: PeerDirectory,
    ) -> Result<Self> {
        let config = TransportConfig {
            max_connections,
            ..TransportConfig::default()
        };
        Self::bind_cancellable(bind_addr, identity, directory, config).await
    }

    pub async fn bind_cancellable(
        bind_addr: SocketAddr,
        identity: &Identity,
        directory: PeerDirectory,
        config: TransportConfig,
    ) -> Result<Self> {
        let local_agent_id = AgentId::parse(identity.agent_id())?;
        let local_pq_agent_id = AgentId::parse(identity.pq_agent_id())?;
        let cert = identity.make_quic_certificate()?;
        let hybrid_cert = identity.make_hybrid_quic_certificate()?;
        let BuiltEndpoint {
            endpoint,
            hybrid_client_config,
            legacy_client_config,
            inbound_tx,
            pair_request_tx,
        } = build_endpoint(
            bind_addr,
            &cert,
            &hybrid_cert,
            directory.pinning_snapshot(),
            config.keepalive,
            config.idle_timeout,
            config.crypto_policy,
        )?;
        let manager = Self {
            endpoint,
            hybrid_client_config,
            legacy_client_config,
            local_agent_id: local_agent_id.clone(),
            local_pq_agent_id: local_pq_agent_id.clone(),
            max_connections: config.max_connections,
            registry: ConnectionRegistry::new(local_agent_id).with_local_pq_id(local_pq_agent_id),
            connecting_locks: Arc::new(Mutex::new(HashMap::new())),
            dial_cancels: Arc::new(Mutex::new(HashMap::new())),
            inbound_tx,
            pair_request_tx,
            connection_semaphore: Arc::new(Semaphore::new(config.max_connections)),
            handshake_semaphore: Arc::new(Semaphore::new(config.max_connections)),
            inbound_gaps: Arc::new(AtomicU64::new(0)),
            cancel: config.cancel,
            response_handler: config.response_handler,
            inbound_read_timeout: config.inbound_read_timeout,
            crypto_policy: config.crypto_policy,
            tasks: TaskTracker::new(),
            reconnect: ReconnectBook::default(),
            directory,
            enrollment_epochs: EnrollmentEpochs::default(),
            #[cfg(test)]
            revocation_pause: Arc::new(RevocationPause::default()),
        };
        manager.spawn_accept_loop();
        Ok(manager)
    }

    pub fn subscribe_inbound(&self) -> broadcast::Receiver<Arc<Envelope>> {
        self.inbound_tx.subscribe()
    }

    pub fn subscribe_inbound_counted(&self) -> InboundReceiver {
        InboundReceiver {
            rx: self.inbound_tx.subscribe(),
            gaps: self.inbound_gaps.clone(),
        }
    }

    pub fn inbound_gap_count(&self) -> u64 {
        self.inbound_gaps.load(Ordering::Relaxed)
    }

    pub fn subscribe_pair_requests(&self) -> broadcast::Receiver<PairRequest> {
        self.pair_request_tx.subscribe()
    }

    pub async fn has_connection(&self, agent_id: &AgentId) -> bool {
        self.connection_id(agent_id).await.is_some()
    }

    /// Opaque installation ID of the peer's currently authoritative live
    /// connection, if any. Fresh on every slot installation (including
    /// cross-dial replacements).
    pub async fn connection_id(&self, agent_id: &AgentId) -> Option<ConnectionId> {
        self.registry.live_connection_id(agent_id).await
    }

    pub async fn connected_count(&self) -> usize {
        self.registry.count().await
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        self.endpoint
            .local_addr()
            .context("failed to get local address")
    }

    pub fn crypto_policy(&self) -> CryptoPolicy {
        self.crypto_policy
    }

    fn local_id_for_peer(&self, peer: &AgentId) -> &AgentId {
        if peer.is_pqc() {
            &self.local_pq_agent_id
        } else {
            &self.local_agent_id
        }
    }

    fn client_config_for_peer(&self, peer: &AgentId) -> Result<quinn::ClientConfig, SendError> {
        if peer.is_pqc() {
            return Ok(self.hybrid_client_config.clone());
        }
        self.legacy_client_config.clone().ok_or_else(|| {
            SendError::pre_send(anyhow!(
                "classical ed25519 peer {peer} rejected under crypto_policy=pqc_only"
            ))
        })
    }

    // -----------------------------------------------------------------------
    // Revocation & shutdown
    // -----------------------------------------------------------------------

    /// Revoke a peer through the single sanctioned pairing: commit trust
    /// removal to `PeerDirectory` first, then tear down transport state.
    pub async fn revoke_peer(&self, agent_id: &AgentId) -> Result<PeerIdentity, DirectoryError> {
        let manager = self.clone();
        let agent_id = agent_id.clone();
        self.tasks
            .spawn(async move {
                let identity = manager.directory.remove_peer(&agent_id).await?;
                #[cfg(test)]
                if manager.revocation_pause.armed.load(Ordering::Acquire) {
                    manager.revocation_pause.release.notified().await;
                }
                manager.close_peer(&agent_id, b"peer revoked").await;
                Ok(identity)
            })
            .await
            .map_err(|err| {
                DirectoryError::Persist(anyhow!("revocation task failed before teardown: {err}"))
            })?
    }

    pub async fn close_peer(&self, agent_id: &AgentId, reason: &'static [u8]) {
        self.enrollment_epochs.advance(agent_id);
        let dial_cancel = self.dial_cancels.lock().await.remove(agent_id);
        if let Some(token) = dial_cancel {
            token.cancel();
        }
        self.registry.close_peer(agent_id, reason).await;
        self.connecting_locks.lock().await.remove(agent_id);
    }

    pub async fn close_all(&self) {
        self.cancel.cancel();
        for (_, token) in self.dial_cancels.lock().await.drain() {
            token.cancel();
        }
        self.endpoint.close(0u32.into(), b"shutdown");
        self.registry.close_all().await;
        self.tasks.close();
        if tokio::time::timeout(Duration::from_secs(2), self.tasks.wait())
            .await
            .is_err()
        {
            warn!(
                "timed out waiting for connection tasks to stop; \
                 residual tasks observe cancellation and will exit"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Reconnect maintenance & outbound exchanges
    // -----------------------------------------------------------------------

    pub async fn maintain(&self) {
        let enrolled: HashSet<_> = self
            .directory
            .enrolled_agent_ids()
            .await
            .into_iter()
            .collect();
        self.reconnect.retain(&enrolled).await;
        for peer in enrolled {
            self.maybe_spawn_reconnect(peer).await;
        }
    }

    async fn maybe_spawn_reconnect(&self, peer: AgentId) {
        if self.registry.live_slot(&peer).await.is_some()
            || self.directory.dial_targets(&peer).await.is_empty()
        {
            return;
        }
        let Some(ticket) = self.reconnect.claim(peer.clone(), Instant::now()).await else {
            return;
        };
        let manager = self.clone();
        let dial_cancel = manager.dial_token(&peer).await;
        self.tasks.spawn(async move {
            tokio::select! {
                _ = manager.cancel.cancelled() => {
                    manager.reconnect.abandoned(&peer, ticket).await;
                }
                _ = dial_cancel.cancelled() => {
                    manager.reconnect.abandoned(&peer, ticket).await;
                }
                result = manager.connect_peer(&peer, Instant::now() + DIAL_TIMEOUT) => {
                    manager.record_reconnect_outcome(&peer, ticket, result).await;
                }
            }
        });
    }

    async fn record_reconnect_outcome(
        &self,
        peer: &AgentId,
        ticket: super::reconnect::AttemptTicket,
        result: Result<(ConnectionId, quinn::Connection), SendError>,
    ) {
        match result {
            Ok(_) => self.reconnect.succeeded(peer, ticket).await,
            Err(err) => {
                if let Some(wait) = self.reconnect.failed(peer, ticket, Instant::now()).await {
                    warn!(peer = %peer, error = %err.inner, retry_in = ?wait, "reconnect attempt failed");
                }
            }
        }
    }

    pub async fn send_to(
        &self,
        peer: &AgentId,
        envelope: Envelope,
        request_timeout: Duration,
    ) -> Result<Option<Envelope>, SendError> {
        self.send_to_with_instance(peer, envelope, request_timeout)
            .await
            .map(|(response, _)| response)
    }

    /// Send an envelope and return both the response (if any) and the
    /// authoritative [`ConnectionId`] of the connection that carried it.
    pub(crate) async fn send_to_with_instance(
        &self,
        peer: &AgentId,
        envelope: Envelope,
        request_timeout: Duration,
    ) -> Result<(Option<Envelope>, ConnectionId), SendError> {
        let wire_bytes = envelope.wire_encode().map_err(|err| {
            SendError::message_too_large(err.context("failed to serialize envelope for wire"))
        })?;
        let deadline = Instant::now().checked_add(request_timeout).ok_or_else(|| {
            SendError::pre_send_timeout(anyhow!("request timeout exceeds the supported range"))
        })?;
        let frame = WireFrame {
            envelope: &envelope,
            bytes: &wire_bytes,
        };
        match self.send_once(peer, frame, deadline).await {
            Ok(outcome) => Ok(outcome),
            Err(first_error) => {
                debug!(peer = %peer.as_str(), error = %first_error.inner, "send failed on suspect slot");
                if !retry_permitted(&envelope.kind, &first_error) || Instant::now() >= deadline {
                    return Err(first_error);
                }
                let retry_frame = WireFrame {
                    envelope: &envelope,
                    bytes: &wire_bytes,
                };
                self.send_once(peer, retry_frame, deadline).await
            }
        }
    }

    async fn send_once(
        &self,
        peer: &AgentId,
        frame: WireFrame<'_>,
        deadline: Instant,
    ) -> Result<(Option<Envelope>, ConnectionId), SendError> {
        let (instance_id, connection) = self.connect_peer(peer, deadline).await?;
        let result = if frame.envelope.kind.expects_response() {
            send_request(
                &connection,
                peer,
                frame.envelope.id,
                frame.bytes,
                self.local_id_for_peer(peer),
                deadline,
            )
            .await
            .map(Some)
        } else {
            send_unidirectional(&connection, frame.bytes, deadline)
                .await
                .map(|()| None)
        };
        if result.is_err() {
            self.registry
                .retire_if_current_connection(peer, &connection, b"send failed on suspect slot")
                .await;
        }
        result.map(|response| (response, instance_id))
    }

    pub async fn ensure_connection(&self, peer: &DialPeer) -> Result<quinn::Connection> {
        let dial_cancel = self.dial_token(&peer.agent_id).await;
        self.dial(peer, Instant::now() + DIAL_TIMEOUT, &dial_cancel)
            .await
            .map(|(_, connection)| connection)
            .map_err(|err| err.inner)
    }

    // -----------------------------------------------------------------------
    // Outbound dialing
    // -----------------------------------------------------------------------

    async fn dial_token(&self, peer: &AgentId) -> CancellationToken {
        self.dial_cancels
            .lock()
            .await
            .entry(peer.clone())
            .or_insert_with(|| self.cancel.child_token())
            .clone()
    }

    async fn peer_connecting_lock(&self, peer: &AgentId) -> Arc<Mutex<()>> {
        self.connecting_locks
            .lock()
            .await
            .entry(peer.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn connect_peer(
        &self,
        peer: &AgentId,
        deadline: Instant,
    ) -> Result<(ConnectionId, quinn::Connection), SendError> {
        if self.cancel.is_cancelled() {
            return Err(SendError::pre_send(anyhow!(
                "connection manager is shutting down"
            )));
        }
        if let Some(existing) = self.registry.live_slot_with_id(peer).await {
            return Ok(existing);
        }
        let targets = tokio::time::timeout(
            remaining_budget(deadline, "peer lookup")?,
            self.directory.dial_targets(peer),
        )
        .await
        .map_err(|_| {
            SendError::pre_send_timeout(anyhow!("peer lookup for {peer} exceeded send budget"))
        })?;
        if targets.is_empty() {
            return Err(SendError::pre_send(anyhow!(
                "peer {peer} has no usable dial target"
            )));
        }
        let dial_cancel = self.dial_token(peer).await;
        let (addresses, mut last_error) =
            resolve_dial_addresses(peer, targets, deadline, &dial_cancel).await;

        for (index, addr) in addresses.iter().enumerate() {
            if dial_cancel.is_cancelled() {
                return Err(SendError::pre_send(anyhow!(
                    "dial to peer {peer} was cancelled"
                )));
            }
            let endpoint_deadline =
                match fair_share_deadline(deadline, *addr, (addresses.len() - index) as u32) {
                    Ok(d) => d,
                    Err(err) => {
                        last_error = Some(err);
                        break;
                    }
                };
            let target = DialPeer {
                agent_id: peer.clone(),
                addr: *addr,
            };
            match self.dial(&target, endpoint_deadline, &dial_cancel).await {
                Ok(connection) => return Ok(connection),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            SendError::pre_send(anyhow!("peer {peer} has no usable dial target"))
        }))
    }

    async fn dial(
        &self,
        peer: &DialPeer,
        deadline: Instant,
        dial_cancel: &CancellationToken,
    ) -> Result<(ConnectionId, quinn::Connection), SendError> {
        if let Some(existing) = self.registry.live_slot_with_id(&peer.agent_id).await {
            return Ok(existing);
        }
        let epoch_at_dial_start = self.enrollment_epochs.peer_epoch(&peer.agent_id);
        let peer_lock = self.peer_connecting_lock(&peer.agent_id).await;
        let _guard = acquire_dial_lock(&peer.agent_id, &peer_lock, deadline, dial_cancel).await?;

        if let Some(existing) = self.registry.live_slot_with_id(&peer.agent_id).await {
            return Ok(existing);
        }
        let client_config = self.client_config_for_peer(&peer.agent_id)?;
        let permit = self
            .connection_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| SendError::pre_send(anyhow!("connection limit reached")))?;
        let connection =
            handshake_outbound(&self.endpoint, client_config, peer, deadline, dial_cancel).await?;
        let gate = self.enrollment_epochs.admission_gate(
            self.directory.pinning_snapshot(),
            peer.agent_id.clone(),
            epoch_at_dial_start,
        );
        match self
            .registry
            .admit_gated(
                peer.agent_id.clone(),
                connection.clone(),
                Direction::Outbound,
                gate,
            )
            .await
        {
            Admission::Accepted {
                generation,
                instance_id,
            } => {
                self.spawn_connection_loop(AcceptedSlot {
                    peer: peer.agent_id.clone(),
                    generation,
                    connection: connection.clone(),
                    permit,
                });
                Ok((instance_id, connection))
            }
            Admission::Existing {
                connection,
                instance_id,
            } => Ok((instance_id, connection)),
            Admission::Rejected => Err(SendError::pre_send(anyhow!(
                "peer {} was revoked or admission could not be verified during connection setup",
                peer.agent_id
            ))),
        }
    }

    // -----------------------------------------------------------------------
    // Inbound accept & connection-loop ownership
    // -----------------------------------------------------------------------

    fn spawn_accept_loop(&self) {
        let manager = self.clone();
        self.tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = manager.cancel.cancelled() => {
                        info!("QUIC accept loop shutting down");
                        break;
                    }
                    incoming = manager.endpoint.accept() => {
                        let Some(incoming) = incoming else { break };
                        manager.dispatch_incoming(incoming);
                    }
                }
            }
        });
    }

    fn dispatch_incoming(&self, incoming: quinn::Incoming) {
        let Ok(permit) = self.handshake_semaphore.clone().try_acquire_owned() else {
            warn!(
                max = self.max_connections,
                "rejecting handshake: pre-auth handshake limit reached"
            );
            incoming.refuse();
            return;
        };
        let remote_addr = incoming.remote_address();
        let epochs = self.enrollment_epochs.capture_all();
        let manager = self.clone();
        self.tasks.spawn(async move {
            let handshake = tokio::select! {
                _ = manager.cancel.cancelled() => return,
                result = tokio::time::timeout(DIAL_TIMEOUT, incoming.into_future()) => match result {
                    Ok(res) => res,
                    Err(_) => {
                        warn!(%remote_addr, "inbound QUIC handshake timed out before authentication");
                        return;
                    }
                },
            };
            drop(permit);
            match handshake {
                Ok(connection) => manager.accept_connection(connection, epochs).await,
                Err(err) => warn!(error = %err, "failed to accept QUIC connection"),
            }
        });
    }

    async fn accept_connection(
        &self,
        connection: quinn::Connection,
        epochs_at_handshake_start: EpochSnapshot,
    ) {
        let Ok(permit) = self.connection_semaphore.clone().try_acquire_owned() else {
            warn!(
                max = self.max_connections,
                "rejecting connection: limit reached"
            );
            connection.close(0u32.into(), b"connection limit reached");
            return;
        };
        let peer = match derive_peer_id_from_connection(&connection) {
            Ok(peer) => peer,
            Err(err) => {
                warn!(error = %err, "failed to derive authenticated peer identity");
                connection.close(0u32.into(), b"invalid peer identity");
                return;
            }
        };
        debug!(peer = %peer, remote = ?connection.remote_address(), "accepted QUIC connection");
        let captured_epoch = epochs_at_handshake_start.epoch_for(&peer);
        let gate = self.enrollment_epochs.admission_gate(
            self.directory.pinning_snapshot(),
            peer.clone(),
            captured_epoch,
        );
        let admission = self
            .registry
            .admit_gated(peer.clone(), connection.clone(), Direction::Inbound, gate)
            .await;
        if let Admission::Accepted { generation, .. } = admission {
            self.spawn_connection_loop(AcceptedSlot {
                peer,
                generation,
                connection,
                permit,
            });
        }
    }

    fn spawn_connection_loop(&self, slot: AcceptedSlot) {
        let manager = self.clone();
        self.tasks.spawn(async move {
            let stable_id = slot.connection.stable_id();
            run_connection(
                slot.connection,
                slot.peer.clone(),
                manager.cancel.clone(),
                ConnectionContext {
                    local_agent_id: manager.local_id_for_peer(&slot.peer).clone(),
                    inbound_tx: manager.inbound_tx.clone(),
                    response_handler: manager.response_handler.clone(),
                    inbound_read_timeout: manager.inbound_read_timeout,
                },
            )
            .await;
            drop(slot.permit);
            manager
                .registry
                .release_if_current(&slot.peer, slot.generation, stable_id)
                .await;
        });
    }

    #[cfg(test)]
    fn peer_enrollment_epoch(&self, peer: &AgentId) -> u64 {
        self.enrollment_epochs.peer_epoch(peer)
    }

    #[cfg(test)]
    fn capture_enrollment_epochs(&self) -> EpochSnapshot {
        self.enrollment_epochs.capture_all()
    }

    #[cfg(test)]
    fn admission_gate(&self, peer: AgentId, captured_epoch: u64) -> impl Fn() -> bool {
        self.enrollment_epochs.admission_gate(
            self.directory.pinning_snapshot(),
            peer,
            captured_epoch,
        )
    }
}

#[cfg(test)]
#[path = "quic_transport_tests/mod.rs"]
mod tests;
