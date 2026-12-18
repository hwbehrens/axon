//! Typed IPC command execution handlers and shared daemon context.
//!
//! Scheduling policy (inline vs. bounded async task vs. serialized peer-edit
//! FIFO worker) lives in `daemon/event_loop.rs`. Each submodule here handles
//! one cohesive family of commands.

pub(super) mod capabilities;
pub(super) mod enrollment;
pub(super) mod peers;
pub(super) mod send;

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;

use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use crate::ipc::{DaemonReply, IpcErrorCode, IpcServer};
use crate::manifest::ManifestCache;
use crate::message::AgentId;
use crate::peer_directory::{DirectoryError, PeerDirectory};
use crate::request_broker::{BrokerError, RequestBroker};
use crate::transport::ConnectionManager;

#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) sent: AtomicU64,
    pub(crate) received: AtomicU64,
}

#[derive(Debug)]
pub(super) struct CommandFailure {
    pub(super) code: IpcErrorCode,
    pub(super) message: String,
}

impl CommandFailure {
    pub(super) fn new(code: IpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct DaemonContext {
    pub(crate) ipc: IpcServer,
    pub(crate) directory: PeerDirectory,
    pub(crate) transport: ConnectionManager,
    pub(crate) broker: RequestBroker,
    pub(crate) local_agent_id: AgentId,
    pub(crate) local_pq_agent_id: AgentId,
    pub(crate) counters: Arc<Counters>,
    pub(crate) start: Instant,
    /// Runtime cache of connected peers' capability manifests (advisory).
    pub(crate) manifest_cache: ManifestCache,
    /// Serializes `who_can` network pulls: one query evaluates at a time while
    /// up to `MAX_INFLIGHT_WHO_CAN - 1` admitted queries wait and then answer
    /// cheaply from the freshly populated cache.
    pub(crate) who_can_gate: Arc<Mutex<()>>,
}

impl DaemonContext {
    pub(super) fn is_local_agent(&self, agent_id: &AgentId) -> bool {
        agent_id == &self.local_agent_id || agent_id == &self.local_pq_agent_id
    }

    pub(super) fn local_id_for_peer(&self, peer: &AgentId) -> &AgentId {
        if peer.is_pqc() {
            &self.local_pq_agent_id
        } else {
            &self.local_agent_id
        }
    }
}

/// Map typed directory failures onto instructive IPC error codes
/// (spec/IPC.md §5): unknown-peer classes stay user-facing while capacity and
/// persistence failures are `internal_error`.
pub(super) fn directory_failure(err: DirectoryError) -> CommandFailure {
    let code = match &err {
        DirectoryError::NotEnrolled(_) => IpcErrorCode::PeerNotFound,
        DirectoryError::NotObserved(_) => IpcErrorCode::PeerNotObserved,
        DirectoryError::LocalAgentId(_) => IpcErrorCode::SelfSend,
        DirectoryError::EnrolledCapacity
        | DirectoryError::LocatorCapacity
        | DirectoryError::Persist(_) => IpcErrorCode::InternalError,
    };
    CommandFailure::new(code, err.to_string())
}

pub(super) fn broker_failure(error: BrokerError) -> CommandFailure {
    let code = match error {
        BrokerError::HandlerBusy => IpcErrorCode::HandlerBusy,
        BrokerError::NotHandler => IpcErrorCode::NotHandler,
        BrokerError::RequestNotFound => IpcErrorCode::RequestNotFound,
        BrokerError::AmbiguousRequest | BrokerError::InvalidPayload => IpcErrorCode::InvalidCommand,
    };
    CommandFailure::new(code, code.message())
}

pub(super) fn error_reply(failure: CommandFailure, req_id: Option<String>) -> DaemonReply {
    DaemonReply::Error {
        ok: false,
        error: failure.code,
        message: failure.message,
        req_id,
    }
}

/// Acquire one bounded concurrency permit or produce a typed backpressure
/// reply. Used identically by the `send` and `who_can` scheduling gates so
/// unwind-safe permit release is guaranteed by [`OwnedSemaphorePermit`].
pub(super) fn reserve_permit(
    budget: &Arc<Semaphore>,
    message: &'static str,
    req_id: Option<String>,
) -> std::result::Result<OwnedSemaphorePermit, Box<DaemonReply>> {
    budget.clone().try_acquire_owned().map_err(|_| {
        Box::new(DaemonReply::Error {
            ok: false,
            error: IpcErrorCode::SendCapacityExceeded,
            message: message.to_string(),
            req_id,
        })
    })
}
