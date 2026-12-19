//! Inbound request ownership: single connection-bound IPC handler lease,
//! peer-scoped pending request correlation, daemon-answered `describe`
//! manifests, reply framing admission, and bounded completion tombstones.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

use crate::ipc::{MAX_IPC_LINE_LENGTH, MAX_REQ_ID_BYTES};
use crate::manifest::Manifest;
use crate::message::{AgentId, Envelope, MAX_MESSAGE_SIZE, MessageKind};

pub const MAX_PENDING_REQUESTS: usize = 1024;
const MAX_COMPLETED_CACHE_ENTRIES: usize = 256;
const MAX_COMPLETED_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Exact byte length of the `DaemonReply::SendOk` JSON wrapper excluding the
/// `response` envelope body itself, reserving a 36-byte UUID `msg_id`,
/// worst-case JSON-escaped `req_id` (`\u0000` × `MAX_REQ_ID_BYTES`), and the
/// trailing `\n`:
/// `{"ok":true,"msg_id":"<36>","req_id":"<6*MAX_REQ_ID_BYTES>","response":}\n`
const SEND_OK_WORST_CASE_OVERHEAD: usize =
    r#"{"ok":true,"msg_id":"","req_id":"","response":}"#.len() + 36 + (MAX_REQ_ID_BYTES * 6) + 1;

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
        self.remember_with_size(key, response, wire_bytes);
    }

    fn remember_with_size(&mut self, key: RequestKey, response: Envelope, wire_bytes: usize) {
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

/// Active IPC handler lease coupled with its optional published capability
/// manifest. Bundling both into one struct makes `(no handler, live manifest)`
/// unrepresentable: dropping or replacing the lease always drops the manifest.
#[derive(Debug)]
struct HandlerLease {
    client_id: u64,
    manifest: Option<Arc<Manifest>>,
}

#[derive(Debug, Default)]
struct BrokerState {
    handler: Option<HandlerLease>,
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

    fn complete_with_size(
        &mut self,
        key: &RequestKey,
        response: Envelope,
        serialized_bytes: usize,
    ) -> Option<bool> {
        let pending = self.pending.remove(key)?;
        if pending.response.is_closed() {
            // The originating QUIC stream task is already gone: do NOT cache
            // the handler's reply (which we are about to reject with
            // `RequestNotFound`), or a transport retry would deliver a payload
            // the handler was told failed. Tombstone an explicit retryable
            // error instead.
            let closed_err = Envelope::response_to(
                &pending.request,
                response
                    .from
                    .clone()
                    .expect("broker reply always sets local from"),
                MessageKind::Error,
                json!({
                    "code": "unhandled",
                    "message": "request stream closed before reply could be delivered",
                    "retryable": true,
                }),
            );
            self.completed.remember(key.clone(), closed_err);
            return Some(false);
        }
        self.completed
            .remember_with_size(key.clone(), response.clone(), serialized_bytes);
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
    fn resolve_reply_key(
        &self,
        client_id: u64,
        request_id: Uuid,
        peer: Option<AgentId>,
    ) -> Result<RequestKey, BrokerError> {
        if let Some(peer_id) = peer {
            let key = RequestKey {
                peer: peer_id,
                id: request_id,
            };
            return if self
                .pending
                .get(&key)
                .is_some_and(|pending| pending.owner == client_id)
            {
                Ok(key)
            } else {
                Err(BrokerError::RequestNotFound)
            };
        }
        let mut candidates: Vec<RequestKey> = self
            .pending
            .iter()
            .filter(|(key, pending)| key.id == request_id && pending.owner == client_id)
            .map(|(key, _)| key.clone())
            .collect();
        match candidates.len() {
            0 => Err(BrokerError::RequestNotFound),
            1 => Ok(candidates.pop().expect("exactly one candidate")),
            _ => Err(BrokerError::AmbiguousRequest),
        }
    }

    fn sweep_expired(&mut self, local_agent_id: &AgentId, pending_ttl: Duration) {
        self.complete_matching(
            |pending| pending.inserted_at.elapsed() > pending_ttl,
            |pending_req| {
                build_error_response(
                    local_agent_id,
                    pending_req,
                    "timeout",
                    "request timed out waiting for a response",
                    true,
                )
            },
        );
    }

    fn complete_disconnected_pending(
        &mut self,
        local_agent_id: &AgentId,
        predicate: impl Fn(&PendingRequest) -> bool,
    ) {
        self.complete_matching(predicate, |pending_req| {
            build_error_response(
                local_agent_id,
                pending_req,
                "unhandled",
                "application handler disconnected before replying",
                true,
            )
        });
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
        match &mut state.handler {
            None => {
                state.handler = Some(HandlerLease {
                    client_id,
                    manifest: manifest.map(Arc::new),
                });
                Ok(())
            }
            Some(lease) if lease.client_id == client_id => {
                lease.manifest = manifest.map(Arc::new);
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
        if request.kind == MessageKind::Describe {
            let manifest = state
                .handler
                .as_ref()
                .and_then(|lease| lease.manifest.clone());
            return BeginRequest::Respond(self.describe_response(manifest.as_deref(), &request));
        }
        if let Some(replay) = state.completed.replay(&key) {
            return BeginRequest::Respond(replay);
        }
        let Some(client_id) = state.handler.as_ref().map(|lease| lease.client_id) else {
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
        state.sweep_expired(&self.local_agent_id, pending_ttl);
        if let Some(replay) = state.completed.replay(&key) {
            return BeginRequest::Respond(replay);
        }
        self.admit_pending(&mut state, client_id, key, request)
    }

    fn admit_pending(
        &self,
        state: &mut BrokerState,
        client_id: u64,
        key: RequestKey,
        request: Arc<Envelope>,
    ) -> BeginRequest {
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
        mut delivery: RequestDelivery,
        deadline: Duration,
    ) -> Envelope {
        match tokio::time::timeout(deadline, &mut delivery.response).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => self.error_response(
                &delivery.request,
                "unhandled",
                "request handler disconnected",
                true,
            ),
            Err(_) => {
                let mut state = self.state.lock().await;
                // Keep `delivery.response` alive until `state` is locked so a
                // handler reply racing the deadline either lands on the live
                // channel (handler gets Ok AND requester receives that exact
                // reply regardless of CompletedCache eviction) or loses the
                // lock to us (handler gets RequestNotFound AND requester gets
                // timeout) — handler and requester never diverge.
                if let Ok(response) = delivery.response.try_recv() {
                    return response;
                }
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
        if state
            .handler
            .as_ref()
            .is_none_or(|lease| lease.client_id != client_id)
        {
            return Err(BrokerError::NotHandler);
        }
        if !kind.is_response() || !payload.is_object() {
            return Err(BrokerError::InvalidPayload);
        }
        let key = state.resolve_reply_key(client_id, request_id, peer)?;
        let pending = state
            .pending
            .get(&key)
            .ok_or(BrokerError::RequestNotFound)?;
        let response =
            Envelope::response_to(&pending.request, self.local_agent_id.clone(), kind, payload);
        let Some(serialized_bytes) = admitted_reply_size(&response) else {
            return Err(BrokerError::InvalidPayload);
        };
        match state.complete_with_size(&key, response, serialized_bytes) {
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
        if state
            .handler
            .as_ref()
            .is_none_or(|lease| lease.client_id != client_id)
        {
            return;
        }
        state.handler = None;
        state.complete_disconnected_pending(&self.local_agent_id, |pending| {
            pending.owner == client_id
        });
    }

    /// Drop the handler lease and pending requests for clients that are no
    /// longer connected (used to recover after lagged disconnect notifications).
    pub async fn reconcile_clients(&self, live_clients: &HashSet<u64>) {
        let mut state = self.state.lock().await;
        if state
            .handler
            .as_ref()
            .is_some_and(|lease| !live_clients.contains(&lease.client_id))
        {
            state.handler = None;
        }
        state.complete_disconnected_pending(&self.local_agent_id, |pending| {
            !live_clients.contains(&pending.owner)
        });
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
        build_error_response(&self.local_agent_id, request, code, message, retryable)
    }
}

fn build_error_response(
    local_agent_id: &AgentId,
    request: &Envelope,
    code: &'static str,
    message: impl Into<String>,
    retryable: bool,
) -> Envelope {
    let message = message.into();
    Envelope::response_to(
        request,
        local_agent_id.clone(),
        MessageKind::Error,
        json!({
            "code": code,
            "message": message,
            "retryable": retryable,
        }),
    )
}

/// Return the serialized `Envelope` byte length when `response` fits the
/// requester daemon's worst-case `DaemonReply::SendOk` IPC line (which is
/// strictly tighter than the 65,536-byte QUIC wire frame), or `None` if it
/// exceeds the bound.
fn admitted_reply_size(response: &Envelope) -> Option<usize> {
    let serialized = serde_json::to_vec(response).ok()?;
    let env_len = serialized.len();
    if env_len + SEND_OK_WORST_CASE_OVERHEAD > MAX_IPC_LINE_LENGTH {
        return None;
    }
    Some(env_len)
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
