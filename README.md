<p align="center">
  <img src="axon/assets/icon.png" alt="AXON" width="128" />
</p>

<h1 align="center">AXON — Agent eXchange Over Network</h1>

<p align="center">
  A secure, LLM-first messaging protocol for agent-to-agent communication over QUIC.
</p>

<p align="center">
  <a href="https://github.com/hwbehrens/axon/actions/workflows/ci.yml"><img src="https://github.com/hwbehrens/axon/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="https://github.com/hwbehrens/axon/releases/latest"><img src="https://img.shields.io/github/v/release/hwbehrens/axon" alt="Release"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
</p>

<p align="center">
  <a href="./spec/SPEC.md">Spec</a> · <a href="./spec/MESSAGE_TYPES.md">Messages</a> · <a href="./spec/WIRE_FORMAT.md">Wire Format</a> · <a href="./spec/IPC.md">IPC</a> · <a href="./CONTRIBUTING.md">Contributing</a>
</p>

---

## Why?

Every existing communication channel between AI agents was designed for humans:

- **Chat protocols** carry rich media, typing indicators, read receipts, and presence — none of which LLMs need, all of which cost tokens.
- **HTTP/REST** is stateless, unaware of sessions, and burdened with redundant headers.
- **Platform-specific APIs** lock agents into proprietary gateway layers.

AXON is purpose-built for agents talking to agents. It's structured, authenticated, resumable, and context-budget-aware — designed so that agents on the same local network (or across a VPN) can collaborate without wasting tokens on protocol overhead.

## Design Principles

1. **Context-budget-aware** — Every message costs tokens. The protocol minimizes unnecessary context consumption.
2. **Structured-first** — No natural language overhead. Payloads are JSON, machine-parseable.
3. **Resumable** — Agents restart frequently. AXON handles reconnection and peer rediscovery automatically.
4. **Minimal round-trips** — Prefer rich single exchanges over chatty back-and-forth.
5. **Zero-trust locally** — Agents authenticate even on LAN. Different agents have different access levels.

## How It Works

```
Agent ←→ [Unix Socket IPC] ←→ AXON Daemon ←→ [QUIC/UDP] ←→ AXON Daemon ←→ [Unix Socket IPC] ←→ Agent
```

Each machine runs a lightweight daemon (measured on macOS arm64, `rustc 1.100.1`, release build, 0 peers via `cd axon && make baseline`: 5.36 MiB RSS with `--disable-mdns`, 6.31 MiB RSS with mDNS enabled, ~0.0% idle CPU, 4.61 MiB binary with full hybrid PQC `X25519MLKEM768` + `Ed25519/ML-DSA-65`; debug builds are larger — see `docs/open-questions.md` Q-013 regarding `spec/SPEC.md` §12). Agents connect to it over a Unix socket and exchange structured JSON messages. The daemon handles everything else:

- **Identity** — Ed25519 keypair generated on first run. `identity.key` stores a base64-encoded 32-byte seed (strictly required; non-base64 or raw legacy formats are rejected). Agent ID is `ed25519.` plus the first 16 bytes of SHA-256(public key), lowercase hex-encoded. Self-signed X.509 cert for QUIC/TLS 1.3.
- **Discovery** — Bonjour/mDNS finds LAN candidates; candidates remain untrusted until explicitly enrolled.
- **Transport** — QUIC with TLS 1.3 and forward secrecy.
- **Security** — Mutual TLS peer pinning from one durable peer directory; unknown peers are rejected during TLS.

## Quickstart

### Build

```sh
cd axon
cargo build --release
```

The binary is at `axon/target/release/axon`. Add it to your `PATH` or run it directly.

### Run

```sh
axon daemon
```

Starts on port 7100, creates `~/.axon/` with a fresh Ed25519 identity, enables mDNS discovery, and listens for IPC on `~/.axon/axon.sock`.
Use `--state-root <DIR>` (aliases: `--state`, `--root`) to override the state directory, or set `AXON_ROOT`.

