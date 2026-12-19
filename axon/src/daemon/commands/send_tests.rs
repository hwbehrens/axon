//! Unit tests for outbound `send` timeout bounds, error mapping, and
//! concurrency-permit accounting.

use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::ipc::{IpcErrorCode, IpcSendKind};

use super::super::{directory_failure, reserve_permit};
use super::{MAX_REQUEST_TIMEOUT_SECS, send_failure, send_timeout};

#[test]
fn permit_budget_of_one_admits_exactly_one_and_reuses_on_drop() {
    let budget = Arc::new(Semaphore::new(1));
    let first = reserve_permit(&budget, "busy", None).expect("limit 1 must admit first");
    assert!(
        reserve_permit(&budget, "busy", Some("r2".into())).is_err(),
        "second concurrent reservation must be rejected at limit 1"
    );
    drop(first);
    assert!(
        reserve_permit(&budget, "busy", None).is_ok(),
        "dropping permit must release the slot immediately"
    );
}

#[test]
fn zero_permit_budget_rejects_every_reservation() {
    let budget = Arc::new(Semaphore::new(0));
    assert!(reserve_permit(&budget, "busy", None).is_err());
}

#[tokio::test]
async fn racing_permit_reservations_never_exceed_the_budget() {
    use tokio::task::JoinSet;

    const BUDGET: usize = 8;
    const CONTENDERS: usize = 256;
    let budget = Arc::new(Semaphore::new(BUDGET));
    let mut tasks = JoinSet::new();
    for _ in 0..CONTENDERS {
        let budget = budget.clone();
        tasks.spawn(async move { reserve_permit(&budget, "busy", None).ok() });
    }
    let mut held = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Some(permit) = result.expect("task") {
            held.push(permit);
        }
    }
    assert_eq!(
        held.len(),
        BUDGET,
        "racing reservations must admit exactly the budget"
    );
}

#[test]
fn maximum_timeout_secs_is_rejected_not_overflowed() {
    let error = send_timeout(IpcSendKind::Request, Some(u64::MAX))
        .expect_err("u64::MAX timeout must be rejected");
    assert_eq!(error.code, IpcErrorCode::InvalidCommand);

    let over = send_timeout(IpcSendKind::Request, Some(MAX_REQUEST_TIMEOUT_SECS + 1))
        .expect_err("timeout above the maximum must be rejected");
    assert_eq!(over.code, IpcErrorCode::InvalidCommand);

    assert!(send_timeout(IpcSendKind::Request, Some(MAX_REQUEST_TIMEOUT_SECS)).is_ok());
    assert!(send_timeout(IpcSendKind::Request, None).is_ok());
}

#[test]
fn directory_failures_map_to_instructive_ipc_codes() {
    use crate::message::AgentId;
    use crate::peer_directory::DirectoryError;

    let agent = AgentId::parse("pq1.ccccccccccccccccccccccccccccccccccccccccccccccccccca").unwrap();

    assert_eq!(
        directory_failure(DirectoryError::NotEnrolled(agent.clone())).code,
        IpcErrorCode::PeerNotFound
    );
    assert_eq!(
        directory_failure(DirectoryError::NotObserved(agent.clone())).code,
        IpcErrorCode::PeerNotObserved
    );
    assert_eq!(
        directory_failure(DirectoryError::LocalAgentId(agent)).code,
        IpcErrorCode::SelfSend
    );
    assert_eq!(
        directory_failure(DirectoryError::EnrolledCapacity).code,
        IpcErrorCode::InternalError
    );
    assert_eq!(
        directory_failure(DirectoryError::LocatorCapacity).code,
        IpcErrorCode::InternalError
    );
    assert_eq!(
        directory_failure(DirectoryError::Persist(anyhow::anyhow!("disk on fire"))).code,
        IpcErrorCode::InternalError
    );
}

fn transport_failure(ambiguous: bool, timed_out: bool) -> crate::transport::SendError {
    use crate::transport::SendError;
    match (ambiguous, timed_out) {
        (false, false) => SendError::pre_send(anyhow::anyhow!("dial refused")),
        (true, false) => SendError {
            inner: anyhow::anyhow!("write failed"),
            ambiguous: true,
            timed_out: false,
            message_too_large: false,
        },
        (false, true) => SendError::pre_send_timeout(anyhow::anyhow!("dial budget exhausted")),
        (true, true) => SendError {
            inner: anyhow::anyhow!("write budget exhausted"),
            ambiguous: true,
            timed_out: true,
            message_too_large: false,
        },
    }
}

