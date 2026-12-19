use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Output};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use tempfile::tempdir;

mod common;
use common::axon_bin;

fn run_command(cmd: &mut Command) -> Output {
    cmd.output().expect("failed to execute axon binary")
}

fn run_doctor(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(axon_bin());
    cmd.arg("--state-root")
        .arg(root.to_str().expect("utf8 path"))
        .arg("doctor");
    cmd.args(args);
    run_command(&mut cmd)
}

fn run_doctor_json(root: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(axon_bin());
    cmd.arg("--state-root")
        .arg(root.to_str().expect("utf8 path"))
        .arg("doctor")
        .arg("--json");
    cmd.args(args);
    run_command(&mut cmd)
}

fn parse_report(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("doctor stdout should be valid JSON")
}

fn check_by_name<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["checks"]
        .as_array()
        .expect("checks must be array")
        .iter()
        .find(|check| check.get("name") == Some(&Value::String(name.to_string())))
        .unwrap_or_else(|| panic!("missing check '{name}'"))
}

#[test]
fn doctor_check_mode_reports_missing_identity_without_creating_files() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");

    let output = run_doctor_json(root.path(), &[]);
    assert_eq!(output.status.code(), Some(2));

    let report = parse_report(&output);
    assert_eq!(report["mode"], "check");
    assert_eq!(report["ok"], false);

    let identity = check_by_name(&report, "identity");
    assert_eq!(identity["ok"], false);
    assert_eq!(identity["fixable"], true);
    assert!(
        identity["message"]
            .as_str()
            .expect("identity message")
            .contains("doctor --fix")
    );

    assert!(
        !root.path().join("identity.key").exists(),
        "check mode should not generate identity files"
    );
}

#[test]
fn doctor_fix_mode_generates_identity() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");

    let output = run_doctor_json(root.path(), &["--fix"]);
    assert!(output.status.success());

    let report = parse_report(&output);
    assert_eq!(report["mode"], "fix");
    assert_eq!(report["ok"], true);

    let identity = check_by_name(&report, "identity");
    assert_eq!(identity["ok"], true);

    let key_contents = fs::read_to_string(root.path().join("identity.key")).expect("read key");
    let decoded = STANDARD
        .decode(key_contents.trim())
        .expect("identity.key should be base64");
    assert_eq!(decoded.len(), 32);
}

#[test]
fn doctor_fix_requires_rekey_for_unrecoverable_identity() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");
    fs::write(root.path().join("identity.key"), "not base64 at all").expect("write invalid key");

    let output = run_doctor_json(root.path(), &["--fix"]);
    assert_eq!(output.status.code(), Some(2));

    let report = parse_report(&output);
    assert_eq!(report["mode"], "fix");
    assert_eq!(report["ok"], false);

    let identity = check_by_name(&report, "identity");
    assert_eq!(identity["ok"], false);
    assert!(
        identity["message"]
            .as_str()
            .expect("identity message")
            .contains("--rekey")
    );

    let still_invalid = fs::read_to_string(root.path().join("identity.key")).expect("read key");
    assert_eq!(still_invalid, "not base64 at all");
}

#[test]
fn doctor_fix_requires_rekey_for_legacy_raw_identity() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");
    fs::write(root.path().join("identity.key"), [7u8; 32]).expect("write legacy raw key");

    let output = run_doctor_json(root.path(), &["--fix"]);
    assert_eq!(output.status.code(), Some(2));

    let report = parse_report(&output);
    assert_eq!(report["mode"], "fix");
    assert_eq!(report["ok"], false);

    let identity = check_by_name(&report, "identity");
    assert_eq!(identity["ok"], false);
    assert!(
        identity["message"]
            .as_str()
            .expect("identity message")
            .contains("--rekey")
    );
}

#[test]
fn doctor_fix_rekey_backs_up_and_regenerates_identity() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");
    fs::write(root.path().join("identity.key"), "not base64 at all").expect("write invalid key");

    let output = run_doctor_json(root.path(), &["--fix", "--rekey"]);
    assert!(output.status.success());

    let report = parse_report(&output);
    assert_eq!(report["mode"], "fix");
    assert_eq!(report["ok"], true);

    let identity = check_by_name(&report, "identity");
    assert_eq!(identity["ok"], true);

    let key_contents = fs::read_to_string(root.path().join("identity.key")).expect("read key");
    let decoded = STANDARD
        .decode(key_contents.trim())
        .expect("identity.key should be base64");
    assert_eq!(decoded.len(), 32);

    let mut backup_found = false;
    for entry in fs::read_dir(root.path()).expect("read dir") {
        let path = entry.expect("dir entry").path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with("identity.key.bak.") {
            backup_found = true;
            break;
        }
    }
    assert!(backup_found, "expected identity.key backup file");
}

