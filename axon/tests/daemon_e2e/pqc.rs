//! End-to-end hybrid post-quantum (`axon/2`, `X25519MLKEM768` + composite
//! `Ed25519+ML-DSA-65`) daemon tests: `pqc_only` full messaging & capabilities,
//! classical peer rejection under `pqc_only`, and dual-stack `hybrid`
//! interoperability.

use std::time::Duration;

use axon::config::AxonPaths;
use axon::daemon::{DaemonOptions, run_daemon};
use axon::identity::Identity;
use axon::peer_token;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

use super::{RunningDaemon, common, ipc_command, wait_for_peer_connected, wait_for_ready};

async fn spawn_daemon_with_policy(pqc_only: bool) -> (RunningDaemon, u16) {
    let root = TempDir::new().expect("tempdir");
    let paths = AxonPaths::from_root(root.path().to_path_buf());
    let identity = Identity::load_or_generate(&paths).expect("identity");
    let mut current = (root, paths, identity);

    for attempt in 1..=common::PORT_BIND_ATTEMPTS {
        let port = common::free_port();
        let (root, paths, identity) = current;
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let root_path = root.path().to_path_buf();
        let task = tokio::spawn(async move {
            run_daemon(DaemonOptions {
                port: Some(port),
                disable_mdns: true,
                pqc_only,
                axon_root: Some(root_path),
                cancel: Some(task_cancel),
                max_inflight_sends: None,
            })
            .await
        });
        let mut daemon = RunningDaemon {
            paths,
            identity,
            cancel,
            task: Some(task),
            root,
        };
        match wait_for_ready(&mut daemon).await {
            Ok(()) => return (daemon, port),
            Err(error)
                if attempt < common::PORT_BIND_ATTEMPTS && common::is_port_conflict(&error) =>
            {
                current = daemon.into_parts().await;
            }
            Err(error) => {
                panic!("daemon failed to start after {attempt} attempt(s): {error:#}")
            }
        }
    }
    unreachable!()
}

#[tokio::test]
async fn pqc_only_daemons_enroll_via_pq1_token_and_exchange_requests_and_manifests() {
    let (daemon_a, port_a) = spawn_daemon_with_policy(true).await;
    let (daemon_b, port_b) = spawn_daemon_with_policy(true).await;

    let pq_a = daemon_a.identity.pq_agent_id().to_string();
    let pq_b = daemon_b.identity.pq_agent_id().to_string();
    assert!(pq_a.starts_with("pq1."));
    assert!(pq_b.starts_with("pq1."));

    // Verify status and whoami surface PQC identity & policy.
    let status_a = ipc_command(&daemon_a.paths.socket, json!({"cmd": "status"})).await;
    assert_eq!(status_a["ok"], json!(true));
    assert_eq!(status_a["crypto_policy"], json!("pqc_only"));

    let whoami_a = ipc_command(&daemon_a.paths.socket, json!({"cmd": "whoami"})).await;
    assert_eq!(whoami_a["ok"], json!(true));
    assert_eq!(whoami_a["pq_agent_id"], json!(pq_a));
    assert_eq!(whoami_a["crypto_policy"], json!("pqc_only"));

    // Cross-enroll using compact 256-bit pq1 tokens (~80 bytes).
    let token_b = peer_token::encode_pq(&pq_b, &format!("127.0.0.1:{port_b}")).expect("token_b");
    let token_a = peer_token::encode_pq(&pq_a, &format!("127.0.0.1:{port_a}")).expect("token_a");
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

    // Verify peers.json persists pq1 fingerprint without a huge pubkey blob.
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
            "services": [{"id": "quantum_echo", "description": "Echo over hybrid PQC mTLS"}]
        }
    });
    h_write
        .write_all(format!("{serve_cmd}\n").as_bytes())
        .await
        .expect("write serve");
    let ack: Value =
        serde_json::from_str(&h_lines.next_line().await.unwrap().unwrap()).expect("serve ack");
    assert_eq!(ack["ok"], json!(true), "{ack}");

    // Spawn handler loop answering the incoming request on B, returning the
    // socket halves so the handler lease (and manifest) stays live for who_can.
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

    // Establish axon/2 hybrid PQC QUIC connection and verify request/reply.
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
async fn pqc_only_daemon_rejects_legacy_ed25519_enrollment_and_inbound_connections() {
    let (daemon_pqc, port_pqc) = spawn_daemon_with_policy(true).await;
    let (daemon_legacy, port_legacy) = spawn_daemon_with_policy(false).await;

    // 1. PqcOnly daemon rejects enrolling a legacy Ed25519 token via IPC.
    let legacy_token = peer_token::encode(
        daemon_legacy.identity.public_key_base64(),
        &format!("127.0.0.1:{port_legacy}"),
    )
    .expect("legacy token");
    let rejected = ipc_command(
        &daemon_pqc.paths.socket,
        json!({"cmd": "add_peer", "token": legacy_token}),
    )
    .await;
    assert_eq!(rejected["ok"], json!(false), "{rejected}");
    assert_eq!(rejected["error"], json!("invalid_command"));

    // 2. Even if a Hybrid peer enrolls the PqcOnly daemon's legacy ed25519 ID
    // and attempts an axon/1 handshake, the PqcOnly daemon rejects it at TLS.
    let pqc_legacy_token = peer_token::encode(
        daemon_pqc.identity.public_key_base64(),
        &format!("127.0.0.1:{port_pqc}"),
    )
    .expect("pqc legacy token");
    let enrolled = ipc_command(
        &daemon_legacy.paths.socket,
        json!({"cmd": "add_peer", "token": pqc_legacy_token}),
    )
    .await;
    assert_eq!(enrolled["ok"], json!(true), "{enrolled}");

    let attempt = tokio::time::timeout(
        Duration::from_secs(10),
        ipc_command(
            &daemon_legacy.paths.socket,
            json!({
                "cmd": "send",
                "to": daemon_pqc.identity.agent_id(),
                "kind": "message",
                "payload": {"data": "should-be-rejected"}
            }),
        ),
    )
    .await
    .expect("bounded rejection");
    assert_eq!(
        attempt["ok"],
        json!(false),
        "pqc_only server MUST reject legacy axon/1 connection: {attempt}"
    );

    daemon_pqc.stop().await;
    daemon_legacy.stop().await;
}

