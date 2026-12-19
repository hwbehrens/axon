use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use crate::message::AgentId;

use super::store::StoredPeer;
use super::{ObservationId, PeerLocator, PeerTrust, PeerView, PinningSnapshot};

#[derive(Debug, Clone, Default)]
pub(super) struct DirectoryState {
    pub(super) enrolled: BTreeMap<AgentId, BTreeSet<PeerLocator>>,
    /// Sole source of truth for all live observations (enrolled peers and
    /// untrusted candidates alike). A candidate is any `AgentId` with at least
    /// one live observation that is not in `enrolled` — eliminating parallel
    /// indexes so ghost observations and empty candidates are unrepresentable.
    pub(super) observations: BTreeMap<ObservationId, LiveObservation>,
}

#[derive(Debug, Clone)]
pub(super) struct LiveObservation {
    pub(super) agent_id: AgentId,
    pub(super) endpoint: Option<SocketAddr>,
    pub(super) display_name: Option<Box<str>>,
    pub(super) observed_at: Instant,
    pub(super) conflicted: bool,
}

impl DirectoryState {
    pub(super) fn recompute_conflicts(&mut self) {
        let mut owners = HashMap::<SocketAddr, BTreeSet<AgentId>>::new();
        for observation in self.observations.values() {
            if let Some(endpoint) = observation.endpoint {
                owners
                    .entry(endpoint)
                    .or_default()
                    .insert(observation.agent_id.clone());
            }
        }
        for observation in self.observations.values_mut() {
            observation.conflicted = observation
                .endpoint
                .is_some_and(|endpoint| owners.get(&endpoint).is_some_and(|set| set.len() > 1));
        }
    }

    pub(super) fn has_observations_for(&self, agent_id: &AgentId) -> bool {
        self.observations
            .values()
            .any(|observation| &observation.agent_id == agent_id)
    }

    pub(super) fn observation_count_for(&self, agent_id: &AgentId) -> usize {
        self.observations
            .values()
            .filter(|observation| &observation.agent_id == agent_id)
            .count()
    }

    pub(super) fn candidate_count(&self) -> usize {
        self.observations
            .values()
            .map(|observation| &observation.agent_id)
            .filter(|agent_id| !self.enrolled.contains_key(*agent_id))
            .collect::<BTreeSet<_>>()
            .len()
    }

    pub(super) fn is_observed_candidate(&self, agent_id: &AgentId) -> bool {
        !self.enrolled.contains_key(agent_id) && self.has_observations_for(agent_id)
    }

    pub(super) fn live_endpoints_for(&self, agent_id: &AgentId) -> Vec<SocketAddr> {
        self.observations
            .values()
            .filter(|observation| &observation.agent_id == agent_id && !observation.conflicted)
            .filter_map(|observation| observation.endpoint)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(super) fn stored_peers(&self) -> Vec<StoredPeer> {
        self.enrolled
            .iter()
            .map(|(agent_id, locators)| StoredPeer {
                agent_id: agent_id.clone(),
                locators: locators.iter().cloned().collect(),
            })
            .collect()
    }

    pub(super) fn pinning_snapshot(&self) -> PinningSnapshot {
        Arc::new(self.enrolled.keys().cloned().collect())
    }

    pub(super) fn candidate_view(&self, agent_id: &AgentId) -> Option<PeerView> {
        if self.enrolled.contains_key(agent_id) {
            return None;
        }
        let matching: Vec<&LiveObservation> = self
            .observations
            .values()
            .filter(|observation| &observation.agent_id == agent_id)
            .collect();
        if matching.is_empty() {
            return None;
        }
        Some(candidate_to_view(agent_id.clone(), &matching))
    }

    pub(super) fn views(&self) -> Vec<PeerView> {
        let mut by_agent: BTreeMap<&AgentId, Vec<&LiveObservation>> = BTreeMap::new();
        for observation in self.observations.values() {
            by_agent
                .entry(&observation.agent_id)
                .or_default()
                .push(observation);
        }

        let enrolled = self.enrolled.iter().map(|(agent_id, locators)| {
            let obs = by_agent.get(agent_id).map(Vec::as_slice).unwrap_or(&[]);
            PeerView {
                agent_id: agent_id.clone(),
                trust: PeerTrust::Enrolled,
                configured_locators: locators.iter().cloned().collect(),
                observed_endpoints: live_endpoints(obs),
                display_name: latest_display_name(obs),
            }
        });

        let candidates = by_agent
            .iter()
            .filter(|(agent_id, _)| !self.enrolled.contains_key(**agent_id))
            .map(|(agent_id, obs)| candidate_to_view((*agent_id).clone(), obs));

        enrolled.chain(candidates).collect()
    }
}

fn candidate_to_view(agent_id: AgentId, observations: &[&LiveObservation]) -> PeerView {
    PeerView {
        agent_id,
        trust: PeerTrust::Candidate,
        configured_locators: Vec::new(),
        observed_endpoints: live_endpoints(observations),
        display_name: latest_display_name(observations),
    }
}

fn live_endpoints(observations: &[&LiveObservation]) -> Vec<SocketAddr> {
    observations
        .iter()
        .filter(|observation| !observation.conflicted)
        .filter_map(|observation| observation.endpoint)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn latest_display_name(observations: &[&LiveObservation]) -> Option<Box<str>> {
    observations
        .iter()
        .filter_map(|observation| {
            observation
                .display_name
                .as_ref()
                .map(|name| (observation.observed_at, name.clone()))
        })
        .max_by_key(|(observed_at, _)| *observed_at)
        .map(|(_, name)| name)
}
