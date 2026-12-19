# AXON — Agent eXchange Over Network

Rust QUIC-based local agent-to-agent messaging daemon and CLI with post-quantum ML-DSA-65 / ML-KEM-768 identity and mTLS, mDNS candidate discovery, and Unix socket IPC.

## Authority

`spec/` (`SPEC.md`, `MESSAGE_TYPES.md`, `WIRE_FORMAT.md`, `IPC.md`) is authoritative. If the implementation disagrees with a spec, the spec wins; stop and clarify rather than silently choosing an interpretation, and record unresolved ambiguities in `docs/open-questions.md`.

## Architecture & Ownership

```
Client (CLI / Agent) ←→ [Unix Socket IPC] ←→ AXON Daemon ←→ [QUIC/UDP] ←→ AXON Daemon ←→ [Unix Socket IPC] ←→ Client
```

The Rust crate lives in `axon/`. Binary-only CLI and `doctor` code lives under `axon/src/app/` (never imported by library modules). Three core owners hold all mutable runtime state — do not introduce parallel representations:

- **`PeerDirectory`** (`axon/src/peer_directory/`) — sole logical owner of enrolled identities, configured locators, live mDNS observations, atomic `peers.json` persistence, and derived immutable TLS pinning snapshots.
- **`ConnectionManager`** (`axon/src/transport/`) — sole owner of QUIC connections, generation-checked per-peer slots with monotonic `ConnectionId`s, cross-dial convergence, reconnect backoff, and caller-detached `revoke_peer`.
- **`RequestBroker`** (`axon/src/request_broker/`) — sole owner of the single connection-bound IPC handler lease, published local capability manifest, peer-scoped request correlation, and completion tombstones.

Subsystem-specific concurrency and dependency invariants are documented in `//!` module doc comments at the top of each owning module (notably `discovery/mod.rs`, `peer_directory/mod.rs`, `transport/mod.rs`, `ipc/mod.rs`, `manifest/mod.rs`, and `daemon/mod.rs`). End-to-end cross-owner flows live in [`CONTRIBUTING.md`](./CONTRIBUTING.md#architectural-traces).

## Load-Bearing Invariants

- **Agent ID derivation:** `pq1.<52 lowercase base32>` commits to full 256-bit `SHA-256("axon-pq1-mldsa65-v1\0" || mldsa65_pk)` (128-bit quantum preimage resistance). Authenticated peer identity always comes from the verified TLS certificate, never wire claims.
- **Pure PQC mTLS (`axon/2`):** Every QUIC connection strictly requires `ML-KEM-768` (`0x0201`, FIPS 203) key exchange and RFC 9881 `ML-DSA-65` (`0x0905`, FIPS 204) mutual TLS 1.3 authentication backed natively by `aws-lc-rs`, with no classical fallback or `axon/1` compatibility layer.
- **Intentional peer pinning:** mDNS creates untrusted candidates only; explicit IPC enrollment (`add_peer`) is the sole path into TLS pinning. Revocation persists `peers.json` before transport teardown via `ConnectionManager::revoke_peer`.
- **Locator conflicts fail closed:** conflicting observations are quarantined and never dialed; address reuse never evicts a trusted identity.
- **Connection generations & capabilities:** each peer has one active QUIC slot; losers are closed, stale attempt/teardown outcomes cannot clear a newer generation, and remote `ManifestCache` entries are scoped to `(AgentId, ConnectionId)`.
- **Messages:** five known v1 kinds (`request`, `response`, `message`, `error`, `describe`); unknown kind strings are retained losslessly. `describe` is answered directly by `RequestBroker` from the manifest published at `serve` time.
- **Co-changes:** update the Configuration Reference tables in `README.md` when changing `config.yaml` settings or internal constants; add a fuzz target in `axon/fuzz/fuzz_targets/` for any new untrusted deserialization entrypoint; record major architectural decisions in `docs/decision-log.md`.

## Commands

Run from `axon/`:

```sh
cd axon
make check        # fast typecheck
make test-unit    # quick lib unit tests
make verify       # cargo fmt + clippy (--all-targets --all-features -D warnings) + full test suite
make baseline     # reproducible release binary size, idle RSS, and CPU measurement
```

## Key References

- [`spec/`](./spec/) — normative protocol, wire format, message types, and IPC specs
- [`CONTRIBUTING.md`](./CONTRIBUTING.md) — cross-owner traces, layout, and testing workflow
- [`docs/decision-log.md`](./docs/decision-log.md) — prior architectural decisions (check before proposing alternatives)
- [`docs/open-questions.md`](./docs/open-questions.md) — unresolved protocol/product ambiguities