#[test]
fn doctor_check_reports_corrupt_config_as_fixable() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");

    // Write valid identity so that check passes, isolating the config check.
    let identity = axon::identity::Identity::load_or_generate(&axon::config::AxonPaths::from_root(
        root.path().to_path_buf(),
    ))
    .expect("generate identity");
    drop(identity);

    // Write corrupt config.
    fs::write(root.path().join("config.yaml"), b"\x80\x81 invalid yaml").expect("write corrupt");

    let output = run_doctor_json(root.path(), &[]);
    assert_eq!(output.status.code(), Some(2));

    let report = parse_report(&output);
    let config = check_by_name(&report, "config");
    assert_eq!(config["ok"], false);
    assert_eq!(config["fixable"], true);
    assert!(
        config["message"]
            .as_str()
            .expect("config message")
            .contains("doctor --fix"),
        "should suggest --fix"
    );
}

#[test]
fn doctor_fix_resets_corrupt_config_with_backup() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");

    // Write valid identity so that check passes, isolating the config check.
    let identity = axon::identity::Identity::load_or_generate(&axon::config::AxonPaths::from_root(
        root.path().to_path_buf(),
    ))
    .expect("generate identity");
    drop(identity);

    let corrupt_content = b"\x80\x81 invalid binary";
    fs::write(root.path().join("config.yaml"), corrupt_content).expect("write corrupt");

    let output = run_doctor_json(root.path(), &["--fix"]);
    assert!(output.status.success());

    let report = parse_report(&output);
    assert_eq!(report["ok"], true);

    // Config check should pass after fix.
    let config = check_by_name(&report, "config");
    assert_eq!(config["ok"], true);

    // Fixes should include config_reset.
    let fixes = report["fixes_applied"]
        .as_array()
        .expect("fixes_applied array");
    assert!(
        fixes
            .iter()
            .any(|f| f["name"].as_str() == Some("config_reset")),
        "should report config_reset fix"
    );

    // Backup file should exist with original corrupt content.
    let mut backup_found = false;
    for entry in fs::read_dir(root.path()).expect("read dir") {
        let path = entry.expect("dir entry").path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with("config.yaml.bak.") {
            let backup_content = fs::read(&path).expect("read backup");
            assert_eq!(backup_content, corrupt_content);
            backup_found = true;
            break;
        }
    }
    assert!(backup_found, "expected config.yaml backup file");

    // New config.yaml should be valid and parseable.
    let new_content = fs::read_to_string(root.path().join("config.yaml")).expect("read new config");
    assert!(
        !new_content.is_empty(),
        "reset config.yaml should not be empty"
    );
}

#[test]
fn doctor_subcommand_is_visible_in_help() {
    let output = run_command(Command::new(axon_bin()).arg("--help"));
    assert!(output.status.success());

    let help = String::from_utf8_lossy(&output.stdout);
    assert!(help.contains("  doctor"));
}

#[test]
fn doctor_check_detects_unsupported_legacy_peer_state() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");

    // Generate identity so other checks pass
    let _identity = axon::identity::Identity::load_or_generate(
        &axon::config::AxonPaths::from_root(root.path().to_path_buf()),
    )
    .expect("generate identity");

    fs::write(root.path().join("known_peers.json"), b"[]").expect("write legacy state");

    let output = run_doctor_json(root.path(), &[]);
    assert_eq!(output.status.code(), Some(2));

    let report = parse_report(&output);
    let legacy = check_by_name(&report, "legacy_peer_state");
    assert_eq!(legacy["ok"], false);
    assert_eq!(legacy["fixable"], true);
    assert!(
        legacy["message"]
            .as_str()
            .unwrap()
            .contains("intentionally re-enroll")
    );
}

#[test]
fn doctor_fix_moves_legacy_peer_state_aside_without_importing_it() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");

    // Generate identity so other checks pass
    let _identity = axon::identity::Identity::load_or_generate(
        &axon::config::AxonPaths::from_root(root.path().to_path_buf()),
    )
    .expect("generate identity");

    fs::write(root.path().join("known_peers.json"), b"[]").expect("write legacy state");

    let output = run_doctor_json(root.path(), &["--fix"]);
    assert!(output.status.success());

    let report = parse_report(&output);
    let legacy = check_by_name(&report, "legacy_peer_state");
    assert_eq!(legacy["ok"], true);
    assert!(!root.path().join("known_peers.json").exists());
    assert!(!root.path().join("peers.json").exists());
    assert!(fs::read_dir(root.path()).unwrap().any(|entry| {
        entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("known_peers.json.bak.")
    }));
}

#[test]
fn doctor_default_output_is_human_readable() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");

    let output = run_doctor(root.path(), &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Doctor:"));
    assert!(!stdout.trim_start().starts_with('{'));
}

