//! Candidate discovery observation handling and rate-limited IPC broadcast
//! coalescing.
//!
//! Untrusted candidates share client queues, so bursts inside one rate window
//! are coalesced per Agent ID (retaining latest observed locators) and
//! flushed when the window opens instead of dropping trailing candidates.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::warn;

use crate::ipc::IpcServer;
use crate::message::AgentId;
use crate::peer_directory::{
    ObservationId, ObservationSource, ObserveOutcome, PeerDirectory, PeerObservation,
};
use crate::transport::PairRequest;

pub(super) const CANDIDATE_BROADCAST_INTERVAL: Duration = Duration::from_millis(50);

/// Queued candidate state: agent ID, public key, observed locators, source.
pub(super) type PendingCandidate = (AgentId, String, Vec<String>, &'static str);

/// Rate-limited candidate-broadcast queue: observations inside a rate window
/// are queued (keyed by Agent ID, latest state per candidate) instead of
/// dropped, and the whole queue is released when the window opens so an mDNS
/// refresh burst delays later candidates without starving them.
#[derive(Default)]
pub(super) struct CandidateBroadcast {
    pub(super) window: Option<Instant>,
    pub(super) pending: BTreeMap<AgentId, PendingCandidate>,
}

impl CandidateBroadcast {
    /// Queue the latest state; `true` means the window is open and the queue
    /// must be released now.
    pub(super) fn enqueue(&mut self, candidate: PendingCandidate, now: Instant) -> bool {
        self.pending.insert(candidate.0.clone(), candidate);
        if self.window.is_some_and(|closes| now < closes) {
            return false;
        }
        self.window = Some(now + CANDIDATE_BROADCAST_INTERVAL);
        true
    }
}

pub(super) async fn handle_pair_request(
    directory: &PeerDirectory,
    ipc: &IpcServer,
    request: PairRequest,
    candidate_broadcast: &mut CandidateBroadcast,
) {
    let result = (|| -> Result<PeerObservation> {
        let agent_id = AgentId::parse(&request.agent_id)?;
        let endpoint = request.addr.as_deref().and_then(|addr| addr.parse().ok());
        let id = ObservationId::new(format!(
            "handshake:{}:{}",
            agent_id,
            request.addr.as_deref().unwrap_or("unknown")
        ))?;
        PeerObservation::new(
            id,
            agent_id,
            &request.pubkey,
            endpoint,
            None,
            ObservationSource::Handshake,
        )
    })();
    match result {
        Ok(observation) => {
            observe_and_publish(directory, ipc, observation, candidate_broadcast).await
        }
        Err(err) => warn!(error = %err, "rejected invalid handshake candidate"),
    }
}

pub(super) async fn observe_and_publish(
    directory: &PeerDirectory,
    ipc: &IpcServer,
    observation: PeerObservation,
    candidate_broadcast: &mut CandidateBroadcast,
) {
    let agent_id = observation.identity.agent_id().clone();
    let source = match observation.source {
        ObservationSource::Mdns => "mdns",
        ObservationSource::Handshake => "handshake",
    };
    let outcome = directory.observe(observation).await;
    match outcome {
        ObserveOutcome::CandidateAdded | ObserveOutcome::CandidateRefreshed => {
            if let Some(peer) = directory.get_candidate(&agent_id).await {
                let candidate = (
                    peer.identity.agent_id().clone(),
                    peer.identity.public_key().to_string(),
                    peer.observed_endpoints
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    source,
                );
                if candidate_broadcast.enqueue(candidate, Instant::now()) {
                    let queued = std::mem::take(&mut candidate_broadcast.pending);
                    flush_candidates(ipc, queued.into_values()).await;
                }
            }
        }
        ObserveOutcome::IdentityConflict => {
            warn!(peer = %agent_id, "rejected conflicting peer identity observation");
        }
        ObserveOutcome::LocatorConflict => {
            warn!(peer = %agent_id, "quarantined conflicting peer locator observation");
        }
        ObserveOutcome::CapacityReached => {
            warn!(peer = %agent_id, "peer observation capacity reached");
        }
        ObserveOutcome::IgnoredSelf | ObserveOutcome::EnrolledPeerRefreshed => {}
    }
}

/// Broadcast every queued candidate; the next observation reopens the window.
pub(super) async fn flush_candidates(
    ipc: &IpcServer,
    candidates: impl Iterator<Item = PendingCandidate>,
) {
    for (agent_id, public_key, locators, source) in candidates {
        if let Err(err) = ipc
            .broadcast_peer_candidate(agent_id.as_str(), &public_key, locators, source)
            .await
        {
            warn!(error = %err, "failed broadcasting peer candidate");
        }
    }
}
