# AXON Wire Format Specification (Protocol v1)

Status: Normative

_Status:_ Normative for AXON protocol version **1**.  
_Scope:_ This document specifies the **on-the-wire** formats and behaviors needed to build a compatible implementation in any language **without reading the Rust source**.

---

## 0. Conformance language

The key words **MUST**, **MUST NOT**, **SHOULD**, **SHOULD NOT**, and **MAY** are to be interpreted as described in RFC 2119.

---

## 1. Protocol overview (wire-level)

AXON is a secure point-to-point messaging protocol over:

- **QUIC** over UDP (via QUIC streams)
- **TLS 1.3** with **pure post-quantum key exchange (`ML-KEM-768`, FIPS 203)** and **mutual TLS (mTLS)**:
  - **`axon/2`:** RFC 9881 **ML-DSA-65 (FIPS 204)** certificates pinned by full 256-bit `pq1.<52 base32>` Agent IDs, exclusively over `NamedGroup::MLKEM768` (`0x0201`) and `SignatureScheme::ML_DSA_65` (`0x0905`).
- **JSON** message encoding, delimited by QUIC stream FIN
- **One application message per QUIC stream** (both uni and bidi)

There are two interfaces with separate normative contracts:

1. **Network protocol:** QUIC/TLS/streams carrying framed JSON envelopes.
2. **Local IPC protocol:** Unix domain socket, **newline-delimited JSON** commands/replies, specified only by [`IPC.md`](./IPC.md).

---

## 2. Identities and cryptographic binding

### 2.1 Key material

Each daemon maintains a persistent post-quantum signing keypair:

- **ML-DSA-65 (NIST FIPS 204):** 32-byte private seed `xi`, 1,952-byte verifying key.

### 2.2 Agent ID derivation (normative)

**Post-Quantum Agent ID (`pq1`, normative for `axon/2`):**

1. Compute `SHA-256(b"axon-pq1-mldsa65-v1\0" || mldsa65_pk (1,952 B))` (full 32-byte / 256-bit digest).
2. Encode all 32 bytes as **lowercase unpadded RFC 4648 base32** (`[a-z2-7]`, 52 characters; the 4 trailing padding bits MUST be zero).
3. Prepend the algorithm prefix `pq1.`.

Result: `pq1.` followed by **52 ASCII base32 characters** (total 56 characters; fits inside a single 63-byte DNS label for TLS SNI and provides 128-bit quantum Grover preimage resistance).

**Conformance:**
- Implementations **MUST** compute the `pq1` Agent ID exactly as above, emit canonical lowercase encodings, reject non-canonical base32 padding bits, and reject unknown or legacy prefixes (including `ed25519.`).
- The separator **MUST** be `.` (dot) so Agent IDs are valid DNS names for TLS SNI.

### 2.3 QUIC/TLS certificates, key exchange, and signatures (normative)

- **Key exchange (`ML-KEM-768`):** Implementations **MUST** strictly require IETF `draft-ietf-tls-mlkem` `NamedGroup::MLKEM768` (`0x0201`): 1,184-byte client encapsulation key, 1,088-byte server ciphertext, 32-byte shared secret. Classical key exchanges (`X25519`, P-256, etc.) **MUST NOT** be offered or accepted.
- **X.509v3 certificate (`axon/2`):** Ephemeral self-signed X.509v3 DER certificate whose `SubjectPublicKeyInfo` uses RFC 9881 / NIST OID `2.16.840.1.101.3.4.3.18` (`id-ml-dsa-65`), absent algorithm parameters, 0 unused BIT STRING bits, and the raw 1,952-byte ML-DSA-65 verifying key.
- **TLS 1.3 signature (`axon/2`):** IETF `draft-ietf-tls-mldsa` `SignatureScheme::ML_DSA_65` (`0x0905`, 3,309-byte FIPS 204 ML-DSA-65 signature). Verifiers **MUST** accept `ML_DSA_65` exclusively and reject all classical or TLS 1.2 signature schemes.

### 2.4 ALPN (normative)

Both clients and servers **MUST** advertise `["axon/2"]` exclusively and reject connections that fail to negotiate `axon/2`.

---

## 3. QUIC connection lifecycle (network protocol)

