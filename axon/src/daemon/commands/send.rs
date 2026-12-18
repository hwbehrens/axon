//! Outbound `send` command execution and phase-aware timeout/error mapping
//! (spec/IPC.md §4.1, §5, Q-011).

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::Value;
use uuid::Uuid;

use crate::ipc::{DaemonReply, IpcErrorCode, IpcSendKind};
use crate::message::{AgentId, Envelope};
use crate::transport::{REQUEST_TIMEOUT, SendError};

use super::{CommandFailure, DaemonContext, error_reply};

/// Upper bound for caller-supplied `timeout_secs` (spec/IPC.md §4.1).
/// Keeps `Instant::now() + timeout` arithmetic overflow-free while comfortably
/// exceeding interactive request durations.
pub(super) const MAX_REQUEST_TIMEOUT_SECS: u64 = 3600;

pub(in crate::daemon) async fn handle(
    ctx: &DaemonContext,
    to: AgentId,
    kind: IpcSendKind,
    payload: Value,
    timeout_secs: Option<u64>,
    ref_id: Option<Uuid>,
    req_id: Option<String>,
) -> DaemonReply {
    match send(ctx, to, kind, payload, timeout_secs, ref_id).await {
        Ok((msg_id, response)) => DaemonReply::SendOk {
            ok: true,
            msg_id,
            req_id,
            response,
        },
        Err(failure) => error_reply(failure, req_id),
    }
}

async fn send(
    ctx: &DaemonContext,
    to: AgentId,
    kind: IpcSendKind,
    payload: Value,
    timeout_secs: Option<u64>,
    ref_id: Option<Uuid>,
) -> std::result::Result<(Uuid, Option<Envelope>), CommandFailure> {
    if to == ctx.local_agent_id {
        return Err(CommandFailure::new(
            IpcErrorCode::SelfSend,
            IpcErrorCode::SelfSend.message(),
        ));
    }
    if ctx.directory.get_enrolled(&to).await.is_none() {
        return Err(CommandFailure::new(
            IpcErrorCode::PeerNotFound,
            IpcErrorCode::PeerNotFound.message(),
        ));
    }
    let timeout = send_timeout(kind, timeout_secs)?;
    let mut envelope = Envelope::new(
        ctx.local_agent_id.clone(),
        to.clone(),
        kind.as_message_kind(),
        payload,
    );
    envelope.ref_id = ref_id;
    envelope
        .validate()
        .map_err(|err| CommandFailure::new(IpcErrorCode::InvalidCommand, err.to_string()))?;
    // Enforce the QUIC wire size limit locally before touching transport so an
    // oversized payload (e.g. expanded JSON floats) fails with
    // `message_too_large` without dialing or tearing down a healthy slot.
    envelope
        .wire_encode()
        .map_err(|err| CommandFailure::new(IpcErrorCode::MessageTooLarge, err.to_string()))?;
    let msg_id = envelope.id;

    // No outer `tokio::time::timeout` here: dropping the send future on a
    // deadline would skip `send_to`'s retirement of the exact failed
    // connection. The budget is enforced inside the transport so every
    // failure returns normally through the retirement path.
    match ctx.transport.send_to(&to, envelope, timeout).await {
        Ok(response) => {
            ctx.counters.sent.fetch_add(1, Ordering::Relaxed);
            if response.is_some() {
                ctx.counters.received.fetch_add(1, Ordering::Relaxed);
            }
            Ok((msg_id, response))
        }
        Err(err) => Err(send_failure(kind, err)),
    }
}

/// Map a transport send failure onto an instructive IPC error
/// (spec/IPC.md §4.1, §5, Q-011). Budget exhaustion is `timeout` for every
/// kind, and post-write ambiguity surfaces explicitly so callers know a retry
/// could duplicate delivery.
fn send_failure(kind: IpcSendKind, err: SendError) -> CommandFailure {
    if err.timed_out {
        let message = if err.ambiguous {
            match kind {
                IpcSendKind::Message => "send timed out; delivery status unknown".to_string(),
                IpcSendKind::Request => {
                    "request timed out waiting for a response; delivery status unknown".to_string()
                }
                IpcSendKind::Describe => {
                    "describe timed out waiting for a response; delivery status unknown".to_string()
                }
            }
        } else {
            match kind {
                IpcSendKind::Message => {
                    format!("message send timed out before delivery: {}", err.inner)
                }
                IpcSendKind::Request => {
                    format!("request timed out before it was sent: {}", err.inner)
                }
                IpcSendKind::Describe => {
                    format!("describe timed out before it was sent: {}", err.inner)
                }
            }
        };
        return CommandFailure::new(IpcErrorCode::Timeout, message);
    }
    let message = if err.ambiguous {
        format!("{}; delivery status unknown", err.inner)
    } else {
        err.inner.to_string()
    };
    CommandFailure::new(IpcErrorCode::PeerUnreachable, message)
}

fn send_timeout(
    kind: IpcSendKind,
    timeout_secs: Option<u64>,
) -> std::result::Result<Duration, CommandFailure> {
    match (kind, timeout_secs) {
        (IpcSendKind::Request | IpcSendKind::Describe, Some(0)) => Err(CommandFailure::new(
            IpcErrorCode::InvalidCommand,
            "timeout_secs must be at least 1",
        )),
        (IpcSendKind::Request | IpcSendKind::Describe, Some(secs))
            if secs > MAX_REQUEST_TIMEOUT_SECS =>
        {
            Err(CommandFailure::new(
                IpcErrorCode::InvalidCommand,
                "timeout_secs exceeds the maximum allowed value",
            ))
        }
        (IpcSendKind::Request | IpcSendKind::Describe, seconds) => Ok(Duration::from_secs(
            seconds.unwrap_or(REQUEST_TIMEOUT.as_secs()),
        )),
        (IpcSendKind::Message, Some(_)) => Err(CommandFailure::new(
            IpcErrorCode::InvalidCommand,
            "timeout_secs is only valid for request and describe kinds",
        )),
        (IpcSendKind::Message, None) => Ok(Duration::from_secs(10)),
    }
}

#[cfg(test)]
#[path = "send_tests.rs"]
mod tests;
