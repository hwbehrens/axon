//! Shared integration-test harness primitives for spawning in-process AXON
//! daemons, allocating collision-free UDP ports with bind-race retries,
//! probing IPC readiness, and issuing JSON IPC commands.

#![allow(dead_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;

/// Startup attempts before giving up on a probed port that another host
/// process took between `free_port` and the daemon's UDP bind.
pub const PORT_BIND_ATTEMPTS: usize = 3;

/// Locate the built `axon` binary for black-box CLI contract tests.
pub fn axon_bin() -> PathBuf {
    if let Some(bin) = std::env::var_os("CARGO_BIN_EXE_axon") {
        return PathBuf::from(bin);
    }

    let current = std::env::current_exe().expect("resolve current test executable");
    let debug_dir = current
        .parent()
        .and_then(Path::parent)
        .expect("resolve target debug dir");
    let fallback = if cfg!(windows) {
        debug_dir.join("axon.exe")
    } else {
        debug_dir.join("axon")
    };
    assert!(
        fallback.exists(),
        "failed to locate axon binary via CARGO_BIN_EXE_axon and fallback path {}",
        fallback.display()
    );
    fallback
}

/// Bind-and-release an ephemeral UDP port, remembering every handed-out port
/// for the lifetime of the test binary so parallel tests never collide.
pub fn free_port() -> u16 {
    static CLAIMED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    let claimed = CLAIMED.get_or_init(|| Mutex::new(HashSet::new()));
    loop {
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        if claimed.lock().unwrap().insert(port) {
            return port;
        }
    }
}

/// True when a failed daemon start is an address-in-use bind conflict: the
/// probe-to-bind race that retrying with a fresh port can win.
pub fn is_port_conflict(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// Wait until a spawned daemon task serves IPC (`whoami` succeeds), or return
/// the daemon's own startup error if the task exited early.
pub async fn wait_for_task_ready(
    socket: &Path,
    task: &mut Option<JoinHandle<anyhow::Result<()>>>,
) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if task.as_ref().is_some_and(JoinHandle::is_finished) {
            let task = task.take().expect("checked finished above");
            let result = task
                .await
                .map_err(|error| anyhow::anyhow!("daemon task failed: {error}"))?;
            return match result {
                Ok(()) => Err(anyhow::anyhow!("daemon exited before serving IPC")),
                Err(error) => Err(error),
            };
        }
        if ipc_probe(socket).await {
            return Ok(());
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "daemon IPC did not become ready: {}",
            socket.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// One `whoami` round trip; false until the daemon serves commands.
pub async fn ipc_probe(socket: &Path) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket).await else {
        return false;
    };
    if stream.write_all(b"{\"cmd\":\"whoami\"}\n").await.is_err() {
        return false;
    }
    let mut line = String::new();
    let read = tokio::time::timeout(
        Duration::from_secs(1),
        BufReader::new(stream).read_line(&mut line),
    )
    .await;
    if !matches!(read, Ok(Ok(n)) if n > 0) {
        return false;
    }
    serde_json::from_str::<Value>(&line).is_ok_and(|reply| reply["ok"] == json!(true))
}

/// Send one IPC command and return the first non-event reply JSON object.
pub async fn ipc_command(path: &Path, command: Value) -> Value {
    let mut stream = UnixStream::connect(path).await.unwrap();
    stream
        .write_all(format!("{command}\n").as_bytes())
        .await
        .unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let value: Value = serde_json::from_str(&line).unwrap();
        if value.get("event").is_some() && value.get("ok").is_none() {
            continue;
        }
        return value;
    }
}

pub async fn read_json(reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>) -> Value {
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line))
        .await
        .expect("IPC read timeout")
        .unwrap();
    serde_json::from_str(&line).unwrap()
}