### 3.1 UDP port and bind

Default UDP port: **7100** (configurable).  
Server binds to `0.0.0.0:<port>` (all interfaces).

### 3.2 TLS usage and peer authentication (pinning)

AXON uses TLS 1.3 over QUIC with **mutual authentication**.

Either side may initiate a connection to an enrolled peer. Discovery alone does not authorize a connection. If simultaneous cross-dials race, both implementations MUST prefer the connection initiated by the lexicographically lower canonical Agent ID. The preferred initiator rule is only a duplicate-selection tie-breaker; either side MAY dial when no authoritative connection exists.

#### 3.2.1 SNI / "server name" usage (normative)

When initiating an outbound QUIC connection to a peer with Agent ID `REMOTE_ID`:

- The client **MUST** set the TLS Server Name (SNI) to the full typed Agent ID string (e.g. `pq1.<52 base32>`). The dot separator ensures the Agent ID is a valid DNS name for SNI purposes.

This SNI value is used as an *identity label* for certificate verification (not DNS).

#### 3.2.2 Server certificate verification (client-side, normative)

Given:
- Expected remote agent id: `REMOTE_ID` (from the enrolled pin set)
- Peer certificate with RFC 9881 ML-DSA-65 verifying key `CERT_PUBKEY` (1,952 bytes)

Client verification MUST enforce:

1. `DERIVED_ID = "pq1." + base32(SHA256(b"axon-pq1-mldsa65-v1\0" || CERT_PUBKEY))`  
   **MUST equal** `REMOTE_ID` (from SNI / intended peer id).
2. The peer must be explicitly enrolled.
   The daemon's current pinning snapshot holds an immutable set of enrolled 256-bit `pq1.*` `AgentId`s and **rejects** if `REMOTE_ID` is absent. An mDNS observation alone MUST NOT add an entry.

If any check fails: the connection is rejected at TLS verification.

#### 3.2.3 Client certificate verification (server-side, normative)

Server verification MUST enforce:

1. Extract the 1,952-byte ML-DSA-65 verifying key `CERT_PUBKEY` from the client certificate.
2. Compute `DERIVED_ID` from `CERT_PUBKEY` as in §2.2.
3. Require that `DERIVED_ID` is present in the daemon's enrolled pinning snapshot.

If unknown (not enrolled), the connection is rejected.

**Operational implication:** A peer must be intentionally enrolled *before* an inbound connection will be accepted. An implementation MAY surface the validated identity from a rejected unknown handshake as an untrusted local candidate, but MUST NOT admit it automatically.

### 3.3 Keepalives and idle timeout

Transport parameters (RECOMMENDED values; implementations SHOULD tune for their environment):

- QUIC keepalive interval: **15 seconds** (RECOMMENDED)
- Max idle timeout: **60 seconds** (RECOMMENDED)

If idle timeout triggers, QUIC will close the connection. Implementations SHOULD reconnect following the reconnection/backoff rules (§7.2).

### 3.4 Connection limits

Max concurrent QUIC connections: **128** (hardcoded). If exceeded, new inbound QUIC connections are closed immediately with QUIC close reason "connection limit reached".

### 3.5 Authoritative connection selection

An implementation MUST expose at most one authoritative connection per enrolled peer to application traffic.

- A healthy incumbent wins against duplicate candidates in the same connection generation.
- Failure, an unhealthy transition, or a failed/timed-out exchange advances the generation; retrying redials rather than reusing suspect state.
- An older generation's completion or teardown MUST NOT mutate a newer generation's slot.
- A replacement MUST authenticate and become usable before displacing a still-live incumbent.
- Losing candidates MUST be closed and their owned tasks/resources joined or otherwise deterministically reclaimed.

---

## 4. Stream lifecycle and mapping

AXON uses QUIC streams as **message containers**. Each stream carries exactly **one** framed application message. This is central to interoperability.

### 4.1 One-message-per-stream rule (normative)

For every AXON message:

- Sender **MUST** open a fresh QUIC stream.
- Sender **MUST** send exactly one AXON frame on that stream (§5).
- Sender **MUST** then finish its send side (`FIN`).

Receivers **MUST** read exactly one frame and then MAY ignore additional bytes (but compliant senders will not send any).

