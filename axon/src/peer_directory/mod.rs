//! Sole logical owner of peer identities, trust pins, configured locators,
//! live mDNS observations, and derived immutable TLS pinning snapshots.
//!
//! # Load-bearing invariants
//! - Discovery adds untrusted candidates only; explicit enrollment is the sole
//!   transition into [`PinningSnapshot`]. Only enrolled intent and configured
//!   locators are persisted in `peers.json` (never mDNS liveness or observed
//!   addresses).
//! - Persistent mutations execute as one serialized transaction under
//!   `save_lock` (lock ordering: `save_lock` -> state lock) on a detached
//!   worker tracked by `pending_saves`, so caller cancellation cannot leave
//!   disk ahead of memory. `PeerStore::save` never errors after its atomic
//!   rename (post-rename parent-directory sync failures log a warning).
//! - `observation_index` stays ghost-free (every entry resolves to a live
//!   observation, and revocation clears the record's observations at commit);
//!   conflicting locator evidence is quarantined rather than resolved by
//!   last-writer-wins.

mod state;
mod store;
mod types;

mod pins;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use tokio::sync::{Mutex as SaveMutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;
use tracing::{debug, warn};

use crate::message::AgentId;
use state::{CandidatePeer, DirectoryState, EnrolledPeer, LiveObservation};

pub use pins::{PinningSnapshot, PinningSnapshotHandle};
#[cfg(test)]
pub(crate) use store::SavePause;
pub use store::{MAX_PEER_STORE_BYTES, PeerStore, StoredPeer};
pub use types::{
    DialTarget, DirectoryError, ObservationId, ObservationSource, ObserveOutcome, PeerIdentity,
    PeerLocator, PeerObservation, PeerTrust, PeerView,
};

pub const MAX_ENROLLED_PEERS: usize = 256;
pub const MAX_CANDIDATE_PEERS: usize = 256;
pub const MAX_LOCATORS_PER_PEER: usize = 8;
pub const MAX_OBSERVATIONS_PER_PEER: usize = 16;
pub const OBSERVATION_STALE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct PeerDirectory {
    local_agent_id: AgentId,
    state: Arc<RwLock<DirectoryState>>,
    /// Published pin/enrollment snapshot. Long-lived consumers (the TLS
    /// verifiers, the connection-admission gate) capture the
    /// `PinningSnapshotHandle` once and read it on every use, so publication
    /// MUST mutate the lock's contents in place (`publish_pins`) and must
    /// never swap this field for a new `Arc` — a swap would silently freeze
    /// every captured handle on a stale snapshot.
    pins: PinningSnapshotHandle,
    store: PeerStore,
    /// Transaction gate for persistent edits: held across build, save, and
    /// apply so save-plus-commit pairs are totally ordered. Lock ordering is
    /// strictly gate -> state lock; no path takes a state lock and then the
    /// gate. Disk I/O still never runs under the state lock itself.
    save_lock: Arc<SaveMutex<()>>,
    /// Tracks detached persistence workers so daemon shutdown can verify no
    /// `save_sync` rename is still active before releasing `daemon.pid`.
    persist_tasks: TaskTracker,
}

impl PeerDirectory {
    pub async fn load(local_agent_id: AgentId, store: PeerStore) -> Result<Self> {
        let mut state = DirectoryState::default();
        for peer in store.load().await? {
            let identity = PeerIdentity::from_parts(peer.agent_id.clone(), &peer.public_key)?;
            if peer.agent_id == local_agent_id {
                bail!("peer store cannot enroll the local Agent ID {local_agent_id}");
            }
            let locators: BTreeSet<_> = peer.locators.into_iter().collect();
            let record = EnrolledPeer {
                identity,
                locators,
                observations: BTreeMap::new(),
            };
            if state
                .enrolled
                .insert(peer.agent_id.clone(), record)
                .is_some()
            {
                bail!("peer store contains duplicate Agent ID {}", peer.agent_id);
            }
        }
        let pins = PinningSnapshotHandle::from_snapshot(state.pinning_snapshot());
        Ok(Self {
            local_agent_id,
            state: Arc::new(RwLock::new(state)),
            pins,
            store,
            save_lock: Arc::new(SaveMutex::new(())),
            persist_tasks: TaskTracker::new(),
        })
    }

    /// Read-only handle to the published pin/enrollment snapshot.
    pub fn pinning_snapshot(&self) -> PinningSnapshotHandle {
        self.pins.clone()
    }