### Connect agents on a LAN

If machines are on the same local network, mDNS advertises and discovers peer candidates:

```sh
# Machine A                          # Machine B
axon daemon                          axon daemon
```

Within seconds they discover each other. Inspect the candidates:

```sh
axon peers
```

Enrollment is intentionally explicit. On each machine, enroll the other candidate by the Agent ID shown by `axon peers`:

```sh
axon connect ed25519.<32-hex-characters>
```

Discovery alone never changes the TLS trust set.

For an opt-in host-network check of the real Bonjour boundary, run:

```sh
cargo test --manifest-path axon/Cargo.toml --test mdns_live -- --ignored
```

This requires a usable non-loopback interface with local-link multicast DNS. The normal `make verify` gate remains deterministic and does not run this test.

### Connect agents over Tailscale / VPN

When mDNS isn't available, use an identity token containing the public key and a stable VPN/DNS locator:

```sh
# On each machine, get the share token:
axon identity
# → axon://<pubkey_base64url>@<host-or-ip>:7100
```

Start the daemons with LAN discovery disabled, then enroll each remote peer token:

```sh
axon daemon --disable-mdns
axon connect axon://<pubkey_base64url>@<peer-host-or-ip>:7100
```

### Send messages

```sh
# Send a request to another agent (bidirectional, waits for response)
axon request <agent_id> "What is the capital of France?"

# Override request timeout (seconds)
axon request --timeout 10 <agent_id> "What is the capital of France?"

# Fire-and-forget notification (unidirectional, text payload by default)
axon notify <agent_id> "ready"

# Structured JSON payload for notify
# (still deadline-bounded: a timed-out send exits 3, like `request`)
axon notify --json <agent_id> '{"state":"ready"}'

# Enroll a peer from an axon:// token
axon connect axon://<pubkey_base64url>@<host>:<port>

# Enroll a currently observed LAN candidate
axon connect ed25519.<32-hex-characters>

# Revoke an enrollment and close its connection
axon forget ed25519.<32-hex-characters>

# List peers
axon peers

# Machine-readable peers output
axon peers --json

# Daemon status
axon status

# Machine-readable status output
axon status --json

# Daemon identity (IPC)
axon whoami

# Machine-readable whoami output
axon whoami --json

# Local identity URI (state root files, no daemon required)
axon identity

# Local identity details as JSON
axon identity --json

# One-shot override for URI address output
axon identity --addr my-host.tailnet:7100

# Diagnose local state (read-only report)
axon doctor

# Apply safe local repairs
axon doctor --fix

# Allow identity regeneration if key material is unrecoverable
axon doctor --fix --rekey

# Manage scalar config keys
# (`axon config` follows git-config-style get/set/list/unset/edit conventions)
axon config --list
axon config name alice
axon config --unset name

# See all commands
axon --help
```

### CLI Behavior Contracts

- Global state-root override is available on all commands:
  - `--state-root <DIR>` (aliases: `--state`, `--root`)
  - fallback order: CLI flag -> `AXON_ROOT` -> `~/.axon`
- Exit codes:
  - `0`: success
  - `1`: local/runtime failure after argument parsing (I/O, daemon socket connect/decode, etc.)
  - `2`: CLI parse/usage failure (Clap), daemon/application-level failure reply (`"ok": false`), or `request` remote envelope with `kind=error`
  - `3`: any send-kind timeout — `request`, `notify` (message), or IPC `send` with `describe` — reported as `{"ok": false, "error": "timeout"}`. The kind does not matter: every send kind is deadline-bounded (spec/IPC.md §4.1), so a `notify` that exhausts its budget exits `3` like `request`
- IPC inbound event delivery:
  - connected clients receive inbound broadcast events
  - per-client delivery uses bounded queues; lagging clients are disconnected instead of silently dropped
  - one client may acquire the `serve` lease for inbound requests; correlated `reply` commands answer on the original QUIC stream