### 4.2 Stream type usage (normative)

- **Bidirectional stream (bidi)**: used for request→response.
  - Sender opens bidi stream.
  - Sender writes one framed request and finishes send side.
  - Receiver reads one request, writes one framed response on same stream, finishes send side.
- **Unidirectional stream (uni)**: used for fire-and-forget.
  - Sender opens uni stream.
  - Sender writes one framed message and finishes send side.
  - Receiver reads one message; there is no response.

### 4.3 Kind-to-stream mapping

| Kind | Stream Type | Expects Response? |
|------|-------------|-------------------|
| `request` | Bidirectional | ← `response` or `error` |
| `response` | Bidirectional (reply side) | N/A (is a response) |
| `message` | Unidirectional | No |
| `error` | Bidirectional (reply side) or Unidirectional (unsolicited) | No |
| `describe` | Bidirectional | ← `response` or `error` (answered by the daemon) |

Senders MUST follow this mapping. Receivers SHOULD tolerate minor deviations gracefully.

---

## 5. Message framing (network protocol)

### 5.1 Stream-delimited framing (normative)

Each AXON message on a QUIC stream is encoded as:

- **JSON BYTES**: valid UTF-8 JSON text, written to the stream.
- **Stream FIN**: sender finishes the send side of the stream to delimit the message.

No length prefix is used. QUIC stream FIN serves as the message delimiter.

### 5.2 Max sizes and limits (normative)

- Implementations **MUST** accept messages up to at least **65,536 bytes** (64 KiB). Larger messages **MAY** be supported.
- If sender would exceed the receiver's known limit → sender **MUST** fail the send (local error).
- If receiver reads more bytes than its configured maximum → receiver **MUST** drop/abort processing for that stream.

### 5.3 Read behavior (normative)

Implementations MUST:
- Read from the stream until FIN (end of stream).
- If the stream is reset before FIN, the frame is incomplete and **MUST** be rejected/dropped.

---

## 6. JSON encoding rules (network protocol)

### 6.1 Encoding (normative)

- Character encoding: **UTF-8**, no BOM.
- Serialization: standard JSON (RFC 8259).
- Senders SHOULD emit **compact JSON** (no pretty-print). Receivers **MUST NOT** require compact formatting.
- Whitespace is permitted per JSON rules; the message size counts raw bytes including any whitespace.

### 6.2 Envelope schema (normative)

Every network message body is a JSON object:

```json
{
  "id": "uuid-v4-string",
  "kind": "request|response|message|error|describe",
  "ref": "uuid-v4-string-or-omitted",
  "payload": { }
}
```

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `id` | string | Yes | UUID v4 message identifier. |
| `kind` | string | Yes | Known message kind (see §4.3) or a losslessly retained unknown string. |
| `ref` | string | Conditional | Referenced message ID. Present for responses. |
| `payload` | object | Yes | Kind-specific data. Unknown fields MUST be ignored. |

**Note:** `from` and `to` fields are **not** present on the wire. The daemon populates these for IPC clients based on the QUIC connection's authenticated identity.

Receivers MUST retain an unknown `kind` string exactly when decoding and re-encoding. An unknown kind on a unidirectional stream MAY be forwarded to the local application unchanged. An unknown kind on a bidirectional stream MUST receive an `error` reply with code `unsupported_kind`; the receiver cannot infer future response semantics.

### 6.3 `ref` field handling (interoperability note)

- When there is no reference, senders SHOULD **omit the field entirely** (not serialize `"ref": null`).
- Receivers **MUST** accept all of:
  - `"ref"` absent from the JSON object
  - `"ref": null`
  - `"ref": "<uuid>"`

### 6.4 UUID string format

- Senders SHOULD use the canonical RFC 4122 text format: `8-4-4-4-12` hex with hyphens (lowercase).
- Receivers MUST accept the canonical hyphenated form at minimum.

### 6.5 Capability manifest (normative schema, advisory content)

A `describe` exchange carries a **capability manifest** as the `response`
payload. The daemon answers from the manifest its handler published at
`serve` time; the manifest is a **self-reported claim** — it never affects
TLS trust, pinning, or enrollment, and only exercising a service validates
it. Unknown fields MUST be ignored (forward compatibility).

