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

use crate::identity::Identity;
use crate::message::{AgentId, Envelope};
use crate::peer_directory::{DialTarget, DirectoryError, PeerDirectory, PeerIdentity};
use crate::transport::{DialPeer, PairRequest};

use super::DIAL_TIMEOUT;
use super::connection::{
    SendError, derive_peer_id_from_connection, remaining_budget, retry_permitted, run_connection,
    send_request, send_unidirectional,
};
use super::connection_registry::{Admission, ConnectionId, ConnectionRegistry, Direction};
use super::epochs::{EnrollmentEpochs, EpochSnapshot};
use super::reconnect::ReconnectBook;
use super::tls::build_endpoint;

pub type ResponseHandlerFn = Arc<
    dyn Fn(Arc<Envelope>) -> Pin<Box<dyn Future<Output = Option<Envelope>> + Send>> + Send + Sync,
>;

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

#[derive(Clone)]
pub struct ConnectionManager {
    endpoint: quinn::Endpoint,
    local_agent_id: AgentId,
    max_connections: usize,
    registry: ConnectionRegistry,
    connecting_locks: Arc<Mutex<HashMap<AgentId, Arc<Mutex<()>>>>>,
    /// Per-peer dial cancellation: cancelled in `close_peer` so in-flight dials
    /// for a revoked peer stop immediately.
    dial_cancels: Arc<Mutex<HashMap<AgentId, CancellationToken>>>,
    inbound_tx: broadcast::Sender<Arc<Envelope>>,
    pair_request_tx: broadcast::Sender<PairRequest>,
    connection_semaphore: Arc<Semaphore>,
    /// Bounds concurrent pre-authentication inbound handshakes so one stalled
    /// handshake cannot block later inbound connections or accumulate tasks.
    handshake_semaphore: Arc<Semaphore>,
    inbound_gaps: Arc<AtomicU64>,
    cancel: CancellationToken,
    response_handler: Option<ResponseHandlerFn>,
    inbound_read_timeout: Duration,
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
        Self::bind_cancellable(
            bind_addr,
            identity,
            CancellationToken::new(),
            max_connections,
            Duration::from_secs(15),
            Duration::from_secs(60),
            None,
            Duration::from_secs(10),
            directory,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn bind_cancellable(
        bind_addr: SocketAddr,
        identity: &Identity,
        cancel: CancellationToken,
        max_connections: usize,
        keepalive: Duration,
        idle_timeout: Duration,
        response_handler: Option<ResponseHandlerFn>,
        inbound_read_timeout: Duration,
        directory: PeerDirectory,
    ) -> Result<Self> {
        let local_agent_id = AgentId::parse(identity.agent_id())?;
        let cert = identity.make_quic_certificate()?;
        let (endpoint, inbound_tx, pair_request_tx) = build_endpoint(
            bind_addr,
            &cert,
            directory.pinning_snapshot(),
            keepalive,
            idle_timeout,
        )?;
        let manager = Self {
            endpoint,
            local_agent_id: local_agent_id.clone(),
            max_connections,
            registry: ConnectionRegistry::new(local_agent_id),
            connecting_locks: Arc::new(Mutex::new(HashMap::new())),
            dial_cancels: Arc::new(Mutex::new(HashMap::new())),
            inbound_tx,
            pair_request_tx,
            connection_semaphore: Arc::new(Semaphore::new(max_connections)),
            handshake_semaphore: Arc::new(Semaphore::new(max_connections)),
            inbound_gaps: Arc::new(AtomicU64::new(0)),
            cancel,
            response_handler,
            inbound_read_timeout,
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
    /// cross-dial replacements), letting connection-scoped caches reject stale
    /// entries across reconnects.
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

    // -----------------------------------------------------------------------
    // Revocation & shutdown
    // -----------------------------------------------------------------------

    /// Revoke a peer through the single sanctioned pairing: commit trust
    /// removal to `PeerDirectory` first, then tear down transport state
    /// (`close_peer`).
    ///
    /// Runs on a tracked task detached from the caller's future so caller
    /// cancellation cannot leave a live connection stranded against revoked
    /// trust, and `close_all` drains in-flight revocations at shutdown.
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
        // Advance THIS peer's enrollment epoch first so any handshake started
        // before revocation fails admission even if the peer is re-enrolled.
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
            if self.registry.live_slot(&peer).await.is_some() {
                continue;
            }
            if self.directory.dial_targets(&peer).await.is_empty() {
                continue;
            }
            let Some(ticket) = self.reconnect.claim(peer.clone(), Instant::now()).await else {
                continue;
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
                        match result {
                            Ok(_) => manager.reconnect.succeeded(&peer, ticket).await,
                            Err(err) => {
                                if let Some(wait) = manager
                                    .reconnect
                                    .failed(&peer, ticket, Instant::now())
                                    .await
                                {
                                    warn!(peer = %peer, error = %err.inner, retry_in = ?wait, "reconnect attempt failed");
                                }
                            }
                        }
                    }
                }
            });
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
    /// authoritative [`ConnectionId`] of the physical connection that carried
    /// the exchange.
    pub(crate) async fn send_to_with_instance(
        &self,
        peer: &AgentId,
        envelope: Envelope,
        request_timeout: Duration,
    ) -> Result<(Option<Envelope>, ConnectionId), SendError> {
        // Encode ONCE before acquiring or retiring any connection slot: a local
        // wire-size or serialization error must fail immediately without
        // tearing down a healthy QUIC slot or triggering a pointless redial.
        let wire_bytes = envelope.wire_encode().map_err(|err| {
            SendError::message_too_large(err.context("failed to serialize envelope for wire"))
        })?;
        // Whole-exchange deadline enforced inside this call (never an outer
        // timeout that drops the future and skips retiring the failed slot).
        let deadline = Instant::now().checked_add(request_timeout).ok_or_else(|| {
            SendError::pre_send_timeout(anyhow!("request timeout exceeds the supported range"))
        })?;
        match self.send_once(peer, &envelope, &wire_bytes, deadline).await {
            Ok(outcome) => Ok(outcome),
            Err(first_error) => {
                debug!(
                    peer = %peer.as_str(),
                    error = %first_error.inner,
                    "send failed on suspect slot"
                );
                if !retry_permitted(&envelope.kind, &first_error) {
                    return Err(first_error);
                }
                if Instant::now() >= deadline {
                    return Err(first_error);
                }
                self.send_once(peer, &envelope, &wire_bytes, deadline).await
            }
        }
    }

