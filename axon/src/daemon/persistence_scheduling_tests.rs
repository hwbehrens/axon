//! Deterministic scheduling tests for slow peer-store persistence.
//!
//! Pins the three concurrency guarantees of the FIFO peer-edit worker:
//! 1. A stalled disk save during `add_peer`/`remove_peer` never blocks
//!    unrelated clients' `status` queries or in-flight `reply` completions.
//! 2. Dependent commands pipelined from the SAME client behind its in-flight
//!    edit stay strictly ordered until the edit completes.
//! 3. Shutdown drains already-accepted edits (and revocation teardown) before
//!    releasing `daemon.pid` and exiting.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio_util::sync::CancellationToken;

use crate::config::AxonPaths;
use crate::identity::Identity;
use crate::message::AgentId;
use crate::peer_directory::{PeerDirectory, PeerIdentity, PeerLocator, PeerStore, SavePause};
use crate::peer_token;

use super::{DaemonOptions, run_daemon_with_save_pause};

struct PausedDaemon {
    paths: AxonPaths,
    identity: Identity,
    port: u16,
    pause: Arc<SavePause>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
    _root: TempDir,
}

impl PausedDaemon {
    async fn spawn_with_seed(seed_peer: Option<(PeerIdentity, u16)>) -> Self {
        for _ in 0..3 {
            let root = tempfile::tempdir().expect("tempdir");
            let paths = AxonPaths::from_root(PathBuf::from(root.path()));
            paths.ensure_root_exists().expect("root");
            let identity = Identity::load_or_generate(&paths).expect("identity");
            if let Some((ref peer_id, peer_port)) = seed_peer {
                let dir = PeerDirectory::load(
                    AgentId::parse(identity.agent_id()).unwrap(),
                    PeerStore::new(paths.peers.clone()),
                )
                .await
                .expect("seed directory");
                dir.enroll(
                    peer_id.clone(),
                    vec![PeerLocator::Socket(
                        format!("127.0.0.1:{peer_port}").parse().unwrap(),
                    )],
                )
                .await
                .expect("seed enroll");
            }
            let port = unique_free_port();
            let pause = Arc::new(SavePause::default());
            let cancel = CancellationToken::new();
            let task = tokio::spawn(run_daemon_with_save_pause(
                DaemonOptions {
                    port: Some(port),
                    disable_mdns: true,
                    pqc_only: false,
                    axon_root: Some(paths.root.clone()),
                    cancel: Some(cancel.clone()),
                    max_inflight_sends: None,
                },
                pause.clone(),
            ));

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            let mut ready = false;
            while tokio::time::Instant::now() < deadline {
                if task.is_finished() {
                    break;
                }
                if ipc_probe(&paths.socket).await {
                    ready = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if ready {
                return Self {
                    paths,
                    identity,
                    port,
                    pause,
                    cancel,
                    task,
                    _root: root,
                };
            }
            cancel.cancel();
            let _ = task.await;
        }
        panic!("failed to start test daemon after port retries");
    }

    async fn stop(self) {
        self.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), self.task)
            .await
            .expect("daemon shutdown timeout")
            .expect("daemon task")
            .expect("daemon result");
    }
}

fn unique_free_port() -> u16 {
    static CLAIMED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let claimed = CLAIMED.get_or_init(|| Mutex::new(HashSet::new()));
    loop {
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .expect("probe port")
            .local_addr()
            .expect("local addr")
            .port();
        if claimed.lock().expect("port set").insert(port) {
            return port;
        }
    }
}

async fn ipc_probe(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket).await else {
        return false;
    };
    if stream.write_all(b"{\"cmd\":\"whoami\"}\n").await.is_err() {
        return false;
    }
    let mut line = String::new();
    matches!(
        tokio::time::timeout(
            Duration::from_secs(1),
            BufReader::new(stream).read_line(&mut line),
        )
        .await,
        Ok(Ok(n)) if n > 0
    ) && serde_json::from_str::<Value>(&line).is_ok_and(|v| v["ok"] == json!(true))
}

