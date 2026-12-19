//! Established QUIC connection loop, stream framing, outbound send phases,
//! and inbound unidirectional/bidirectional stream handlers.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::CertificateDer;
use serde_json::json;
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::message::{AgentId, Envelope, MessageKind};

use super::MAX_MESSAGE_SIZE_USIZE;
use super::quic_transport::ResponseHandlerFn;
use super::tls::extract_ed25519_pubkey_from_cert_der;

// ---------------------------------------------------------------------------
// Framing helpers — stream-delimited read/write on QUIC streams
// ---------------------------------------------------------------------------

pub(crate) async fn write_framed(stream: &mut quinn::SendStream, bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_MESSAGE_SIZE_USIZE {
        return Err(anyhow!("message too large for framing"));
    }

    stream
        .write_all(bytes)
        .await
        .context("failed to write frame body")?;
    Ok(())
}

pub(crate) async fn read_framed(stream: &mut quinn::RecvStream) -> Result<Vec<u8>> {
    let buf = stream
        .read_to_end(MAX_MESSAGE_SIZE_USIZE)
        .await
        .context("failed to read frame body")?;
    Ok(buf)
}

// ---------------------------------------------------------------------------
// Send errors & whole-exchange deadline accounting
// ---------------------------------------------------------------------------

/// A transport send failure annotated with delivery ambiguity and timeout
/// classification.
///
/// `ambiguous` is true once payload bytes may already have reached the peer:
/// retrying such a send can duplicate application delivery, which violates
/// AXON's at-most-once guarantee for fire-and-forget messages. The boundary is
/// PAYLOAD bytes, not connection establishment: a failure after connecting but
/// before any payload byte is written is provably undelivered and safe to
/// refresh-and-retry.
///
/// `timed_out` marks budget exhaustion so callers surface the distinct
/// `timeout` IPC code instead of `peer_unreachable` (spec/IPC.md §5).
#[derive(Debug)]
pub struct SendError {
    pub inner: anyhow::Error,
    pub ambiguous: bool,
    pub timed_out: bool,
    /// True when the local envelope could not be wire-encoded within
    /// `MAX_MESSAGE_SIZE` before any connection slot was touched.
    pub message_too_large: bool,
}

impl SendError {
    pub(crate) fn pre_send(inner: anyhow::Error) -> Self {
        Self {
            inner,
            ambiguous: false,
            timed_out: false,
            message_too_large: false,
        }
    }

    pub(crate) fn message_too_large(inner: anyhow::Error) -> Self {
        Self {
            inner,
            ambiguous: false,
            timed_out: false,
            message_too_large: true,
        }
    }

    fn ambiguous(inner: anyhow::Error) -> Self {
        Self {
            inner,
            ambiguous: true,
            timed_out: false,
            message_too_large: false,
        }
    }

    /// Budget exhaustion before any payload byte was written (dial lock,
    /// resolution, handshake, stream open, or pre-write check).
    pub(crate) fn pre_send_timeout(inner: anyhow::Error) -> Self {
        Self {
            inner,
            ambiguous: false,
            timed_out: true,
            message_too_large: false,
        }
    }

    /// Budget exhaustion after payload bytes may have been written.
    fn timeout(inner: anyhow::Error) -> Self {
        Self {
            inner,
            ambiguous: true,
            timed_out: true,
            message_too_large: false,
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.inner)
    }
}

/// Whether a failed exchange may be retried once on a refreshed connection.
/// Requests keep the single documented transport-level retry (DEC-016): reply
/// correlation is at-most-one-reply, not exactly-once execution. Fire-and-
/// forget kinds retry only when failure is provably pre-delivery.
pub(crate) fn retry_permitted(kind: &MessageKind, error: &SendError) -> bool {
    kind.expects_response() || !error.ambiguous
}

/// Remaining budget before `deadline` for a phase where NO payload byte has
/// been written yet (exhaustion stays non-ambiguous).
pub(crate) fn remaining_budget(
    deadline: Instant,
    phase: &'static str,
) -> Result<Duration, SendError> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| SendError::pre_send_timeout(anyhow!("send budget exhausted before {phase}")))
}

/// Remaining budget for a phase after payload bytes may already have reached
/// the peer (exhaustion is ambiguous so callers retain the retry warning).
pub(crate) fn remaining_budget_after_write(
    deadline: Instant,
    phase: &'static str,
) -> Result<Duration, SendError> {
    deadline
        .checked_duration_since(Instant::now())
        .ok_or_else(|| SendError::timeout(anyhow!("send budget exhausted before {phase}")))
}