    async fn send_once(
        &self,
        peer: &AgentId,
        envelope: &Envelope,
        wire_bytes: &[u8],
        deadline: Instant,
    ) -> Result<(Option<Envelope>, ConnectionId), SendError> {
        let (instance_id, connection) = self.connect_peer(peer, deadline).await?;
        let result = if envelope.kind.expects_response() {
            send_request(
                &connection,
                peer,
                envelope.id,
                wire_bytes,
                &self.local_agent_id,
                deadline,
            )
            .await
            .map(Some)
        } else {
            send_unidirectional(&connection, wire_bytes, deadline)
                .await
                .map(|()| None)
        };
        if result.is_err() {
            // Retire only the exact slot this failed exchange used so a newer
            // cross-dial replacement survives untouched.
            self.registry
                .retire_if_current_connection(peer, &connection, b"send failed on suspect slot")
                .await;
        }
        result.map(|response| (response, instance_id))
    }

    pub async fn ensure_connection(&self, peer: &DialPeer) -> Result<quinn::Connection> {
        let dial_cancel = self.dial_token(&peer.agent_id).await;
        self.dial(peer, Instant::now() + DIAL_TIMEOUT, dial_cancel)
            .await
            .map(|(_, connection)| connection)
            .map_err(|err| err.inner)
    }

    // -----------------------------------------------------------------------
    // Outbound dialing
    // -----------------------------------------------------------------------