#[test]
fn wire_size_failure_maps_to_message_too_large() {
    let failure = send_failure(
        IpcSendKind::Message,
        crate::transport::SendError::message_too_large(anyhow::anyhow!("exceeds 65536")),
    );
    assert_eq!(failure.code, IpcErrorCode::MessageTooLarge);
}

#[test]
fn timed_out_transport_failure_is_timeout_for_every_kind() {
    for kind in [
        IpcSendKind::Request,
        IpcSendKind::Describe,
        IpcSendKind::Message,
    ] {
        for ambiguous in [false, true] {
            let failure = send_failure(kind, transport_failure(ambiguous, true));
            assert_eq!(
                failure.code,
                IpcErrorCode::Timeout,
                "a timed-out {kind:?} send must never be reported as peer_unreachable"
            );
            if ambiguous {
                assert!(failure.message.contains("delivery status unknown"));
            }
        }
    }
}

#[test]
fn timed_out_message_send_does_not_claim_it_waited_for_a_response() {
    let failure = send_failure(IpcSendKind::Message, transport_failure(false, true));
    assert_eq!(failure.code, IpcErrorCode::Timeout);
    assert!(failure.message.contains("message send timed out"));
    assert!(!failure.message.contains("waiting for a response"));
}

#[test]
fn ambiguous_non_timeout_failure_surfaces_delivery_ambiguity() {
    let failure = send_failure(IpcSendKind::Message, transport_failure(true, false));
    assert_eq!(failure.code, IpcErrorCode::PeerUnreachable);
    assert!(failure.message.contains("delivery status unknown"));
}

#[test]
fn pre_delivery_failure_keeps_the_transport_message() {
    let failure = send_failure(IpcSendKind::Request, transport_failure(false, false));
    assert_eq!(failure.code, IpcErrorCode::PeerUnreachable);
    assert!(failure.message.contains("dial refused"));
    assert!(!failure.message.contains("delivery status unknown"));
}

#[test]
fn pre_send_timeout_keeps_the_transport_detail_without_a_response_claim() {
    for (kind, operation) in [
        (IpcSendKind::Request, "request"),
        (IpcSendKind::Describe, "describe"),
    ] {
        let failure = send_failure(kind, transport_failure(false, true));
        assert_eq!(failure.code, IpcErrorCode::Timeout);
        assert!(
            failure
                .message
                .starts_with(&format!("{operation} timed out before it was sent"))
        );
        assert!(failure.message.contains("dial budget exhausted"));
        assert!(!failure.message.contains("waiting for a response"));
    }
}

#[test]
fn post_connect_stream_open_timeout_does_not_claim_the_peer_was_unreached() {
    for kind in [IpcSendKind::Request, IpcSendKind::Describe] {
        let failure = send_failure(
            kind,
            crate::transport::SendError {
                inner: anyhow::anyhow!("send budget exhausted before bidi stream open"),
                ambiguous: false,
                timed_out: true,
                message_too_large: false,
            },
        );
        assert_eq!(failure.code, IpcErrorCode::Timeout);
        assert!(
            failure
                .message
                .contains("send budget exhausted before bidi stream open")
        );
        assert!(!failure.message.contains("connecting to the peer"));
        assert!(!failure.message.contains("waiting for a response"));
        assert!(!failure.message.contains("delivery status unknown"));
    }
}

#[test]
fn post_write_timeout_wording_is_kind_aware() {
    let response_read = || crate::transport::SendError {
        inner: anyhow::anyhow!("send budget exhausted before response read"),
        ambiguous: true,
        timed_out: true,
        message_too_large: false,
    };

    let request = send_failure(IpcSendKind::Request, response_read());
    assert_eq!(request.code, IpcErrorCode::Timeout);
    assert!(
        request
            .message
            .starts_with("request timed out waiting for a response;")
    );
    assert!(request.message.contains("delivery status unknown"));

    let describe = send_failure(IpcSendKind::Describe, response_read());
    assert_eq!(describe.code, IpcErrorCode::Timeout);
    assert!(
        describe
            .message
            .starts_with("describe timed out waiting for a response;")
    );
    assert!(describe.message.contains("delivery status unknown"));
}

#[test]
fn post_write_request_timeout_keeps_the_response_wait_and_ambiguity_wording() {
    let failure = send_failure(IpcSendKind::Request, transport_failure(true, true));
    assert_eq!(failure.code, IpcErrorCode::Timeout);
    assert!(failure.message.contains("waiting for a response"));
    assert!(failure.message.contains("delivery status unknown"));
}
