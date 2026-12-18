use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

use crate::manifest::Manifest;
use crate::message::{AgentId, Envelope, MessageKind};

mod completed_cache;
mod describe;
mod reply_admission;

use completed_cache::CompletedCache;

pub const MAX_PENDING_REQUESTS: usize = 1024;

#[derive(Debug)]
pub struct RequestDelivery {
    pub client_id: u64,
    pub request_id: Uuid,
    request: Arc<Envelope>,
    /// Peer-scoped correlation key matching the pending entry for this
    /// delivery; used to remove exactly this request on timeout.
    key: RequestKey,
    response: oneshot::Receiver<Envelope>,
}

/// Correlation key scoped to the authenticated remote peer.
///
/// A request UUID is chosen by the remote side, so two peers can present
/// the same UUID. Pending entries and cached terminal responses are keyed
/// by `(peer, uuid)` so one peer's cached outcome can never be replayed to
/// — or satisfied by a stale reply for — another peer's exchange.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct RequestKey {
    peer: AgentId,
    id: Uuid,
}

impl RequestKey {
    /// Derive the key from an inbound envelope. `from` is overwritten with
    /// TLS-derived identity before broker entry, so it is authoritative.
    fn of(envelope: &Envelope) -> Option<Self> {
        envelope.from.as_ref().map(|peer| Self {
            peer: peer.clone(),
            id: envelope.id,
        })
    }
}

#[derive(Debug)]
pub enum BeginRequest {
    Deliver(RequestDelivery),
    Respond(Envelope),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrokerError {
    HandlerBusy,
    NotHandler,
    RequestNotFound,
    /// The request ID matches more than one peer-scoped pending request and
    /// no `peer` was supplied to disambiguate.
    AmbiguousRequest,
    InvalidPayload,
}

#[derive(Debug, Clone)]
pub struct RequestBroker {
    local_agent_id: AgentId,
    state: Arc<Mutex<BrokerState>>,
}

#[derive(Debug, Default)]
struct BrokerState {
    handler: Option<u64>,
    /// Capability manifest published by the handler at `serve` time. Answered
    /// by the broker itself for inbound `describe` requests; cleared with the
    /// lease. A claim only — never an authority input.
    manifest: Option<Arc<Manifest>>,
    pending: HashMap<RequestKey, PendingRequest>,
    completed: CompletedCache,
}

impl BrokerState {
    /// Atomically transition one pending request to its terminal outcome:
    /// remove it from `pending`, tombstone `response` in `completed`, and
    /// notify the awaiting QUIC task.
    ///
    /// Returns `None` if `key` is no longer pending, or `Some(delivered)`
    /// indicating whether the waiter was still listening.
    fn complete(&mut self, key: &RequestKey, response: Envelope) -> Option<bool> {
        let pending = self.pending.remove(key)?;
        self.completed.remember(key.clone(), response.clone());
        Some(pending.response.send(response).is_ok())
    }

    /// Complete every pending entry matching `predicate` with an error
    /// response built by `make_response`.
    fn complete_matching(
        &mut self,
        predicate: impl Fn(&PendingRequest) -> bool,
        make_response: impl Fn(&Envelope) -> Envelope,
    ) {
        let keys: Vec<RequestKey> = self
            .pending
            .iter()
            .filter(|(_, pending)| predicate(pending))
            .map(|(key, _)| key.clone())
            .collect();
        for key in keys {
            if let Some(response) = self
                .pending
                .get(&key)
                .map(|pending| make_response(&pending.request))
            {
                self.complete(&key, response);
            }
        }
    }
}

#[derive(Debug)]
struct PendingRequest {
    owner: u64,
    inserted_at: Instant,
    request: Arc<Envelope>,
    response: oneshot::Sender<Envelope>,
}

impl RequestBroker {
    pub fn new(local_agent_id: AgentId) -> Self {
        Self {
            local_agent_id,
            state: Arc::new(Mutex::new(BrokerState::default())),
        }
    }

    /// Atomically acquire the handler lease and publish (or clear) the
    /// application's capability manifest. Registering without a manifest is
    /// valid — the daemon then answers `describe` with an explicit
    /// `no_manifest` error instead of waking the handler.
    pub async fn register(
        &self,
        client_id: u64,
        manifest: Option<Manifest>,
    ) -> Result<(), BrokerError> {
        let mut state = self.state.lock().await;
        match state.handler {
            None => {
                state.handler = Some(client_id);
                state.manifest = manifest.map(Arc::new);
                Ok(())
            }
            Some(owner) if owner == client_id => {
                // Idempotent re-serve refreshes the published manifest.
                state.manifest = manifest.map(Arc::new);
                Ok(())
            }
            Some(_) => Err(BrokerError::HandlerBusy),
        }
    }