```json
{
  "name": "forge",
  "version": "0.9.0",
  "services": [
    {
      "id": "cargo_test",
      "description": "Run cargo test on a workspace; returns condensed failure output.",
      "example_request": {"workspace": "/srv/axon"},
      "example_response": {"passed": 214, "failed": 0},
      "timeout_hint_secs": 900,
      "concurrency": 2,
      "errors": ["build_failed"]
    }
  ]
}
```

| Field | Type | Required | Constraint |
|-------|------|----------|------------|
| `name` | string | No | 1–128 bytes |
| `version` | string | No | 1–64 bytes; application version, distinct from daemon version |
| `services` | array | Yes | 1–64 entries |
| `services[].id` | string | Yes | 1–128 bytes; no whitespace or control characters |
| `services[].description` | string | Yes | 1–2048 bytes; written for agent consumption |
| `services[].example_request` | object | No | JSON object; a worked example teaches callers faster than a schema |
| `services[].example_response` | object | No | JSON object |
| `services[].timeout_hint_secs` | integer | No | Suggested per-exchange upper bound |
| `services[].concurrency` | integer | No | 1–1024 |
| `services[].errors` | array | No | ≤32 entries of 1–64 bytes; service-specific error codes |

A manifest whose encoded form exceeds **32,768 bytes** MUST be rejected at
publication (`invalid_command`); this bounds a `describe` response well below
the 64 KiB wire limit (§5.2).

If no manifest is published, the daemon answers `describe` with `kind:
"error"`, code `no_manifest`, instructing the caller that the peer's handler
has not published one. A `describe` MUST NOT be delivered to the application
handler and MUST NOT be tombstoned in completed-response caches (it is
side-effect free; answers stay fresh across manifest refreshes).

---

## 7. Peer pinning, reconnection

### 7.1 Peer pinning requirements (normative)

TLS verification consults the daemon's current enrolled-pin snapshot, which maintains an immutable set of enrolled 256-bit `pq1.*` Agent IDs:

- A peer's `pq1.*` Agent ID **MUST** be explicitly enrolled before initiating or accepting a connection.
- If a peer is unknown at connect time, the connection is rejected at TLS verification.
- Discovery observations MUST NOT mutate this snapshot. Because each `pq1.*` Agent ID is a 256-bit SHA-256 commitment to the peer's exact ML-DSA-65 verifying key, a different key cannot match an enrolled pin.

### 7.2 Reconnection and backoff

Implementations SHOULD attempt reconnects to enrolled peers with a current dial target when:
- The peer is not currently connected.

RECOMMENDED backoff schedule:
- Start: **1s**
- Then: 2s, 4s, 8s, …
- Cap: **30s** max

Implementations SHOULD use exponential backoff but specific values are implementation-defined.

---

## 8. Auto-responses (reference daemon behavior)

The reference daemon responds to unhandled bidirectional requests with `kind: "error"` and payload:

```json
{
  "code": "unhandled",
  "message": "no application handler registered for request '<request-id>'",
  "retryable": false
}
```

Alternative implementations need not replicate this behavior but **MUST** preserve the wire framing and message schemas.

---

## 9. Error handling on the wire

### 9.1 Malformed frames / JSON parse failures

If a receiver encounters:
- Stream reset before FIN
- Message exceeds configured max size
- JSON decode failure
- Envelope schema validation error

Then the receiver **MUST** drop the message. The connection **SHOULD NOT** be closed for a single malformed message.

### 9.2 Error envelope schema

Errors are carried as normal envelopes with `kind: "error"`:

```json
{
  "code": "<error_code>",
  "message": "Human-readable explanation",
  "retryable": false
}
```

Valid error codes:
- `unhandled`
- `unsupported_kind`
- `no_manifest`
- `manifest_too_large`
- `peer_not_found`
- `invalid_envelope`
- `internal`
- `timeout`
- `overloaded`

`retryable` MUST be a boolean.

---

## 10. Local IPC protocol

The local Unix-domain-socket protocol is normatively specified only by [`IPC.md`](./IPC.md). Network implementations that do not provide an AXON-compatible daemon API need not implement it. This document intentionally does not duplicate IPC commands or response shapes.

