use mdns_sd::ServiceInfo;

use super::*;
use crate::message::MLDSA65_PUBKEY_LEN;
use crate::peer_directory::OBSERVATION_STALE_TIMEOUT;

fn identity(seed: u8) -> AgentId {
    AgentId::from_mldsa65_pubkey(&[seed; MLDSA65_PUBKEY_LEN]).expect("valid test key")
}

fn service(agent_id: &AgentId) -> ServiceInfo {
    let properties = [("agent_id", agent_id.as_str())];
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

fn service_with_addresses(agent_id: &AgentId, addresses: &str) -> ServiceInfo {
    let properties = [("agent_id", agent_id.as_str())];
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
    let local = identity(1);
    let remote = identity(2);

    let observations =
        parse_resolved_service(&local, &service(&remote)).expect("valid observation");

    assert_eq!(observations.len(), 1);
    let observation = &observations[0];
    assert_eq!(observation.agent_id, remote);
    assert_eq!(observation.endpoint.expect("endpoint").port(), 7100);
    assert_eq!(observation.source, ObservationSource::Mdns);
}

#[test]
fn self_advertisement_is_ignored() {
    let local = identity(3);

    let observations =
        parse_resolved_service(&local, &service(&local)).expect("self observation parses");

    assert!(observations.is_empty());
}

#[test]
fn legacy_ed25519_advertisement_is_rejected() {
    let local = identity(4);
    let properties = [("agent_id", "ed25519.0123456789abcdef0123456789abcdef")];
    let info = ServiceInfo::new(
        SERVICE_TYPE,
        "legacy-agent",
        "legacy-agent.local.",
        "192.168.1.21",
        7100,
        &properties[..],
    )
    .expect("service info");

    assert!(
        parse_resolved_service(&local, &info).is_err(),
        "legacy ed25519 mDNS advertisements must be rejected"
    );
}

#[test]
fn observation_id_is_endpoint_scoped() {
    let local = identity(9);
    let remote = identity(10);
    let info = service_with_addresses(&remote, "192.168.1.22,192.168.1.23");

    let observations = parse_resolved_service(&local, &info).expect("valid observations");

    assert_eq!(observations.len(), 2);
    assert_ne!(observations[0].id, observations[1].id);
}

#[test]
fn service_without_agent_id_is_not_a_candidate() {
    let local = identity(11);
    let properties = [("other", "value")];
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
    let local = identity(13);
    let remote = identity(14);
    let info = service(&remote);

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
    let local = identity(15);
    let remote = identity(16);
    let info = service(&remote);
    let valid = parse_resolved_service(&local, &info).expect("valid observation");

    let mut tracker = ServiceTracker::new();
    let _ = tracker.observe_resolution("live-peer._axon._udp.local.".to_string(), valid);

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
    let local = identity(19);
    let victim = identity(20);
    let attacker = identity(21);

    let mut tracker = ServiceTracker::new();
    let victim_obs = parse_resolved_service(&local, &service(&victim)).expect("victim");
    let _ = tracker.observe_resolution("victim._axon._udp.local.".to_string(), victim_obs);

    for i in 0..MAX_OBSERVATIONS_PER_PEER {
        let info = service_with_addresses(&attacker, &format!("192.168.10.{}", 10 + i));
        let obs = parse_resolved_service(&local, &info).expect("attacker obs");
        let _ = tracker.observe_resolution(format!("atk-base-{i}._axon._udp.local."), obs);
    }

    for i in 0..(MAX_TRACKED_SERVICES + 64) {
        let info = service_with_addresses(&attacker, &format!("192.168.20.{}", 1 + (i % 250)));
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
    let local = identity(31);
    let remote = identity(32);
    let properties = [("agent_id", remote.as_str())];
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
        "0.0.0.0,224.0.0.251,255.255.255.255,::,ff02::fb,192.168.1.55",
    );
    let obs = parse_resolved_service(&local, &bad_ips).expect("filters non-unicast");
    assert_eq!(obs.len(), 1);
    assert_eq!(obs[0].endpoint.unwrap().ip().to_string(), "192.168.1.55");
}

#[test]
fn removal_compacts_stale_queue_entries() {
    let local = identity(17);
    let remote = identity(18);
    let info = service(&remote);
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
    let local = identity(15);
    let remote = identity(16);
    let observations =
        parse_resolved_service(&local, &service(&remote)).expect("valid observation");
    let expected_id = observations[0].id.clone();

    let mut tracker = ServiceTracker::new();
    tracker.observe_resolution("remote._axon._udp.local.".to_string(), observations);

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
    let local = identity(17);
    let remote = identity(18);
    let name = "remote._axon._udp.local.".to_string();
    let observations =
        parse_resolved_service(&local, &service(&remote)).expect("valid observation");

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
    let local = identity(19);
    let remote = identity(20);
    let name = "remote._axon._udp.local.".to_string();

    let mut tracker = ServiceTracker::new();
    tracker.observe_resolution(
        name.clone(),
        parse_resolved_service(&local, &service(&remote)).expect("first resolve"),
    );
    tracker.remove_service(&name);
    tracker.observe_resolution(
        name,
        parse_resolved_service(&local, &service(&remote)).expect("second resolve"),
    );

    assert_eq!(
        tracker.refresh_events(Instant::now()).len(),
        1,
        "one live service must appear exactly once per refresh"
    );
}

#[test]
fn single_service_endpoints_are_capped_at_the_directory_limit() {
    let local = identity(21);
    let remote = identity(22);
    let info = service_with_addresses(&remote, &address_list(24, 3));

    let observations = parse_resolved_service(&local, &info).expect("service parses");

    assert_eq!(
        observations.len(),
        MAX_OBSERVATIONS_PER_PEER,
        "one service may not exceed the directory's per-peer observation bound"
    );
}

#[test]
fn tracked_observations_per_agent_stay_within_the_directory_limit() {
    let local = identity(23);
    let remote = identity(24);
    let first = service_with_addresses(&remote, &address_list(10, 1));
    let second = service_with_addresses(&remote, &address_list(10, 2));

    let mut tracker = ServiceTracker::new();
    let events = tracker.observe_resolution(
        "first._axon._udp.local.".to_string(),
        parse_resolved_service(&local, &first).expect("first service parses"),
    );
    assert_eq!(events.len(), 10);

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
    let local = identity(25);
    let remote = identity(26);
    let info = service_with_addresses(&remote, "fe80::1,192.168.1.30");

    let observations = parse_resolved_service(&local, &info).expect("service parses");

    assert_eq!(observations.len(), 1);
    assert!(
        observations[0].endpoint.expect("endpoint").is_ipv4(),
        "unscoped IPv6 link-local endpoints are not dialable and must be dropped"
    );
}

#[test]
fn display_name_control_characters_are_replaced() {
    let local = identity(27);
    let remote = identity(28);
    let properties = [("agent_id", remote.as_str())];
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
    let local = identity(29);
    let remote = identity(30);
    let properties = [("agent_id", remote.as_str())];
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
