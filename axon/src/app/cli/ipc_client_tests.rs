use std::path::PathBuf;
use std::process::ExitCode;

use axon::ipc::{IpcCommand, IpcSendKind};
use axon::message::AgentId;
use serde_json::json;

use super::{
    DaemonOutcome, SendMessageReply, SendRequestReply, StatusReply, is_unsolicited_event,
    parse_daemon_reply, send_typed, validate_command_line,
};

fn sample_agent_id() -> AgentId {
    AgentId::parse("ed25519.00000000000000000000000000000000").unwrap()
}

#[test]
fn daemon_error_maps_to_exit_two_and_timeout_to_exit_three() {
    match parse_daemon_reply::<StatusReply>(
        "status",
        json!({"ok": false, "error": "peer_not_found"}),
    )
    .expect("valid error")
    {
        DaemonOutcome::Err { exit_code, .. } => assert_eq!(exit_code, ExitCode::from(2)),
        DaemonOutcome::Ok { .. } => panic!("expected error outcome"),
    }

    match parse_daemon_reply::<SendRequestReply>("send", json!({"ok": false, "error": "timeout"}))
        .expect("valid timeout error")
    {
        DaemonOutcome::Err { exit_code, .. } => assert_eq!(exit_code, ExitCode::from(3)),
        DaemonOutcome::Ok { .. } => panic!("expected error outcome"),
    }
}

#[test]
fn request_with_embedded_error_envelope_maps_to_exit_two() {
    let outcome = parse_daemon_reply::<SendRequestReply>(
        "send",
        json!({
            "ok": true,
            "msg_id": "550e8400-e29b-41d4-a716-446655440000",
            "response": {"kind": "error", "payload": {"message": "no handler"}}
        }),
    )
    .expect("valid request reply");
    match outcome {
        DaemonOutcome::Ok { data, .. } => assert_eq!(data.exit_code(), ExitCode::from(2)),
        DaemonOutcome::Err { .. } => panic!("expected ok daemon envelope with remote error"),
    }
}

#[tokio::test]
async fn send_typed_rejects_oversized_command() {
    let paths = axon::config::AxonPaths {
        root: PathBuf::from("/tmp/axon-test-nonexistent"),
        socket: PathBuf::from("/tmp/axon-test-nonexistent/axon.sock"),
        config: PathBuf::from("/tmp/axon-test-nonexistent/config.yaml"),
        peers: PathBuf::from("/tmp/axon-test-nonexistent/peers.json"),
        legacy_known_peers: PathBuf::from("/tmp/axon-test-nonexistent/known_peers.json"),
        identity_key: PathBuf::from("/tmp/axon-test-nonexistent/identity.key"),
        identity_pub: PathBuf::from("/tmp/axon-test-nonexistent/identity.pub"),
        daemon_lock: PathBuf::from("/tmp/axon-test-nonexistent/daemon.pid"),
    };

    let big_payload = "x".repeat(70_000);
    let command = IpcCommand::Send {
        to: sample_agent_id(),
        kind: IpcSendKind::Message,
        payload: json!(big_payload),
        timeout_secs: None,
        ref_id: None,
        req_id: None,
    };
    let err = send_typed::<SendMessageReply>(&paths, &command)
        .await
        .expect_err("should reject oversized command");
    assert!(err.to_string().contains("exceeds"), "error: {err}");
}

#[test]
fn unsolicited_event_detection_uses_event_key_without_ok() {
    assert!(is_unsolicited_event(&json!({"event": "inbound"})));
    assert!(is_unsolicited_event(
        &json!({"event": "pair_request", "agent_id": "ed25519.abc"})
    ));
    assert!(!is_unsolicited_event(&json!({"ok": true})));
    assert!(!is_unsolicited_event(
        &json!({"event": "inbound", "ok": true})
    ));
}

#[test]
fn parse_daemon_reply_rejects_malformed_shapes_and_preserves_unknown_fields() {
    assert!(parse_daemon_reply::<StatusReply>("status", json!({})).is_err());
    assert!(parse_daemon_reply::<StatusReply>("status", json!({"ok": "true"})).is_err());
    assert!(parse_daemon_reply::<StatusReply>("status", json!({"ok": true})).is_err());
    assert!(parse_daemon_reply::<StatusReply>("status", json!({"ok": false})).is_err());
    assert!(
        parse_daemon_reply::<StatusReply>("status", json!({"ok": false, "error": ""})).is_err()
    );

    let outcome = parse_daemon_reply::<StatusReply>(
        "status",
        json!({
            "ok": true,
            "uptime_secs": 1,
            "peers_connected": 0,
            "messages_sent": 2,
            "messages_received": 3,
            "extra_future_field": "kept"
        }),
    )
    .expect("valid status with extra forward-compatible field");
    match outcome {
        DaemonOutcome::Ok { raw, data } => {
            assert_eq!(data.uptime_secs, 1);
            assert_eq!(raw["extra_future_field"], "kept");
        }
        DaemonOutcome::Err { .. } => panic!("expected ok outcome"),
    }

    assert!(
        parse_daemon_reply::<SendRequestReply>("send", json!({"ok": true, "msg_id": "x"})).is_err(),
        "request reply without response object must fail validation"
    );
    assert!(
        parse_daemon_reply::<SendRequestReply>(
            "send",
            json!({"ok": true, "msg_id": "x", "response": {"kind": "request"}})
        )
        .is_err(),
        "non-reply response.kind must fail validation instead of exiting 0"
    );
}

#[test]
fn command_line_limit_includes_the_newline() {
    assert!(validate_command_line(&"a".repeat(65_535)).is_ok());
    assert!(validate_command_line(&"a".repeat(65_536)).is_err());
    assert!(validate_command_line(&"a".repeat(65_537)).is_err());
    assert!(validate_command_line("").is_ok());
}
