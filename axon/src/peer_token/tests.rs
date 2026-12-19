use super::*;

fn sample_pq_id(seed: u8) -> AgentId {
    AgentId::from_mldsa65_pubkey(&[seed; 1952]).expect("pq1 id")
}

#[test]
fn roundtrip_encodes_and_decodes_pq1_token() {
    let pq_id = sample_pq_id(7);
    let token = encode(pq_id.as_str(), "peer.tailnet:7100").expect("encode");
    assert_eq!(token, format!("axon://{pq_id}@peer.tailnet:7100"));
    assert!(token.len() < 100);

    let decoded = decode(&token).expect("decode");
    assert_eq!(decoded.agent_id, pq_id);
    assert_eq!(decoded.addr, "peer.tailnet:7100");

    // Case-insensitive pq1 prefix and body normalize to lowercase canonical ID.
    let upper = format!(
        "axon://{}@127.0.0.1:7100",
        pq_id.as_str().to_ascii_uppercase()
    );
    assert_eq!(decode(&upper).expect("decode upper").agent_id, pq_id);

    // Reject legacy ed25519 IDs.
    assert!(encode("ed25519.0123456789abcdef0123456789abcdef", "127.0.0.1:7100").is_err());
    assert!(decode("axon://ed25519.0123456789abcdef0123456789abcdef@127.0.0.1:7100").is_err());
}

#[test]
fn decode_rejects_bad_scheme() {
    let err = decode("http://abc@127.0.0.1:7100").expect_err("bad scheme should fail");
    assert!(err.to_string().contains("must start"));
}

#[test]
fn decode_rejects_empty_agent_id() {
    let err = decode("axon://@127.0.0.1:7100").expect_err("empty agent_id should fail");
    assert!(err.to_string().contains("empty"));
}

#[test]
fn decode_rejects_legacy_base64url_token() {
    let err = decode("axon://BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc@127.0.0.1:7100")
        .expect_err("legacy base64url token should fail");
    assert!(err.to_string().contains("algorithm prefix"));
}

#[test]
fn encode_rejects_malformed_addr() {
    let pq_id = sample_pq_id(7);
    let err = encode(pq_id.as_str(), "host-without-port").expect_err("bad addr should fail");
    assert!(err.to_string().contains("host:port"));
}

#[test]
fn addr_validation_matches_peer_locator_parse() {
    // One authority for the address segment: anything the enrollment path
    // (`PeerLocator::parse`) rejects must be rejected by the token codec
    // too, in both directions.
    let pq_id = sample_pq_id(7);
    for addr in [
        "127.0.0.1:7100",
        "peer.local:7100",
        "[::1]:7100",
        "peer name:7100",
        "peer.local:0",
        "peer.local:65536",
        "peer.local",
        ":7100",
        "peer.local:",
    ] {
        assert_eq!(
            encode(pq_id.as_str(), addr).is_ok(),
            PeerLocator::parse(addr).is_ok(),
            "token encode and PeerLocator::parse disagree about {addr:?}"
        );
    }
}

#[test]
fn decode_rejects_addr_that_peer_locator_rejects() {
    let pq_id = sample_pq_id(7);
    for addr in ["peer name:7100", "peer.local:0"] {
        assert!(
            PeerLocator::parse(addr).is_err(),
            "test input {addr:?} must be locator-invalid"
        );
        let err = decode(&format!("axon://{pq_id}@{addr}"))
            .expect_err("locator-invalid addr must fail token decode");
        assert!(
            err.to_string().contains("addr"),
            "unexpected error for {addr:?}: {err:#}"
        );
    }
}

#[test]
fn locator_valid_addrs_round_trip_through_decode() {
    let pq_id = sample_pq_id(7);
    for addr in ["127.0.0.1:7100", "peer.local:7100", "[::1]:7100"] {
        let token = encode(pq_id.as_str(), addr).expect("locator-valid addr must encode");
        let decoded = decode(&token).expect("locator-valid token must decode");
        assert_eq!(decoded.addr, addr);
        assert_eq!(decoded.agent_id, pq_id);
    }
}
