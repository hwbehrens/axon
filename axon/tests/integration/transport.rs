use crate::*;

// =========================================================================
// Wire format integration (encode → decode through the full pipeline)
// =========================================================================

/// Envelope survives encode → decode roundtrip for all message kinds.
#[test]
fn envelope_roundtrip_all_kinds() {
    let a = AgentId::parse("pq1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap();
    let b = AgentId::parse("pq1.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbba").unwrap();

    let payloads = vec![
        (MessageKind::Request, json!({"question": "test?"})),
        (MessageKind::Message, json!({"topic": "t", "data": {}})),
        (MessageKind::Response, json!({"answer": "42"})),
        (MessageKind::Error, json!({"code": "fail"})),
    ];

    for (kind, payload) in payloads {
        let env = Envelope::new(a.clone(), b.clone(), kind.clone(), payload.clone());
        let encoded = encode(&env).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.kind, kind, "kind mismatch for {kind}");
        assert_eq!(decoded.from, Some(a.clone()));
        assert_eq!(decoded.to, Some(b.clone()));
    }
}
