//! Regression coverage for the concurrency classes behind round-two review:
//!
//! - Revocation must linearize with connection admission (P1): the
//!   enrollment gate is consulted under the registry's admission lock, so a
//!   handshake racing `remove_peer` can never land a live slot.
//! - Retry must retire exactly the failed exchange's connection (P1): a
//!   stale retirement must never destroy the current authoritative slot.
//! - Fire-and-forget retries must preserve at-most-once delivery (P1):
//!   ambiguous failures are not retried for non-request kinds.

use std::time::{Duration, Instant};

use serde_json::json;
use std::sync::atomic::Ordering;

use super::fixtures::make_transport_pair;
use crate::message::{AgentId, Envelope, MessageKind};
use crate::peer_directory::DirectoryError;
use crate::transport::DialPeer;
use crate::transport::connection_registry::{Admission, Direction};

#[test]
fn retry_permitted_allows_only_at_most_once_safe_combinations() {
    let pre_send = crate::transport::connection::SendError {
        inner: anyhow::anyhow!("dial failed"),
        ambiguous: false,
        timed_out: false,
        message_too_large: false,
    };
    let ambiguous = crate::transport::connection::SendError {
        inner: anyhow::anyhow!("stream died mid-exchange"),
        ambiguous: true,
        timed_out: false,
        message_too_large: false,
    };

    // Requests keep DEC-016's single transport-level retry: reply
    // correlation is specified as at-most-one-reply.
    assert!(crate::transport::connection::retry_permitted(
        &MessageKind::Request,
        &pre_send
    ));
    assert!(crate::transport::connection::retry_permitted(
        &MessageKind::Request,
        &ambiguous
    ));

    // Fire-and-forget kinds may only be retried when provably
    // undelivered; an ambiguous retry could broadcast twice.
    assert!(crate::transport::connection::retry_permitted(
        &MessageKind::Message,
        &pre_send
    ));
    assert!(!crate::transport::connection::retry_permitted(
        &MessageKind::Message,
        &ambiguous
    ));

    let ambiguous_timeout = crate::transport::connection::SendError {
        inner: anyhow::anyhow!("send budget exhausted before response read"),
        ambiguous: true,
        timed_out: true,
        message_too_large: false,
    };
    let pre_send_timeout = crate::transport::connection::SendError {
        inner: anyhow::anyhow!("send budget exhausted before bidi stream open"),
        ambiguous: false,
        timed_out: true,
        message_too_large: false,
    };

    // Deliberate request-retry behavior: DEC-016's single transport-level
    // retry does not depend on ambiguity (reply correlation is specified as
    // at-most-one-reply), so both ambiguous post-write budget failures
    // (in-flight frame write, response read) and non-ambiguous pre-send
    // budget failures keep retrying exactly once.
    assert!(crate::transport::connection::retry_permitted(
        &MessageKind::Request,
        &ambiguous_timeout
    ));
    assert!(crate::transport::connection::retry_permitted(
        &MessageKind::Request,
        &pre_send_timeout
    ));
    // A fire-and-forget budget failure after the first byte may have been
    // written is never retried; the pre-write budget checks stay retryable.
    assert!(!crate::transport::connection::retry_permitted(
        &MessageKind::Message,
        &ambiguous_timeout
    ));
    assert!(crate::transport::connection::retry_permitted(
        &MessageKind::Message,
        &pre_send_timeout
    ));
}

#[tokio::test]
async fn uni_failure_before_any_write_is_classified_pre_send() {
    let pair = make_transport_pair().await;
    let agent_a = AgentId::parse(pair.id_a.agent_id()).unwrap();
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();
    let addr = pair.transport_b.local_addr().unwrap();
    let connection = pair
        .transport_a
        .ensure_connection(&DialPeer {
            agent_id: agent_b.clone(),
            addr,
        })
        .await
        .expect("connect");

    // Tearing down the peer's endpoint closes every connection locally;
    // opening a fresh uni stream then fails before any byte is written.
    pair.transport_b.close_all().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let envelope = Envelope::new(agent_a, agent_b, MessageKind::Message, json!({}));
    let wire_bytes = envelope.wire_encode().unwrap();
    let err = crate::transport::connection::send_unidirectional(
        &connection,
        &wire_bytes,
        std::time::Instant::now() + Duration::from_secs(5),
    )
    .await
    .expect_err("send on closed endpoint must fail");
    assert!(
        !err.ambiguous,
        "open-stream failure happens before any payload byte is written"
    );
}