// ---------------------------------------------------------------------------
// Outbound send paths
// ---------------------------------------------------------------------------

pub(crate) async fn send_unidirectional(
    connection: &quinn::Connection,
    wire_bytes: &[u8],
    deadline: Instant,
) -> Result<(), SendError> {
    let mut stream = tokio::time::timeout(
        remaining_budget(deadline, "uni stream open")?,
        connection.open_uni(),
    )
    .await
    .map_err(|_| SendError::pre_send_timeout(anyhow!("uni stream open exceeded send budget")))?
    .map_err(|err| {
        SendError::pre_send(anyhow::Error::new(err).context("failed to open uni stream"))
    })?;
    // Past this point payload bytes may reach the peer: failures are ambiguous.
    tokio::time::timeout(
        remaining_budget(deadline, "uni frame write")?,
        write_framed(&mut stream, wire_bytes),
    )
    .await
    .map_err(|_| SendError::timeout(anyhow!("uni frame write exceeded send budget")))?
    .map_err(|err| SendError::ambiguous(err.context("uni frame write failed")))?;
    stream.finish().map_err(|err| {
        SendError::ambiguous(anyhow::Error::new(err).context("failed to finish uni stream"))
    })?;
    Ok(())
}

pub(crate) async fn send_request(
    connection: &quinn::Connection,
    peer_id: &AgentId,
    request_id: Uuid,
    wire_bytes: &[u8],
    local_agent_id: &AgentId,
    deadline: Instant,
) -> Result<Envelope, SendError> {
    let (mut send, mut recv) = tokio::time::timeout(
        remaining_budget(deadline, "bidi stream open")?,
        connection.open_bi(),
    )
    .await
    .map_err(|_| SendError::pre_send_timeout(anyhow!("bidi stream open exceeded send budget")))?
    .map_err(|err| {
        SendError::pre_send(anyhow::Error::new(err).context("failed to open bidi stream"))
    })?;
    // Pre-write budget exhaustion stays non-ambiguous; in-flight write timeout
    // is ambiguous because partial/complete bytes may already have reached the peer.
    tokio::time::timeout(
        remaining_budget(deadline, "request frame write")?,
        write_framed(&mut send, wire_bytes),
    )
    .await
    .map_err(|_| SendError::timeout(anyhow!("request frame write exceeded send budget")))?
    .map_err(|err| SendError::ambiguous(err.context("request frame write failed")))?;
    send.finish().map_err(|err| {
        SendError::ambiguous(anyhow::Error::new(err).context("failed to finish request stream"))
    })?;

    let response_budget = remaining_budget_after_write(deadline, "response read")?;
    let timeout_label = if response_budget.as_millis() < 1000 {
        format!("{}ms", response_budget.as_millis())
    } else {
        format!("{}s", response_budget.as_secs())
    };
    let response_bytes = timeout(response_budget, read_framed(&mut recv))
        .await
        .map_err(|_| SendError::timeout(anyhow!("request timed out after {timeout_label}")))?
        .map_err(SendError::ambiguous)?;
    let mut response = serde_json::from_slice::<Envelope>(&response_bytes).map_err(|err| {
        SendError::ambiguous(anyhow::Error::new(err).context("failed to decode response envelope"))
    })?;
    response
        .compact_payload()
        .map_err(|err| SendError::ambiguous(err.context("failed to compact response payload")))?;
    response
        .validate()
        .map_err(|err| SendError::ambiguous(err.context("response envelope failed validation")))?;
    validate_bidi_response(&response, request_id).map_err(SendError::ambiguous)?;
    overwrite_authenticated_identity(&mut response, peer_id, local_agent_id);
    Ok(response)
}