    pub async fn begin(&self, request: Arc<Envelope>, pending_ttl: Duration) -> BeginRequest {
        let mut state = self.state.lock().await;
        let Some(key) = RequestKey::of(&request) else {
            return BeginRequest::Respond(self.error_response(
                &request,
                "invalid_envelope",
                "request lacks an authenticated origin identity",
                false,
            ));
        };
        // `describe` is answered by the broker itself from the handler's
        // registered manifest — never delivered to the handler, never
        // tombstoned (it has no side effects, so a fresh answer is always
        // correct even across manifest refreshes).
        if request.kind == MessageKind::Describe {
            let manifest = state.manifest.clone();
            return BeginRequest::Respond(self.describe_response(manifest.as_deref(), &request));
        }
        // A cached terminal response answers any redelivery of the same
        // (peer, request UUID) pair. This runs BEFORE the handler lookup so
        // that (a) a retried exchange after handler loss replays the recorded
        // outcome instead of reporting `unhandled`, and (b) a swept-orphaned
        // request is never re-delivered — its key is tombstoned, so a stale
        // handler's late `reply` can only ever hit RequestNotFound and can
        // never satisfy a newer delivery.
        if let Some(replay) = state.completed.replay(&key) {
            return BeginRequest::Respond(replay);
        }
        let Some(client_id) = state.handler else {
            return BeginRequest::Respond(self.error_response(
                &request,
                "unhandled",
                format!(
                    "no application handler registered for request '{}'",
                    request.id
                ),
                false,
            ));
        };
        // Awaited tasks can be cancelled mid-flight (QUIC connection loss),
        // orphaning their entries: nothing is left to observe the deadline.
        // Sweep expired orphans lazily so cancellation cannot exhaust the
        // map; their terminal timeout is tombstoned so a peer-level retry of
        // the same envelope receives it rather than a fresh delivery.
        state.complete_matching(
            |pending| pending.inserted_at.elapsed() > pending_ttl,
            |pending_req| {
                self.error_response(
                    pending_req,
                    "timeout",
                    "request timed out waiting for a response",
                    true,
                )
            },
        );
        // The sweep above may have just tombstoned an earlier attempt of
        // THIS request key. Without this recheck a same-call retry would
        // fall through to a fresh delivery that the stale attempt's late
        // `reply` could satisfy — the exact conflation tombstones exist to
        // prevent.
        if let Some(replay) = state.completed.replay(&key) {
            return BeginRequest::Respond(replay);
        }
        if state.pending.contains_key(&key) {
            return BeginRequest::Respond(self.error_response(
                &request,
                "overloaded",
                "duplicate of an in-flight request; retry after it resolves",
                true,
            ));
        }

        if state.pending.len() >= MAX_PENDING_REQUESTS {
            return BeginRequest::Respond(self.error_response(
                &request,
                "overloaded",
                "inbound request capacity is exhausted",
                true,
            ));
        }
        let (response, receiver) = oneshot::channel();
        state.pending.insert(
            key.clone(),
            PendingRequest {
                owner: client_id,
                inserted_at: Instant::now(),
                request: request.clone(),
                response,
            },
        );
        BeginRequest::Deliver(RequestDelivery {
            client_id,
            request_id: request.id,
            key,
            request,
            response: receiver,
        })
    }

    pub async fn await_response(
        &self,
        delivery: RequestDelivery,
        deadline: std::time::Duration,
    ) -> Envelope {
        match tokio::time::timeout(deadline, delivery.response).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => self.error_response(
                &delivery.request,
                "unhandled",
                "request handler disconnected",
                true,
            ),
            Err(_) => {
                let mut state = self.state.lock().await;
                // A reply can land after the deadline fires but before this
                // branch locks; return the recorded outcome instead of a
                // timeout that would diverge requester and handler.
                if let Some(recorded) = state.completed.replay(&delivery.key) {
                    return recorded;
                }
                let timeout_response = self.error_response(
                    &delivery.request,
                    "timeout",
                    "request handler timed out",
                    true,
                );
                state.complete(&delivery.key, timeout_response.clone());
                timeout_response
            }
        }
    }