/// Producer-level pin for the in-flight open boundary: once the peer's uni
/// stream-credit window is full, `open_uni` awaits and the whole-exchange
/// budget can expire AFTER the pre-check passed but BEFORE a stream exists.
/// A timed-out open returns no stream and `write_framed` never ran, so the
/// failure must stay non-ambiguous and keep the open phase detail.
#[tokio::test]
async fn in_flight_uni_open_timeout_is_classified_pre_send() {
    let pair = make_transport_pair().await;
    let agent_a = AgentId::parse(pair.id_a.agent_id()).unwrap();
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();
    let addr = pair.transport_b.local_addr().unwrap();
    let connection = pair
        .transport_a
        .ensure_connection(&DialPeer {
            agent_id: agent_b.clone(),
            addr,
        })
        .await
        .expect("connect");

    // Exhaust the peer-advertised uni stream credit (16) and hold every
    // stream open: the peer replenishes MAX_STREAMS only when its receive
    // side releases a stream, and its handlers are blocked reading our
    // never-finished frames.
    let mut held = Vec::new();
    for _ in 0..16 {
        held.push(connection.open_uni().await.expect("uni stream credit"));
    }

    let envelope = Envelope::new(agent_a, agent_b, MessageKind::Message, json!({}));
    let wire_bytes = envelope.wire_encode().unwrap();
    let err = crate::transport::connection::send_unidirectional(
        &connection,
        &wire_bytes,
        Instant::now() + Duration::from_millis(300),
    )
    .await
    .expect_err("open must not complete while the credit window is full");

    assert!(
        err.timed_out,
        "budget exhaustion must stay timed_out: {err}"
    );
    assert!(
        !err.ambiguous,
        "a timed-out open wrote no payload byte: {err}"
    );
    assert!(
        err.to_string().contains("uni stream open"),
        "the daemon needs the open phase detail: {err}"
    );
    drop(held);
}

#[tokio::test]
async fn admission_gate_refuses_and_closes_when_not_enrolled() {
    let pair = make_transport_pair().await;
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();
    let addr = pair.transport_b.local_addr().unwrap();
    let connection = pair
        .transport_a
        .ensure_connection(&DialPeer {
            agent_id: agent_b.clone(),
            addr,
        })
        .await
        .expect("connect");

    // Positive control: an enrolled peer passes the gate; offering the
    // incumbent's own connection resolves to Existing without changes.
    let admitted = pair
        .transport_a
        .registry
        .admit_gated(
            agent_b.clone(),
            connection.clone(),
            Direction::Outbound,
            || true,
        )
        .await;
    assert!(matches!(admitted, Admission::Existing { .. }));

    // A refused gate (e.g., revoked between handshake and admission) closes
    // the offered connection and installs nothing.
    let refused = pair
        .transport_a
        .registry
        .admit_gated(
            agent_b.clone(),
            connection.clone(),
            Direction::Outbound,
            || false,
        )
        .await;
    assert!(matches!(refused, Admission::Rejected));
}

