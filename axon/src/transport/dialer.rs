//! Outbound dial target resolution, configured-first address ordering, and
//! bounded/cancellable QUIC handshake helpers.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::Instant;

use anyhow::{Context, anyhow};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::message::AgentId;
use crate::peer_directory::{DialTarget, PeerLocator};

use super::DialPeer;
use super::connection::{SendError, derive_peer_id_from_connection, remaining_budget};

/// Resolve configured locators (bounded by `deadline` and `dial_cancel`) and
/// order configured addresses ahead of observed mDNS endpoints.
pub(super) async fn resolve_dial_addresses(
    peer: &AgentId,
    targets: Vec<DialTarget>,
    deadline: Instant,
    dial_cancel: &CancellationToken,
) -> (Vec<SocketAddr>, Option<SendError>) {
    let mut configured = Vec::new();
    let mut observed = Vec::new();
    let mut last_error = None;

    for target in targets {
        match target {
            DialTarget::Observed(address) => observed.push(address),
            DialTarget::Configured(locator) => {
                match resolve_locator(peer, locator, deadline, dial_cancel).await {
                    LocatorOutcome::Resolved(addrs) => configured.extend(addrs),
                    LocatorOutcome::Failed(err) => last_error = Some(err),
                    LocatorOutcome::Abort(err) => {
                        last_error = Some(err);
                        break;
                    }
                }
            }
        }
    }

    (order_dial_addresses(configured, observed), last_error)
}

enum LocatorOutcome {
    Resolved(Vec<SocketAddr>),
    Failed(SendError),
    Abort(SendError),
}

async fn resolve_locator(
    peer: &AgentId,
    locator: PeerLocator,
    deadline: Instant,
    dial_cancel: &CancellationToken,
) -> LocatorOutcome {
    let Some(budget) = deadline.checked_duration_since(Instant::now()) else {
        return LocatorOutcome::Abort(SendError::pre_send_timeout(anyhow!(
            "send budget exhausted before resolving {:?}",
            locator
        )));
    };
    let outcome = tokio::select! {
        _ = dial_cancel.cancelled() => None,
        result = tokio::time::timeout(budget, locator.resolve()) => Some(result),
    };
    match outcome {
        None => LocatorOutcome::Abort(SendError::pre_send(anyhow!(
            "dial to peer {peer} was cancelled during resolution"
        ))),
        Some(Ok(Ok(resolved))) => LocatorOutcome::Resolved(resolved),
        Some(Ok(Err(err))) => LocatorOutcome::Failed(SendError::pre_send(err)),
        Some(Err(_)) => LocatorOutcome::Failed(SendError::pre_send_timeout(anyhow!(
            "locator resolution exceeded send budget"
        ))),
    }
}

/// Wait for the per-peer dial lock within `deadline`, aborting promptly on
/// `dial_cancel`.
pub(super) async fn acquire_dial_lock<'a>(
    peer: &AgentId,
    lock: &'a Mutex<()>,
    deadline: Instant,
    dial_cancel: &CancellationToken,
) -> Result<tokio::sync::MutexGuard<'a, ()>, SendError> {
    let budget = remaining_budget(deadline, "per-peer dial lock")
        .map_err(|err| SendError::pre_send_timeout(anyhow!("dial to {peer} failed: {err}")))?;
    tokio::select! {
        _ = dial_cancel.cancelled() => Err(SendError::pre_send(anyhow!(
            "dial to {peer} was cancelled"
        ))),
        guard = tokio::time::timeout(budget, lock.lock()) => guard.map_err(|_| {
            SendError::pre_send_timeout(anyhow!(
                "timed out waiting for the per-peer dial lock for {peer}"
            ))
        }),
    }
}

/// Execute an outbound QUIC handshake within `deadline` using the appropriate
/// client configuration (`axon/2` hybrid for `pq1.*` peers, `axon/1` legacy
/// for `ed25519.*` peers when policy permits) and verify the authenticated
/// peer certificate matches `peer.agent_id`.
pub(super) async fn handshake_outbound(
    endpoint: &quinn::Endpoint,
    client_config: quinn::ClientConfig,
    peer: &DialPeer,
    deadline: Instant,
    dial_cancel: &CancellationToken,
) -> Result<quinn::Connection, SendError> {
    let connecting = endpoint
        .connect_with(client_config, peer.addr, peer.agent_id.as_str())
        .with_context(|| format!("failed to begin QUIC connect to {}", peer.addr))
        .map_err(SendError::pre_send)?;
    let budget = remaining_budget(deadline, "QUIC handshake").map_err(|err| {
        SendError::pre_send_timeout(anyhow!("dial to {} failed: {err}", peer.agent_id))
    })?;
    let connection = tokio::select! {
        _ = dial_cancel.cancelled() => {
            return Err(SendError::pre_send(anyhow!(
                "dial to {} was cancelled",
                peer.agent_id
            )));
        }
        result = tokio::time::timeout(budget, connecting) => result
            .map_err(|_| SendError::pre_send_timeout(anyhow!(
                "QUIC handshake timed out with {}",
                peer.addr
            )))?
            .with_context(|| format!("QUIC handshake failed with {}", peer.addr))
            .map_err(SendError::pre_send)?,
    };
    let authenticated = derive_peer_id_from_connection(&connection).map_err(SendError::pre_send)?;
    if authenticated != peer.agent_id {
        connection.close(0u32.into(), b"authenticated peer mismatch");
        return Err(SendError::pre_send(anyhow!(
            "authenticated peer {authenticated} does not match {}",
            peer.agent_id
        )));
    }
    Ok(connection)
}

/// Compute a fair-share endpoint deadline when `remaining_endpoints` targets
/// remain to be dialed under the exchange `deadline`.
pub(super) fn fair_share_deadline(
    deadline: Instant,
    addr: SocketAddr,
    remaining_endpoints: u32,
) -> Result<Instant, SendError> {
    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
        return Err(SendError::pre_send_timeout(anyhow!(
            "send budget exhausted before dialing {addr}"
        )));
    };
    Ok((Instant::now() + remaining / remaining_endpoints).min(deadline))
}

/// Dial order for one exchange: configured locators first (explicitly entered
/// trust anchors, in resolution order), then observed mDNS candidates (sorted
/// for stable order), deduplicated keeping first occurrence.
pub(super) fn order_dial_addresses(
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