/// A `daemon.pid` naming a live process that does not hold the lock is the
/// state the daemon's own startup backstop refuses to start beside (a
/// pre-flock daemon may still be running, DEC-028). Both report and fix mode
/// must keep the record and any socket manual-only and apply no fixes, so a
/// second daemon cannot start beside the recorded process.
#[test]
fn doctor_manual_only_for_live_pid_without_lock() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");
    let _identity = axon::identity::Identity::load_or_generate(
        &axon::config::AxonPaths::from_root(root.path().to_path_buf()),
    )
    .expect("generate identity");

    let lock = root.path().join("daemon.pid");
    let socket = root.path().join("axon.sock");
    // This test process is a live PID the doctor child sees as foreign, and
    // it never locks the record, so the lock is provably unheld.
    fs::write(&lock, std::process::id().to_string()).expect("write live pid");
    let _listener = UnixListener::bind(&socket).expect("bind socket");

    let output = run_doctor_json(root.path(), &[]);
    assert_eq!(output.status.code(), Some(2));
    let report = parse_report(&output);
    let pid_check = check_by_name(&report, "daemon_pid");
    assert_eq!(pid_check["ok"], false);
    assert_eq!(pid_check["fixable"], false);
    assert!(
        pid_check["message"]
            .as_str()
            .expect("pid message")
            .contains("live process"),
        "live-PID guard must be manual-only: {}",
        pid_check["message"]
    );
    assert_eq!(check_by_name(&report, "ipc_socket")["fixable"], false);
    assert_eq!(report["fixes_applied"].as_array().expect("fixes").len(), 0);

    let output = run_doctor_json(root.path(), &["--fix"]);
    assert_eq!(output.status.code(), Some(2));
    let fix_report = parse_report(&output);
    assert_eq!(fix_report["ok"], false);
    let pid_check = check_by_name(&fix_report, "daemon_pid");
    assert_eq!(pid_check["ok"], false);
    assert_eq!(pid_check["fixable"], false);
    assert_eq!(
        fix_report["fixes_applied"].as_array().expect("fixes").len(),
        0,
        "fix mode must not touch a live-PID guard or its socket: {}",
        fix_report["fixes_applied"]
    );
    assert!(lock.exists(), "fix mode must leave the guard record");
    assert!(socket.exists(), "fix mode must leave the daemon's socket");
}

/// Without a live guard, a dead or malformed record is a stale artifact:
/// report mode marks it fixable and fix mode removes it.
#[test]
fn doctor_fix_removes_dead_or_malformed_pid_record() {
    for contents in ["1999999999", "not-a-pid at all"] {
        let root = tempdir().expect("tempdir");
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");
        let _identity = axon::identity::Identity::load_or_generate(
            &axon::config::AxonPaths::from_root(root.path().to_path_buf()),
        )
        .expect("generate identity");
        let lock = root.path().join("daemon.pid");
        fs::write(&lock, contents).expect("write pid record");

        let output = run_doctor_json(root.path(), &[]);
        assert_eq!(output.status.code(), Some(2));
        let report = parse_report(&output);
        let pid_check = check_by_name(&report, "daemon_pid");
        assert_eq!(
            pid_check["ok"], false,
            "record '{contents}' must fail closed"
        );
        assert_eq!(
            pid_check["fixable"], true,
            "record '{contents}' must stay auto-fixable"
        );

        let output = run_doctor_json(root.path(), &["--fix"]);
        assert!(
            output.status.success(),
            "fix of record '{contents}' must succeed"
        );
        assert!(!lock.exists(), "fix must remove record '{contents}'");
    }
}

#[test]
fn doctor_flags_classical_peers_when_crypto_policy_is_pqc_only() {
    let root = tempdir().expect("tempdir");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("set perms");
    let paths = axon::config::AxonPaths::from_root(root.path().to_path_buf());
    let _identity = axon::identity::Identity::load_or_generate(&paths).expect("identity");
    fs::write(&paths.config, "crypto_policy: pqc_only\n").expect("write config");

    // Seed peers.json with one legacy ed25519 peer.
    let peer_root = tempdir().expect("peer tempdir");
    let peer_id = axon::identity::Identity::load_or_generate(&axon::config::AxonPaths::from_root(
        peer_root.path().to_path_buf(),
    ))
    .expect("peer identity");
    let peers_json = serde_json::json!({
        "version": 1,
        "peers": [{
            "agent_id": peer_id.agent_id(),
            "pubkey": peer_id.public_key_base64(),
            "locators": ["127.0.0.1:7100"]
        }]
    });
    fs::write(&paths.peers, peers_json.to_string()).expect("write peers.json");

    let output = run_doctor_json(root.path(), &[]);
    assert_eq!(output.status.code(), Some(2));
    let report = parse_report(&output);
    let pqc_check = check_by_name(&report, "pqc_policy");
    assert_eq!(pqc_check["ok"], false);
    assert!(
        pqc_check["message"]
            .as_str()
            .unwrap_or("")
            .contains("ed25519"),
        "{pqc_check}"
    );

    // Replacing with a pq1 fingerprint-pinned peer clears the check.
    let pq_peers_json = serde_json::json!({
        "version": 1,
        "peers": [{
            "agent_id": peer_id.pq_agent_id(),
            "locators": ["127.0.0.1:7100"]
        }]
    });
    fs::write(&paths.peers, pq_peers_json.to_string()).expect("write pq peers.json");
    let output = run_doctor_json(root.path(), &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}
