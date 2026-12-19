//! Per-peer enrollment epochs with O(1) copy-on-write snapshots and
//! fail-closed synchronous admission gates.
//!
//! Each entry is bumped only on peer revocation (`close_peer`) and is never
//! pruned (pruning would allow ABA reuse of epoch 0 against restored trust).
//! Storing the map behind `StdRwLock<Arc<HashMap<AgentId, u64>>>` makes
//! inbound handshake snapshotting an O(1) `Arc::clone` with zero per-handshake
//! allocation, regardless of how many distinct peers have been revoked over
//! the daemon's lifetime.

use std::collections::HashMap;
use std::sync::{Arc, RwLock as StdRwLock};

use tracing::warn;

use crate::message::AgentId;
use crate::peer_directory::PinningSnapshotHandle;

/// Immutable snapshot of all peers' enrollment epochs captured before an
/// inbound handshake starts. Cloning or reading is lock-free and O(1).
#[derive(Clone, Default)]
pub(crate) struct EpochSnapshot(Arc<HashMap<AgentId, u64>>);

impl EpochSnapshot {
    pub(crate) fn epoch_for(&self, peer: &AgentId) -> u64 {
        self.0.get(peer).copied().unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Per-peer revocation epoch book shared across a [`super::ConnectionManager`].
#[derive(Clone, Default)]
pub(crate) struct EnrollmentEpochs {
    state: Arc<StdRwLock<Arc<HashMap<AgentId, u64>>>>,
}

impl EnrollmentEpochs {
    /// Current epoch for one dialed peer (0 if never revoked).
    ///
    /// A poisoned lock reads as `0`; the admission gate reads the same lock
    /// and fails closed while poisoned, so no capture taken during poisoning
    /// can ever be admitted.
    pub(crate) fn peer_epoch(&self, peer: &AgentId) -> u64 {
        let Ok(guard) = self.state.read() else {
            return 0;
        };
        guard.get(peer).copied().unwrap_or(0)
    }

    /// O(1) snapshot of every tracked peer's enrollment epoch, taken BEFORE an
    /// inbound handshake begins. At admission time only the authenticated
    /// peer's entry is compared, so revoking peer B never invalidates an
    /// unrelated in-flight handshake for peer A.
    pub(crate) fn capture_all(&self) -> EpochSnapshot {
        let Ok(guard) = self.state.read() else {
            return EpochSnapshot::default();
        };
        EpochSnapshot(Arc::clone(&guard))
    }

    /// Advance `peer`'s epoch on revocation via copy-on-write (`Arc::make_mut`
    /// mutates in place when no handshake holds the previous snapshot, and
    /// clones once only when an active handshake holds it).
    pub(crate) fn advance(&self, peer: &AgentId) {
        match self.state.write() {
            Ok(mut guard) => {
                let map = Arc::make_mut(&mut *guard);
                let entry = map.entry(peer.clone()).or_insert(0);
                *entry = entry.saturating_add(1);
            }
            Err(_poisoned) => {
                // Never recover a poisoned lock; admission fails closed until
                // restart while slot teardown in `close_peer` still runs.
                warn!(
                    peer = %peer,
                    "enrollment epoch lock poisoned; skipping epoch bump \
                     (admission gate fails closed while poisoned)"
                );
            }
        }
    }

    /// Build the synchronous two-part admission gate executed inside
    /// `ConnectionRegistry`'s write lock: unchanged per-peer epoch AND current
    /// enrollment in the published pinning snapshot. Poisoning fails CLOSED.
    pub(crate) fn admission_gate(
        &self,
        pins: PinningSnapshotHandle,
        peer: AgentId,
        captured_epoch: u64,
    ) -> impl Fn() -> bool {
        let state = Arc::clone(&self.state);
        move || {
            let Ok(guard) = state.read() else {
                return false;
            };
            let current = guard.get(&peer).copied().unwrap_or(0);
            if current != captured_epoch {
                return false;
            }
            pins.read()
                .map(|pins| pins.contains_key(peer.as_str()))
                .unwrap_or(false)
        }
    }

    #[cfg(test)]
    pub(crate) fn poison_for_test(&self) {
        let state = Arc::clone(&self.state);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = state.write().expect("lock before poisoning");
            panic!("intentional: poison enrollment epoch lock");
        }));
    }
}
