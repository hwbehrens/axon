use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;

use tempfile::tempdir;

use super::*;
use crate::message::MLDSA65_PUBKEY_LEN;

pub(super) fn identity(seed: u8) -> AgentId {
    AgentId::from_mldsa65_pubkey(&[seed; MLDSA65_PUBKEY_LEN]).expect("valid test key")
}

pub(super) fn identity_u16(seed: u16) -> AgentId {
    let mut key_bytes = [0u8; MLDSA65_PUBKEY_LEN];
    key_bytes[..2].copy_from_slice(&seed.to_be_bytes());
    AgentId::from_mldsa65_pubkey(&key_bytes).expect("valid test key")
}

pub(super) fn observation(seed: u8, id: &str, endpoint: &str) -> PeerObservation {
    PeerObservation::new(
        ObservationId::new(id).expect("valid observation id"),
        identity(seed),
        Some(endpoint.parse::<SocketAddr>().expect("valid endpoint")),
        None,
        ObservationSource::Mdns,
    )
    .expect("valid observation")
}

pub(super) async fn directory() -> (tempfile::TempDir, PeerDirectory) {
    let root = tempdir().expect("tempdir");
    let local = identity(99);
    let store = PeerStore::new(root.path().join("peers.json"));
    let directory = PeerDirectory::load(local, store)
        .await
        .expect("load empty directory");
    (root, directory)
}

#[tokio::test]
async fn discovery_candidate_does_not_enter_tls_pin_snapshot() {
    let (_root, directory) = directory().await;
    let remote = identity(1);

    let outcome = directory
        .observe(observation(1, "mdns:one", "127.0.0.1:7100"))
        .await;

    assert_eq!(outcome, ObserveOutcome::CandidateAdded);
    let pins = directory.pinning_snapshot();
    assert!(
        !pins.read().expect("pin snapshot lock").contains(&remote),
        "an untrusted discovery observation must not establish TLS trust"
    );
}

#[test]
fn pinning_snapshot_handle_is_a_shared_published_view() {
    let peer = identity(1);
    let handle = PinningSnapshotHandle::from_snapshot(Arc::new(BTreeSet::from([peer.clone()])));
    let captured = handle.clone();
    assert!(captured.read().expect("read pins").contains(&peer));

    handle.replace(Arc::new(BTreeSet::new()));
    assert!(
        !captured.read().expect("read pins").contains(&peer),
        "publication must be visible through previously captured handles"
    );
}

#[tokio::test]
async fn explicit_candidate_enrollment_persists_before_publishing_pin() {
    let (root, directory) = directory().await;
    let remote = identity(2);
    directory
        .observe(observation(2, "mdns:two", "127.0.0.1:7101"))
        .await;

    directory
        .enroll_candidate(&remote)
        .await
        .expect("enroll candidate");

    assert!(
        directory
            .pinning_snapshot()
            .read()
            .expect("pin snapshot lock")
            .contains(&remote)
    );
    let reloaded =
        PeerDirectory::load(identity(99), PeerStore::new(root.path().join("peers.json")))
            .await
            .expect("reload persisted directory");
    assert!(reloaded.get_enrolled(&remote).await.is_some());
}

#[tokio::test]
async fn removing_peer_removes_durable_and_tls_authority() {
    let (root, directory) = directory().await;
    let remote = identity(3);
    directory
        .enroll(
            remote.clone(),
            vec![PeerLocator::parse("peer.local:7100").expect("locator")],
        )
        .await
        .expect("enroll peer");

    directory.remove_peer(&remote).await.expect("remove peer");

    assert!(directory.get_enrolled(&remote).await.is_none());
    assert!(
        !directory
            .pinning_snapshot()
            .read()
            .expect("pin snapshot lock")
            .contains(&remote)
    );
    let reloaded =
        PeerDirectory::load(identity(99), PeerStore::new(root.path().join("peers.json")))
            .await
            .expect("reload persisted directory");
    assert!(reloaded.get_enrolled(&remote).await.is_none());
}

