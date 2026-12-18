use std::time::Duration;

use super::{MAX_MANIFEST_CACHE_ENTRIES, Manifest, ManifestCache};
use crate::message::AgentId;
use crate::transport::ConnectionId;

fn agent(value: char) -> AgentId {
    AgentId::parse(&format!("ed25519.{}", value.to_string().repeat(32))).expect("valid Agent ID")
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

#[tokio::test]
async fn fresh_entries_skip_repull_but_expire() {
    let cache = ManifestCache::new();
    let peer = agent('a');
    cache
        .insert(peer.clone(), conn(1), manifest_named("forge"))
        .await;

    assert!(
        cache
            .fresh(&peer, conn(1), Duration::from_secs(60))
            .await
            .is_some(),
        "recently inserted entry is fresh for the same connection"
    );
    assert!(
        cache.fresh(&peer, conn(1), Duration::ZERO).await.is_none(),
        "zero TTL forces a repull"
    );
    // Advisory reads ignore age on the same connection...
    assert!(cache.get(&peer, conn(1)).await.is_some());
    // ...but reject any mismatched connection ID (reconnection).
    assert!(
        cache.get(&peer, conn(2)).await.is_none(),
        "reconnected peer must not surface cached manifest from old connection"
    );
    assert!(
        cache
            .fresh(&peer, conn(2), Duration::from_secs(60))
            .await
            .is_none(),
        "fresh lookup must miss on a newer connection ID"
    );
}

#[tokio::test]
async fn stale_connection_insert_cannot_overwrite_newer_connection() {
    let cache = ManifestCache::new();
    let peer = agent('a');
    cache
        .insert(peer.clone(), conn(2), manifest_named("new"))
        .await;
    cache
        .insert(peer.clone(), conn(1), manifest_named("old"))
        .await;

    let current = cache.get(&peer, conn(2)).await.expect("newer entry kept");
    assert_eq!(current.name.as_deref(), Some("new"));
    assert!(cache.get(&peer, conn(1)).await.is_none());
}

#[tokio::test]
async fn remove_drops_the_entry() {
    let cache = ManifestCache::new();
    let peer = agent('b');
    cache
        .insert(peer.clone(), conn(1), manifest_named("x"))
        .await;
    cache.remove(&peer).await;
    assert!(cache.get(&peer, conn(1)).await.is_none());
    assert!(cache.is_empty().await);
}

#[tokio::test]
async fn insert_evicts_oldest_at_capacity() {
    let cache = ManifestCache::new();
    let first = agent('c');
    cache
        .insert(first.clone(), conn(1), manifest_named("first"))
        .await;
    // MAX unique filler peers (hex-encoded indices): at capacity the
    // oldest-inserted entry — `first` — must be the one evicted.
    for i in 0..MAX_MANIFEST_CACHE_ENTRIES {
        let id = AgentId::parse(&format!("ed25519.{:032x}", i)).expect("valid Agent ID");
        cache
            .insert(id, conn((i + 2) as u64), manifest_named("filler"))
            .await;
    }
    assert_eq!(cache.len().await, MAX_MANIFEST_CACHE_ENTRIES);
    assert!(
        cache.get(&first, conn(1)).await.is_none(),
        "oldest entry must be evicted at capacity"
    );
}

#[tokio::test]
async fn retain_connected_evicts_disconnected_and_reconnected_peers() {
    let cache = ManifestCache::new();
    let steady = agent('a');
    let gone = agent('b');
    let reconnected = agent('c');
    cache
        .insert(steady.clone(), conn(1), manifest_named("a"))
        .await;
    cache
        .insert(gone.clone(), conn(2), manifest_named("b"))
        .await;
    cache
        .insert(reconnected.clone(), conn(3), manifest_named("old-c"))
        .await;

    cache
        .retain_connected(&[(steady.clone(), conn(1)), (reconnected.clone(), conn(4))])
        .await;
    assert!(cache.get(&steady, conn(1)).await.is_some());
    assert!(
        cache.get(&gone, conn(2)).await.is_none(),
        "disconnected peers must not retain advisory service summaries"
    );
    assert!(
        cache.get(&reconnected, conn(3)).await.is_none(),
        "reconnected peer's old connection entry must be evicted"
    );
    assert_eq!(cache.len().await, 1);
}