    pub async fn observe(&self, observation: PeerObservation) -> ObserveOutcome {
        if observation.identity.agent_id() == &self.local_agent_id {
            return ObserveOutcome::IgnoredSelf;
        }

        let mut state = self.state.write().await;
        if state
            .observation_index
            .get(&observation.id)
            .is_some_and(|existing| existing != observation.identity.agent_id())
        {
            return ObserveOutcome::IdentityConflict;
        }

        let is_enrolled = state.enrolled.contains_key(observation.identity.agent_id());
        let is_refresh = state
            .candidates
            .contains_key(observation.identity.agent_id());
        let at_candidate_cap =
            !is_enrolled && !is_refresh && state.candidates.len() >= MAX_CANDIDATE_PEERS;
        if at_candidate_cap {
            return ObserveOutcome::CapacityReached;
        }

        state.remove_observation(&observation.id);
        if !insert_live_observation(&mut state, observation.clone()) {
            return ObserveOutcome::CapacityReached;
        }
        state.recompute_conflicts();
        let conflicted = state
            .observation(&observation.id)
            .is_some_and(|obs| obs.conflicted);
        classify_observe_outcome(conflicted, is_enrolled, is_refresh)
    }

    pub async fn remove_observation(&self, id: &ObservationId) {
        let mut state = self.state.write().await;
        if state.remove_observation(id).is_some() {
            state.recompute_conflicts();
        }
    }

    pub async fn expire_observations(&self, now: Instant, ttl: Duration) -> Vec<AgentId> {
        let mut state = self.state.write().await;
        let expired: Vec<_> = state
            .observation_index
            .keys()
            .filter(|id| {
                state
                    .observation(id)
                    .is_some_and(|observation| now.duration_since(observation.observed_at) > ttl)
            })
            .cloned()
            .collect();
        if expired.is_empty() {
            return Vec::new();
        }
        let mut removed_candidates = Vec::new();
        for id in expired {
            if let Some(agent_id) = state.remove_observation(&id)
                && is_untracked_peer(&state, &agent_id)
            {
                removed_candidates.push(agent_id);
            }
        }
        state.recompute_conflicts();
        removed_candidates.sort();
        removed_candidates.dedup();
        removed_candidates
    }

    pub async fn enroll_candidate(
        &self,
        agent_id: &AgentId,
    ) -> Result<PeerIdentity, DirectoryError> {
        let agent_id = agent_id.clone();
        self.commit_persistent(move |current| enroll_candidate_plan(current, &agent_id))
            .await
    }

    #[cfg(test)]
    pub(super) fn enroll_candidate_detached(
        &self,
        agent_id: &AgentId,
    ) -> tokio::task::JoinHandle<Result<PeerIdentity, DirectoryError>> {
        let agent_id = agent_id.clone();
        self.spawn_persistent_edit(move |current| enroll_candidate_plan(current, &agent_id))
    }

    pub async fn enroll(
        &self,
        identity: PeerIdentity,
        locators: Vec<PeerLocator>,
    ) -> Result<PeerIdentity, DirectoryError> {
        if identity.agent_id() == &self.local_agent_id {
            return Err(DirectoryError::LocalAgentId(identity.agent_id().clone()));
        }
        self.commit_persistent(move |current| enroll_plan(current, &identity, &locators))
            .await
    }

    /// Revoke a peer: remove the durable record and republish pins.
    ///
    /// Crate-private BY DESIGN: trust removal must be paired with transport
    /// teardown (the admission gate's revocation guarantee depends on
    /// `close_peer` following every successful commit), so runtime callers
    /// — in-crate or library — must use
    /// [`crate::transport::ConnectionManager::revoke_peer`]. Directory-level
    /// tests reach this method from inside the module tree.
    pub(crate) async fn remove_peer(
        &self,
        agent_id: &AgentId,
    ) -> Result<PeerIdentity, DirectoryError> {
        let agent_id = agent_id.clone();
        self.commit_persistent(move |current| remove_peer_plan(current, &agent_id))
            .await
    }

    pub async fn get_enrolled(&self, agent_id: &AgentId) -> Option<PeerIdentity> {
        self.state
            .read()
            .await
            .enrolled
            .get(agent_id)
            .map(|peer| peer.identity.clone())
    }

    pub async fn enrolled_agent_ids(&self) -> Vec<AgentId> {
        self.state.read().await.enrolled.keys().cloned().collect()
    }