#[tokio::test]
async fn hybrid_daemon_interoperates_with_both_pq1_and_legacy_ed25519_peers() {
    let (daemon_hub, port_hub) = spawn_daemon_with_policy(false).await;
    let (daemon_pq, port_pq) = spawn_daemon_with_policy(true).await;
    let (daemon_ed, port_ed) = spawn_daemon_with_policy(false).await;

    // Hub <-> PQ peer via pq1 (axon/2, X25519MLKEM768 + Ed25519+ML-DSA-65).
    let pq_token_for_hub = peer_token::encode_pq(
        daemon_pq.identity.pq_agent_id(),
        &format!("127.0.0.1:{port_pq}"),
    )
    .unwrap();
    let hub_pq_token = peer_token::encode_pq(
        daemon_hub.identity.pq_agent_id(),
        &format!("127.0.0.1:{port_hub}"),
    )
    .unwrap();
    assert_eq!(
        ipc_command(
            &daemon_hub.paths.socket,
            json!({"cmd": "add_peer", "token": pq_token_for_hub}),
        )
        .await["ok"],
        json!(true)
    );
    assert_eq!(
        ipc_command(
            &daemon_pq.paths.socket,
            json!({"cmd": "add_peer", "token": hub_pq_token}),
        )
        .await["ok"],
        json!(true)
    );

    // Hub <-> Legacy peer via ed25519 (axon/1, X25519MLKEM768 + Ed25519).
    let ed_token_for_hub = peer_token::encode(
        daemon_ed.identity.public_key_base64(),
        &format!("127.0.0.1:{port_ed}"),
    )
    .unwrap();
    let hub_ed_token = peer_token::encode(
        daemon_hub.identity.public_key_base64(),
        &format!("127.0.0.1:{port_hub}"),
    )
    .unwrap();
    assert_eq!(
        ipc_command(
            &daemon_hub.paths.socket,
            json!({"cmd": "add_peer", "token": ed_token_for_hub}),
        )
        .await["ok"],
        json!(true)
    );
    assert_eq!(
        ipc_command(
            &daemon_ed.paths.socket,
            json!({"cmd": "add_peer", "token": hub_ed_token}),
        )
        .await["ok"],
        json!(true)
    );

    let send_pq = ipc_command(
        &daemon_hub.paths.socket,
        json!({
            "cmd": "send",
            "to": daemon_pq.identity.pq_agent_id(),
            "kind": "message",
            "payload": {"via": "axon/2"}
        }),
    )
    .await;
    assert_eq!(send_pq["ok"], json!(true), "{send_pq}");

    let send_ed = ipc_command(
        &daemon_hub.paths.socket,
        json!({
            "cmd": "send",
            "to": daemon_ed.identity.agent_id(),
            "kind": "message",
            "payload": {"via": "axon/1"}
        }),
    )
    .await;
    assert_eq!(send_ed["ok"], json!(true), "{send_ed}");

    daemon_hub.stop().await;
    daemon_pq.stop().await;
    daemon_ed.stop().await;
}
