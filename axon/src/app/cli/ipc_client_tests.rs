use std::path::PathBuf;
use std::process::ExitCode;

use axon::ipc::{IpcCommand, IpcSendKind};
use axon::message::AgentId;
use serde_json::json;

use super::{
    ResponseMode, daemon_reply_exit_code, is_unsolicited_event, send_ipc, validate_daemon_reply,
};

fn sample_agent_id() -> AgentId {
    AgentId::parse("ed25519.00000000000000000000000000000000").unwrap()
}

#[test]
fn daemon_error_maps_to_exit_two() {
    let code = daemon_reply_exit_code(
        &json!({"ok": false, "error": "peer_not_found"}),
        ResponseMode::Generic,
    );
    assert_eq!(code, ExitCode::from(2));
}

#[test]
fn missing_ok_maps_to_local_error_exit_one() {
    let code = daemon_reply_exit_code(&json!({}), ResponseMode::Generic);
    assert_eq!(code, ExitCode::from(1));
}

#[test]
fn timeout_error_maps_to_exit_three() {
    let code = daemon_reply_exit_code(
        &json!({"ok": false, "error": "timeout"}),
        ResponseMode::Request,
    );
    assert_eq!(code, ExitCode::from(3));
}

#[test]
fn request_with_embedded_error_envelope_maps_to_exit_two() {
    let code = daemon_reply_exit_code(
        &json!({
            "ok": true,
            "msg_id": "550e8400-e29b-41d4-a716-446655440000",
            "response": {"kind": "error", "payload": {"message": "no handler"}}
        }),
        ResponseMode::Request,
    );
    assert_eq!(code, ExitCode::from(2));
}

#[tokio::test]
async fn send_ipc_rejects_oversized_command() {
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
    let err = send_ipc(&paths, &command)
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
fn validate_daemon_reply_rejects_malformed_shapes_and_preserves_unknown_fields() {
    let status = IpcCommand::Status { req_id: None };
    assert!(validate_daemon_reply(&status, &json!({})).is_err());
    assert!(validate_daemon_reply(&status, &json!({"ok": "true"})).is_err());
    assert!(validate_daemon_reply(&status, &json!({"ok": true})).is_err());
    assert!(validate_daemon_reply(&status, &json!({"ok": false})).is_err());
    assert!(validate_daemon_reply(&status, &json!({"ok": false, "error": ""})).is_err());
    assert!(
        validate_daemon_reply(&status, &json!({"ok": false, "error": "timeout"})).is_ok(),
        "valid error replies must pass"
    );
    assert!(
        validate_daemon_reply(
            &status,
            &json!({
                "ok": true,
                "uptime_secs": 1,
                "peers_connected": 0,
                "messages_sent": 2,
                "messages_received": 3,
                "extra_future_field": "kept"
            })
        )
        .is_ok(),
        "valid status with unknown forward-compatible fields must pass"
    );

    let req = IpcCommand::Send {
        to: sample_agent_id(),
        kind: IpcSendKind::Request,
        payload: json!({}),
        timeout_secs: Some(5),
        ref_id: None,
        req_id: None,
    };
    assert!(
        validate_daemon_reply(&req, &json!({"ok": true, "msg_id": "x"})).is_err(),
        "request reply without response object must fail validation"
    );
    assert!(
        validate_daemon_reply(
            &req,
            &json!({
                "ok": true,
                "msg_id": "x",
                "response": {"kind": "response", "payload": {}}
            })
        )
        .is_ok()
    );
}

#[test]
fn command_line_limit_includes_the_newline() {
    use super::validate_command_line;

    // A 65,535-byte body + newline = exactly the 65,536-byte frame limit.
    assert!(
        validate_command_line(&"a".repeat(65_535)).is_ok(),
        "the maximum legal body is limit-minus-one for the newline"
    );
    // One byte more is a 65,537-byte frame the daemon must reject; the
    // client must refuse locally instead of sending an unframeable line.
    assert!(validate_command_line(&"a".repeat(65_536)).is_err());
    assert!(validate_command_line(&"a".repeat(65_537)).is_err());
    assert!(validate_command_line("").is_ok());
}
