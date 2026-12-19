use base64::{Engine as _, engine::general_purpose::STANDARD};
use mdns_sd::ServiceInfo;

use super::*;
use crate::peer_directory::OBSERVATION_STALE_TIMEOUT;

fn identity(seed: u8) -> (AgentId, String) {
    let public_key = STANDARD.encode([seed; 32]);
    let agent_id = AgentId::from_pubkey_base64(&public_key).expect("valid test key");
    (agent_id, public_key)
}

fn service(agent_id: &AgentId, public_key: &str) -> ServiceInfo {
    let properties = [("agent_id", agent_id.as_str()), ("pubkey", public_key)];
    ServiceInfo::new(
        SERVICE_TYPE,
        "remote-agent",
        "remote-agent.local.",
        "192.168.1.20",
        7100,
        &properties[..],
    )
    .expect("service info")
}

fn service_with_addresses(agent_id: &AgentId, public_key: &str, addresses: &str) -> ServiceInfo {
    let properties = [("agent_id", agent_id.as_str()), ("pubkey", public_key)];
    ServiceInfo::new(
        SERVICE_TYPE,
        "remote-agent",
        "remote-agent.local.",
        addresses,
        7100,
        &properties[..],
    )
    .expect("service info")
}

fn address_list(count: u8, subnet: u8) -> String {
    (1..=count)
        .map(|host| format!("192.168.{subnet}.{host}"))
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn valid_service_becomes_untrusted_observation() {
    let (local, _) = identity(1);
    let (remote, public_key) = identity(2);

    let observations =
        parse_resolved_service(&local, &service(&remote, &public_key)).expect("valid observation");

    assert_eq!(observations.len(), 1);
    let observation = &observations[0];
    assert_eq!(observation.identity.agent_id(), &remote);
    assert_eq!(observation.identity.public_key(), public_key);
    assert_eq!(observation.endpoint.expect("endpoint").port(), 7100);
    assert_eq!(observation.source, ObservationSource::Mdns);
}

#[test]
fn self_advertisement_is_ignored() {
    let (local, public_key) = identity(3);

    let observations = parse_resolved_service(&local, &service(&local, &public_key))
        .expect("self observation parses");

    assert!(observations.is_empty());
}

#[test]
fn advertised_agent_id_must_match_public_key() {
    let (local, _) = identity(4);
    let (claimed, _) = identity(5);
    let (_, other_public_key) = identity(6);

    let result = parse_resolved_service(&local, &service(&claimed, &other_public_key));

    assert!(
        result.is_err(),
        "identity mismatch must be rejected at discovery"
    );
}

#[test]
fn service_without_public_key_is_not_a_candidate() {
    let (local, _) = identity(7);
    let (remote, _) = identity(8);
    let properties = [("agent_id", remote.as_str())];
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        "remote-agent",
        "remote-agent.local.",
        "192.168.1.21",
        7100,
        &properties[..],
    )
    .expect("service info");

    let observations = parse_resolved_service(&local, &info).expect("missing key is ignored");

    assert!(observations.is_empty());
}

#[test]
fn observation_id_is_endpoint_scoped() {
    let (local, _) = identity(9);
    let (remote, public_key) = identity(10);
    let properties = [
        ("agent_id", remote.as_str()),
        ("pubkey", public_key.as_str()),
    ];
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        "remote-agent",
        "remote-agent.local.",
        "192.168.1.22,192.168.1.23",
        7100,
        &properties[..],
    )
    .expect("service info");

    let observations = parse_resolved_service(&local, &info).expect("valid observations");

    assert_eq!(observations.len(), 2);
    assert_ne!(observations[0].id, observations[1].id);
}

#[test]
fn service_without_agent_id_is_not_a_candidate() {
    let (local, _) = identity(11);
    let (_, public_key) = identity(12);
    // A valid-looking pubkey with no agent_id property cannot identify a peer.
    let properties = [("pubkey", public_key.as_str())];
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        "remote-agent",
        "remote-agent.local.",
        "192.168.1.24",
        7100,
        &properties[..],
    )
    .expect("service info");

    let observations = parse_resolved_service(&local, &info).expect("missing id is ignored");

    assert!(observations.is_empty());
}