    pub async fn dial_targets(&self, agent_id: &AgentId) -> Vec<DialTarget> {
        let state = self.state.read().await;
        let Some(peer) = state.enrolled.get(agent_id) else {
            return Vec::new();
        };
        let mut targets: Vec<_> = peer
            .locators
            .iter()
            .cloned()
            .map(DialTarget::Configured)
            .collect();
        targets.extend(peer.observations.values().filter_map(|observation| {
            (!observation.conflicted)
                .then_some(observation.endpoint)
                .flatten()
                .map(DialTarget::Observed)
        }));
        targets
    }

    pub async fn get_candidate(&self, agent_id: &AgentId) -> Option<PeerView> {
        self.state.read().await.candidate_view(agent_id)
    }

    pub async fn list(&self) -> Vec<PeerView> {
        self.state.read().await.views()
    }

    // -----------------------------------------------------------------------
    // Serialized lock-free persistence transactions
    // -----------------------------------------------------------------------

    /// Commit a persistent edit through a detached transaction worker so caller
    /// cancellation cannot leave disk and memory divergent.
    async fn commit_persistent<T>(
        &self,
        build: impl FnOnce(&DirectoryState) -> Result<PersistPlan<T>, DirectoryError> + Send + 'static,
    ) -> Result<T, DirectoryError>
    where
        T: Send + 'static,
    {
        self.spawn_persistent_edit(build).await.map_err(|err| {
            DirectoryError::Persist(anyhow!("peer-directory transaction worker failed: {err}"))
        })?
    }

    /// Wait up to `timeout` for all currently tracked persistence tasks
    /// (`PeerStore::save`) to finish. Returns `true` when zero persistence
    /// tasks remain active; `false` if a disk save is still in flight.
    pub(crate) async fn wait_pending_saves(&self, timeout: Duration) -> bool {
        self.persist_tasks.close();
        tokio::time::timeout(timeout, self.persist_tasks.wait())
            .await
            .is_ok()
    }

    /// Spawn the transaction worker without awaiting it (exposed for tests
    /// verifying that detached commits complete).
    fn spawn_persistent_edit<T>(
        &self,
        build: impl FnOnce(&DirectoryState) -> Result<PersistPlan<T>, DirectoryError> + Send + 'static,
    ) -> JoinHandle<Result<T, DirectoryError>>
    where
        T: Send + 'static,
    {
        let directory = self.clone();
        self.persist_tasks.spawn(async move {
            let result = directory.run_persistent_edit(build).await;
            if let Err(err) = &result {
                debug!(error = %err, "peer-directory persistent edit did not commit");
            }
            result
        })
    }

    /// Run one persistent edit as a serialized transaction.
    ///
    /// Lock ordering is strictly `save_lock -> state` and disk I/O runs between
    /// the read-lock snapshot and the write-lock delta apply (never under the
    /// state lock), so a stalled save never blocks `dial_targets` or `observe`,
    /// while serialized commits guarantee snapshot and apply never race.
    async fn run_persistent_edit<T>(
        &self,
        build: impl FnOnce(&DirectoryState) -> Result<PersistPlan<T>, DirectoryError>,
    ) -> Result<T, DirectoryError> {
        let _gate = self.save_lock.lock().await;
        let plan = {
            let state = self.state.read().await;
            build(&state)?
        };
        let PersistMutation::Commit {
            stored_peers,
            apply,
        } = plan.mutation
        else {
            // Pure idempotent no-op: skip disk I/O, write lock, and pin churn.
            return Ok(plan.value);
        };
        let durable = self
            .store
            .save(stored_peers)
            .await
            .map_err(DirectoryError::Persist)?;
        let mut state = self.state.write().await;
        apply(&mut state);
        let pins = state.pinning_snapshot();
        drop(state);
        self.pins.replace(pins);
        if !durable {
            warn!(
                durable = false,
                "peer-directory edit committed with uncertain durability: content is live but the store rename may not survive a crash"
            );
        }
        Ok(plan.value)
    }
}

type StateDelta = Box<dyn FnOnce(&mut DirectoryState) + Send>;

enum PersistMutation {
    NoOp,
    Commit {
        stored_peers: Vec<StoredPeer>,
        apply: StateDelta,
    },
}

/// Validated persistent edit built against a read snapshot of directory state:
/// either a pure `NoOp` or a `Commit` carrying the exact sorted `stored_peers`
/// to write and the delta to apply onto live state.
struct PersistPlan<T> {
    mutation: PersistMutation,
    value: T,
}

/// Promotion plan: candidate -> enrolled, keeping the candidate's CURRENT
/// observation set (refreshes between snapshot and commit move with the
/// promotion).
fn enroll_candidate_plan(
    current: &DirectoryState,
    agent_id: &AgentId,
) -> Result<PersistPlan<PeerIdentity>, DirectoryError> {
    if let Some(peer) = current.enrolled.get(agent_id) {
        return Ok(PersistPlan {
            mutation: PersistMutation::NoOp,
            value: peer.identity.clone(),
        });
    }
    let candidate = current
        .candidates
        .get(agent_id)
        .ok_or_else(|| DirectoryError::NotObserved(agent_id.clone()))?;
    if current.enrolled.len() >= MAX_ENROLLED_PEERS {
        return Err(DirectoryError::EnrolledCapacity);
    }

    let identity = candidate.identity.clone();
    let mut stored_peers = current.stored_peers();
    stored_peers.push(StoredPeer {
        agent_id: identity.agent_id().clone(),
        public_key: identity.public_key().to_string(),
        locators: Vec::new(),
    });
    stored_peers.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));

    let (apply_agent_id, apply_identity) = (agent_id.clone(), identity.clone());
    Ok(PersistPlan {
        mutation: PersistMutation::Commit {
            stored_peers,
            apply: Box::new(move |state| {
                let observations = state
                    .candidates
                    .remove(&apply_agent_id)
                    .map(|candidate| candidate.observations)
                    .unwrap_or_default();
                state.enrolled.insert(
                    apply_agent_id,
                    EnrolledPeer {
                        identity: apply_identity,
                        locators: BTreeSet::new(),
                        observations,
                    },
                );
            }),
        },
        value: identity,
    })
}

