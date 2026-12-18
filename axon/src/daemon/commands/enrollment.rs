//! Persistent peer-enrollment and revocation commands (`add_peer`,
//! `remove_peer`) executed by one bounded FIFO worker.
//!
//! Disk persistence (`PeerStore::save`) runs off the main event loop inside
//! this single serialized worker so a slow disk write never blocks unrelated
//! clients' `reply`, `status`, `peers`, disconnect handling, or shutdown
//! transitions, while still avoiding unbounded task spawning per mutation.
//! Shutdown drops the job sender and awaits the worker handle so every
//! accepted edit and revocation teardown finishes before releasing the daemon
//! lock.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::warn;

use crate::config::CryptoPolicy;
use crate::ipc::{DaemonReply, IpcErrorCode};
use crate::message::AgentId;
use crate::peer_directory::PeerIdentity;
use crate::peer_token;

use super::{CommandFailure, DaemonContext, directory_failure, error_reply};

/// Capacity of the single FIFO peer-edit queue. Matches `MAX_IPC_CLIENTS` so
/// every connected client can have one active edit queued simultaneously
/// without one client starving others.
pub(in crate::daemon) const MAX_QUEUED_PEER_EDITS: usize = 64;

pub(in crate::daemon) enum PeerEdit {
    Add {
        agent_id: Option<AgentId>,
        token: Option<String>,
        req_id: Option<String>,
    },
    Remove {
        agent_id: AgentId,
        req_id: Option<String>,
    },
}

pub(in crate::daemon) struct PeerEditJob {
    pub(in crate::daemon) client_id: u64,
    pub(in crate::daemon) edit: PeerEdit,
}

/// Join handle for the single bounded FIFO peer-edit worker.
///
/// Consumed by [`Self::drain`] during daemon shutdown once the event loop has
/// dropped the job sender, ensuring accepted peer edits and revocation
/// teardowns complete before releasing `daemon.pid`.
pub(in crate::daemon) struct PeerEditWorker {
    handle: JoinHandle<()>,
}

impl PeerEditWorker {
    pub(in crate::daemon) async fn drain(mut self, timeout: Duration) -> Option<anyhow::Error> {
        match tokio::time::timeout(timeout, &mut self.handle).await {
            Ok(Ok(())) => None,
            Ok(Err(err)) => {
                warn!(error = %err, "peer-edit worker panicked during shutdown");
                Some(anyhow::anyhow!("peer-edit worker panicked: {err}"))
            }
            Err(_) => {
                warn!("timed out draining in-flight peer edits during shutdown; aborting worker");
                self.handle.abort();
                let _ = self.handle.await;
                Some(anyhow::anyhow!(
                    "timed out draining in-flight peer edits during shutdown"
                ))
            }
        }
    }
}

/// Spawn the single bounded FIFO peer-edit worker.
///
/// Returns `(job_tx, done_rx, worker)`:
/// - Submit edits to `job_tx` via `try_send`.
/// - `done_rx` yields the `client_id` as each edit finishes so the event loop
///   can release any dependent pipelined commands queued for that client.
/// - Drop `job_tx` (when the event loop exits) and call `worker.drain(timeout)`
///   before releasing `daemon.pid`.
pub(in crate::daemon) fn spawn_peer_edit_worker(
    ctx: DaemonContext,
) -> (
    mpsc::Sender<PeerEditJob>,
    mpsc::Receiver<u64>,
    PeerEditWorker,
) {
    let (job_tx, mut job_rx) = mpsc::channel::<PeerEditJob>(MAX_QUEUED_PEER_EDITS);
    // At most MAX_QUEUED_PEER_EDITS edits can be in flight, so a completion
    // channel of matching capacity never stalls the worker.
    let (done_tx, done_rx) = mpsc::channel::<u64>(MAX_QUEUED_PEER_EDITS + 1);
    let handle = tokio::spawn(async move {
        while let Some(job) = job_rx.recv().await {
            let reply = execute_edit(&ctx, job.edit).await;
            if let Err(err) = ctx.ipc.send_reply(job.client_id, &reply).await {
                warn!(
                    client_id = job.client_id,
                    error = %err,
                    "failed sending peer-edit IPC reply"
                );
            }
            let _ = done_tx.send(job.client_id).await;
        }
    });
    (job_tx, done_rx, PeerEditWorker { handle })
}