// ---------------------------------------------------------------------------
// ServiceTracker — bounded tracking under repeated refreshes
//
// Regression coverage for the insertion-order queue: a service whose stored
// observation set is empty (self, malformed, or address-less) refreshes
// periodically, and every refresh must keep its original queue position
// instead of re-appending.
// ---------------------------------------------------------------------------

fn empty_resolution(tracker: &mut ServiceTracker, fullname: &str) {
    let events = tracker.observe_resolution(fullname.to_string(), Vec::new());
    assert!(events.is_empty(), "empty resolution emits no events");
}

#[test]
fn repeated_empty_refresh_consumes_zero_tracking_capacity() {
    let mut tracker = ServiceTracker::new();

    for _ in 0..1_000 {
        empty_resolution(&mut tracker, "self-or-malformed._axon._udp.local.");
    }

    assert!(tracker.observations_by_service.is_empty());
    assert!(
        tracker.insertion_order.is_empty(),
        "empty/self/malformed records must never occupy tracking slots"
    );
}

#[test]
fn valid_service_refresh_keeps_single_queue_entry() {
    let (local, _) = identity(13);
    let (remote, public_key) = identity(14);
    let info = service(&remote, &public_key);

    let mut tracker = ServiceTracker::new();
    let first = parse_resolved_service(&local, &info).expect("valid observation");
    let second = parse_resolved_service(&local, &info).expect("valid observation");

    let events = tracker.observe_resolution("remote._axon._udp.local.".to_string(), first);
    assert_eq!(events.len(), 1);
    let events = tracker.observe_resolution("remote._axon._udp.local.".to_string(), second);
    assert_eq!(events.len(), 1, "refresh emits one Observed event");

    assert_eq!(tracker.insertion_order.len(), 1);
}

#[test]
fn empty_service_flood_cannot_evict_live_peers() {
    let (local, _) = identity(15);
    let (remote, public_key) = identity(16);
    let info = service(&remote, &public_key);
    let valid = parse_resolved_service(&local, &info).expect("valid observation");

    let mut tracker = ServiceTracker::new();
    let _ = tracker.observe_resolution("live-peer._axon._udp.local.".to_string(), valid);

    // Flood more unique empty/malformed service names than MAX_TRACKED_SERVICES:
    // the live peer must survive untouched with zero Lost events.
    for index in 0..(MAX_TRACKED_SERVICES + 64) {
        let events =
            tracker.observe_resolution(format!("flood-{index}._axon._udp.local."), Vec::new());
        assert!(events.is_empty(), "empty flood must not evict live peers");
    }

    assert_eq!(tracker.observations_by_service.len(), 1);
    assert_eq!(tracker.insertion_order.len(), 1);
    assert!(
        tracker
            .observations_by_service
            .contains_key("live-peer._axon._udp.local.")
    );
}

#[test]
fn budget_saturated_agent_flood_cannot_evict_live_peers() {
    let (local, _) = identity(19);
    let (victim, victim_key) = identity(20);
    let (attacker, attacker_key) = identity(21);

    let mut tracker = ServiceTracker::new();
    let victim_obs =
        parse_resolved_service(&local, &service(&victim, &victim_key)).expect("victim");
    let _ = tracker.observe_resolution("victim._axon._udp.local.".to_string(), victim_obs);

    // Attacker fills its MAX_OBSERVATIONS_PER_PEER (16) budget across 16 services.
    for i in 0..MAX_OBSERVATIONS_PER_PEER {
        let info =
            service_with_addresses(&attacker, &attacker_key, &format!("192.168.10.{}", 10 + i));
        let obs = parse_resolved_service(&local, &info).expect("attacker obs");
        let _ = tracker.observe_resolution(format!("atk-base-{i}._axon._udp.local."), obs);
    }

    // Attacker now floods > MAX_TRACKED_SERVICES unique service names for the
    // same saturated keypair: every extra observation is budget-dropped, so
    // ZERO placeholders are stored and the legitimate victim is never evicted.
    for i in 0..(MAX_TRACKED_SERVICES + 64) {
        let info = service_with_addresses(
            &attacker,
            &attacker_key,
            &format!("192.168.20.{}", 1 + (i % 250)),
        );
        let obs = parse_resolved_service(&local, &info).expect("attacker flood obs");
        let events = tracker.observe_resolution(format!("atk-flood-{i}._axon._udp.local."), obs);
        assert!(
            events.is_empty(),
            "budget-saturated flood must never emit Lost/Observed events"
        );
    }

    assert!(
        tracker
            .observations_by_service
            .contains_key("victim._axon._udp.local."),
        "legitimate live peer must survive budget-saturated attacker flood"
    );
    assert_eq!(
        tracker.observations_by_service.len(),
        1 + MAX_OBSERVATIONS_PER_PEER
    );
}

