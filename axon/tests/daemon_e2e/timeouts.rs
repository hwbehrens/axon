//! Daemon-level timeout mapping for `send` (spec/IPC.md §5, Q-011).
//!
//! A budget-exhausting exchange must surface as `timeout` — never
//! `peer_unreachable` — and the reply wording must match the phase: a
//! dial-phase timeout names the unreachable locator instead of implying the
//! peer was reached and a response awaited, while a post-write timeout
//! warns that delivery status is unknown.

use axon::peer_token;

use super::*;

/// A send that exhausts its exchange budget must surface as the IPC
/// `timeout` error over the real daemon path, never as `peer_unreachable`,
/// and the post-write response-wait phase must keep its wording plus the
/// duplicate-delivery warning.
#[tokio::test]
async fn timed_out_request_is_reported_as_timeout_not_unreachable() {
    let (daemon_a, daemon_b) = prepare_pair().await;
    let peer_b = daemon_b.identity.agent_id().to_string();

    // B's handler holds the request without replying, so A's response
    // wait (not the dial) exhausts the one-second exchange budget.
    let handler = UnixStream::connect(&daemon_b.paths.socket)
        .await
        .expect("handler connect");
    let (handler_read, mut handler_write) = handler.into_split();
    let mut handler_reader = BufReader::new(handler_read);
    handler_write
        .write_all(b"{\"cmd\":\"serve\"}\n")
        .await
        .expect("serve write");
    assert_eq!(read_json(&mut handler_reader).await["serving"], true);

    let reply = ipc_command(
        &daemon_a.paths.socket,
        json!({
            "cmd": "send",
            "to": peer_b,
            "kind": "request",
            "payload": {"question": "never answered"},
            "timeout_secs": 1,
            "req_id": "req-timeout"
        }),
    )
    .await;

    assert_eq!(reply["ok"], false, "unexpected reply: {reply}");
    assert_eq!(
        reply["error"], "timeout",
        "a budget-exhausted send must be reported as timeout, not \
         peer_unreachable: {reply}"
    );
    assert_eq!(reply["req_id"], "req-timeout");
    let message = reply["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("waiting for a response"),
        "the response phase must keep the response-wait wording: {reply}"
    );
    assert!(
        message.contains("delivery status unknown"),
        "a post-write timeout must warn that delivery status is unknown: {reply}"
    );

    drop(handler_write);
    daemon_a.stop().await;
    daemon_b.stop().await;
}

/// A bound-but-silent UDP locator: only the dial budget can end the
/// attempt. Every send kind (`request`, `describe`, `message`) must surface
/// as `timeout` with phase-accurate pre-delivery wording (spec/IPC.md §5,
/// Q-011).
#[tokio::test]
async fn dial_phase_timeout_is_reported_as_timeout_not_unreachable() {
    let root = tempfile::tempdir().unwrap();
    let paths = AxonPaths::from_root(PathBuf::from(root.path()));
    paths.ensure_root_exists().unwrap();
    let identity = Identity::load_or_generate(&paths).unwrap();
    let daemon = spawn_ready(root, paths, identity).await;

    let sink = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind silent locator");
    let sink_addr = sink.local_addr().expect("sink addr").to_string();

    // A verified identity that runs nowhere; enrollment needs a token.
    let peer_root = tempfile::tempdir().expect("tempdir peer");
    let peer_paths = AxonPaths::from_root(PathBuf::from(peer_root.path()));
    let peer_identity = Identity::load_or_generate(&peer_paths).expect("identity");
    let peer = peer_identity.agent_id().to_string();
    let token = peer_token::encode(peer_identity.public_key_base64(), &sink_addr).expect("token");
    let reply = ipc_command(
        &daemon.paths.socket,
        json!({"cmd": "add_peer", "token": token}),
    )
    .await;
    assert_eq!(reply["ok"], true, "enrollment failed: {reply}");

    // The 1-second request/describe budgets and the fixed 10-second message
    // budget are all spent inside the dial: the kind must not change the
    // `timeout` classification, and the wording must say the send stopped
    // before any payload byte was written instead of claiming a response
    // was awaited or that the peer was never connected.
    for (command, expected) in [
        (
            json!({"cmd": "send", "to": peer, "kind": "request",
                   "payload": {"question": "hello?"}, "timeout_secs": 1,
                   "req_id": "req-dial-timeout"}),
            "request timed out before it was sent",
        ),
        (
            json!({"cmd": "send", "to": peer, "kind": "describe",
                   "payload": {"service": "capabilities"}, "timeout_secs": 1,
                   "req_id": "req-dial-describe-timeout"}),
            "describe timed out before it was sent",
        ),
        (
            json!({"cmd": "send", "to": peer, "kind": "message",
                   "payload": {"note": "into the void"}}),
            "message send timed out before delivery",
        ),
    ] {
        let reply = ipc_command(&daemon.paths.socket, command).await;
        assert_eq!(
            reply["error"], "timeout",
            "dial budget exhaustion must be timeout, not peer_unreachable: {reply}"
        );
        let message = reply["message"].as_str().unwrap_or_default();
        assert!(
            message.starts_with(expected),
            "timeout wording must match the kind and phase ({expected}): {reply}"
        );
        if expected != "message send timed out before delivery" {
            // The transport detail names the locator or, when the dial lock
            // was the contended phase, the peer identity. Either proves the
            // dial-phase reason was not discarded.
            assert!(
                message.contains(&sink_addr) || message.contains(&peer),
                "the dial-phase wording must keep the transport's reason \
                 (locator or peer): {reply}"
            );
        }
    }

    drop(sink);
    daemon.stop().await;
}