    async fn dial_token(&self, peer: &AgentId) -> CancellationToken {
        // Child of `self.cancel` so `close_all()` cancels every dial token
        // automatically, even one allocated concurrently during shutdown.
        self.dial_cancels
            .lock()
            .await
            .entry(peer.clone())
            .or_insert_with(|| self.cancel.child_token())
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

        let mut configured = Vec::new();
        let mut observed = Vec::new();
        let mut last_error = None;
        for target in targets {
            match target {
                DialTarget::Observed(address) => observed.push(address),
                DialTarget::Configured(locator) => {
                    let Some(resolve_budget) = deadline.checked_duration_since(Instant::now())
                    else {
                        last_error = Some(SendError::pre_send_timeout(anyhow!(
                            "send budget exhausted before resolving {:?}",
                            locator
                        )));
                        break;
                    };
                    let outcome = tokio::select! {
                        _ = dial_cancel.cancelled() => None,
                        result = tokio::time::timeout(resolve_budget, locator.resolve()) => {
                            Some(result)
                        }
                    };
                    match outcome {
                        None => {
                            last_error = Some(SendError::pre_send(anyhow!(
                                "dial to peer {peer} was cancelled during resolution"
                            )));
                            break;
                        }
                        Some(Ok(Ok(resolved))) => configured.extend(resolved),
                        Some(Ok(Err(err))) => last_error = Some(SendError::pre_send(err)),
                        Some(Err(_)) => {
                            last_error = Some(SendError::pre_send_timeout(anyhow!(
                                "locator resolution exceeded send budget"
                            )));
                        }
                    }
                }
            }
        }

        let addresses = order_dial_addresses(configured, observed);
        for (index, addr) in addresses.iter().enumerate() {
            if dial_cancel.is_cancelled() {
                return Err(SendError::pre_send(anyhow!(
                    "dial to peer {peer} was cancelled"
                )));
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                last_error = Some(SendError::pre_send_timeout(anyhow!(
                    "send budget exhausted before dialing {addr}"
                )));
                break;
            };
            // Fair-share per-endpoint budget so one blackholed address cannot
            // starve remaining endpoints.
            let endpoints_left = (addresses.len() - index) as u32;
            let endpoint_deadline = (Instant::now() + remaining / endpoints_left).min(deadline);
            match self
                .dial(
                    &DialPeer {
                        agent_id: peer.clone(),
                        addr: *addr,
                    },
                    endpoint_deadline,
                    dial_cancel.clone(),
                )
                .await
            {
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
        dial_cancel: CancellationToken,
    ) -> Result<(ConnectionId, quinn::Connection), SendError> {
        if let Some(existing) = self.registry.live_slot_with_id(&peer.agent_id).await {
            return Ok(existing);
        }
        let epoch_at_dial_start = self.enrollment_epochs.peer_epoch(&peer.agent_id);
        let peer_lock = {
            let mut locks = self.connecting_locks.lock().await;
            locks
                .entry(peer.agent_id.clone())
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone()
        };
        let _guard = tokio::select! {
            _ = dial_cancel.cancelled() => {
                return Err(SendError::pre_send(anyhow!(
                    "dial to {} was cancelled",
                    peer.agent_id
                )));
            }
            guard = tokio::time::timeout(
                remaining_budget(deadline, "per-peer dial lock")
                    .map_err(|err| SendError::pre_send_timeout(
                        anyhow!("dial to {} failed: {err}", peer.agent_id)
                    ))?,
                peer_lock.lock(),
            ) => {
                guard.map_err(|_| {
                    SendError::pre_send_timeout(anyhow!(
                        "timed out waiting for the per-peer dial lock for {}",
                        peer.agent_id
                    ))
                })?
            }
        };
        if let Some(existing) = self.registry.live_slot_with_id(&peer.agent_id).await {
            return Ok(existing);
        }
        let permit = self
            .connection_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| SendError::pre_send(anyhow!("connection limit reached")))?;
        let connecting = self
            .endpoint
            .connect(peer.addr, peer.agent_id.as_str())
            .with_context(|| format!("failed to begin QUIC connect to {}", peer.addr))
            .map_err(SendError::pre_send)?;
        let connection = tokio::select! {
            _ = dial_cancel.cancelled() => {
                return Err(SendError::pre_send(anyhow!(
                    "dial to {} was cancelled",
                    peer.agent_id
                )));
            }
            result = tokio::time::timeout(
                remaining_budget(deadline, "QUIC handshake")
                    .map_err(|err| SendError::pre_send_timeout(
                        anyhow!("dial to {} failed: {err}", peer.agent_id)
                    ))?,
                connecting,
            ) => result
                .map_err(|_| SendError::pre_send_timeout(anyhow!(
                    "QUIC handshake timed out with {}",
                    peer.addr
                )))?
                .with_context(|| format!("QUIC handshake failed with {}", peer.addr))
                .map_err(SendError::pre_send)?,
        };
        let authenticated =
            derive_peer_id_from_connection(&connection).map_err(SendError::pre_send)?;
        if authenticated != peer.agent_id {
            connection.close(0u32.into(), b"authenticated peer mismatch");
            return Err(SendError::pre_send(anyhow!(
                "authenticated peer {authenticated} does not match {}",
                peer.agent_id
            )));
        }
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
                self.spawn_connection_loop(
                    peer.agent_id.clone(),
                    generation,
                    connection.clone(),
                    permit,
                );
                Ok((instance_id, connection))
            }
            Admission::Existing {
                connection,
                instance_id,
            } => Ok((instance_id, connection)),
            Admission::Rejected => Err(SendError::pre_send(anyhow!(
                "peer {} was revoked or admission could not be verified \
                 during connection setup",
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
                        let permit = match manager.handshake_semaphore.clone().try_acquire_owned() {
                            Ok(permit) => permit,
                            Err(_) => {
                                warn!(
                                    max = manager.max_connections,
                                    "rejecting handshake: pre-auth handshake limit reached"
                                );
                                incoming.refuse();
                                continue;
                            }
                        };
                        let remote_addr = incoming.remote_address();
                        // O(1) CoW snapshot of every peer's revocation epoch
                        // before awaiting the handshake.
                        let epochs_at_handshake_start = manager.enrollment_epochs.capture_all();
                        manager.spawn_handshake(
                            incoming,
                            remote_addr,
                            epochs_at_handshake_start,
                            permit,
                        );
                    }
                }
            }
        });
    }

    fn spawn_handshake(
        &self,
        incoming: quinn::Incoming,
        remote_addr: SocketAddr,
        epochs_at_handshake_start: EpochSnapshot,
        permit: OwnedSemaphorePermit,
    ) {
        let manager = self.clone();
        self.tasks.spawn(async move {
            // Bound pre-authentication handshakes to DIAL_TIMEOUT so an
            // unauthenticated peer trickling Handshake PINGs cannot hold
            // `handshake_semaphore` permits indefinitely.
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
                Ok(connection) => {
                    manager
                        .accept_connection(connection, epochs_at_handshake_start)
                        .await
                }
                Err(err) => warn!(error = %err, "failed to accept QUIC connection"),
            }
        });
    }

    async fn accept_connection(
        &self,
        connection: quinn::Connection,
        epochs_at_handshake_start: EpochSnapshot,
    ) {
        let permit = match self.connection_semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                warn!(
                    max = self.max_connections,
                    "rejecting connection: limit reached"
                );
                connection.close(0u32.into(), b"connection limit reached");
                return;
            }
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
            self.spawn_connection_loop(peer, generation, connection, permit);
        }
    }

    fn spawn_connection_loop(
        &self,
        peer: AgentId,
        generation: u64,
        connection: quinn::Connection,
        permit: OwnedSemaphorePermit,
    ) {
        let manager = self.clone();
        self.tasks.spawn(async move {
            let stable_id = connection.stable_id();
            run_connection(
                connection,
                peer.clone(),
                manager.local_agent_id.clone(),
                manager.inbound_tx.clone(),
                manager.cancel.clone(),
                manager.response_handler.clone(),
                manager.inbound_read_timeout,
            )
            .await;
            drop(permit);
            manager
                .registry
                .release_if_current(&peer, generation, stable_id)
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

/// Dial order for one exchange: configured locators first (explicitly entered
/// trust anchors, in resolution order), then observed mDNS candidates (sorted
/// for stable order), deduplicated keeping first occurrence.
fn order_dial_addresses(
    configured: Vec<SocketAddr>,
    mut observed: Vec<SocketAddr>,
) -> Vec<SocketAddr> {
    observed.sort();
    observed.dedup();
    let mut seen = HashSet::new();
    configured
        .into_iter()
        .chain(observed)
        .filter(|addr| seen.insert(*addr))
        .collect()
}

#[cfg(test)]
#[path = "quic_transport_tests/mod.rs"]
mod tests;
