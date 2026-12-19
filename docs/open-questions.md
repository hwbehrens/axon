# Open Questions

Unresolved protocol or product ambiguities that should not be silently guessed. Each entry records ID, date opened, context, resolution path/outcome, owner, and status.

## Open

### Q-012: "Durable success" wording for peer-store saves after a post-rename fsync failure

- Date opened: 2026-10-19
- Context: DEC-022 deliberately treats a post-rename parent-directory fsync failure as a warning: the renamed file content is live, so `PeerStore::save` returns success and `add_peer`/`remove_peer` acknowledge the mutation. `spec/SPEC.md` §7 says peer-store writes use "file sync, atomic rename, and parent-directory sync", which reads as a stronger durability guarantee than the acknowledged-success behavior provides.
- Resolution path: Keep the acknowledged-success behavior (an `Err` after the rename would falsely report "nothing persisted" while new content is live) and qualify the wording: durable means the write is atomic and crash-localized to the rename, not that a power loss immediately after the rename cannot lose the directory entry; or make the directory sync a hard requirement and fail the mutation before publishing the pin snapshot. Until decided, the warning-and-success behavior in `axon/src/peer_directory/store.rs` (documented in `axon/src/peer_directory/mod.rs`) is authoritative.
- Owner: protocol, peer directory, persistence
- Status: open

### Q-013: Spec `<5MB RSS` target vs measured release daemon memory footprint

- Date opened: 2026-12-18
- Context: `spec/SPEC.md` §12 success criterion 5 states "Daemon uses <5MB RSS memory." Reproducible local release measurements via `axon/scripts/measure_baseline.sh` (`make baseline`, macOS arm64, `rustc 1.100.1`, 0 peers, idle after 2s) measure 5.88 MiB RSS with `--disable-mdns` and 7.03 MiB RSS with mDNS enabled (~0.0% idle CPU; 6.94 MiB release binary), down from ~10 MB before the `ring`-only TLS cleanup (`DEC-029`) and Tokio runtime sizing + driver trimming + release profile tuning (`DEC-032`/`DEC-033`), leaving <1 MiB above 5 MB with `--disable-mdns`.
- Resolution path: Either update `spec/SPEC.md` §12 to reflect a realistic RSS target for a Rust + tokio + quinn + ring + mdns-sd daemon (with explicit OS/mode/peer-count measurement conditions matching `make baseline`), or fund a deeper memory-reduction pass if sub-5 MB RSS is a hard product requirement. Until resolved, `README.md` reports the reproducible measured baseline without altering `spec/SPEC.md` §12.
- Owner: product, daemon, transport
- Status: open

---

## Resolved

### Q-001: Rendezvous server for non-LAN discovery

- Date opened: 2025-01-01 | Date resolved: 2026-08-24 | Owner: protocol | Status: resolved
- Context: `spec/SPEC.md` §2 mentions a future rendezvous server for discovery beyond LAN/VPN, but no design exists.
- Resolution: Automatic discovery is local-link only, using Bonjour/zeroconf through DNS-SD/mDNS at `_axon._udp.local.`. AXON will not define a rendezvous, STUN, or WAN-discovery protocol. Explicit peer locators over Tailscale, another VPN, or operator-managed DNS remain supported without becoming discovery mechanisms.

### Q-002: Canonical Agent ID digest length

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: protocol, identity | Status: resolved
- Context: `spec/SPEC.md` and `spec/WIRE_FORMAT.md` require `ed25519.` plus the first 16 bytes of SHA-256 (32 hex characters), while `docs/decision-log.md` DEC-002 originally said the full 256-bit digest was used.
- Resolution: The canonical Agent ID is `ed25519.` followed by 32 lowercase hexadecimal characters representing the first 16 bytes of SHA-256 over the Ed25519 public key. A new identity key creates a new Agent ID rather than rotating a key beneath an existing ID.

