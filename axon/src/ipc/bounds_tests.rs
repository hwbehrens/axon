//! Bounded-reply tests: `peers`/`who_can` must always fit the framed IPC
//! line limit even with legal adversarial state, and must mark omissions
//! explicitly (I6).

use serde_json::Value;

use super::{bounded_peers_reply, bounded_who_can_reply};
use crate::ipc::protocol::{
    DaemonReply, MAX_IPC_LINE_LENGTH, PeerSummary, ServiceMatch, ServiceSummary, encode_reply_line,
};
use crate::message::{AgentId, MLDSA65_PUBKEY_LEN};

fn pq_id(seed: u16) -> String {
    let mut key = [0u8; MLDSA65_PUBKEY_LEN];
    key[..2].copy_from_slice(&seed.to_be_bytes());
    AgentId::from_mldsa65_pubkey(&key)
        .expect("valid pq1 id")
        .to_string()
}

fn peer(agent_id: &str, locators: Vec<String>) -> PeerSummary {
    PeerSummary {
        agent_id: agent_id.to_string(),
        trust: "enrolled",
        locators,
        status: "connected",
        rtt_ms: None,
        display_name: None,
        services: None,
    }
}

fn decode(reply: &DaemonReply) -> (Value, usize) {
    let line = encode_reply_line(reply).expect("a bounded reply must always encode");
    assert!(
        line.len() < MAX_IPC_LINE_LENGTH,
        "bounded reply must stay under the framed limit, got {} bytes",
        line.len()
    );
    (
        serde_json::from_str(&line).expect("bounded reply is JSON"),
        line.len(),
    )
}

// ---------------------------------------------------------------------------
// peers
// ---------------------------------------------------------------------------

/// Two peers with ~40 KiB host locators are legal enrollment state and made
/// the complete `peers` reply unanswerable (`message_too_large`) before the
/// reply was bounded by construction.
#[test]
fn peers_reply_with_overlong_locators_is_bounded_and_marked() {
    let reply = bounded_peers_reply(
        vec![
            peer(
                &pq_id(1),
                vec![format!("{}.example:7100", "a".repeat(40_000))],
            ),
            peer(
                &pq_id(2),
                vec![format!("{}.example:7100", "b".repeat(40_000))],
            ),
        ],
        Some("req-1".to_string()),
    );

    let (decoded, _) = decode(&reply);
    assert_eq!(decoded["ok"], true);
    assert_eq!(
        decoded["truncated"], true,
        "the omission must be explicit, never silent"
    );
    assert_eq!(decoded["req_id"], "req-1", "correlation must survive");
    assert_eq!(
        decoded["peers"].as_array().map(Vec::len),
        Some(2),
        "peer identities are the most valuable data and must be kept"
    );
}

/// Even a single peer whose locators alone exceed the line limit must not
/// make the command unanswerable.
#[test]
fn peers_reply_with_one_pathological_peer_is_still_answered() {
    let reply = bounded_peers_reply(
        vec![peer(
            &pq_id(3),
            vec![format!("{}.example:7100", "c".repeat(200_000))],
        )],
        None,
    );

    let (decoded, _) = decode(&reply);
    assert_eq!(decoded["truncated"], true);
    assert_eq!(decoded["peers"].as_array().map(Vec::len), Some(1));
}

/// A bounded listing that cannot even hold every peer's identity drops
/// trailing peers and still fits: the peer count itself is variable.
#[test]
fn peers_reply_bounds_the_number_of_listed_peers() {
    let peers: Vec<PeerSummary> = (0..512u16)
        .map(|index| {
            peer(
                &pq_id(index),
                vec![format!("{}.example:7100", "x".repeat(200))],
            )
        })
        .collect();
    let reply = bounded_peers_reply(peers, None);

    let (decoded, _) = decode(&reply);
    assert_eq!(decoded["truncated"], true);
    let listed = decoded["peers"].as_array().map(Vec::len).unwrap_or(0);
    assert!(listed < 512, "the listing must be bounded");
}

/// The common case is untouched: a complete reply keeps the documented
/// `peers` shape (a distinct variant only when bounding occurred).
#[test]
fn complete_peers_reply_keeps_its_shape() {
    let reply = bounded_peers_reply(
        vec![peer(&pq_id(4), vec!["127.0.0.1:7100".to_string()])],
        None,
    );
    assert!(matches!(reply, DaemonReply::Peers { .. }));
    let value = serde_json::to_value(&reply).expect("json");
    assert!(
        value.get("truncated").is_none(),
        "the complete reply must not grow a truncation marker"
    );
}