fn validate_bidi_response(response: &Envelope, request_id: Uuid) -> Result<()> {
    if !response.kind.is_response() {
        bail!(
            "bidirectional reply must use response|error kind, got {}",
            response.kind
        );
    }
    if response.ref_id != Some(request_id) {
        bail!(
            "bidirectional reply ref {:?} does not match request {}",
            response.ref_id,
            request_id
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Default error response & authenticated peer-ID derivation
// ---------------------------------------------------------------------------

/// Default response for unhandled bidi requests when no response handler is
/// registered (or the handler returns `None`).
pub fn default_error_response(request: &Envelope, local_agent_id: &str) -> Envelope {
    Envelope::response_to(
        request,
        AgentId::parse(local_agent_id).expect("transport local Agent ID is validated at bind"),
        MessageKind::Error,
        json!({
            "code": "unhandled",
            "message": format!(
                "no application handler registered for request '{}'",
                request.id
            ),
            "retryable": false,
        }),
    )
}

/// Derive the canonical authenticated [`AgentId`] directly from the peer's
/// mTLS certificate public key (no intermediate base64 round-trip).
pub(crate) fn derive_peer_id_from_connection(connection: &quinn::Connection) -> Result<AgentId> {
    let identity = connection
        .peer_identity()
        .ok_or_else(|| anyhow!("peer did not provide an identity"))?;
    let certs = identity
        .downcast::<Vec<CertificateDer>>()
        .map_err(|_| anyhow!("peer identity was not a rustls certificate chain"))?;
    let cert = certs
        .first()
        .ok_or_else(|| anyhow!("peer certificate chain is empty"))?;
    let pubkey = extract_ed25519_pubkey_from_cert_der(cert.as_ref())?;
    AgentId::from_pubkey_bytes(&pubkey)
}

fn overwrite_authenticated_identity(
    envelope: &mut Envelope,
    peer_id: &AgentId,
    local_agent_id: &AgentId,
) {
    envelope.from = Some(peer_id.clone());
    envelope.to = Some(local_agent_id.clone());
}

// ---------------------------------------------------------------------------
// Inbound connection loop & stream handlers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ConnectionContext {
    local_agent_id: AgentId,
    inbound_tx: broadcast::Sender<Arc<Envelope>>,
    response_handler: Option<ResponseHandlerFn>,
    inbound_read_timeout: Duration,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_connection(
    connection: quinn::Connection,
    peer_id: AgentId,
    local_agent_id: AgentId,
    inbound_tx: broadcast::Sender<Arc<Envelope>>,
    cancel: CancellationToken,
    response_handler: Option<ResponseHandlerFn>,
    inbound_read_timeout: Duration,
) {
    let ctx = Arc::new(ConnectionContext {
        local_agent_id,
        inbound_tx,
        response_handler,
        inbound_read_timeout,
    });
    let mut streams = JoinSet::new();

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                debug!("connection loop shutting down via cancellation");
                break;
            }
            uni = connection.accept_uni() => {
                match uni {
                    Ok(recv) => {
                        let ctx = ctx.clone();
                        let peer_id = peer_id.clone();
                        streams.spawn(async move {
                            handle_uni_stream(&ctx, &peer_id, recv).await;
                        });
                    }
                    Err(_) => break,
                }
            }
            bi = connection.accept_bi() => {
                match bi {
                    Ok((send, recv)) => {
                        let ctx = ctx.clone();
                        let peer_id = peer_id.clone();
                        streams.spawn(async move {
                            handle_bidi_stream(&ctx, &peer_id, send, recv).await;
                        });
                    }
                    Err(_) => break,
                }
            }
            finished = streams.join_next(), if !streams.is_empty() => {
                // Reap completed stream tasks so handles cannot accumulate
                // over a long-lived connection's lifetime.
                match finished {
                    Some(Ok(())) => {}
                    Some(Err(err)) => warn!(error = %err, "stream task failed"),
                    None => {}
                }
            }
        }
    }

    streams.abort_all();
    while streams.join_next().await.is_some() {}
}

async fn handle_uni_stream(
    ctx: &ConnectionContext,
    peer_id: &AgentId,
    mut recv: quinn::RecvStream,
) {
    match timeout(ctx.inbound_read_timeout, read_framed(&mut recv)).await {
        Ok(Ok(bytes)) => match serde_json::from_slice::<Envelope>(&bytes) {
            Ok(mut envelope) => {
                if let Err(err) = envelope.compact_payload() {
                    debug!(error = %err, "dropping uni envelope with invalid payload");
                    return;
                }
                overwrite_authenticated_identity(&mut envelope, peer_id, &ctx.local_agent_id);
                if !envelope.kind.is_allowed_on_unidirectional() {
                    debug!(kind = %envelope.kind, "dropping kind that is invalid on uni stream");
                } else if let Err(err) = envelope.validate() {
                    debug!(error = %err, "dropping invalid uni envelope");
                } else {
                    let _ = ctx.inbound_tx.send(Arc::new(envelope));
                }
            }
            Err(err) => {
                warn!(
                    error = %bounded_malformed_reason(&err),
                    peer = %peer_id,
                    "dropping malformed uni envelope"
                );
            }
        },
        Ok(Err(err)) => {
            warn!(error = %err, peer = %peer_id, "failed reading uni stream");
        }
        Err(_) => {
            warn!(peer = %peer_id, "uni stream read timed out");
        }
    }
}