#[tokio::test]
async fn revoked_peer_is_closed_and_never_redialled() {
    let pair = make_transport_pair().await;
    let agent_a = AgentId::parse(pair.id_a.agent_id()).unwrap();
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();

    let first = Envelope::new(
        agent_a.clone(),
        agent_b.clone(),
        MessageKind::Message,
        json!({"n": 1}),
    );
    pair.transport_a
        .send_to(&agent_b, first, Duration::from_secs(5))
        .await
        .expect("initial send");
    assert!(pair.transport_a.has_connection(&agent_b).await);

    // Revoke through the sanctioned paired path: directory commit followed
    // by transport teardown (what the daemon's remove_peer command calls).
    pair.transport_a.revoke_peer(&agent_b).await.unwrap();
    assert!(!pair.transport_a.has_connection(&agent_b).await);
    assert!(pair.directory_a.get_enrolled(&agent_b).await.is_none());

    // Neither an explicit send nor reconnect maintenance may re-establish
    // the revoked peer.
    let second = Envelope::new(
        agent_a,
        agent_b.clone(),
        MessageKind::Message,
        json!({"n": 2}),
    );
    assert!(
        pair.transport_a
            .send_to(&agent_b, second, Duration::from_secs(5))
            .await
            .is_err(),
        "revoked peer must be unreachable"
    );
    pair.transport_a.maintain().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !pair.transport_a.has_connection(&agent_b).await,
        "maintenance must not redial a revoked peer"
    );
}

#[tokio::test]
async fn cancelled_revoke_still_tears_down_transport() {
    let pair = make_transport_pair().await;
    let agent_a = AgentId::parse(pair.id_a.agent_id()).unwrap();
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();
    let transport = pair.transport_a.clone();
    let directory = pair.directory_a.clone();

    let first = Envelope::new(agent_a, agent_b.clone(), MessageKind::Message, json!({}));
    transport
        .send_to(&agent_b, first, Duration::from_secs(5))
        .await
        .expect("initial send");
    assert!(transport.has_connection(&agent_b).await);

    // Arm the per-manager gate, then put the revocation pair into the exact
    // cancellation window: parked between the directory commit and
    // transport teardown. Trust removal is detached and completes once
    // started, so without revoke_peer owning the pair on its own tracked
    // task, an aborted caller would skip teardown.
    transport
        .revocation_pause
        .armed
        .store(true, Ordering::Release);
    let revoker = tokio::spawn({
        let transport = transport.clone();
        let agent_b = agent_b.clone();
        async move { transport.revoke_peer(&agent_b).await }
    });

    // Wait for the commit to land: the pair is now parked at the gate.
    let deadline = Instant::now() + Duration::from_secs(5);
    while directory.get_enrolled(&agent_b).await.is_some() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        directory.get_enrolled(&agent_b).await.is_none(),
        "directory commit must have landed while the pair is gated"
    );

    // Phase 1 (caller cancellation): abort the caller inside the pairing
    // window; the detached pair must survive.
    revoker.abort();

    // Phase 2 (tracker ownership): close_all must NOT return while the pair
    // is still parked — shutdown joins in-flight revocations instead of
    // leaving them to be dropped at runtime teardown.
    let closer = tokio::spawn({
        let transport = transport.clone();
        async move { transport.close_all().await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !closer.is_finished(),
        "close_all must wait for in-flight revocation pairs (tracker ownership)"
    );

    // Release the pair; teardown and shutdown must both complete.
    transport
        .revocation_pause
        .armed
        .store(false, Ordering::Release);
    transport.revocation_pause.release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), closer).await;
    assert!(
        !transport.has_connection(&agent_b).await,
        "transport teardown must complete despite caller abort"
    );
    assert!(directory.get_enrolled(&agent_b).await.is_none());
}

#[tokio::test]
async fn failed_revoke_leaves_transport_state_untouched() {
    let pair = make_transport_pair().await;
    let agent_a = AgentId::parse(pair.id_a.agent_id()).unwrap();
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();

    let first = Envelope::new(agent_a, agent_b.clone(), MessageKind::Message, json!({}));
    pair.transport_a
        .send_to(&agent_b, first, Duration::from_secs(5))
        .await
        .expect("initial send");

    // Revoking an unenrolled peer fails and must not tear down unrelated
    // state: transport authority follows trust, never leads it.
    let stranger =
        AgentId::parse("pq1.ccccccccccccccccccccccccccccccccccccccccccccccccccca").unwrap();
    let err = pair.transport_a.revoke_peer(&stranger).await.unwrap_err();
    assert!(matches!(err, DirectoryError::NotEnrolled(_)));
    assert!(pair.transport_a.has_connection(&agent_b).await);
    assert!(pair.directory_a.get_enrolled(&agent_b).await.is_some());
}