fn insert_live_observation(state: &mut DirectoryState, observation: PeerObservation) -> bool {
    let agent_id = observation.identity.agent_id().clone();
    let live = LiveObservation {
        endpoint: observation.endpoint,
        display_name: observation.display_name,
        observed_at: observation.observed_at,
        conflicted: false,
    };
    if let Some(peer) = state.enrolled.get_mut(&agent_id) {
        if peer.observations.len() >= MAX_OBSERVATIONS_PER_PEER {
            return false;
        }
        peer.observations.insert(observation.id.clone(), live);
    } else {
        let candidate_full = state
            .candidates
            .get(&agent_id)
            .is_some_and(|peer| peer.observations.len() >= MAX_OBSERVATIONS_PER_PEER);
        if candidate_full {
            return false;
        }
        let peer = state
            .candidates
            .entry(agent_id.clone())
            .or_insert_with(|| CandidatePeer {
                identity: observation.identity,
                observations: BTreeMap::new(),
            });
        peer.observations.insert(observation.id.clone(), live);
    }
    state.observation_index.insert(observation.id, agent_id);
    true
}

fn classify_observe_outcome(
    conflicted: bool,
    is_enrolled: bool,
    is_refresh: bool,
) -> ObserveOutcome {
    if conflicted {
        ObserveOutcome::LocatorConflict
    } else if is_enrolled {
        ObserveOutcome::EnrolledPeerRefreshed
    } else if is_refresh {
        ObserveOutcome::CandidateRefreshed
    } else {
        ObserveOutcome::CandidateAdded
    }
}

fn is_untracked_peer(state: &DirectoryState, agent_id: &AgentId) -> bool {
    !state.enrolled.contains_key(agent_id) && !state.candidates.contains_key(agent_id)
}

/// Upsert plan for explicit enrollment with configured locators.
fn enroll_plan(
    current: &DirectoryState,
    identity: &PeerIdentity,
    locators: &[PeerLocator],
) -> Result<PersistPlan<PeerIdentity>, DirectoryError> {
    if let Some(existing) = current.enrolled.get(identity.agent_id()) {
        return enroll_existing_peer_plan(current, existing, locators);
    }
    enroll_new_peer_plan(current, identity, locators)
}

