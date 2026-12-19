use std::time::Instant;

use axon::peer_directory::{
    ObservationId, ObservationSource, PeerDirectory, PeerObservation, PeerStore, PeerTrust,
};

use crate::*;

#[tokio::test]
async fn discovery_requires_explicit_enrollment_before_pinning() {
    let (local, local_dir) = make_identity();
    let (remote, _remote_dir) = make_identity();
    let local_id = local.agent_id().clone();
    let remote_id = remote.agent_id().clone();
    let directory = PeerDirectory::load(
        local_id,
        PeerStore::new(local_dir.path().join("peers.json")),
    )
    .await
    .unwrap();
    let mut observation = PeerObservation::new(
        ObservationId::new("integration-mdns").unwrap(),
        remote_id.clone(),
        Some("127.0.0.1:7100".parse().unwrap()),
        Some("remote".into()),
        ObservationSource::Mdns,
    )
    .unwrap();
    observation.observed_at = Instant::now();
    directory.observe(observation).await;

    assert_eq!(directory.list().await[0].trust, PeerTrust::Candidate);
    assert!(
        !directory
            .pinning_snapshot()
            .read()
            .unwrap()
            .contains(&remote_id)
    );
    directory.enroll_candidate(&remote_id).await.unwrap();
    assert!(
        directory
            .pinning_snapshot()
            .read()
            .unwrap()
            .contains(&remote_id)
    );
}
