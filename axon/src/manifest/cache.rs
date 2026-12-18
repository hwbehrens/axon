//! Runtime cache of capability manifests observed from connected peers.
//!
//! Entries are *claims* pulled via `describe` exchanges; they are advisory
//! views that age out and never grant authority. Each entry is bound to the
//! opaque [`ConnectionId`] of the installed physical connection that answered
//! the pull, so a peer that disconnects and reconnects between queries can
//! never expose stale services from its superseded connection. All operations
//! are purely synchronous in-memory map manipulations guarded by a lightweight
//! `std::sync::Mutex`.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::message::AgentId;
use crate::transport::ConnectionId;

use super::types::Manifest;

/// Upper bound on cached peer manifests. Generous for any realistic LAN;
/// prevents unbounded growth if enrollment churns.
pub const MAX_MANIFEST_CACHE_ENTRIES: usize = 256;

#[derive(Debug)]
struct CachedManifest {
    connection_id: ConnectionId,
    manifest: Arc<Manifest>,
    fetched_at: Instant,
}

#[derive(Debug, Default)]
struct CacheState {
    map: HashMap<AgentId, CachedManifest>,
    order: VecDeque<AgentId>,
}

/// Bounded, connection-scoped, TTL-aware cache of remote peer manifests.
#[derive(Debug, Clone, Default)]
pub struct ManifestCache {
    state: Arc<Mutex<CacheState>>,
}

impl ManifestCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store (or refresh) the manifest for a peer on `connection_id`.
    ///
    /// Ignores inserts from a superseded connection when a newer
    /// [`ConnectionId`] is already cached for the same peer.
    pub fn insert(&self, agent_id: AgentId, connection_id: ConnectionId, manifest: Manifest) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .map
            .get(&agent_id)
            .is_some_and(|existing| existing.connection_id > connection_id)
        {
            return;
        }
        state.map.insert(
            agent_id.clone(),
            CachedManifest {
                connection_id,
                manifest: Arc::new(manifest),
                fetched_at: Instant::now(),
            },
        );
        // Refresh recency ordering for existing keys.
        state.order.retain(|id| id != &agent_id);
        state.order.push_back(agent_id);
        while state.map.len() > MAX_MANIFEST_CACHE_ENTRIES {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            state.map.remove(&oldest);
        }
    }

    /// Return the manifest when a fresh entry for `connection_id` exists
    /// (no re-pull needed).
    pub fn fresh(
        &self,
        agent_id: &AgentId,
        connection_id: ConnectionId,
        ttl: Duration,
    ) -> Option<Arc<Manifest>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .map
            .get(agent_id)
            .filter(|cached| {
                cached.connection_id == connection_id && cached.fetched_at.elapsed() <= ttl
            })
            .map(|cached| Arc::clone(&cached.manifest))
    }

    /// Return the cached manifest for `connection_id` regardless of age
    /// (advisory display only). A mismatched `connection_id` returns `None`,
    /// so `peers` never displays services from a superseded connection even
    /// when a disconnect-reconnect occurred with no intervening `who_can`.
    pub fn get(&self, agent_id: &AgentId, connection_id: ConnectionId) -> Option<Arc<Manifest>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .map
            .get(agent_id)
            .filter(|cached| cached.connection_id == connection_id)
            .map(|cached| Arc::clone(&cached.manifest))
    }

    /// Evict entries whose `(agent_id, connection_id)` is not in `connected`,
    /// keeping the cache scoped to currently installed connections.
    pub fn retain_connected(&self, connected: &[(AgentId, ConnectionId)]) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut *guard;
        state.map.retain(|id, cached| {
            connected
                .iter()
                .any(|(peer, conn_id)| peer == id && *conn_id == cached.connection_id)
        });
        state.order.retain(|id| state.map.contains_key(id));
    }

    /// Drop a peer's entry only when it belongs to `connection_id` (used when
    /// a `describe` pull observes `no_manifest` so `peers` stops reporting
    /// withdrawn services without racing a newer connection).
    pub fn remove_if_connection(&self, agent_id: &AgentId, connection_id: ConnectionId) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .map
            .get(agent_id)
            .is_some_and(|cached| cached.connection_id == connection_id)
        {
            state.map.remove(agent_id);
            state.order.retain(|id| id != agent_id);
        }
    }

    /// Drop one peer's entry unconditionally (on revocation).
    pub fn remove(&self, agent_id: &AgentId) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.map.remove(agent_id);
        state.order.retain(|id| id != agent_id);
    }

    pub fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
#[path = "cache_tests.rs"]
mod tests;