fn enroll_existing_peer_plan(
    current: &DirectoryState,
    existing: &EnrolledPeer,
    locators: &[PeerLocator],
) -> Result<PersistPlan<PeerIdentity>, DirectoryError> {
    let agent_id = existing.identity.agent_id();
    let mut merged = existing.locators.clone();
    let before_len = merged.len();
    merged.extend(locators.iter().cloned());
    if merged.len() > MAX_LOCATORS_PER_PEER {
        return Err(DirectoryError::LocatorCapacity);
    }
    if merged.len() == before_len {
        return Ok(PersistPlan {
            mutation: PersistMutation::NoOp,
            value: existing.identity.clone(),
        });
    }
    let stored_peers = current
        .enrolled
        .values()
        .map(|peer| StoredPeer {
            agent_id: peer.identity.agent_id().clone(),
            public_key: peer.identity.public_key().to_string(),
            locators: if peer.identity.agent_id() == agent_id {
                merged.iter().cloned().collect()
            } else {
                peer.locators.iter().cloned().collect()
            },
        })
        .collect();
    let (apply_agent_id, apply_locators) = (agent_id.clone(), locators.to_vec());
    Ok(PersistPlan {
        mutation: PersistMutation::Commit {
            stored_peers,
            apply: Box::new(move |state| {
                if let Some(peer) = state.enrolled.get_mut(&apply_agent_id) {
                    peer.locators.extend(apply_locators);
                }
            }),
        },
        value: existing.identity.clone(),
    })
}

fn enroll_new_peer_plan(
    current: &DirectoryState,
    identity: &PeerIdentity,
    locators: &[PeerLocator],
) -> Result<PersistPlan<PeerIdentity>, DirectoryError> {
    if current.enrolled.len() >= MAX_ENROLLED_PEERS {
        return Err(DirectoryError::EnrolledCapacity);
    }
    let unique_locators: BTreeSet<_> = locators.iter().cloned().collect();
    if unique_locators.len() > MAX_LOCATORS_PER_PEER {
        return Err(DirectoryError::LocatorCapacity);
    }
    let agent_id = identity.agent_id();
    let mut stored_peers = current.stored_peers();
    stored_peers.push(StoredPeer {
        agent_id: agent_id.clone(),
        public_key: identity.public_key().to_string(),
        locators: unique_locators.iter().cloned().collect(),
    });
    stored_peers.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));

    let (apply_agent_id, apply_identity) = (agent_id.clone(), identity.clone());
    Ok(PersistPlan {
        mutation: PersistMutation::Commit {
            stored_peers,
            apply: Box::new(move |state| {
                let observations = state
                    .candidates
                    .remove(&apply_agent_id)
                    .map(|candidate| candidate.observations)
                    .unwrap_or_default();
                state.enrolled.insert(
                    apply_agent_id,
                    EnrolledPeer {
                        identity: apply_identity,
                        locators: unique_locators,
                        observations,
                    },
                );
            }),
        },
        value: identity.clone(),
    })
}

/// Revocation plan. The apply step removes the record's ENTIRE observation
/// set at commit time — the snapshot IDs plus any observation a concurrent
/// `observe` landed on the still-enrolled record between snapshot and
/// commit — so `observation_index` stays ghost-free. Observations arriving
/// after commit are legitimate post-revocation discovery candidates.
fn remove_peer_plan(
    current: &DirectoryState,
    agent_id: &AgentId,
) -> Result<PersistPlan<PeerIdentity>, DirectoryError> {
    let removed = current
        .enrolled
        .get(agent_id)
        .ok_or_else(|| DirectoryError::NotEnrolled(agent_id.clone()))?;
    let stored_peers = current
        .enrolled
        .values()
        .filter(|peer| peer.identity.agent_id() != agent_id)
        .map(|peer| StoredPeer {
            agent_id: peer.identity.agent_id().clone(),
            public_key: peer.identity.public_key().to_string(),
            locators: peer.locators.iter().cloned().collect(),
        })
        .collect();

    let apply_agent_id = agent_id.clone();
    Ok(PersistPlan {
        mutation: PersistMutation::Commit {
            stored_peers,
            apply: Box::new(move |state| {
                if let Some(record) = state.enrolled.remove(&apply_agent_id) {
                    for observation_id in record.observations.keys() {
                        state.observation_index.remove(observation_id);
                    }
                }
                state.recompute_conflicts();
            }),
        },
        value: removed.identity.clone(),
    })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

#[cfg(test)]
#[path = "store_tests.rs"]
mod store_tests;

#[cfg(test)]
#[path = "limits_tests.rs"]
mod limits_tests;

#[cfg(test)]
#[path = "interleaving_tests.rs"]
mod interleaving_tests;

#[cfg(test)]
#[path = "properties.rs"]
mod properties;

#[cfg(test)]
#[path = "state_machine.rs"]
mod state_machine_tests;