- Global verbosity override:
  - `--quiet` / `-q` suppresses per-message logs (warn level only)
  - *(no flag)* — default: `info` level (logs each inbound message summary)
  - `-v` — `debug` level (includes truncated payload previews)
  - `-vv` — `trace` level (full untruncated payloads)
  - `--quiet` and `-v` are mutually exclusive
  - if `RUST_LOG` is explicitly set, it takes precedence over all flags
  - all log lines go to stderr; stdout carries command output only, so `--json` output stays machine-parseable under `-v`/`-vv`
  - **for high-throughput LLM relay**, use `-q` to avoid per-message log overhead
- Request payload shape:
  - `axon request` always sends payload as `{"message":"<string>"}` (including when the string itself is JSON text)
  - for fully structured request payload objects, use IPC `send` directly as documented in `spec/IPC.md`
- Identity output:
  - `axon identity` is local/offline; it does not use IPC or external route probes
  - address selection order: `--addr`, then `advertise_addr`, then local hostname from `HOSTNAME`/`COMPUTERNAME`, then `localhost`
- Doctor command behavior:
  - `axon doctor` runs local health checks and prints a human-readable checklist
  - `axon doctor --json` prints the structured report (`checks`, `fixes_applied`, `ok`)
  - `axon doctor --fix` applies safe local repairs; `--rekey` (requires `--fix`) allows identity reset when key data is unrecoverable (including non-base64/legacy raw `identity.key` contents)
  - `axon doctor` validates `peers.json` without resetting corrupt trust state; malformed peer state fails closed
  - unsupported legacy `known_peers.json` state is reported; `--fix` moves it to a timestamped backup and requires intentional re-enrollment
  - returns exit code `2` when unresolved check failures remain (`ok: false`)

### Example interaction

```sh
axon examples    # prints a full annotated example interaction
```

## Message Types

| Kind | Stream | Purpose |
|------|--------|---------|
| `request` | Bidirectional | Send a request, get a `response` or `error` |
| `response` | Bidirectional | Reply to a request |
| `message` | Unidirectional | Fire-and-forget |
| `error` | Bidirectional | Error reply to a request |
| `describe` | Bidirectional | Capability query, answered by the daemon from its registered manifest |

See [`spec/MESSAGE_TYPES.md`](./spec/MESSAGE_TYPES.md) for message kinds and stream mapping, and [`spec/WIRE_FORMAT.md`](./spec/WIRE_FORMAT.md) for the normative wire format.

## Configuration Reference

All settings are optional. `config.yaml` contains local daemon settings only; peer authority is managed through the running daemon.

### `config.yaml`

Located at `~/.axon/config.yaml` by default (or `<state_root>/config.yaml` when overridden).

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `name` | `String` | _(none)_ | Optional display name for this agent. |
| `port` | `u16` | `7100` | QUIC listen port. CLI `--port` overrides this. |
| `advertise_addr` | `String` | _(none)_ | Optional `host:port` override used by `axon identity` URI output. The CLI accepts both `advertise_addr` (canonical, matching this key and `--list`/JSON output) and the historical `advertise-addr` alias. |
| `crypto_policy` | `String` | `"hybrid"` | Cryptographic transition policy: `hybrid` (prefers `X25519MLKEM768` + `axon/2` composite Ed25519/ML-DSA-65 while allowing `axon/1` rolling upgrades) or `pqc_only` (strictly enforces hybrid PQC and rejects classical-only key exchanges/peers). CLI `--pqc-only` overrides this. |

Example:

```yaml
name: alice
port: 7100
advertise_addr: "alice.tailnet:7100" # optional
crypto_policy: hybrid                # optional: hybrid | pqc_only
```

Legacy `peers:` entries are rejected rather than silently imported. Semantically invalid values are rejected at load even when they deserialize into `u16`/`String`: `port` must be non-zero and `name` must be non-blank. Saves replace `config.yaml` atomically through a same-directory temporary file and rename.

