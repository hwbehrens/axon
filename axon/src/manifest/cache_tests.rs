use std::time::Duration;

use super::{MAX_MANIFEST_CACHE_ENTRIES, Manifest, ManifestCache};
use crate::message::AgentId;
use crate::transport::ConnectionId;

fn agent(value: char) -> AgentId {
    AgentId::from_mldsa65_pubkey(&[value as u8; crate::message::MLDSA65_PUBKEY_LEN])
        .expect("valid Agent ID")
}

fn conn(raw: u64) -> ConnectionId {
    ConnectionId::from_raw_for_test(raw)
}

fn manifest_named(name: &str) -> Manifest {
    Manifest::from_parts(
        Some(name.to_string()),
        None,
        vec![super::super::ServiceEntry {
            id: "svc".to_string(),
            description: "does things".to_string(),
            example_request: None,
            example_response: None,
            timeout_hint_secs: None,
            concurrency: None,
            errors: None,
        }],
    )
    .expect("valid manifest")
}

#[test]
fn fresh_entries_skip_repull_but_expire() {
    let cache = ManifestCache::new();
    let peer = agent('a');
    cache.insert(peer.clone(), conn(1), manifest_named("forge"));

    assert!(
        cache
            .fresh(&peer, conn(1), Duration::from_secs(60))
            .is_some(),
        "recently inserted entry is fresh for the same connection"
    );
    assert!(
        cache.fresh(&peer, conn(1), Duration::ZERO).is_none(),
        "zero TTL forces a repull"
    );
    assert!(cache.get(&peer, conn(1)).is_some());
    assert!(
        cache.get(&peer, conn(2)).is_none(),
        "reconnected peer must not surface cached manifest from old connection"
    );
    assert!(
        cache
            .fresh(&peer, conn(2), Duration::from_secs(60))
            .is_none(),
        "fresh lookup must miss on a newer connection ID"
    );
}

#[test]
fn stale_connection_insert_cannot_overwrite_newer_connection() {
    let cache = ManifestCache::new();
    let peer = agent('a');
    cache.insert(peer.clone(), conn(2), manifest_named("new"));
    cache.insert(peer.clone(), conn(1), manifest_named("old"));

    let current = cache.get(&peer, conn(2)).expect("newer entry kept");
    assert_eq!(current.name.as_deref(), Some("new"));
    assert!(cache.get(&peer, conn(1)).is_none());
}

#[test]
fn remove_and_remove_if_connection_respect_instance_ids() {
    let cache = ManifestCache::new();
    let peer = agent('b');
    cache.insert(peer.clone(), conn(2), manifest_named("x"));

    // Declined pull from an older connection must not evict the newer entry.
    cache.remove_if_connection(&peer, conn(1));
    assert!(cache.get(&peer, conn(2)).is_some());

    // Declined pull from the current connection evicts it.
    cache.remove_if_connection(&peer, conn(2));
    assert!(cache.get(&peer, conn(2)).is_none());
    assert!(cache.is_empty());

    cache.insert(peer.clone(), conn(3), manifest_named("y"));
    cache.remove(&peer);
    assert!(cache.is_empty());
}

#[test]
fn insert_evicts_oldest_at_capacity() {
    let cache = ManifestCache::new();
    let first = agent('c');
    cache.insert(first.clone(), conn(1), manifest_named("first"));
    for i in 0..MAX_MANIFEST_CACHE_ENTRIES {
        let mut key = [0u8; crate::message::MLDSA65_PUBKEY_LEN];
        key[..8].copy_from_slice(&(i as u64).to_be_bytes());
        let id = AgentId::from_mldsa65_pubkey(&key).expect("valid Agent ID");
        cache.insert(id, conn((i + 2) as u64), manifest_named("filler"));
    }
    assert_eq!(cache.len(), MAX_MANIFEST_CACHE_ENTRIES);
    assert!(
        cache.get(&first, conn(1)).is_none(),
        "oldest entry must be evicted at capacity"
    );
}

#[test]
fn retain_connected_evicts_disconnected_and_reconnected_peers() {
    let cache = ManifestCache::new();
    let steady = agent('a');
    let gone = agent('b');
    let reconnected = agent('c');
    cache.insert(steady.clone(), conn(1), manifest_named("a"));
    cache.insert(gone.clone(), conn(2), manifest_named("b"));
    cache.insert(reconnected.clone(), conn(3), manifest_named("old-c"));

    cache.retain_connected(&[(steady.clone(), conn(1)), (reconnected.clone(), conn(4))]);
    assert!(cache.get(&steady, conn(1)).is_some());
    assert!(cache.get(&gone, conn(2)).is_none());
    assert!(cache.get(&reconnected, conn(3)).is_none());
    assert_eq!(cache.len(), 1);
}