async fn ipc_command(socket: &Path, command: Value) -> Value {
    let mut stream = UnixStream::connect(socket).await.expect("ipc connect");
    stream
        .write_all(format!("{command}\n").as_bytes())
        .await
        .expect("ipc write");
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .expect("IPC reply timeout")
            .expect("ipc read");
        let value: Value = serde_json::from_str(&line).expect("ipc reply JSON");
        if value.get("event").is_some() {
            continue;
        }
        return value;
    }
}

async fn read_reply_json(reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> Value {
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("IPC read timeout")
            .expect("IPC read");
        let value: Value = serde_json::from_str(&line).expect("valid JSON line");
        if value.get("event").is_some() {
            continue;
        }
        return value;
    }
}

async fn read_request_event(reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> Value {
    loop {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
            .await
            .expect("IPC request event timeout")
            .expect("IPC read");
        let value: Value = serde_json::from_str(&line).expect("valid JSON line");
        if value.get("event") == Some(&json!("request")) {
            return value;
        }
    }
}

fn fresh_peer_token() -> (String, String) {
    let dir = tempfile::tempdir().expect("peer tempdir");
    let paths = AxonPaths::from_root(PathBuf::from(dir.path()));
    let id = Identity::load_or_generate(&paths).expect("peer identity");
    let token = peer_token::encode(id.public_key_base64(), "127.0.0.1:7999").expect("token");
    (id.agent_id().to_string(), token)
}

#[tokio::test]
async fn stalled_save_does_not_block_unrelated_status_or_request_reply() {
    // Start B first, then A with B seeded, then enroll A on B so A can send a
    // real QUIC request to B's handler while B's peer-store save is paused.
    let daemon_b = PausedDaemon::spawn_with_seed(None).await;
    let peer_b_identity =
        PeerIdentity::from_public_key(daemon_b.identity.public_key_base64()).unwrap();
    let daemon_a = PausedDaemon::spawn_with_seed(Some((peer_b_identity, daemon_b.port))).await;

    let token_a = peer_token::encode(
        daemon_a.identity.public_key_base64(),
        &format!("127.0.0.1:{}", daemon_a.port),
    )
    .unwrap();
    let enroll_a = ipc_command(
        &daemon_b.paths.socket,
        json!({"cmd": "add_peer", "token": token_a}),
    )
    .await;
    assert_eq!(enroll_a["ok"], json!(true), "{enroll_a}");

    // Client 1 on B holds the request handler lease.
    let handler = UnixStream::connect(&daemon_b.paths.socket).await.unwrap();
    let (h_read, mut h_write) = handler.into_split();
    let mut h_reader = BufReader::new(h_read);
    h_write.write_all(b"{\"cmd\":\"serve\"}\n").await.unwrap();
    assert_eq!(read_reply_json(&mut h_reader).await["serving"], json!(true));

    // A sends a request to B; B's handler receives the request event and holds it.
    let socket_a = daemon_a.paths.socket.clone();
    let peer_b_id = daemon_b.identity.agent_id().to_string();
    let outbound = tokio::spawn(async move {
        ipc_command(
            &socket_a,
            json!({
                "cmd": "send",
                "to": peer_b_id,
                "kind": "request",
                "payload": {"question": "still responsive?"},
                "timeout_secs": 5
            }),
        )
        .await
    });
    let req_event = read_request_event(&mut h_reader).await;
    assert_eq!(req_event["event"], "request");
    let request_id = req_event["request_id"].as_str().unwrap().to_string();

    // Arm B's save pause and start a slow `add_peer` from client 3.
    daemon_b.pause.arm();
    let (third_agent_id, third_token) = fresh_peer_token();
    let socket_b = daemon_b.paths.socket.clone();
    let slow_add = tokio::spawn(async move {
        ipc_command(&socket_b, json!({"cmd": "add_peer", "token": third_token})).await
    });
    tokio::time::timeout(Duration::from_secs(5), daemon_b.pause.wait_entered())
        .await
        .expect("add_peer must enter PeerStore::save");

    // While the save is stalled:
    // (a) Unrelated client 2's `status` must answer promptly.
    let status = tokio::time::timeout(
        Duration::from_secs(2),
        ipc_command(&daemon_b.paths.socket, json!({"cmd": "status"})),
    )
    .await
    .expect("status must not block behind a stalled peer save");
    assert_eq!(status["ok"], json!(true));

    // (b) Unrelated handler client 1's `reply` must resolve the in-flight QUIC
    //     request promptly while the save is still stalled.
    h_write
        .write_all(
            format!(
                "{}\n",
                json!({
                    "cmd": "reply",
                    "request_id": request_id,
                    "kind": "response",
                    "payload": {"answer": "yes"}
                })
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    let reply_ack = tokio::time::timeout(Duration::from_secs(2), read_reply_json(&mut h_reader))
        .await
        .expect("reply must not block behind a stalled peer save");
    assert_eq!(reply_ack["ok"], json!(true));

    let response = tokio::time::timeout(Duration::from_secs(2), outbound)
        .await
        .expect("remote requester must receive reply while save is paused")
        .unwrap();
    assert_eq!(response["ok"], json!(true));
    assert_eq!(response["response"]["payload"]["answer"], "yes");

    // Release the stalled save and verify the edit completes durably.
    daemon_b.pause.release();
    let add_reply = tokio::time::timeout(Duration::from_secs(5), slow_add)
        .await
        .expect("add_peer must complete after release")
        .unwrap();
    assert_eq!(add_reply["ok"], json!(true));
    assert_eq!(add_reply["agent_id"], third_agent_id);

    drop(h_write);
    daemon_a.stop().await;
    daemon_b.stop().await;
}

#[tokio::test]
async fn pipelined_commands_from_same_client_wait_for_in_flight_edit() {
    let daemon = PausedDaemon::spawn_with_seed(None).await;
    let (peer_id, token) = fresh_peer_token();

    daemon.pause.arm();
    let client = UnixStream::connect(&daemon.paths.socket).await.unwrap();
    let (c_read, mut c_write) = client.into_split();
    let mut c_reader = BufReader::new(c_read);

    // Same client pipelines `add_peer` followed immediately by `peers`
    // without awaiting the first reply: `peers` MUST observe the enrolled peer.
    c_write
        .write_all(
            format!(
                "{}\n{}\n",
                json!({"cmd": "add_peer", "token": token, "req_id": "step-1"}),
                json!({"cmd": "peers", "req_id": "step-2"})
            )
            .as_bytes(),
        )
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), daemon.pause.wait_entered())
        .await
        .expect("add_peer must reach paused save");

    // Unrelated client still progresses immediately.
    let status = tokio::time::timeout(
        Duration::from_secs(2),
        ipc_command(&daemon.paths.socket, json!({"cmd": "status"})),
    )
    .await
    .expect("unrelated status must not wait on pipelining client");
    assert_eq!(status["ok"], json!(true));

    // Release the save: client 1 gets step-1 then step-2, and step-2 lists the
    // newly enrolled peer in strict FIFO order.
    daemon.pause.release();
    let first = read_reply_json(&mut c_reader).await;
    assert_eq!(first["req_id"], "step-1");
    assert_eq!(first["ok"], json!(true));

    let second = read_reply_json(&mut c_reader).await;
    assert_eq!(second["req_id"], "step-2");
    assert_eq!(second["ok"], json!(true));
    assert!(
        second["peers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["agent_id"] == json!(&peer_id)),
        "pipelined peers command from same client must see the completed add_peer: {second}"
    );

    drop(c_write);
    daemon.stop().await;
}

#[tokio::test]
async fn shutdown_completes_accepted_edit_before_releasing_daemon_lock() {
    let daemon = PausedDaemon::spawn_with_seed(None).await;
    let (peer_id, token) = fresh_peer_token();
    let lock_path = daemon.paths.daemon_lock.clone();
    let peers_path = daemon.paths.peers.clone();
    let local_id = AgentId::parse(daemon.identity.agent_id()).unwrap();

    daemon.pause.arm();
    let socket = daemon.paths.socket.clone();
    let add_task = tokio::spawn(async move {
        ipc_command(&socket, json!({"cmd": "add_peer", "token": token})).await
    });

    tokio::time::timeout(Duration::from_secs(5), daemon.pause.wait_entered())
        .await
        .expect("add_peer must reach paused save");

    // Trigger shutdown while the accepted edit is still saving.
    daemon.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // The daemon must NOT have exited or released its lock file yet.
    assert!(
        !daemon.task.is_finished(),
        "daemon must wait for accepted peer edit before exiting"
    );
    assert!(
        lock_path.exists(),
        "daemon lock file must stay held until accepted peer edits finish"
    );

    // Release the save: the edit commits durably, then the daemon exits and
    // releases its lock cleanly.
    daemon.pause.release();
    let add_reply = tokio::time::timeout(Duration::from_secs(5), add_task)
        .await
        .expect("accepted add_peer should finish during shutdown drain")
        .unwrap();
    assert_eq!(add_reply["ok"], json!(true));

    tokio::time::timeout(Duration::from_secs(5), daemon.task)
        .await
        .expect("daemon shutdown timeout")
        .expect("daemon task")
        .expect("daemon exit cleanly");
    assert!(
        !lock_path.exists(),
        "daemon lock must be released after peer edits drain"
    );

    // Reload peers.json from disk and confirm the edit persisted cleanly.
    let reloaded = PeerDirectory::load(local_id, PeerStore::new(peers_path))
        .await
        .expect("reload peers.json");
    assert!(
        reloaded
            .get_enrolled(&AgentId::parse(&peer_id).unwrap())
            .await
            .is_some(),
        "accepted peer edit must be persisted on disk before shutdown completes"
    );
}

#[tokio::test]
async fn shutdown_completes_accepted_revocation_before_releasing_daemon_lock() {
    let daemon_b = PausedDaemon::spawn_with_seed(None).await;
    let peer_b_id = daemon_b.identity.agent_id().to_string();
    let peer_b_identity =
        PeerIdentity::from_public_key(daemon_b.identity.public_key_base64()).unwrap();
    let daemon_a = PausedDaemon::spawn_with_seed(Some((peer_b_identity, daemon_b.port))).await;
    let lock_path = daemon_a.paths.daemon_lock.clone();
    let peers_path = daemon_a.paths.peers.clone();
    let local_id = AgentId::parse(daemon_a.identity.agent_id()).unwrap();

    // Pause A's peer store, submit `remove_peer`, and cancel A while the
    // revocation commit is stalled.
    daemon_a.pause.arm();
    let socket_a = daemon_a.paths.socket.clone();
    let peer_b_for_cmd = peer_b_id.clone();
    let revoke_task = tokio::spawn(async move {
        ipc_command(
            &socket_a,
            json!({"cmd": "remove_peer", "agent_id": peer_b_for_cmd}),
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(5), daemon_a.pause.wait_entered())
        .await
        .expect("remove_peer must reach paused save");

    daemon_a.cancel.cancel();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!daemon_a.task.is_finished());
    assert!(lock_path.exists());

    daemon_a.pause.release();
    let reply = tokio::time::timeout(Duration::from_secs(5), revoke_task)
        .await
        .expect("accepted remove_peer must complete during shutdown")
        .unwrap();
    assert_eq!(reply["ok"], json!(true));

    tokio::time::timeout(Duration::from_secs(5), daemon_a.task)
        .await
        .expect("daemon A shutdown timeout")
        .expect("daemon A task")
        .expect("daemon A exit cleanly");
    assert!(!lock_path.exists());

    let reloaded = PeerDirectory::load(local_id, PeerStore::new(peers_path))
        .await
        .expect("reload peers.json");
    assert!(
        reloaded
            .get_enrolled(&AgentId::parse(&peer_b_id).unwrap())
            .await
            .is_none(),
        "accepted revocation must persist before daemon lock release"
    );

    daemon_b.stop().await;
}