#[tokio::test]
async fn stale_retirement_spares_current_slot() {
    let pair = make_transport_pair().await;
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();
    let addr = pair.transport_b.local_addr().unwrap();

    let first = pair
        .transport_a
        .ensure_connection(&DialPeer {
            agent_id: agent_b.clone(),
            addr,
        })
        .await
        .expect("first connection");
    pair.transport_a.close_peer(&agent_b, b"refresh").await;
    let replacement = pair
        .transport_a
        .ensure_connection(&DialPeer {
            agent_id: agent_b.clone(),
            addr,
        })
        .await
        .expect("replacement connection");
    assert_ne!(
        first.stable_id(),
        replacement.stable_id(),
        "fixture requires distinct connections"
    );

    // A failure reported against the retired connection must leave the
    // current authoritative slot untouched — this is the exact property
    // whose violation let a retry destroy a healthy replacement.
    pair.transport_a
        .registry
        .retire_if_current_connection(&agent_b, &first, b"stale send failure")
        .await;
    assert!(
        pair.transport_a.has_connection(&agent_b).await,
        "stale retirement destroyed the current slot"
    );

    // Retiring by the current connection still works.
    pair.transport_a
        .registry
        .retire_if_current_connection(&agent_b, &replacement, b"current send failure")
        .await;
    assert!(!pair.transport_a.has_connection(&agent_b).await);
}

#[tokio::test]
async fn close_peer_cancels_in_flight_dial_tokens() {
    // The IPC revocation contract requires cancelling attempts, not just
    // refusing their admission: close_peer must retire the per-peer dial
    // token so handshake awaits and reconnect dials observe cancellation.
    let pair = make_transport_pair().await;
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();

    let token = pair.transport_a.dial_token(&agent_b).await;
    assert!(!token.is_cancelled());

    pair.transport_a.close_peer(&agent_b, b"peer revoked").await;
    assert!(
        token.is_cancelled(),
        "close_peer must cancel the per-peer dial token"
    );

    // A subsequent dial installs a fresh, uncancelled token.
    let fresh = pair.transport_a.dial_token(&agent_b).await;
    assert!(!fresh.is_cancelled());
}

#[tokio::test]
async fn oversized_send_fails_locally_without_retiring_healthy_connection() {
    let pair = make_transport_pair().await;
    let agent_a = AgentId::parse(pair.id_a.agent_id()).unwrap();
    let agent_b = AgentId::parse(pair.id_b.agent_id()).unwrap();

    // Establish a healthy slot and capture its ConnectionId.
    let small = Envelope::new(
        agent_a.clone(),
        agent_b.clone(),
        MessageKind::Message,
        json!({"ok": true}),
    );
    pair.transport_a
        .send_to(&agent_b, small, Duration::from_secs(5))
        .await
        .expect("initial send");
    let before_id = pair
        .transport_a
        .connection_id(&agent_b)
        .await
        .expect("healthy slot");

    // Sending an envelope exceeding MAX_MESSAGE_SIZE must fail locally before
    // touching the connection registry — leaving the healthy slot intact.
    let huge = Envelope::new(
        agent_a,
        agent_b.clone(),
        MessageKind::Message,
        json!({"pad": "x".repeat(70_000)}),
    );
    let err = pair
        .transport_a
        .send_to(&agent_b, huge, Duration::from_secs(5))
        .await
        .expect_err("oversized envelope must fail locally");
    assert!(
        format!("{:#}", err.inner).contains("exceeds maximum"),
        "unexpected error: {:#}",
        err.inner
    );
    assert_eq!(
        pair.transport_a.connection_id(&agent_b).await,
        Some(before_id),
        "local wire-encoding failure must not retire a healthy QUIC slot"
    );
}