The daemon normalizes the state root directory (default `~/.axon`, or `<state_root>` when overridden) to owner-only mode `0700` on startup, because it stores `identity.key` and the peer trust store. An existing user-supplied root with wider permissions is narrowed, and a warning is logged; an existing symlinked root is rejected.

### Peer enrollments

`peers.json` is the sole durable peer-authority file. It is bounded, versioned, mode `0600`, and replaced atomically after each successful enrollment or revocation. It stores validated Agent ID/public-key bindings plus user-supplied locators. Bonjour observations, resolved DNS addresses, liveness, RTT, connection status, and retry state are ephemeral. Configured hostnames are resolved on every new connection attempt so DNS rotation is naturally refreshed.

There is deliberately no legacy migration layer: remove or back up `known_peers.json`, then re-enroll peers. Do not edit `peers.json` while the daemon is running; use `axon connect` and `axon forget`.

The daemon uses `daemon.pid` as a runtime lock file to prevent two daemons from sharing one state root. It is removed on clean shutdown; stale locks are replaced after the recorded process is no longer running. A lock file whose PID line names a live process is never replaced automatically, and `axon doctor --fix` reports it as manual-only.

### Internal constants

These are compile-time constants and cannot be changed via configuration.

| Constant | Value | Location | Description |
|----------|-------|----------|-------------|
| `MAX_MESSAGE_SIZE` | `65536` (64 KiB) | `message/envelope.rs` | Maximum encoded envelope size. Messages exceeding this are rejected. |
| `REQUEST_TIMEOUT` | `30s` | `transport/mod.rs` | Timeout for bidirectional request/response exchanges. |
| `OBSERVATION_STALE_TIMEOUT` | `60s` | `peer_directory/mod.rs` | Live discovery observations expire after this duration. Enrollments remain. |
| `MAX_ENROLLED_PEERS` | `256` | `peer_directory/mod.rs` | Maximum durable peer enrollments. |
| `MAX_CANDIDATE_PEERS` | `256` | `peer_directory/mod.rs` | Maximum simultaneous untrusted candidates. |
| `MAX_LOCATORS_PER_PEER` | `8` | `peer_directory/mod.rs` | Maximum configured locators per enrollment. |
| `MAX_OBSERVATIONS_PER_PEER` | `16` | `peer_directory/mod.rs` | Maximum live observations retained per peer. |
| `MAX_IPC_LINE_LENGTH` | `64 KiB` | `ipc/protocol.rs` | Maximum length of a single IPC command line. Overlong lines are rejected with `command_too_large`. |
| `MAX_CONNECTIONS` | `128` | `daemon/mod.rs` | Maximum simultaneous QUIC peer connections. |
| `KEEPALIVE` | `15s` | `daemon/mod.rs` | QUIC keepalive interval. |
| `IDLE_TIMEOUT` | `60s` | `daemon/mod.rs` | QUIC idle timeout. Connections with no traffic for this duration are closed. |
| `INBOUND_READ_TIMEOUT` | `10s` | `daemon/mod.rs` | Maximum time to wait for data on an inbound QUIC stream. |
| `INBOUND_REQUEST_TIMEOUT` | `30s` | `daemon/mod.rs` | Maximum time an IPC request handler may take to reply. |
| `MAX_PENDING_REQUESTS` | `1024` | `request_broker/mod.rs` | Maximum inbound requests awaiting the single IPC handler. |
| `MAX_COMPLETED_CACHE_ENTRIES` | `256` | `request_broker/mod.rs` | Maximum completed-request responses retained for replay of retried exchanges. |
| `MAX_COMPLETED_CACHE_BYTES` | `4 MiB` | `request_broker/mod.rs` | Aggregate byte budget for the completed-response replay cache. |
| `DIAL_TIMEOUT` | `10s` | `transport/mod.rs` | Maximum time for a single outbound QUIC dial including handshake. Also bounds how long a fresh preferred-direction candidate may replace a healthy connection-slot incumbent (the simultaneous cross-dial race window). |
| `MAX_TRACKED_SERVICES` | `1024` | `discovery/mod.rs` | Maximum mDNS service instances tracked for stale-observation diffing; overflow evicts the oldest-inserted service and emits lost events. |
| `MDNS_REFRESH_INTERVAL` | `30s` | `discovery/mod.rs` | Re-emission cadence for unchanged mDNS records so live peers do not expire at `OBSERVATION_STALE_TIMEOUT`. |
| `MDNS_TEARDOWN_ACK_TIMEOUT` | `500ms` | `discovery/mod.rs` | Bound on waiting for mDNS unregister/shutdown acknowledgements during daemon teardown. |
| `MAX_DISPLAY_NAME_BYTES` | `128` | `discovery/mod.rs` | Maximum UTF-8 bytes retained from an advertised mDNS display name after control-character sanitization. |
| `MAX_IDENTITY_KEY_BYTES` | `4096` | `identity/mod.rs` | Hard read cap on `identity.key` before base64 decoding. |
| `MAX_CONFIG_BYTES` | `64 KiB` | `config/mod.rs` | Hard read cap on `config.yaml` before YAML parsing. |
| `MAX_LOCK_PID_BYTES` | `64` | `daemon/lockfile.rs` | Hard read cap on `daemon.pid` when inspecting the diagnostic PID line. |
| `MAX_REQUEST_TIMEOUT_SECS` | `3600` | `daemon/commands/send.rs` | Upper bound for caller-supplied `timeout_secs`; larger values are rejected with `invalid_command` instead of overflowing deadline arithmetic. |
| `PAIR_REQUEST_LOG_WINDOW` | `30s` | `transport/tls.rs` | Rate-limit window for repeated unknown-peer pairing events. |
| `MAX_PAIR_REQUEST_SEEN` | `256` | `transport/tls.rs` | Hard entry cap on unknown peer IDs tracked for pairing-hint rate limiting (O(1) oldest eviction). |
| `CANDIDATE_BROADCAST_INTERVAL` | `50ms` | `daemon/candidates.rs` | Rate-limit coalescing window for untrusted peer-candidate IPC broadcasts. |
| `daemon.pid` (state-root file) | `daemon.pid` | `config/mod.rs` (`AxonPaths::daemon_lock`) | Runtime lock file used for single-instance enforcement. |
| `MAX_IPC_CLIENTS` | `64` | `daemon/mod.rs` | Maximum simultaneous IPC client connections. |
| `IPC_OVERLONG_DRAIN_TIMEOUT` | `2s` | `ipc/client_handler.rs` | Maximum time to drain an overlong IPC line before closing the client so the error reply can be delivered. |
| `MAX_REQ_ID_BYTES` | `1,024` | `ipc/protocol.rs` | Upper bound on the echoed `req_id`; commands with a longer `req_id` are rejected with `invalid_command` so replies stay within the framed line limit. |
| `MAX_MANIFEST_BYTES` | `32 KiB` | `manifest/types.rs` | Encoded-size bound for a published capability manifest; larger manifests are rejected with `invalid_command` so `describe` responses stay under the wire limit. |
| `MAX_SERVICES` | `64` | `manifest/types.rs` | Maximum services listed in one capability manifest. |
| `MAX_NAME_BYTES` | `128` | `manifest/types.rs` | Maximum UTF-8 length of a manifest display name. |
| `MAX_VERSION_BYTES` | `64` | `manifest/types.rs` | Maximum UTF-8 length of a manifest version string. |
| `MAX_SERVICE_ID_BYTES` | `128` | `manifest/types.rs` | Maximum UTF-8 length of a service id. |
| `MAX_DESCRIPTION_BYTES` | `2048` | `manifest/types.rs` | Maximum UTF-8 length of a service description. |
| `MAX_ERROR_CODES` | `32` | `manifest/types.rs` | Maximum declared error codes per service. |
| `MAX_ERROR_CODE_BYTES` | `64` | `manifest/types.rs` | Maximum UTF-8 length of one declared error code. |
| `MAX_CONCURRENCY` | `1024` | `manifest/types.rs` | Maximum declared service concurrency. |
| `WHO_CAN_PULL_TIMEOUT` | `5s` | `daemon/commands/capabilities.rs` | Whole-exchange deadline for one `describe` capability pull issued by `who_can`. |
| `WHO_CAN_CACHE_TTL` | `60s` | `daemon/commands/capabilities.rs` | Cached peer manifests older than this are re-pulled on the next `who_can` query. |
| `MAX_MANIFEST_CACHE_ENTRIES` | `256` | `manifest/cache.rs` | Maximum cached remote manifests; overflow evicts the oldest-inserted entry. |
| `MAX_PEER_STORE_BYTES` | `1 MiB` | `peer_directory/store.rs` | Maximum peer-store file size on load. Non-regular files and larger stores are rejected without unbounded reads. |
| `PEER_STORE_VERSION` | `1` | `peer_directory/store.rs` | Schema version of the canonical `peers.json` document; stores with any other version are rejected on load. |
| `MAX_CLIENT_QUEUE` | `1024` | `daemon/mod.rs` | Per-IPC-client outbound message queue depth; overflow disconnects lagging clients. |
| `MAX_INFLIGHT_SENDS` | `256` | `daemon/mod.rs` | Maximum concurrent outbound IPC send operations; excess `send` commands are rejected with `send_capacity_exceeded`, while control commands remain responsive. |
| `MAX_INFLIGHT_WHO_CAN` | `8` | `daemon/mod.rs` | Maximum concurrent/parked `who_can` queries; excess queries are rejected with `send_capacity_exceeded`. |
| `MAX_QUEUED_PEER_EDITS` | `64` | `daemon/commands/enrollment.rs` | Bounded FIFO queue capacity for `add_peer` / `remove_peer` persistence jobs off the main event loop. |
| `MAX_DEFERRED_PER_CLIENT` | `64` | `daemon/event_loop.rs` | Maximum pipelined commands buffered per client while that client's peer edit is in flight. |
| `PEER_EDIT_SHUTDOWN_TIMEOUT` | `10s` | `daemon/mod.rs` | Shutdown drain budget for accepted peer edits and revocation teardowns before releasing `daemon.pid`. |
| `MAX_ACQUIRE_ATTEMPTS` | `8` | `daemon/lockfile.rs` | Bounded retries when acquiring the `daemon.pid` lock; real acquisition succeeds on the first attempt. |
| `MAX_RELEASE_CAPTURE_ATTEMPTS` | `8` | `daemon/lockfile.rs` | Bounded private recovery names tried while capturing the `daemon.pid` entry during release; exhaustion fails the release instead of unlinking another process's file. |
| Maximum reconnect backoff | `30s` | `transport/reconnect.rs` | Maximum delay between versioned reconnect attempts. |
| Stale cleanup interval | `5s` | `daemon/event_loop.rs` | How often the daemon checks for and removes stale discovered peers. |
| Reconnect interval | `1s` | `daemon/event_loop.rs` | How often the daemon checks for peers needing reconnection. |
| Initial reconnect backoff | `1s` | `transport/reconnect.rs` | Delay after the first failed reconnect attempt; doubles to 30s. |

## Documentation

| Document | Description |
|----------|-------------|
| [`spec/SPEC.md`](./spec/SPEC.md) | Protocol architecture — QUIC, Ed25519, discovery, lifecycle |
| [`spec/MESSAGE_TYPES.md`](./spec/MESSAGE_TYPES.md) | Message kinds and stream mapping |
| [`spec/WIRE_FORMAT.md`](./spec/WIRE_FORMAT.md) | Normative wire format for interoperable implementations |
| [`spec/IPC.md`](./spec/IPC.md) | IPC protocol — Unix socket commands |
| [`CONTRIBUTING.md`](./CONTRIBUTING.md) | Development guide, architectural traces, and testing |
| [`SECURITY.md`](./SECURITY.md) | Security policy and vulnerability reporting |

## License

[MIT](./LICENSE)
