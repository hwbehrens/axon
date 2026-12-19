//! End-to-end pure post-quantum (`axon/2`, `ML-KEM-768` + `ML-DSA-65`) daemon
//! tests: compact `pq1` token enrollment, request/response, capability
//! manifests, and rejection of legacy `ed25519.*` identities/tokens.

use axon::peer_token;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use super::{ipc_command, spawn_pair, wait_for_peer_connected};

#[tokio::test]
async fn pure_pqc_daemons_enroll_via_pq1_token_and_exchange_requests_and_manifests() {
    let (daemon_a, daemon_b, identity_a, identity_b, port_a, port_b) = spawn_pair().await;

    let pq_a = identity_a.agent_id().to_string();
    let pq_b = identity_b.agent_id().to_string();
    assert!(pq_a.starts_with("pq1."));
    assert!(pq_b.starts_with("pq1."));

    let whoami_a = ipc_command(&daemon_a.paths.socket, json!({"cmd": "whoami"})).await;
    assert_eq!(whoami_a["ok"], json!(true));
    assert_eq!(whoami_a["agent_id"], json!(pq_a));

    // Cross-enroll using compact 256-bit pq1 tokens (~80 bytes).
    let token_b = peer_token::encode(&pq_b, &format!("127.0.0.1:{port_b}")).expect("token_b");
    let token_a = peer_token::encode(&pq_a, &format!("127.0.0.1:{port_a}")).expect("token_a");
    assert!(
        token_b.len() < 100,
        "pq1 token should be compact: {token_b}"
    );

    let enroll_b = ipc_command(
        &daemon_a.paths.socket,
        json!({"cmd": "add_peer", "token": token_b}),
    )
    .await;
    assert_eq!(enroll_b["ok"], json!(true), "{enroll_b}");
    assert_eq!(enroll_b["agent_id"], json!(pq_b));

    let enroll_a = ipc_command(
        &daemon_b.paths.socket,
        json!({"cmd": "add_peer", "token": token_a}),
    )
    .await;
    assert_eq!(enroll_a["ok"], json!(true), "{enroll_a}");
    assert_eq!(enroll_a["agent_id"], json!(pq_a));

    // Verify peers.json persists pq1 fingerprint without embedding a pubkey blob.
    let peers_json = std::fs::read_to_string(&daemon_a.paths.peers).expect("read peers.json");
    assert!(peers_json.contains(&pq_b));
    assert!(
        !peers_json.contains("\"pubkey\""),
        "fingerprint-pinned pq1 peers omit pubkey field: {peers_json}"
    );

    // Register a request handler + capability manifest on B.
    let handler_stream = UnixStream::connect(&daemon_b.paths.socket)
        .await
        .expect("connect handler");
    let (h_read, mut h_write) = handler_stream.into_split();
    let mut h_lines = BufReader::new(h_read).lines();
    let serve_cmd = json!({
        "cmd": "serve",
        "manifest": {
            "name": "pqc-worker",
            "services": [{"id": "quantum_echo", "description": "Echo over pure PQC mTLS"}]
        }
    });
    h_write
        .write_all(format!("{serve_cmd}\n").as_bytes())
        .await
        .expect("write serve");
    let ack: Value =
        serde_json::from_str(&h_lines.next_line().await.unwrap().unwrap()).expect("serve ack");
    assert_eq!(ack["ok"], json!(true), "{ack}");

    let handler_task = tokio::spawn(async move {
        while let Ok(Some(line)) = h_lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).expect("json");
            if msg.get("event").and_then(Value::as_str) == Some("request") {
                let req_id = msg["request_id"].as_str().unwrap();
                let from = msg["from"].as_str().unwrap();
                assert_eq!(from, pq_a, "authenticated peer must be pq1 Agent ID");
                let reply = json!({
                    "cmd": "reply",
                    "request_id": req_id,
                    "peer": from,
                    "kind": "response",
                    "payload": {"echo": msg["envelope"]["payload"]["prompt"]}
                });
                h_write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .expect("write reply");
                break;
            }
        }
        (h_write, h_lines)
    });

    // Establish axon/2 pure PQC QUIC connection and verify request/reply.
    let send_reply = ipc_command(
        &daemon_a.paths.socket,
        json!({
            "cmd": "send",
            "to": pq_b,
            "kind": "request",
            "payload": {"prompt": "post-quantum hello"}
        }),
    )
    .await;
    assert_eq!(send_reply["ok"], json!(true), "{send_reply}");
    assert_eq!(
        send_reply["response"]["payload"]["echo"],
        json!("post-quantum hello")
    );
    let _live_handler = handler_task.await.expect("handler finished");

    // Verify `who_can` discovers capabilities over the axon/2 PQC connection.
    wait_for_peer_connected(&daemon_a.paths.socket, &pq_b).await;
    let who_can = ipc_command(
        &daemon_a.paths.socket,
        json!({"cmd": "who_can", "query": "quantum_echo"}),
    )
    .await;
    assert_eq!(who_can["ok"], json!(true), "{who_can}");
    assert_eq!(who_can["matches"][0]["agent_id"], json!(pq_b));

    daemon_a.stop().await;
    daemon_b.stop().await;
}

#[tokio::test]
async fn daemon_rejects_legacy_ed25519_tokens_and_agent_ids() {
    let (daemon_a, daemon_b, _id_a, _id_b, _port_a, _port_b) = spawn_pair().await;

    // Legacy base64url Ed25519 peer token rejected.
    let rejected_token = ipc_command(
        &daemon_a.paths.socket,
        json!({
            "cmd": "add_peer",
            "token": "axon://BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc@127.0.0.1:7100"
        }),
    )
    .await;
    assert_eq!(rejected_token["ok"], json!(false), "{rejected_token}");
    assert_eq!(rejected_token["error"], json!("invalid_command"));

    // Legacy ed25519.* candidate agent_id rejected at IPC parse boundary.
    let rejected_id = ipc_command(
        &daemon_a.paths.socket,
        json!({
            "cmd": "add_peer",
            "agent_id": "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }),
    )
    .await;
    assert_eq!(rejected_id["ok"], json!(false), "{rejected_id}");
    assert_eq!(rejected_id["error"], json!("invalid_command"));

    daemon_a.stop().await;
    daemon_b.stop().await;
}