### Q-003: Canonical IPC peer shape and command inventory

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: protocol, ipc | Status: resolved
- Context: `spec/IPC.md` and `spec/WIRE_FORMAT.md` §10 disagreed on peer field names (`agent_id` vs `id`) and command inventory.
- Resolution: `spec/IPC.md` is the sole detailed IPC authority; `spec/WIRE_FORMAT.md` references it. The canonical peer field is `agent_id`. Command inventory includes `send`, `peers`, `status`, `whoami`, `add_peer`, `remove_peer`, `serve`, `reply` (later extended with `who_can` in DEC-026).

### Q-004: Inbound request ownership and reply mechanism

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: protocol, ipc, transport | Status: resolved
- Context: The protocol promised one `response` or `error` per bidirectional `request`, but IPC had no handler registration or reply correlation.
- Resolution: Exactly one connection-bound IPC handler lease (`serve`) per daemon identity, owned by `RequestBroker`. `reply` resolves one pending request on its originating QUIC stream; no handler returns `unhandled`; disconnect terminates pending requests; AXON guarantees at most one protocol reply.

### Q-005: TOFU pin continuity after discovery

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: protocol, discovery, security | Status: resolved
- Context: Unauthenticated mDNS observations could previously replace a discovered public key for an existing Agent ID.
- Resolution: Once explicitly enrolled, `(Agent ID, public key)` is durable and cannot be rotated by discovery. Conflicting keys are rejected and surfaced; legitimate key rotation creates a new Agent ID and requires explicit enrollment.

### Q-006: Duplicate QUIC connection selection

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: protocol, transport | Status: resolved
- Context: Simultaneous dialing could create multiple authenticated connections per peer without closing displaced losers.
- Resolution: One authoritative generation-checked connection slot per peer. First healthy connection wins within a generation; failure starts a new generation; for simultaneous cross-dials, the lexicographically lower Agent ID is the preferred initiator tie-breaker.

### Q-007: Dynamic cache trust and address lifetime

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: protocol, peer directory, persistence | Status: resolved
- Context: Legacy `known_peers.json` conflated durable public-key pins with ephemeral restart address hints.
- Resolution: Separate durable intent from ephemeral observation across three core owners (`PeerDirectory`, `ConnectionManager`, `RequestBroker`). Persist only enrolled pins and configured locators; resolve configured hostnames on each new connection attempt; quarantine conflicting locator observations.

### Q-008: Unknown message-kind preservation

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: protocol, message | Status: resolved
- Context: Deserializing unknown message kinds to a unit sentinel lost the original string on reserialization.
- Resolution: Retain unknown remote message-kind strings losslessly. Unknown unidirectional messages may be exposed/forwarded unchanged; unknown bidirectional kinds receive `unsupported_kind`. Unknown IPC commands are rejected immediately. (`describe` was later added as the fifth known kind in DEC-026.)

### Q-009: Default admission policy for Bonjour-discovered peers

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: product, protocol, discovery, security | Status: resolved
- Context: Automatic TOFU from unauthenticated mDNS made local broadcast equivalent to TLS trust admission.
- Resolution: Bonjour discovers untrusted candidates only; explicit local `add_peer` (from candidate or peer token) is the sole transition into the TLS pin set.

### Q-010: Canonical persistent source for enrolled peers

- Date opened: 2026-08-24 | Date resolved: 2026-08-24 | Owner: product, config, peer directory, persistence | Status: resolved
- Context: Peer state was split between static `config.yaml` entries and `known_peers.json`.
- Resolution: One canonical, daemon-owned, bounded, atomically replaced `peers.json` for enrolled identities and configured locators. `config.yaml` holds only local daemon settings; legacy `known_peers.json` is reported rather than silently migrated.

### Q-011: Timeout reporting for unidirectional `message` sends

- Date opened: 2026-10-19 | Date resolved: 2026-10-19 | Owner: protocol, ipc | Status: resolved
- Context: `spec/IPC.md` §5 forbade reporting timeouts as `peer_unreachable` while §4.1 only mentioned `timeout` for `request`/`describe`.
- Resolution: Every `send` kind is deadline-bounded (`message` uses a fixed 10s budget) and maps budget exhaustion to `timeout` (never `peer_unreachable`). Post-write timeouts state that delivery status is unknown rather than claiming a response wait.