#[test]
fn port_zero_and_non_unicast_addresses_are_rejected() {
    let (local, _) = identity(31);
    let (remote, public_key) = identity(32);
    let properties = [
        ("agent_id", remote.as_str()),
        ("pubkey", public_key.as_str()),
    ];
    let port_zero = ServiceInfo::new(
        SERVICE_TYPE,
        "zero-port",
        "zero-port.local.",
        "192.168.1.50",
        0,
        &properties[..],
    )
    .expect("service info");
    assert!(
        parse_resolved_service(&local, &port_zero)
            .expect("parses cleanly")
            .is_empty(),
        "mDNS SRV port 0 must yield no observations"
    );

    let bad_ips = service_with_addresses(
        &remote,
        &public_key,
        "0.0.0.0,224.0.0.251,255.255.255.255,::,ff02::fb,192.168.1.55",
    );
    let obs = parse_resolved_service(&local, &bad_ips).expect("filters non-unicast");
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].endpoint.unwrap().ip().to_string(), "192.168.1.55");
}

#[test]
fn removal_compacts_stale_queue_entries() {
    let (local, _) = identity(17);
    let (remote, public_key) = identity(18);
    let info = service(&remote, &public_key);
    let mut tracker = ServiceTracker::new();
    for index in 0..8 {
        let obs = parse_resolved_service(&local, &info).expect("valid observation");
        let _ = tracker.observe_resolution(format!("gone-{index}._axon._udp.local."), obs);
    }

    for index in 0..8 {
        let _ = tracker.remove_service(&format!("gone-{index}._axon._udp.local."));
    }

    assert!(tracker.observations_by_service.is_empty());
    assert!(tracker.insertion_order.is_empty());
}

// ---------------------------------------------------------------------------
// I2 — liveness under unchanged mDNS records
//
// mdns-sd 0.21.5 emits ServiceResolved only when a record is new or changes,
// so a live peer that keeps re-announcing identical records would go stale at
// the directory's 60s timeout and never come back. These tests pin the
// refresh contract that keeps such peers alive, using an explicit clock
// argument as the fake-clock shape (no wall-clock sleeps).
// ---------------------------------------------------------------------------

#[test]
fn refresh_interval_precedes_the_observation_stale_timeout() {
    assert!(
        MDNS_REFRESH_INTERVAL < OBSERVATION_STALE_TIMEOUT,
        "liveness refresh ({MDNS_REFRESH_INTERVAL:?}) must fire before observations \
         expire ({OBSERVATION_STALE_TIMEOUT:?})"
    );
}

#[test]
fn unchanged_records_re_refresh_with_the_supplied_clock() {
    let (local, _) = identity(15);
    let (remote, public_key) = identity(16);
    let observations =
        parse_resolved_service(&local, &service(&remote, &public_key)).expect("valid observation");
    let expected_id = observations[0].id.clone();

    let mut tracker = ServiceTracker::new();
    tracker.observe_resolution("remote._axon._udp.local.".to_string(), observations);

    // No further ServiceResolved arrives for unchanged records; every refresh
    // tick must instead re-emit the cached observation stamped with the tick
    // time, or the directory's stale sweep expires the live peer.
    let base = Instant::now();
    for tick in 1..=3u32 {
        let now = base + Duration::from_secs(u64::from(tick) * 30);
        let events = tracker.refresh_events(now);
        match events.as_slice() {
            [DiscoveryEvent::Observed(observation)] => {
                assert_eq!(
                    observation.id, expected_id,
                    "same live observation re-emitted"
                );
                assert_eq!(
                    observation.observed_at, now,
                    "refresh must stamp the tick time"
                );
            }
            other => panic!("expected exactly one Observed event, got {other:?}"),
        }
    }
}

