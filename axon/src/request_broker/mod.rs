//! Inbound request ownership: single connection-bound IPC handler lease,
//! peer-scoped pending request correlation, daemon-answered `describe`
//! manifests, reply framing admission, and bounded completion tombstones.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

use crate::ipc::{DaemonReply, MAX_REQ_ID_BYTES, encode_reply_line};
use crate::manifest::Manifest;
use crate::message::{AgentId, Envelope, MAX_MESSAGE_SIZE, MessageKind};

pub const MAX_PENDING_REQUESTS: usize = 1024;
const MAX_COMPLETED_CACHE_ENTRIES: usize = 256;
const MAX_COMPLETED_CACHE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug)]
pub struct RequestDelivery {
    pub client_id: u64,
    pub request_id: Uuid,
    request: Arc<Envelope>,
    key: RequestKey,
    response: oneshot::Receiver<Envelope>,
}

/// Correlation key scoped to the authenticated remote peer.
///
/// Request UUIDs are chosen by the remote side, so two peers can present the
/// same UUID. Pending entries and cached terminal responses are keyed by
/// `(peer, uuid)` so one peer's outcome can never be replayed to or satisfied
/// by another peer's exchange.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RequestKey {
    peer: AgentId,
    id: Uuid,
}

impl RequestKey {
    fn of(envelope: &Envelope) -> Option<Self> {
        envelope.from.as_ref().map(|peer| Self {
            peer: peer.clone(),
            id: envelope.id,
        })
    }
}

#[derive(Debug)]
struct CompletedResponse {
    key: RequestKey,
    response: Envelope,
    wire_bytes: usize,
}

/// Bounded cache of completed terminal outcomes so transport-level retries
/// replay the recorded outcome without re-executing application side effects.
#[derive(Debug, Default)]
struct CompletedCache {
    queue: VecDeque<CompletedResponse>,
    total_bytes: usize,
}

impl CompletedCache {
    fn remember(&mut self, key: RequestKey, response: Envelope) {
        let wire_bytes = serde_json::to_vec(&response)
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        if wire_bytes > MAX_COMPLETED_CACHE_BYTES {
            return;
        }
        while self.total_bytes + wire_bytes > MAX_COMPLETED_CACHE_BYTES
            || self.queue.len() >= MAX_COMPLETED_CACHE_ENTRIES
        {
            let Some(evicted) = self.queue.pop_front() else {
                break;
            };
            self.total_bytes -= evicted.wire_bytes;
        }
        self.total_bytes += wire_bytes;
        self.queue.push_back(CompletedResponse {
            key,
            response,
            wire_bytes,
        });
    }

    fn replay(&self, key: &RequestKey) -> Option<Envelope> {
        self.queue
            .iter()
            .find(|entry| &entry.key == key)
            .map(|entry| entry.response.clone())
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
    /// directly for inbound `describe` requests and cleared with the lease.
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

    /// Atomically acquire (or refresh) the single handler lease and published
    /// capability manifest.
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
        // `describe` is answered directly from the registered manifest without
        // waking the handler or entering the tombstone cache (side-effect free).
        if request.kind == MessageKind::Describe {
            let manifest = state.manifest.clone();
            return BeginRequest::Respond(self.describe_response(manifest.as_deref(), &request));
        }
        // Replay cached terminal outcomes before handler lookup so retries
        // after handler disconnect or orphan sweep never trigger re-delivery.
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
        // Lazily sweep orphaned entries left behind by cancelled QUIC tasks.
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
        // Recheck tombstones in case the sweep above just expired an earlier
        // attempt of THIS key.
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

    pub async fn await_response(&self, delivery: RequestDelivery, deadline: Duration) -> Envelope {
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
                // branch acquires the lock; return the recorded outcome so
                // requester and handler never diverge.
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
        // Validate against both wire and requester-side IPC framing BEFORE
        // consuming the pending entry so the handler can retry with a smaller
        // payload if rejected.
        if !admits_reply_frame(pending.request.id, &response) {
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
    /// longer connected (used to recover after lagged disconnect notifications).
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

    fn describe_response(&self, manifest: Option<&Manifest>, request: &Envelope) -> Envelope {
        let Some(manifest) = manifest else {
            return self.error_response(
                request,
                "no_manifest",
                "no capability manifest registered; the application handler has not published one (serve with a manifest to publish it)",
                false,
            );
        };
        let payload = manifest
            .to_payload_value()
            .unwrap_or_else(|_| json!({"services": []}));
        let response = Envelope::response_to(
            request,
            self.local_agent_id.clone(),
            MessageKind::Response,
            payload,
        );
        match response.wire_encode() {
            Ok(bytes) if bytes.len() <= MAX_MESSAGE_SIZE as usize => response,
            _ => self.error_response(
                request,
                "manifest_too_large",
                "registered capability manifest exceeds the wire limit",
                false,
            ),
        }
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

/// True when `response` fits both the QUIC wire frame (`MAX_MESSAGE_SIZE`) and
/// the requester daemon's `DaemonReply::SendOk` IPC line, reserving the
/// worst-case JSON-escaped `req_id` (`MAX_REQ_ID_BYTES` × 6 bytes for `\u0000`).
fn admits_reply_frame(msg_id: Uuid, response: &Envelope) -> bool {
    let wire_fits = response
        .wire_encode()
        .is_ok_and(|bytes| bytes.len() <= MAX_MESSAGE_SIZE as usize);
    if !wire_fits {
        return false;
    }
    let worst_case_req_id = "\u{0}".repeat(MAX_REQ_ID_BYTES);
    let send_reply = DaemonReply::SendOk {
        ok: true,
        msg_id,
        req_id: Some(worst_case_req_id),
        response: Some(response.clone()),
    };
    encode_reply_line(&send_reply).is_ok()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "replay_tests.rs"]
mod replay_tests;

#[cfg(test)]
#[path = "describe_tests.rs"]
mod describe_tests;