async fn execute_edit(ctx: &DaemonContext, edit: PeerEdit) -> DaemonReply {
    match edit {
        PeerEdit::Add {
            agent_id,
            token,
            req_id,
        } => match add_peer(ctx, agent_id, token).await {
            Ok(agent_id) => DaemonReply::PeerChanged {
                ok: true,
                agent_id: agent_id.to_string(),
                req_id,
            },
            Err(failure) => error_reply(failure, req_id),
        },
        PeerEdit::Remove { agent_id, req_id } => {
            // `revoke_peer` is the sole sanctioned revocation path: it pairs
            // the directory commit with transport teardown so the admission
            // gate's revocation guarantee cannot be bypassed.
            match ctx.transport.revoke_peer(&agent_id).await {
                Ok(_) => {
                    ctx.manifest_cache.remove(&agent_id);
                    DaemonReply::PeerChanged {
                        ok: true,
                        agent_id: agent_id.to_string(),
                        req_id,
                    }
                }
                Err(err) => error_reply(directory_failure(err), req_id),
            }
        }
    }
}

async fn add_peer(
    ctx: &DaemonContext,
    agent_id: Option<AgentId>,
    token: Option<String>,
) -> std::result::Result<AgentId, CommandFailure> {
    match (agent_id, token) {
        (Some(agent_id), None) => {
            if ctx.is_local_agent(&agent_id) {
                return Err(CommandFailure::new(
                    IpcErrorCode::SelfSend,
                    IpcErrorCode::SelfSend.message(),
                ));
            }
            if !agent_id.is_pqc() && ctx.transport.crypto_policy() == CryptoPolicy::PqcOnly {
                return Err(CommandFailure::new(
                    IpcErrorCode::InvalidCommand,
                    "classical ed25519 peers cannot be enrolled under crypto_policy=pqc_only; use a pq1 identity or token",
                ));
            }
            ctx.directory
                .enroll_candidate(&agent_id)
                .await
                .map(|identity| identity.agent_id().clone())
                .map_err(directory_failure)
        }
        (None, Some(token)) => {
            let decoded = peer_token::decode(&token).map_err(|err| {
                CommandFailure::new(IpcErrorCode::InvalidCommand, err.to_string())
            })?;
            if !decoded.agent_id.is_pqc() && ctx.transport.crypto_policy() == CryptoPolicy::PqcOnly
            {
                return Err(CommandFailure::new(
                    IpcErrorCode::InvalidCommand,
                    "classical ed25519 peer tokens cannot be enrolled under crypto_policy=pqc_only; use a pq1 token",
                ));
            }
            let identity = if decoded.agent_id.is_pqc() {
                PeerIdentity::from_pq_fingerprint(decoded.agent_id)
            } else {
                PeerIdentity::from_public_key(&decoded.pubkey)
            }
            .map_err(|err| CommandFailure::new(IpcErrorCode::InvalidCommand, err.to_string()))?;
            if ctx.is_local_agent(identity.agent_id()) {
                return Err(CommandFailure::new(
                    IpcErrorCode::SelfSend,
                    IpcErrorCode::SelfSend.message(),
                ));
            }
            ctx.directory
                .enroll(identity, vec![decoded.locator])
                .await
                .map(|identity| identity.agent_id().clone())
                .map_err(directory_failure)
        }
        _ => Err(CommandFailure::new(
            IpcErrorCode::InvalidCommand,
            "add_peer requires exactly one of agent_id or token",
        )),
    }
}