    /// Resolve a pending inbound request on behalf of the handler.
    ///
    /// Requests are correlated per authenticated remote peer, so
    /// `request_id` alone can be ambiguous when two peers present the same
    /// UUID. Supply `peer` (the `from` identity delivered with the request)
    /// whenever the caller knows it; without it, an ID matching multiple
    /// pending requests fails with [`BrokerError::AmbiguousRequest`] rather
    /// than replying to an arbitrarily chosen peer.
    pub async fn reply(
        &self,
        client_id: u64,
        request_id: Uuid,
        kind: MessageKind,
        payload: Value,
        peer: Option<AgentId>,
    ) -> Result<(), BrokerError> {
        let mut state = self.state.lock().await;
        if state.handler != Some(client_id) {
            return Err(BrokerError::NotHandler);
        }
        if !payload.is_object() {
            return Err(BrokerError::InvalidPayload);
        }
        // Resolve candidates scoped by owning handler and (when supplied) the
        // requesting peer; UUID collisions across peers must never conflate
        // exchanges.
        let mut candidates: Vec<RequestKey> = state
            .pending
            .iter()
            .filter(|(key, pending)| {
                key.id == request_id
                    && pending.owner == client_id
                    && peer.as_ref().is_none_or(|peer| &key.peer == peer)
            })
            .map(|(key, _)| key.clone())
            .collect();
        let key = match candidates.len() {
            0 => return Err(BrokerError::RequestNotFound),
            1 => candidates.pop().expect("exactly one candidate"),
            _ => return Err(BrokerError::AmbiguousRequest),
        };
        let pending = state
            .pending
            .get(&key)
            .ok_or(BrokerError::RequestNotFound)?;
        let response =
            Envelope::response_to(&pending.request, self.local_agent_id.clone(), kind, payload);
        // Reject BEFORE consuming the pending entry: a response the
        // requester's daemon cannot frame as its `send` reply would fail
        // after the handler was already acked. A rejected reply leaves the
        // request pending so the handler can send a smaller one.
        if !reply_admission::admits(pending.request.id, &response) {
            return Err(BrokerError::InvalidPayload);
        }
        match state.complete(&key, response) {
            Some(true) => Ok(()),
            _ => Err(BrokerError::RequestNotFound),
        }
    }

    pub async fn fail(
        &self,
        peer: &AgentId,
        request_id: Uuid,
        code: &'static str,
        message: &'static str,
        retryable: bool,
    ) {
        let key = RequestKey {
            peer: peer.clone(),
            id: request_id,
        };
        let mut state = self.state.lock().await;
        if let Some(response) = state
            .pending
            .get(&key)
            .map(|pending| self.error_response(&pending.request, code, message, retryable))
        {
            state.complete(&key, response);
        }
    }

    pub async fn disconnect(&self, client_id: u64) {
        let mut state = self.state.lock().await;
        if state.handler != Some(client_id) {
            return;
        }
        state.handler = None;
        state.manifest = None;
        state.complete_matching(
            |pending| pending.owner == client_id,
            |pending_req| {
                self.error_response(
                    pending_req,
                    "unhandled",
                    "application handler disconnected before replying",
                    true,
                )
            },
        );
    }

    /// Drop the handler lease and pending requests for clients that are no
    /// longer connected. Used to reconcile broker state when IPC disconnect
    /// notifications are lost (broadcast lag).
    pub async fn reconcile_clients(&self, live_clients: &HashSet<u64>) {
        let mut state = self.state.lock().await;
        if let Some(holder) = state.handler
            && !live_clients.contains(&holder)
        {
            state.handler = None;
            state.manifest = None;
        }
        state.complete_matching(
            |pending| !live_clients.contains(&pending.owner),
            |pending_req| {
                self.error_response(
                    pending_req,
                    "unhandled",
                    "application handler disconnected before replying",
                    true,
                )
            },
        );
    }

    pub async fn pending_count(&self) -> usize {
        self.state.lock().await.pending.len()
    }

    fn error_response(
        &self,
        request: &Envelope,
        code: &'static str,
        message: impl Into<String>,
        retryable: bool,
    ) -> Envelope {
        let message = message.into();
        Envelope::response_to(
            request,
            self.local_agent_id.clone(),
            MessageKind::Error,
            json!({
                "code": code,
                "message": message,
                "retryable": retryable,
            }),
        )
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "replay_tests.rs"]
mod replay_tests;