#[test]
fn refresh_after_removal_emits_nothing() {
    let (local, _) = identity(17);
    let (remote, public_key) = identity(18);
    let name = "remote._axon._udp.local.".to_string();
    let observations =
        parse_resolved_service(&local, &service(&remote, &public_key)).expect("valid observation");

    let mut tracker = ServiceTracker::new();
    tracker.observe_resolution(name.clone(), observations);
    tracker.remove_service(&name);

    assert!(
        tracker.refresh_events(Instant::now()).is_empty(),
        "a withdrawn service must not be kept alive by refresh ticks"
    );
}

#[test]
fn re_resolved_service_is_not_double_reported_by_refresh() {
    let (local, _) = identity(19);
    let (remote, public_key) = identity(20);
    let name = "remote._axon._udp.local.".to_string();

    let mut tracker = ServiceTracker::new();
    tracker.observe_resolution(
        name.clone(),
        parse_resolved_service(&local, &service(&remote, &public_key)).expect("first resolve"),
    );
    tracker.remove_service(&name);
    tracker.observe_resolution(
        name,
        parse_resolved_service(&local, &service(&remote, &public_key)).expect("second resolve"),
    );

    assert_eq!(
        tracker.refresh_events(Instant::now()).len(),
        1,
        "one live service must appear exactly once per refresh"
    );
}

// ---------------------------------------------------------------------------
// I12 — hostile mDNS floods
//
// AXON cannot bound mdns-sd's record cache, so it bounds everything it tracks
// and forwards: at most MAX_OBSERVATIONS_PER_PEER live observations per
// advertised Agent ID and only dialable endpoint families.
// ---------------------------------------------------------------------------

#[test]
fn single_service_endpoints_are_capped_at_the_directory_limit() {
    let (local, _) = identity(21);
    let (remote, public_key) = identity(22);
    let info = service_with_addresses(&remote, &public_key, &address_list(24, 3));

    let observations = parse_resolved_service(&local, &info).expect("service parses");

    assert_eq!(
        observations.len(),
        MAX_OBSERVATIONS_PER_PEER,
        "one service may not exceed the directory's per-peer observation bound"
    );
}

#[test]
fn tracked_observations_per_agent_stay_within_the_directory_limit() {
    let (local, _) = identity(23);
    let (remote, public_key) = identity(24);
    let first = service_with_addresses(&remote, &public_key, &address_list(10, 1));
    let second = service_with_addresses(&remote, &public_key, &address_list(10, 2));

    let mut tracker = ServiceTracker::new();
    let events = tracker.observe_resolution(
        "first._axon._udp.local.".to_string(),
        parse_resolved_service(&local, &first).expect("first service parses"),
    );
    assert_eq!(events.len(), 10);

    // A second instance claiming the same Agent ID would overflow the
    // directory's per-peer capacity; the tracker must drop the excess instead
    // of generating a rejection warning on every resolution and refresh tick.
    let events = tracker.observe_resolution(
        "second._axon._udp.local.".to_string(),
        parse_resolved_service(&local, &second).expect("second service parses"),
    );
    assert_eq!(events.len(), MAX_OBSERVATIONS_PER_PEER - 10);
    assert_eq!(
        tracker.refresh_events(Instant::now()).len(),
        MAX_OBSERVATIONS_PER_PEER
    );
}

#[test]
fn ipv6_link_local_addresses_are_not_candidates() {
    let (local, _) = identity(25);
    let (remote, public_key) = identity(26);
    let info = service_with_addresses(&remote, &public_key, "fe80::1,192.168.1.30");

    let observations = parse_resolved_service(&local, &info).expect("service parses");

    assert_eq!(observations.len(), 1);
    assert!(
        observations[0].endpoint.expect("endpoint").is_ipv4(),
        "unscoped IPv6 link-local endpoints are not dialable and must be dropped"
    );
}