#[tokio::test]
async fn conflicting_endpoint_is_not_returned_as_a_dial_target() {
    let (_root, directory) = directory().await;
    let first = identity(4);
    let second = identity(5);
    directory
        .observe(observation(4, "mdns:first", "127.0.0.1:7102"))
        .await;
    directory
        .enroll_candidate(&first)
        .await
        .expect("enroll first");

    let outcome = directory
        .observe(observation(5, "mdns:second", "127.0.0.1:7102"))
        .await;

    assert_eq!(outcome, ObserveOutcome::LocatorConflict);
    assert!(directory.dial_targets(&first).await.is_empty());
    assert!(directory.dial_targets(&second).await.is_empty());
}

#[tokio::test]
async fn malformed_store_fails_closed_without_partial_load() {
    let root = tempdir().expect("tempdir");
    let document = serde_json::json!({
        "version": 1,
        "peers": [
            {
                "agent_id": "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "locators": []
            }
        ]
    });
    std::fs::write(
        root.path().join("peers.json"),
        serde_json::to_vec(&document).expect("serialize fixture"),
    )
    .expect("write fixture");

    let result =
        PeerDirectory::load(identity(99), PeerStore::new(root.path().join("peers.json"))).await;

    assert!(
        result.is_err(),
        "legacy or invalid agent_id must fail the whole load"
    );
    assert!(
        PeerStore::new(root.path().join("peers.json"))
            .validate()
            .await
            .is_err(),
        "the standalone store validator must reject non-pq1 identities"
    );
}

#[tokio::test]
async fn duplicate_store_locators_fail_closed() {
    let root = tempdir().expect("tempdir");
    let remote = identity(8);
    let document = serde_json::json!({
        "version": 1,
        "peers": [{
            "agent_id": remote,
            "locators": ["peer.local:7100", "peer.local:7100"]
        }]
    });
    std::fs::write(
        root.path().join("peers.json"),
        serde_json::to_vec(&document).expect("serialize fixture"),
    )
    .expect("write fixture");

    assert!(
        PeerStore::new(root.path().join("peers.json"))
            .validate()
            .await
            .is_err()
    );
}

#[tokio::test]
async fn revocation_removes_observation_index_entries() {
    let (_root, directory) = directory().await;
    let remote = identity(9);
    directory
        .observe(observation(9, "mdns:nine", "127.0.0.1:7109"))
        .await;
    directory
        .enroll_candidate(&remote)
        .await
        .expect("enroll candidate");
    directory.remove_peer(&remote).await.expect("revoke peer");

    assert_eq!(
        directory
            .observe(observation(10, "mdns:nine", "127.0.0.1:7110"))
            .await,
        ObserveOutcome::CandidateAdded,
        "revocation must not leave a stale observation owner"
    );
}

#[tokio::test]
async fn revocation_unquarantines_survivors_of_conflicting_endpoints() {
    let (_root, directory) = directory().await;
    let first = identity(41);
    let second = identity(42);
    directory
        .observe(observation(41, "mdns:first", "127.0.0.1:7171"))
        .await;
    directory
        .enroll_candidate(&first)
        .await
        .expect("enroll first");
    // Second peer claims the same endpoint: both sides quarantine.
    assert_eq!(
        directory
            .observe(observation(42, "mdns:second", "127.0.0.1:7171"))
            .await,
        ObserveOutcome::LocatorConflict
    );
    assert!(directory.dial_targets(&first).await.is_empty());

    // Enroll the conflicting peer so both sides hold trusted claims.
    directory.enroll_candidate(&second).await.unwrap();

    // Revoking the conflicting claim must release the survivor's endpoint.
    directory.remove_peer(&second).await.unwrap();
    assert!(
        !directory.dial_targets(&first).await.is_empty(),
        "surviving peer must become dialable once the conflict is gone"
    );
}

