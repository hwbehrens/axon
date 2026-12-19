use super::*;

/// whoami response includes identity fields.
#[test]
fn ipc_whoami_command_and_response_shape() {
    let cmd: axon::ipc::IpcCommand = serde_json::from_value(json!({
        "cmd": "whoami"
    }))
    .unwrap();
    assert!(matches!(cmd, axon::ipc::IpcCommand::Whoami { .. }));

    let reply = axon::ipc::DaemonReply::Whoami {
        ok: true,
        info: axon::ipc::WhoamiInfo {
            agent_id: "pq1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            public_key: "pubkey_base64".to_string(),
            name: Some("test-agent".to_string()),
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_secs: 123,
        },
        req_id: None,
    };
    let j: Value = serde_json::to_value(&reply).unwrap();
    assert_eq!(j["ok"], true);
    assert_eq!(
        j["agent_id"],
        "pq1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(j["uptime_secs"], 123);
}

#[test]
fn ipc_add_peer_response_shape() {
    let reply = axon::ipc::DaemonReply::PeerChanged {
        ok: true,
        agent_id: "pq1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        req_id: None,
    };
    let j: Value = serde_json::to_value(&reply).unwrap();
    assert_eq!(j["ok"], true);
    assert_eq!(
        j["agent_id"],
        "pq1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
}