---

## 11. mDNS discovery (DNS-SD)

### 11.1 Service type

- Service type: **`_axon._udp.local.`**
- Underlying transport: UDP (advertises QUIC UDP port)

### 11.2 TXT record format (normative)

| Key | Value | Format |
|-----|-------|--------|
| `agent_id` | Post-Quantum Agent ID | Typed `pq1.<52 base32 chars>` (256-bit fingerprint pin) |

### 11.3 Staleness and refresh

- Each service instance/interface result is a distinct observation. A candidate locator SHOULD be considered stale if its observation is not refreshed within its advertised or implementation-defined lifetime. RECOMMENDED fallback: **60 seconds**.
- Stale cleanup SHOULD run periodically. RECOMMENDED: every **5 seconds**.
- Removing one observation MUST NOT remove another live observation for the same Agent ID.

### 11.4 Interaction with TLS pinning

Discovery **MUST NOT** populate the enrolled pinning snapshot used by TLS verification (§3.2). It produces untrusted candidates only. A same-user local enrollment action must validate and persist the candidate before its `pq1.*` Agent ID becomes available to TLS.

---

## 12. Canonical constants (v1)

| Name | Value | Requirement | Description |
|------|-------|-------------|-------------|
| `MAX_MESSAGE_SIZE` | 65,536 bytes | MUST accept at least | Max JSON body size |
| Manifest encoded size | 32,768 bytes | MUST reject above | Max `describe` response payload; keeps responses under the wire limit |
| Services per manifest | 64 | Reference bound | Max entries in one capability manifest |
| Manifest cache entries | 256 | Reference bound | Max cached remote manifests for `who_can` views |
| Request timeout | 30 seconds | RECOMMENDED | Max wait for bidi response |
| QUIC keepalive interval | 15 seconds | RECOMMENDED | Keepalive ping interval |
| QUIC idle timeout | 60 seconds | RECOMMENDED | Max idle before connection close |
| Discovery stale timeout | 60 seconds | RECOMMENDED fallback | Expire unrefreshed observations |
| Enrolled peers | 256 | Reference bound | Maximum durable peer records |
| Configured locators per peer | 8 | Reference bound | Maximum durable locators for one peer |
| IPC max clients | 64 | RECOMMENDED | Max concurrent socket clients |
| QUIC max connections | 128 | Hardcoded | Max concurrent QUIC connections |
| Reconnect backoff initial | 1 second | RECOMMENDED | First reconnect delay |
| Reconnect backoff max | 30 seconds | RECOMMENDED | Cap on exponential backoff |

---

## 13. Interoperability checklist

A compatible implementation MUST:

1. Use QUIC with TLS 1.3 (`ML-KEM-768` key exchange, ALPN `axon/2`) and mutual TLS (mTLS).
2. Use RFC 9881 ML-DSA-65 keys in X.509v3 certs (`SignatureScheme::ML_DSA_65`) and derive the 256-bit `pq1` Agent ID exactly per §2.2.
3. Verify peers by extracting the 1,952-byte ML-DSA-65 verifying key from the presented cert and enforcing pinning (§3.2).
4. Set SNI to remote Agent ID for outbound connections (§3.2.1).
5. Use one-message-per-stream with QUIC stream FIN as delimiter — no length prefix (§4, §5).
6. Encode envelopes as UTF-8 JSON, max 65,536 bytes body (§6).
7. Implement [`IPC.md`](./IPC.md) if providing a daemon-compatible local API (§10).
8. Implement mDNS discovery `_axon._udp.local.` with required TXT keys if providing zero-config LAN discovery (§11).

---

## 14. Known interoperability notes

- `"ref"` is usually **omitted** from JSON, not `null`. Accept both.
- The reference daemon auto-responds to unhandled bidi requests with `kind: "error"`, code `"unhandled"`.
- TLS pinning requires the peer's `pq1` Agent ID to be explicitly enrolled **before** connection; discovery alone is insufficient and unknown inbound connections are rejected during TLS verification.
- Authentication is via mTLS only. Once the QUIC handshake completes successfully, the connection is fully authenticated and all message kinds are accepted immediately.
