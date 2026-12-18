# AGENTS.md (daemon)

This file applies to daemon orchestration code in `axon/src/daemon/`.

## Priorities

Reliability > correctness > simplicity. The daemon is a lightweight router — no protocol logic here.

## File responsibilities

- `mod.rs`: Composition, resource bounds, normative startup ordering (DEC-027), and bounded shutdown drain (peer edits -> transport -> tasks -> IPC -> lockfile).
- `event_loop.rs`: Main `tokio::select!` loop, single exhaustive typed `IpcCommand` scheduling switch, unified `Semaphore` permits (`send`, `who_can`), and per-client deferral for commands pipelined behind an active peer edit.
- `commands/`: Typed command handlers — `send.rs` (outbound send + timeout mapping), `peers.rs` (`peers`/`status`/`whoami`), `enrollment.rs` (`add_peer`/`remove_peer` + bounded FIFO persistence worker), `capabilities.rs` (`who_can` derived view).
- `candidates.rs`: Discovery/handshake candidate observation and rate-limited broadcast coalescing.
- `handler_lifecycle.rs`: Inbound request-handler delivery classification and lag reconciliation.
- `lockfile.rs`: `DaemonLock` single-instance lockfile and shared Unix `flock`/PID/inode primitives reused by `app/doctor`.

## Guardrails

- Do not embed protocol logic (message routing rules, envelope validation) in the daemon — that belongs in `transport/` or `message/`.
- Maintain bounded resource usage; all constants changes require README.md update.
- The daemon coordinates owners; peer truth belongs to `PeerDirectory`, request state to `RequestBroker`, and connection/reconnect state to `ConnectionManager`.
- All IPC scheduling policy belongs in `event_loop.rs`'s single `match` on `IpcCommand`; never add parallel string-dispatch paths.
- Persistent peer edits run on the single bounded FIFO worker (`commands/enrollment.rs`) and drain before releasing `daemon.pid` on shutdown.

## Test targets

- Unit: `tests.rs`, `persistence_scheduling_tests.rs`, `lockfile_tests.rs`, `commands/send_tests.rs`, `commands/capabilities_tests.rs`
- E2E: `axon/tests/daemon_lifecycle.rs`, `axon/tests/daemon_e2e/`
- Integration: `axon/tests/integration.rs`
