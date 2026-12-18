use super::super::ipc_client::{PeerEntry, PeersReply, StatusReply, WhoamiReply};
use super::{render_peers_human, render_status_human, render_whoami_human};

fn sample_peer(locators: Vec<&str>, display_name: Option<&str>) -> PeerEntry {
    PeerEntry {
        agent_id: "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        public_key: "Zm9v".to_string(),
        trust: "enrolled".to_string(),
        locators: locators.into_iter().map(String::from).collect(),
        status: "connected".to_string(),
        display_name: display_name.map(String::from),
    }
}

#[test]
fn peers_renderer_outputs_table_headers() {
    let output = render_peers_human(&PeersReply {
        peers: vec![sample_peer(vec!["127.0.0.1:7100"], Some("alice"))],
        truncated: false,
    });

    assert!(output.contains("AGENT_ID"));
    assert!(output.contains("TRUST"));
    assert!(output.contains("enrolled"));
    assert!(output.contains("127.0.0.1:7100"));
    assert!(output.contains("alice"));
    assert!(!output.contains("truncated"), "{output}");
}

#[test]
fn peers_renderer_discloses_truncation_for_retained_peers() {
    let output = render_peers_human(&PeersReply {
        peers: vec![sample_peer(vec![], None)],
        truncated: true,
    });

    assert!(output.contains("truncated"), "{output}");
}

#[test]
fn peers_renderer_discloses_truncation_with_no_retained_peers() {
    let output = render_peers_human(&PeersReply {
        peers: vec![],
        truncated: true,
    });

    assert!(!output.contains("No peers."), "{output}");
    assert!(output.contains("truncated"), "{output}");
}

#[test]
fn status_renderer_outputs_key_lines() {
    let output = render_status_human(&StatusReply {
        uptime_secs: 7,
        peers_connected: 2,
        messages_sent: 10,
        messages_received: 4,
        crypto_policy: Some("hybrid".to_string()),
    });

    assert!(output.contains("Uptime: 7s"));
    assert!(output.contains("Peers Connected: 2"));
    assert!(output.contains("Crypto Policy: hybrid"));
}

#[test]
fn whoami_renderer_prints_name_or_unset() {
    let named = render_whoami_human(&WhoamiReply {
        agent_id: "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        public_key: "Zm9v".to_string(),
        pq_agent_id: Some("pq1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
        crypto_policy: Some("hybrid".to_string()),
        name: Some("alice".to_string()),
        version: "0.1.0".to_string(),
        uptime_secs: 1,
    });
    assert!(named.contains("Name: alice"));

    let unnamed = render_whoami_human(&WhoamiReply {
        agent_id: "ed25519.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
        public_key: "Zm9v".to_string(),
        pq_agent_id: None,
        crypto_policy: None,
        name: None,
        version: "0.1.0".to_string(),
        uptime_secs: 1,
    });
    assert!(unnamed.contains("Name: (unset)"));
}
