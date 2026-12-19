//! Daemon readiness and port-conflict retry helpers for `daemon_e2e`.

use axon::config::AxonPaths;
use axon::identity::Identity;
use serde_json::json;

use super::{
    PORT_BIND_ATTEMPTS, RunningDaemon, free_port, ipc_command, is_port_conflict, prepare_pair_with,
    spawn_with_budget, wait_for_peer_connected, wait_for_task_ready,
};

/// Spawn a single daemon and wait until it serves IPC, retrying with a
/// fresh port on a bind conflict.
pub(crate) async fn spawn_ready(
    root: tempfile::TempDir,
    paths: AxonPaths,
    identity: Identity,
) -> RunningDaemon {
    spawn_ready_with(root, paths, identity, free_port).await
}

/// `spawn_ready` with an injectable port source so the stolen-port regression
/// test can force the probe-to-bind race deterministically.
pub(crate) async fn spawn_ready_with(
    root: tempfile::TempDir,
    paths: AxonPaths,
    identity: Identity,
    mut next_port: impl FnMut() -> u16,
) -> RunningDaemon {
    let mut daemon = spawn_with_budget(root, paths, identity, next_port(), None);
    let mut attempt = 1;
    loop {
        match wait_for_ready(&mut daemon).await {
            Ok(()) => return daemon,
            Err(error) if attempt < PORT_BIND_ATTEMPTS && is_port_conflict(&error) => {
                eprintln!(
                    "[diag] daemon startup hit a port conflict (attempt \
                     {attempt}/{PORT_BIND_ATTEMPTS}): {error:#}; retrying with a fresh port"
                );
                let (root, paths, identity) = daemon.into_parts().await;
                attempt += 1;
                daemon = spawn_with_budget(root, paths, identity, next_port(), None);
            }
            Err(error) => panic!("daemon failed to start after {attempt} attempt(s): {error:#}"),
        }
    }
}

pub(crate) async fn wait_for_ready(daemon: &mut RunningDaemon) -> anyhow::Result<()> {
    wait_for_task_ready(&daemon.paths.socket, &mut daemon.task).await
}

#[tokio::test]
async fn stolen_probed_port_is_retried_for_a_single_daemon() {
    let stolen = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let stolen_port = stolen.local_addr().unwrap().port();

    let root = tempfile::tempdir().unwrap();
    let paths = AxonPaths::from_root(std::path::PathBuf::from(root.path()));
    paths.ensure_root_exists().unwrap();
    let identity = Identity::load_or_generate(&paths).unwrap();

    let mut probed: Vec<u16> = Vec::new();
    let daemon = {
        let mut next_port = || {
            let port = if probed.is_empty() {
                stolen_port
            } else {
                free_port()
            };
            probed.push(port);
            port
        };
        spawn_ready_with(root, paths, identity, &mut next_port).await
    };

    assert!(
        probed.len() >= 2,
        "a bound probed port must trigger a retry: {probed:?}"
    );
    let retry_port = probed[1];
    assert!(
        std::net::UdpSocket::bind(("0.0.0.0", retry_port)).is_err(),
        "daemon did not bind the retry port {retry_port}"
    );
    let whoami = ipc_command(&daemon.paths.socket, json!({"cmd": "whoami"})).await;
    assert_eq!(whoami["ok"], json!(true), "{whoami}");

    daemon.stop().await;
    assert!(
        std::net::UdpSocket::bind(("0.0.0.0", retry_port)).is_ok(),
        "stopping the daemon must release the retry port {retry_port}"
    );
}

#[tokio::test]
async fn stolen_probed_port_is_retried_for_a_daemon_pair() {
    let stolen = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let stolen_port = stolen.local_addr().unwrap().port();

    let mut attempts = 0usize;
    let (daemon_a, daemon_b) = {
        let mut port_a = || {
            attempts += 1;
            if attempts == 1 {
                stolen_port
            } else {
                free_port()
            }
        };
        prepare_pair_with(&mut port_a, free_port, None).await
    };
    assert!(
        attempts >= 2,
        "a bound probed port must trigger a pair retry, attempts={attempts}"
    );

    wait_for_peer_connected(&daemon_a.paths.socket, daemon_b.identity.agent_id()).await;
    let ack = ipc_command(
        &daemon_a.paths.socket,
        json!({
            "cmd": "send",
            "to": daemon_b.identity.agent_id(),
            "kind": "message",
            "payload": {"after": "port retry"}
        }),
    )
    .await;
    assert_eq!(ack["ok"], json!(true), "{ack}");

    daemon_a.stop().await;
    daemon_b.stop().await;
}