#[tokio::test]
async fn remove_peer_allows_reobservation_as_fresh_candidate() {
    let (_root, directory) = directory().await;
    let agent_id = identity(21);

    directory
        .observe(observation(21, "mdns:revoke", "127.0.0.1:7102"))
        .await;
    let enrolled = directory.enroll_candidate(&agent_id).await.expect("enroll");
    assert_eq!(
        directory.get_enrolled(&agent_id).await,
        Some(enrolled.clone())
    );

    let removed = directory.remove_peer(&agent_id).await.expect("remove");
    assert_eq!(removed, enrolled);
    assert_eq!(directory.get_enrolled(&agent_id).await, None);

    let outcome = directory
        .observe(observation(21, "mdns:revoke", "127.0.0.1:7102"))
        .await;
    assert_eq!(outcome, ObserveOutcome::CandidateAdded);
}

#[tokio::test]
async fn remove_peer_persists_across_reload() {
    let (root, directory) = directory().await;
    let keep = identity(22);
    let drop_agent_id = identity(23);

    directory
        .enroll(
            keep.clone(),
            vec![PeerLocator::Socket("127.0.0.1:7103".parse().expect("addr"))],
        )
        .await
        .expect("enroll keep");
    directory
        .enroll(
            drop_agent_id.clone(),
            vec![PeerLocator::Socket("127.0.0.1:7104".parse().expect("addr"))],
        )
        .await
        .expect("enroll drop");

    directory.remove_peer(&drop_agent_id).await.expect("remove");

    let reloaded =
        PeerDirectory::load(identity(99), PeerStore::new(root.path().join("peers.json")))
            .await
            .expect("reload");
    assert!(reloaded.get_enrolled(&drop_agent_id).await.is_none());
    assert!(
        reloaded.get_enrolled(&keep).await.is_some(),
        "unrelated enrolled peer must survive another peer's persisted removal"
    );
    assert_eq!(reloaded.list().await.len(), 1);
}

#[tokio::test]
async fn concurrent_observations_are_not_clobbered_by_persistent_edits() {
    use std::sync::Arc;

    let (_root, dir) = directory().await;
    let directory = Arc::new(dir);
    let observer = directory.clone();
    let editor = directory.clone();
    let churn_agent_id = identity(24);
    let churn_agent_id_task = churn_agent_id.clone();

    let churn = tokio::spawn(async move {
        for round in 0..64u32 {
            let id = ObservationId::new(format!("mdns:churn:{round}")).expect("id");
            let observation = PeerObservation::new(
                id,
                churn_agent_id_task.clone(),
                Some(format!("127.0.0.1:{}", 7200 + round).parse().expect("addr")),
                None,
                ObservationSource::Mdns,
            )
            .expect("observation");
            let _ = observer.observe(observation).await;
        }
    });

    let target = identity(25);
    for _ in 0..16 {
        let _ = editor
            .enroll(
                target.clone(),
                vec![PeerLocator::Socket("127.0.0.1:7300".parse().expect("addr"))],
            )
            .await
            .expect("enroll");
        editor.remove_peer(&target).await.expect("remove");
    }
    churn.await.expect("churn task");

    let views = directory.list().await;
    let churn_view = views
        .iter()
        .find(|view| view.agent_id == churn_agent_id)
        .expect("concurrently observed candidate must survive persistent-edit commits");
    assert_eq!(
        churn_view.observed_endpoints.len(),
        MAX_OBSERVATIONS_PER_PEER,
        "ephemeral observations must survive persistent-edit commits (bounded \
         only by the documented per-peer observation cap)"
    );
}

#[tokio::test]
async fn get_candidate_returns_single_candidate_view_and_excludes_enrolled() {
    let (_root, directory) = directory().await;
    let candidate_id = identity(77);
    assert!(directory.get_candidate(&candidate_id).await.is_none());

    directory
        .observe(observation(77, "mdns:single", "127.0.0.1:7777"))
        .await;
    let single = directory
        .get_candidate(&candidate_id)
        .await
        .expect("observed candidate view");
    let listed = directory
        .list()
        .await
        .into_iter()
        .find(|view| view.agent_id == candidate_id)
        .expect("listed candidate view");
    assert_eq!(single, listed);
    assert_eq!(single.trust, PeerTrust::Candidate);

    directory
        .enroll_candidate(&candidate_id)
        .await
        .expect("enroll");
    assert!(
        directory.get_candidate(&candidate_id).await.is_none(),
        "enrolled peers are no longer candidates"
    );
}
