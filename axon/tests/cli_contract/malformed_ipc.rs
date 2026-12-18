//! Black-box CLI response-validation and framing-bound contract tests.
//!
//! Pins the CLI against faulty or incompatible local Unix socket endpoints:
//! missing `ok`, missing required fields, oversized frames (>65,536 bytes),
//! and EOF without a trailing newline must all fail locally with exit code 1,
//! while unknown forward-compatible fields survive `--json` output.

use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::thread::JoinHandle;

use serde_json::{Value, json};
use tempfile::tempdir;

use super::{VALID_AGENT_ID, axon_bin, require_socket_server, run_command};

fn require_raw_socket_server(root: &Path, raw_reply: Vec<u8>) -> Option<JoinHandle<String>> {
    fs::create_dir_all(root).expect("create root");
    let socket_path = root.join("axon.sock");
    let _ = fs::remove_file(&socket_path);
    let listener = match UnixListener::bind(&socket_path) {
        Ok(listener) => listener,
        Err(err) if err.kind() == ErrorKind::PermissionDenied => {
            eprintln!("skipping socket-dependent test: unix socket bind not permitted");
            return None;
        }
        Err(err) => panic!("failed to bind unix socket: {err}"),
    };

    Some(std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept connection");
        let mut line = String::new();
        {
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            reader.read_line(&mut line).expect("read command line");
        }
        let _ = stream.write_all(&raw_reply);
        line
    }))
}

#[test]
fn empty_object_status_reply_exits_one_even_with_json_flag() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let Some(server) = require_socket_server(root.path(), json!({})) else {
        return;
    };

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root.path().to_str().expect("utf8 path"),
        "status",
        "--json",
    ]));
    assert_eq!(
        output.status.code(),
        Some(1),
        "empty JSON object must never look like success: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("missing boolean 'ok'"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = server.join().expect("server thread");
}

#[test]
fn oversized_status_reply_exits_one_before_parsing() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    // 65,561-byte line (> MAX_IPC_LINE_LENGTH = 65,536) with valid JSON + ok:true.
    let pad = "x".repeat(65_500);
    let mut raw = serde_json::to_vec(&json!({
        "ok": true,
        "uptime_secs": 1,
        "peers_connected": 0,
        "messages_sent": 0,
        "messages_received": 0,
        "pad": pad
    }))
    .expect("serialize oversized reply");
    raw.push(b'\n');
    assert!(raw.len() > 65_536);

    let Some(server) = require_raw_socket_server(root.path(), raw) else {
        return;
    };

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root.path().to_str().expect("utf8 path"),
        "status",
        "--json",
    ]));
    assert_eq!(
        output.status.code(),
        Some(1),
        "oversized reply must fail locally with exit code 1: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("exceeds"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = server.join().expect("server thread");
}

#[test]
fn unterminated_reply_line_exits_one() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let raw = serde_json::to_vec(&json!({
        "ok": true,
        "uptime_secs": 1,
        "peers_connected": 0,
        "messages_sent": 0,
        "messages_received": 0
    }))
    .expect("serialize reply without newline");

    let Some(server) = require_raw_socket_server(root.path(), raw) else {
        return;
    };

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root.path().to_str().expect("utf8 path"),
        "status",
        "--json",
    ]));
    assert_eq!(
        output.status.code(),
        Some(1),
        "EOF without trailing newline must fail locally with exit code 1"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unterminated"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = server.join().expect("server thread");
}

#[test]
fn status_reply_missing_required_fields_exits_one() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let Some(server) = require_socket_server(root.path(), json!({"ok": true})) else {
        return;
    };

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root.path().to_str().expect("utf8 path"),
        "status",
        "--json",
    ]));
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("malformed daemon reply"),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = server.join().expect("server thread");
}

#[test]
fn status_json_preserves_unknown_forward_compatible_fields() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let Some(server) = require_socket_server(
        root.path(),
        json!({
            "ok": true,
            "uptime_secs": 42,
            "peers_connected": 1,
            "messages_sent": 3,
            "messages_received": 4,
            "future_metric": "preserved"
        }),
    ) else {
        return;
    };

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root.path().to_str().expect("utf8 path"),
        "status",
        "--json",
    ]));
    assert!(output.status.success());
    let parsed: Value = serde_json::from_slice(&output.stdout).expect("valid JSON");
    assert_eq!(parsed["future_metric"], "preserved");
    let _ = server.join().expect("server thread");
}

#[test]
fn request_missing_response_object_exits_one() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let Some(server) = require_socket_server(root.path(), json!({"ok": true, "msg_id": "x"}))
    else {
        return;
    };

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root.path().to_str().expect("utf8 path"),
        "request",
        VALID_AGENT_ID,
        "hello",
    ]));
    assert_eq!(
        output.status.code(),
        Some(1),
        "request reply lacking required response field must fail validation"
    );
    let _ = server.join().expect("server thread");
}

#[test]
fn error_reply_without_error_code_exits_one() {
    let bin = axon_bin();
    let root = tempdir().expect("tempdir");
    let Some(server) = require_socket_server(root.path(), json!({"ok": false})) else {
        return;
    };

    let output = run_command(Command::new(&bin).args([
        "--state-root",
        root.path().to_str().expect("utf8 path"),
        "status",
    ]));
    assert_eq!(
        output.status.code(),
        Some(1),
        "error reply missing error code must fail locally with exit code 1"
    );
    let _ = server.join().expect("server thread");
}