// ---------------------------------------------------------------------------
// I12 — attacker-controlled display names
// ---------------------------------------------------------------------------

#[test]
fn display_name_control_characters_are_replaced() {
    let (local, _) = identity(27);
    let (remote, public_key) = identity(28);
    let properties = [
        ("agent_id", remote.as_str()),
        ("pubkey", public_key.as_str()),
    ];
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        "bad\u{1b}[31m\nname\u{7}",
        "bad-name.local.",
        "192.168.1.40",
        7100,
        &properties[..],
    )
    .expect("service info");

    let observations = parse_resolved_service(&local, &info).expect("service parses");
    let name = observations[0]
        .display_name
        .as_deref()
        .expect("display name survives");

    assert!(
        name.chars().all(|ch| !ch.is_control()),
        "control characters must not reach tables, logs, or IPC: {name:?}"
    );
    assert_eq!(name, "bad\u{FFFD}[31m\u{FFFD}name\u{FFFD}");
}

#[test]
fn display_name_is_truncated_on_a_char_boundary() {
    let (local, _) = identity(29);
    let (remote, public_key) = identity(30);
    let properties = [
        ("agent_id", remote.as_str()),
        ("pubkey", public_key.as_str()),
    ];
    let long_name = "\u{e9}".repeat(200);
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        &long_name,
        "long-name.local.",
        "192.168.1.41",
        7100,
        &properties[..],
    )
    .expect("service info");

    let observations = parse_resolved_service(&local, &info).expect("service parses");
    let name = observations[0]
        .display_name
        .as_deref()
        .expect("display name survives");

    assert!(name.len() <= MAX_DISPLAY_NAME_BYTES);
    assert_eq!(name.chars().count(), MAX_DISPLAY_NAME_BYTES / 2);
    assert!(name.chars().all(|ch| ch == '\u{e9}'));
}

#[test]
fn mdns_prefers_pq_agent_id_and_pqc_only_ignores_classical_peers() {
    let (local_ed, _) = identity(40);
    let local_pq = AgentId::from_hybrid_pubkey_bytes(&[40u8; 32], &[40u8; 1952]).unwrap();
    let (remote_ed, remote_pk) = identity(41);
    let remote_pq = AgentId::from_hybrid_pubkey_bytes(&[41u8; 32], &[41u8; 1952]).unwrap();

    // Dual-stack advertisement carrying both pq_agent_id and legacy fields
    // resolves to the compact 256-bit pq1 candidate.
    let dual_props = [
        ("pq_agent_id", remote_pq.as_str()),
        ("agent_id", remote_ed.as_str()),
        ("pubkey", remote_pk.as_str()),
    ];
    let dual = ServiceInfo::new(
        SERVICE_TYPE,
        "dual-peer",
        "dual-peer.local.",
        "192.168.1.42",
        7100,
        &dual_props[..],
    )
    .expect("dual service");
    let obs =
        parse_resolved_service_with_policy(&local_ed, Some(&local_pq), CryptoPolicy::Hybrid, &dual)
            .expect("dual parses");
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].identity.agent_id(), &remote_pq);
    assert!(obs[0].identity.public_key().is_empty());

    // Self pq_agent_id advertisement is ignored.
    let self_props = [("pq_agent_id", local_pq.as_str())];
    let self_info = ServiceInfo::new(
        SERVICE_TYPE,
        "self-pq",
        "self-pq.local.",
        "192.168.1.43",
        7100,
        &self_props[..],
    )
    .expect("self pq service");
    assert!(
        parse_resolved_service_with_policy(
            &local_ed,
            Some(&local_pq),
            CryptoPolicy::PqcOnly,
            &self_info,
        )
        .expect("self parses")
        .is_empty()
    );

    // Classical-only advertisement is ignored under CryptoPolicy::PqcOnly.
    let legacy = service(&remote_ed, &remote_pk);
    assert!(
        parse_resolved_service_with_policy(
            &local_ed,
            Some(&local_pq),
            CryptoPolicy::PqcOnly,
            &legacy,
        )
        .expect("legacy ignored")
        .is_empty()
    );
}