/// An in-process caller can bypass the ingress req_id bound; the bounded
/// reply must still fit and drop the overbound echo rather than fail.
#[test]
fn peers_reply_never_exceeds_the_limit_even_with_an_overbound_req_id() {
    let reply = bounded_peers_reply(
        vec![peer(&pq_id(5), vec!["127.0.0.1:7100".to_string()])],
        Some("r".repeat(70_000)),
    );

    let (decoded, _) = decode(&reply);
    assert!(
        decoded.get("req_id").is_none(),
        "the overbound echo must be dropped, never truncated"
    );
}

// ---------------------------------------------------------------------------
// who_can
// ---------------------------------------------------------------------------

/// Every connected peer may contribute a full manifest, so a large fleet can
/// push `who_can` past the line limit; the reply must be capped explicitly.
#[test]
fn who_can_reply_with_many_manifests_is_bounded_and_marked() {
    let matches: Vec<ServiceMatch> = (0..256u16)
        .map(|index| ServiceMatch {
            agent_id: pq_id(index),
            services: vec![ServiceSummary {
                id: format!("svc-{index}"),
                description: "d".repeat(1024),
            }],
        })
        .collect();
    let unreachable: Vec<String> = (0..256u16).map(pq_id).collect();

    let reply = bounded_who_can_reply(matches, unreachable, Some("req-2".to_string()));

    let (decoded, _) = decode(&reply);
    assert_eq!(decoded["truncated"], true);
    assert_eq!(decoded["req_id"], "req-2");
    assert!(
        !decoded["matches"]
            .as_array()
            .expect("matches array")
            .is_empty(),
        "matching services are the answer and must be kept first"
    );
}

/// A single match near the manifest bound still fits whole; the bound only
/// engages when the total reply overflows.
#[test]
fn complete_who_can_reply_keeps_its_shape() {
    let reply = bounded_who_can_reply(
        vec![ServiceMatch {
            agent_id: pq_id(10),
            services: vec![ServiceSummary {
                id: "cargo_test".to_string(),
                description: "Run cargo test.".to_string(),
            }],
        }],
        vec![pq_id(11)],
        None,
    );
    assert!(matches!(
        reply,
        DaemonReply::WhoCan {
            truncated: false,
            ..
        }
    ));
    let value = serde_json::to_value(&reply).expect("json");
    assert!(
        value.get("truncated").is_none(),
        "the complete reply must not grow a truncation marker"
    );
}

#[test]
fn who_can_reply_never_exceeds_the_limit_even_with_an_overbound_req_id() {
    let reply = bounded_who_can_reply(
        vec![ServiceMatch {
            agent_id: pq_id(12),
            services: vec![],
        }],
        Vec::new(),
        Some("r".repeat(70_000)),
    );

    let (decoded, _) = decode(&reply);
    assert!(decoded.get("req_id").is_none());
}

/// Boundary: a match whose identity fits but whose first service does not
/// must be dropped whole. Emitting it with `services: []` claimed the peer
/// matched the query while exposing nothing — the opposite of what a match
/// means. Matches after it must still be considered.
#[test]
fn partial_match_without_a_fitting_service_is_dropped_whole() {
    let agent = |letter: char| pq_id(u16::from(letter as u8));
    let full = |letter: char| ServiceMatch {
        agent_id: agent(letter),
        services: vec![ServiceSummary {
            // Two legal manifests of this size exhaust the line budget while
            // leaving room for one more identity but not for one more service.
            id: "bulk".to_string(),
            description: "d".repeat(32_000),
        }],
    };

    let reply = bounded_who_can_reply(
        vec![
            full('a'),
            full('b'),
            // Identity fits in the remaining budget; its service does not.
            ServiceMatch {
                agent_id: agent('c'),
                services: vec![ServiceSummary {
                    id: "too_big".to_string(),
                    description: "x".repeat(3_000),
                }],
            },
            // A later, smaller match still fits and must not be starved by
            // the dropped one.
            ServiceMatch {
                agent_id: agent('d'),
                services: vec![ServiceSummary {
                    id: "cargo_test".to_string(),
                    description: "Run cargo test.".to_string(),
                }],
            },
        ],
        Vec::new(),
        None,
    );

    let (decoded, _) = decode(&reply);
    assert_eq!(
        decoded["truncated"], true,
        "omitting the partial match must be explicit"
    );
    let matches = decoded["matches"].as_array().expect("matches array");
    let ids: Vec<&str> = matches
        .iter()
        .map(|entry| entry["agent_id"].as_str().expect("agent id"))
        .collect();
    assert!(
        !ids.contains(&agent('c').as_str()),
        "a match with no fitting service must be dropped, not emitted bare: {ids:?}"
    );
    assert!(
        ids.contains(&agent('d').as_str()),
        "later matches must still be considered after a dropped partial: {ids:?}"
    );
    for entry in matches {
        assert!(
            !entry["services"]
                .as_array()
                .expect("services array")
                .is_empty(),
            "no match may carry an empty services array: {entry}"
        );
    }
}
