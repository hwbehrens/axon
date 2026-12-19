use std::fs;
use std::io::{BufRead, BufReader, Error, ErrorKind, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output};
use std::thread::JoinHandle;

use axon::message::{AgentId, MLDSA65_PUBKEY_LEN};
use axon::peer_token;
use serde_json::{Value, json};
use tempfile::tempdir;

mod common;
use common::axon_bin;

fn run_command(cmd: &mut Command) -> Output {
    cmd.output().expect("failed to execute axon binary")
}

fn spawn_multi_reply_server(
    root: &Path,
    replies: Vec<Value>,
) -> std::result::Result<JoinHandle<Value>, Error> {
    fs::create_dir_all(root).expect("create root");
    let socket_path = root.join("axon.sock");
    let _ = fs::remove_file(&socket_path);
    let listener = UnixListener::bind(&socket_path)?;

    Ok(std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept connection");
        let mut line = String::new();
        {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            reader.read_line(&mut line).expect("read command line");
        }

        for reply in replies {
            let payload = serde_json::to_string(&reply).expect("serialize reply");
            stream
                .write_all(payload.as_bytes())
                .expect("write reply payload");
            stream.write_all(b"\n").expect("write reply newline");
        }

        serde_json::from_str(line.trim()).expect("decode command JSON")
    }))
}

fn require_socket_server(root: &Path, reply: Value) -> Option<JoinHandle<Value>> {
    match spawn_multi_reply_server(root, vec![reply]) {
        Ok(server) => Some(server),
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            eprintln!(
                "skipping socket-dependent test: unix socket bind not permitted in this environment"
            );
            None
        }
        Err(err) => panic!("failed to start unix socket server: {err}"),
    }
}

#[test]
fn config_get_set_list_and_unset_roundtrip() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let root_str = root.path().to_str().expect("utf8 path");

    let get_initial =
        run_command(Command::new(&bin).args(["--state-root", root_str, "config", "name"]));
    assert_eq!(get_initial.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&get_initial.stdout)
            .trim()
            .is_empty()
    );
    let get_initial_stderr = String::from_utf8_lossy(&get_initial.stderr);
    assert!(
        get_initial_stderr.contains("name: not set"),
        "stderr should indicate unset key, got: {get_initial_stderr}"
    );

    let set_name =
        run_command(Command::new(&bin).args(["--state-root", root_str, "config", "name", "Alice"]));
    assert!(set_name.status.success());

    let get_name =
        run_command(Command::new(&bin).args(["--state-root", root_str, "config", "name"]));
    assert!(get_name.status.success());
    assert_eq!(String::from_utf8_lossy(&get_name.stdout).trim(), "Alice");

    let list = run_command(Command::new(&bin).args(["--state-root", root_str, "config", "--list"]));
    assert!(list.status.success());
    let list_stdout = String::from_utf8_lossy(&list.stdout);
    assert!(list_stdout.contains("name=Alice"));
    assert!(!list_stdout.contains("port="));

    let unset = run_command(Command::new(&bin).args([
        "--state-root",
        root_str,
        "config",
        "--unset",
        "name",
    ]));
    assert!(unset.status.success());

    let get_after_unset =
        run_command(Command::new(&bin).args(["--state-root", root_str, "config", "name"]));
    assert_eq!(get_after_unset.status.code(), Some(1));
}

#[test]
fn config_set_invalid_port_fails() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let root_str = root.path().to_str().expect("utf8 path");

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root_str,
        "config",
        "port",
        "not-a-number",
    ]));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid port"));
}

#[test]
fn config_set_port_zero_fails() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let root_str = root.path().to_str().expect("utf8 path");

    let output =
        run_command(Command::new(&bin).args(["--state-root", root_str, "config", "port", "0"]));
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("port 0"),
        "stderr should mention port 0, got: {stderr}"
    );
}

#[test]
fn connect_delegates_enrollment_to_daemon_without_mutating_config() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let root_str = root.path().to_str().expect("utf8 path");

    let expected_agent = AgentId::from_mldsa65_pubkey(&[9u8; MLDSA65_PUBKEY_LEN])
        .expect("derive")
        .to_string();
    let token = peer_token::encode(&expected_agent, "127.0.0.1:7710").expect("token");

    let Some(server) =
        require_socket_server(root.path(), json!({"ok": true, "agent_id": expected_agent}))
    else {
        return;
    };

    let output =
        run_command(Command::new(&bin).args(["--state-root", root_str, "connect", &token]));
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Enrolled peer"));

    let command = server.join().expect("server thread");
    assert_eq!(command["cmd"], "add_peer");
    assert_eq!(command["token"], token);
    assert!(command.get("addr").is_none());
    assert!(command.get("pubkey").is_none());

    assert!(!root.path().join("config.yaml").exists());
}

#[test]
fn connect_returns_daemon_error_without_partial_local_write() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let root_str = root.path().to_str().expect("utf8 path");

    let agent = AgentId::from_mldsa65_pubkey(&[11u8; MLDSA65_PUBKEY_LEN]).expect("derive");
    let token = peer_token::encode(agent.as_str(), "127.0.0.1:7720").expect("token");

    let Some(server) = require_socket_server(
        root.path(),
        json!({"ok": false, "error": "invalid_command", "message": "bad peer"}),
    ) else {
        return;
    };

    let output =
        run_command(Command::new(&bin).args(["--state-root", root_str, "connect", &token]));
    assert_eq!(output.status.code(), Some(2));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("bad peer"));
    assert!(!root.path().join("config.yaml").exists());

    let command = server.join().expect("server thread");
    assert_eq!(command["cmd"], "add_peer");
}
