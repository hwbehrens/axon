use std::path::{Path, PathBuf};
use std::time::Duration;

use axon::config::AxonPaths;
use axon::daemon::{DaemonOptions, run_daemon};
use serde_json::json;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

mod common;

use common::{PORT_BIND_ATTEMPTS, free_port, ipc_command, is_port_conflict, wait_for_task_ready};

async fn spawn_daemon(
    root: &Path,
    paths: &AxonPaths,
    cancel: &CancellationToken,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    spawn_daemon_with(root, paths, cancel, free_port).await
}

async fn spawn_daemon_with(
    root: &Path,
    paths: &AxonPaths,
    cancel: &CancellationToken,
    mut next_port: impl FnMut() -> u16,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let mut attempt = 1;
    loop {
        let port = next_port();
        let task_cancel = cancel.clone();
        let root_path = root.to_path_buf();
        let mut task = Some(tokio::spawn(async move {
            run_daemon(DaemonOptions {
                port: Some(port),
                disable_mdns: true,
                pqc_only: false,
                axon_root: Some(root_path),
                cancel: Some(task_cancel),
                max_inflight_sends: None,
            })
            .await
        }));
        match wait_for_task_ready(&paths.socket, &mut task).await {
            Ok(()) => return task.take().expect("ready task present"),
            Err(error) if attempt < PORT_BIND_ATTEMPTS && is_port_conflict(&error) => {
                eprintln!(
                    "[diag] daemon startup hit a port conflict (attempt \
                     {attempt}/{PORT_BIND_ATTEMPTS}): {error:#}; retrying with a fresh port"
                );
                attempt += 1;
            }
            Err(error) => panic!("daemon failed to start after {attempt} attempt(s): {error:#}"),
        }
    }
}

#[tokio::test]
async fn daemon_starts_serves_ipc_and_shuts_down_cleanly() {
    let root = tempdir().unwrap();
    let paths = AxonPaths::from_root(PathBuf::from(root.path()));
    let cancel = CancellationToken::new();
    let task = spawn_daemon(root.path(), &paths, &cancel).await;

    let reply = ipc_command(&paths.socket, json!({"cmd": "whoami"})).await;
    assert_eq!(reply["ok"], true);
    assert!(reply["agent_id"].as_str().unwrap().starts_with("ed25519."));

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("shutdown timeout")
        .expect("daemon task")
        .expect("daemon result");
    assert!(!paths.socket.exists());
}

#[tokio::test]
async fn daemon_rejects_legacy_peer_cache_without_importing_it() {
    let root = tempdir().unwrap();
    let paths = AxonPaths::from_root(PathBuf::from(root.path()));
    paths.ensure_root_exists().unwrap();
    std::fs::write(&paths.legacy_known_peers, b"[]").unwrap();
    let error = run_daemon(DaemonOptions {
        port: Some(free_port()),
        disable_mdns: true,
        pqc_only: false,
        axon_root: Some(root.path().to_path_buf()),
        cancel: Some(CancellationToken::new()),
        max_inflight_sends: None,
    })
    .await
    .expect_err("legacy state must fail closed");
    assert!(error.to_string().contains("re-enroll"));
    assert!(!paths.peers.exists());
}

#[tokio::test]
async fn transport_bind_failure_cleans_up_ipc_and_lock() {
    let root = tempdir().unwrap();
    let paths = AxonPaths::from_root(PathBuf::from(root.path()));
    let occupied = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = occupied.local_addr().unwrap().port();

    let error = run_daemon(DaemonOptions {
        port: Some(port),
        disable_mdns: true,
        pqc_only: false,
        axon_root: Some(root.path().to_path_buf()),
        cancel: Some(CancellationToken::new()),
        max_inflight_sends: None,
    })
    .await
    .expect_err("occupied QUIC port must fail startup");

    assert!(error.to_string().contains("bind"));
    assert!(!paths.socket.exists());
    assert!(!root.path().join("daemon.pid").exists());
}

#[tokio::test]
async fn daemon_start_retries_a_probed_port_taken_before_bind() {
    let stolen = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let stolen_port = stolen.local_addr().unwrap().port();
    let root = tempdir().unwrap();
    let paths = AxonPaths::from_root(PathBuf::from(root.path()));
    let cancel = CancellationToken::new();

    let mut probed: Vec<u16> = Vec::new();
    let task = {
        let mut next_port = || {
            let port = if probed.is_empty() {
                stolen_port
            } else {
                free_port()
            };
            probed.push(port);
            port
        };
        spawn_daemon_with(root.path(), &paths, &cancel, &mut next_port).await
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
    let reply = ipc_command(&paths.socket, json!({"cmd": "whoami"})).await;
    assert_eq!(reply["ok"], true);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("shutdown timeout")
        .expect("daemon task")
        .expect("daemon result");
    assert!(!paths.socket.exists());
}
