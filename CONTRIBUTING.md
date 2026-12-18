# Contributing to AXON

Specs in [`spec/`](./spec/) are authoritative: if externally visible behavior, wire framing, message kinds, or IPC commands change, update the relevant spec and conformance tests in the same PR.

## Verification

Run before pushing:

```sh
cd axon
make verify       # cargo fmt + cargo clippy --all-targets --all-features -- -D warnings + cargo test
```

Additional checks run in CI or locally when relevant:
- `cargo audit` (in both `axon/` and `axon/fuzz/`)
- `cargo bench --locked --no-run`
- `make fuzz` (nightly `cargo-fuzz`; add a fuzz target in `axon/fuzz/fuzz_targets/` for any new untrusted parser)
- `make baseline` (release binary size and idle RSS/CPU check)

Update the Configuration Reference tables in [`README.md`](./README.md) whenever adding or changing `config.yaml` keys or internal constants. Record major architectural decisions in [`docs/decision-log.md`](./docs/decision-log.md) and unresolved spec ambiguities in [`docs/open-questions.md`](./docs/open-questions.md).

## Codebase Layout

- **Library vs. binary:** reusable daemon/protocol modules live under `axon/src/<module>/mod.rs` and are exported by `lib.rs`; binary-only CLI and `doctor` code lives under `axon/src/app/` and is never imported by library modules.
- **Cohesion:** split modules by natural responsibility rather than line-count targets; keep core owners cohesive instead of fracturing a single `impl` across `#[path]` shards.
- **Tests:** unit tests live alongside their module (`tests.rs` or `<name>_tests.rs`); integration, spec-compliance, adversarial, CLI/doctor contract, and daemon E2E suites live in `axon/tests/`. Commit `axon/proptest-regressions/` entries if generated.

## Architectural Traces

Three end-to-end flows show how `PeerDirectory`, `ConnectionManager`, and `RequestBroker` coordinate under concurrency:

### 1. Enroll or revoke a peer
- **Owners:** `PeerDirectory` (`axon/src/peer_directory/mod.rs`) owns trust state and atomic `peers.json` persistence; `ConnectionManager` (`axon/src/transport/quic_transport.rs`) owns paired revocation teardown.
- **Flow:** `daemon/event_loop.rs` routes `add_peer`/`remove_peer` onto one bounded FIFO worker (`daemon/commands/enrollment.rs`) while deferring pipelined commands from that same client so unrelated clients never stall on disk I/O. `PeerDirectory::commit_persistent` holds `save_lock` across snapshot -> lock-free `PeerStore::save` -> delta apply -> in-place `PinningSnapshotHandle::replace` inside a tracked detached worker (cancellation-shielded). Revocation runs exclusively through `ConnectionManager::revoke_peer` on a tracked detached task: commit trust removal first, then `close_peer` (advance per-peer enrollment epoch -> cancel dial token -> close slot). Shutdown drains accepted edits and pending saves before releasing `daemon.pid`.
- **Key tests:** `peer_directory/interleaving_tests.rs`, `transport/quic_transport_tests/send_semantics.rs::cancelled_revoke_still_tears_down_transport`, `daemon/persistence_scheduling_tests.rs`.

### 2. Send, retry, and reply
- **Owners:** `ConnectionManager` (`axon/src/transport/quic_transport.rs`) owns the whole-exchange deadline and slot retirement; `RequestBroker` (`axon/src/request_broker/mod.rs`) owns the single handler lease, pending map, and tombstones.
- **Flow:** `event_loop.rs` acquires an unwind-safe `send_budget` `Semaphore` permit and spawns `daemon/commands/send.rs`. `ConnectionManager::send_to_with_instance` encodes the frame before touching any slot and enforces one `Instant` deadline across dial lock, DNS resolution, QUIC handshake, stream open, write, and response read; on failure it retires only the failing connection (`retire_if_current_connection`) and retries at most once when at-most-once safety permits (never retrying an ambiguous fire-and-forget `message`). On the receiver, `BrokerState::complete` is the single synchronous transition that removes a pending request, records its tombstone in `CompletedCache`, and notifies the awaiting QUIC stream.
- **Key tests:** `transport/quic_transport_tests/{send_semantics.rs,dial_bounds.rs}`, `request_broker/replay_tests.rs`, `tests/daemon_e2e/timeouts.rs`.

### 3. Serve and discover capabilities
- **Owners:** `RequestBroker` (`axon/src/request_broker/mod.rs`) owns the local published manifest alongside the handler lease; `ManifestCache` (`axon/src/manifest/cache.rs`) caches remote claims keyed by `(AgentId, ConnectionId)`.
- **Flow:** `serve` atomically acquires/refreshes the handler lease and manifest; disconnect clears both immediately. Inbound `describe` is answered directly by the broker before the tombstone cache without waking the handler. `who_can` acquires a `who_can_budget` permit, serializes pulls under `who_can_gate`, sends `describe` via `ConnectionManager::send_to_with_instance`, and inserts/reads `ManifestCache` only when the responding `ConnectionId` matches the peer's currently installed slot. `peers` reads the same `(AgentId, ConnectionId)` entry so reconnects across an unobserved gap never surface stale services.
- **Key tests:** `manifest/cache_tests.rs`, `daemon/commands/capabilities_tests.rs`, `tests/daemon_e2e/capabilities.rs::reconnected_peer_does_not_expose_stale_capabilities_across_unobserved_gap`.