async fn handle_authenticated_bidi(
    ctx: &ConnectionContext,
    request: Envelope,
    mut send: quinn::SendStream,
) {
    if let Err(err) = request.validate() {
        let response = Envelope::response_to(
            &request,
            ctx.local_agent_id.clone(),
            MessageKind::Error,
            json!({
                "code": "invalid_envelope",
                "message": format!("envelope validation failed: {err}"),
                "retryable": false,
            }),
        );
        send_response(&mut send, &response, ctx.inbound_read_timeout).await;
    } else if let MessageKind::Unknown(kind) = &request.kind {
        let response = Envelope::response_to(
            &request,
            ctx.local_agent_id.clone(),
            MessageKind::Error,
            json!({
                "code": "unsupported_kind",
                "message": format!(
                    "unsupported message kind '{}' on bidirectional stream",
                    kind.chars().take(64).collect::<String>()
                ),
                "retryable": false,
            }),
        );
        send_response(&mut send, &response, ctx.inbound_read_timeout).await;
    } else if !request.kind.expects_response() {
        let response = Envelope::response_to(
            &request,
            ctx.local_agent_id.clone(),
            MessageKind::Error,
            json!({
                "code": "invalid_envelope",
                "message": format!("message kind '{}' cannot initiate a bidirectional stream", request.kind),
                "retryable": false,
            }),
        );
        send_response(&mut send, &response, ctx.inbound_read_timeout).await;
    } else {
        let request_arc = Arc::new(request.clone());
        let response = if let Some(ref handler) = ctx.response_handler {
            match handler(request_arc).await {
                Some(resp) => resp,
                None => default_error_response(&request, ctx.local_agent_id.as_str()),
            }
        } else {
            default_error_response(&request, ctx.local_agent_id.as_str())
        };
        send_response(&mut send, &response, ctx.inbound_read_timeout).await;
    }
}

async fn handle_bidi_stream(
    ctx: &ConnectionContext,
    peer_id: &AgentId,
    send: quinn::SendStream,
    mut recv: quinn::RecvStream,
) {
    let mut request = match timeout(ctx.inbound_read_timeout, read_framed(&mut recv)).await {
        Ok(Ok(bytes)) => match serde_json::from_slice::<Envelope>(&bytes) {
            Ok(mut r) => {
                if let Err(err) = r.compact_payload() {
                    warn!(error = %err, peer = %peer_id, "dropping bidi envelope with invalid payload");
                    return;
                }
                r
            }
            Err(err) => {
                warn!(
                    error = %bounded_malformed_reason(&err),
                    peer = %peer_id,
                    "dropping malformed bidi envelope"
                );
                return;
            }
        },
        Ok(Err(err)) => {
            warn!(error = %err, peer = %peer_id, "failed reading bidi stream");
            return;
        }
        Err(_) => {
            warn!(peer = %peer_id, "bidi stream read timed out");
            return;
        }
    };

    overwrite_authenticated_identity(&mut request, peer_id, &ctx.local_agent_id);
    handle_authenticated_bidi(ctx, request, send).await;
}

/// Cap logged serde_json errors so attacker-controlled fragments cannot flood
/// warning logs (spec/SPEC.md §9).
fn bounded_malformed_reason(err: &serde_json::Error) -> String {
    const MAX_CHARS: usize = 256;
    let text = err.to_string();
    let mut bounded: String = text.chars().take(MAX_CHARS).collect();
    if bounded.len() < text.len() {
        bounded.push('…');
    }
    bounded
}

async fn send_response(send: &mut quinn::SendStream, response: &Envelope, write_timeout: Duration) {
    if let Ok(response_bytes) = response.wire_encode()
        && matches!(
            timeout(write_timeout, write_framed(send, &response_bytes)).await,
            Ok(Ok(()))
        )
    {
        let _ = send.finish();
    }
}

#[cfg(test)]
#[path = "connection_tests.rs"]
mod tests;
