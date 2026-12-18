use std::fmt::{self, Write as _};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest as sha256};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use serde_json::value::RawValue;
use uuid::Uuid;

/// AXON message kind — determines stream mapping.
///
/// - `Request` → bidirectional stream (expects a `Response` or `Error`)
/// - `Response` → bidirectional stream (reply to a `Request`)
/// - `Message` → unidirectional stream (fire-and-forget)
/// - `Error` → bidirectional stream (error reply to a `Request`)
/// - `Describe` → bidirectional stream (capability-manifest query; answered
///   by the receiving daemon from its registered manifest, never delivered
///   to the application handler)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MessageKind {
    Request,
    Response,
    Message,
    Error,
    Describe,
    Unknown(Box<str>),
}

impl MessageKind {
    pub fn expects_response(&self) -> bool {
        matches!(self, MessageKind::Request | MessageKind::Describe)
    }

    pub fn is_response(&self) -> bool {
        matches!(self, MessageKind::Response | MessageKind::Error)
    }

    pub fn is_allowed_on_unidirectional(&self) -> bool {
        matches!(
            self,
            MessageKind::Message | MessageKind::Error | MessageKind::Unknown(_)
        )
    }

    pub fn unknown(value: impl Into<Box<str>>) -> Self {
        Self::Unknown(value.into())
    }

    pub fn as_str(&self) -> &str {
        match self {
            MessageKind::Request => "request",
            MessageKind::Response => "response",
            MessageKind::Message => "message",
            MessageKind::Error => "error",
            MessageKind::Describe => "describe",
            MessageKind::Unknown(value) => value,
        }
    }
}

impl fmt::Display for MessageKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for MessageKind {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MessageKind {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "request" => Self::Request,
            "response" => Self::Response,
            "message" => Self::Message,
            "error" => Self::Error,
            "describe" => Self::Describe,
            _ => Self::Unknown(value.into_boxed_str()),
        })
    }
}

/// Cryptographic identity scheme identified by an [`AgentId`] prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityScheme {
    /// Legacy v1 Ed25519 identity (`ed25519.<32 lowercase hex chars>`,
    /// 128-bit truncated SHA-256).
    Ed25519,
    /// Hybrid post-quantum Ed25519 + ML-DSA-65 identity (`pq1.<52 lowercase
    /// RFC 4648 base32 chars>`, full 256-bit SHA-256 commitment).
    Pq1,
}

/// Canonical byte length of a hybrid Ed25519 (32 B) + ML-DSA-65 (1,952 B)
/// public key blob.
pub const HYBRID_ED25519_MLDSA65_PUBKEY_LEN: usize = 32 + 1952;

const PQ1_AGENT_ID_DOMAIN: &[u8] = b"axon-pq1-identity-v1\0";
const BASE32_LOWER: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

/// Typed agent identity string (`pq1.<52 base32 chars>` or legacy
/// `ed25519.<32 hex chars>`).
///
/// See `spec/SPEC.md` §1 and `spec/WIRE_FORMAT.md` §2.2 for derivation rules.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AgentId(String);

impl AgentId {
    pub const PREFIX: &'static str = "ed25519.";
    pub const HEX_LENGTH: usize = 32;
    pub const PQ1_PREFIX: &'static str = "pq1.";
    pub const PQ1_BASE32_LENGTH: usize = 52;

    pub fn parse(input: &str) -> Result<Self> {
        let (prefix, body) = input
            .split_once('.')
            .ok_or_else(|| anyhow::anyhow!("agent_id must contain an algorithm prefix"))?;
        if prefix.eq_ignore_ascii_case("ed25519") {
            if body.len() != Self::HEX_LENGTH || !body.chars().all(|c| c.is_ascii_hexdigit()) {
                bail!("agent_id must contain exactly 32 hexadecimal characters");
            }
            return Ok(Self(format!(
                "{}{}",
                Self::PREFIX,
                body.to_ascii_lowercase()
            )));
        }
        if prefix.eq_ignore_ascii_case("pq1") {
            let normalized = normalize_canonical_base32_256(body)?;
            return Ok(Self(format!("{}{normalized}", Self::PQ1_PREFIX)));
        }
        bail!("unsupported agent_id algorithm '{prefix}'")
    }

    pub fn scheme(&self) -> IdentityScheme {
        if self.0.starts_with(Self::PQ1_PREFIX) {
            IdentityScheme::Pq1
        } else {
            IdentityScheme::Ed25519
        }
    }

    pub fn is_pqc(&self) -> bool {
        self.scheme() == IdentityScheme::Pq1
    }

    pub fn from_pubkey_bytes(pubkey: &[u8]) -> Result<Self> {
        if pubkey.len() != 32 {
            bail!(
                "Ed25519 public key must contain exactly 32 bytes, got {}",
                pubkey.len()
            );
        }
        let digest = sha256(&SHA256, pubkey);
        let mut out = String::with_capacity(Self::PREFIX.len() + Self::HEX_LENGTH);
        out.push_str(Self::PREFIX);
        for byte in &digest.as_ref()[..16] {
            let _ = write!(out, "{byte:02x}");
        }
        Ok(Self(out))
    }

    /// Derive a 256-bit quantum-resistant `pq1.<52 base32>` Agent ID from the
    /// canonical hybrid `ed25519_pk (32 B) || mldsa65_pk (1,952 B)` keypair.
    pub fn from_hybrid_pubkey_bytes(ed25519_pk: &[u8; 32], mldsa65_pk: &[u8]) -> Result<Self> {
        if mldsa65_pk.len() != HYBRID_ED25519_MLDSA65_PUBKEY_LEN - 32 {
            bail!(
                "ML-DSA-65 public key must contain exactly 1952 bytes, got {}",
                mldsa65_pk.len()
            );
        }
        let mut ctx = ring::digest::Context::new(&SHA256);
        ctx.update(PQ1_AGENT_ID_DOMAIN);
        ctx.update(ed25519_pk);
        ctx.update(mldsa65_pk);
        let digest = ctx.finish();
        let digest_bytes: &[u8; 32] = digest
            .as_ref()
            .try_into()
            .expect("SHA-256 produces 32 bytes");
        Ok(Self(format!(
            "{}{}",
            Self::PQ1_PREFIX,
            encode_base32_256(digest_bytes)
        )))
    }

    /// Derive a `pq1` Agent ID from a concatenated 1,984-byte
    /// `ed25519_pk || mldsa65_pk` public key blob.
    pub fn from_hybrid_pubkey_blob(blob: &[u8]) -> Result<Self> {
        if blob.len() != HYBRID_ED25519_MLDSA65_PUBKEY_LEN {
            bail!(
                "hybrid public key must contain exactly {HYBRID_ED25519_MLDSA65_PUBKEY_LEN} bytes, got {}",
                blob.len()
            );
        }
        let (ed, mldsa) = blob.split_at(32);
        let ed_arr: &[u8; 32] = ed.try_into().expect("32-byte slice");
        Self::from_hybrid_pubkey_bytes(ed_arr, mldsa)
    }

    pub fn from_pubkey_base64(pubkey: &str) -> Result<Self> {
        let bytes = STANDARD
            .decode(pubkey.trim())
            .map_err(|err| anyhow::anyhow!("public key is not valid base64: {err}"))?;
        if bytes.len() == HYBRID_ED25519_MLDSA65_PUBKEY_LEN {
            return Self::from_hybrid_pubkey_blob(&bytes);
        }
        Self::from_pubkey_bytes(&bytes)
    }

    pub fn matches_pubkey_base64(&self, pubkey: &str) -> Result<bool> {
        Ok(*self == Self::from_pubkey_base64(pubkey)?)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Encode 32 bytes (256 bits) as 52 lowercase unpadded RFC 4648 base32 chars.
fn encode_base32_256(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(AgentId::PQ1_BASE32_LENGTH);
    let mut acc: u32 = 0;
    let mut bits: u32 = 0;
    for &byte in bytes {
        acc = (acc << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((acc >> bits) & 0x1f) as usize;
            out.push(BASE32_LOWER[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((acc << (5 - bits)) & 0x1f) as usize;
        out.push(BASE32_LOWER[idx] as char);
    }
    debug_assert_eq!(out.len(), AgentId::PQ1_BASE32_LENGTH);
    out
}

/// Validate and normalize a 52-char RFC 4648 base32 encoding of a 256-bit
/// digest, rejecting non-alphabet bytes and non-zero trailing padding bits so
/// the representation is canonical and bijective.
fn normalize_canonical_base32_256(input: &str) -> Result<String> {
    if input.len() != AgentId::PQ1_BASE32_LENGTH {
        bail!(
            "pq1 agent_id must contain exactly {} base32 characters",
            AgentId::PQ1_BASE32_LENGTH
        );
    }
    let mut out = String::with_capacity(AgentId::PQ1_BASE32_LENGTH);
    let mut last_val = 0u8;
    for b in input.bytes() {
        let lower = b.to_ascii_lowercase();
        let val = match lower {
            b'a'..=b'z' => lower - b'a',
            b'2'..=b'7' => lower - b'2' + 26,
            _ => bail!("pq1 agent_id must contain only RFC 4648 base32 characters [a-z2-7]"),
        };
        last_val = val;
        out.push(lower as char);
    }
    // 52 * 5 = 260 bits for a 256-bit digest -> the 4 LSBs of the final char
    // must be zero for canonical encoding.
    if (last_val & 0x0f) != 0 {
        bail!("pq1 agent_id has non-canonical trailing base32 padding bits");
    }
    Ok(out)
}

impl std::fmt::Display for AgentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for AgentId {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self> {
        Self::parse(&value)
    }
}

impl TryFrom<&str> for AgentId {
    type Error = anyhow::Error;

    fn try_from(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

impl AsRef<str> for AgentId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for AgentId {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::borrow::Borrow<str> for AgentId {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl PartialEq<str> for AgentId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<&str> for AgentId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<String> for AgentId {
    fn eq(&self, other: &String) -> bool {
        self.0 == *other
    }
}

impl serde::Serialize for AgentId {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for AgentId {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// AXON wire envelope — the top-level JSON object for every QUIC message.
///
/// The wire format carries only `id`, `kind`, `payload`, and optionally `ref`.
/// The `from` and `to` fields are populated by the daemon layer (not on wire)
/// for IPC client consumption.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub id: Uuid,
    pub kind: MessageKind,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<Uuid>,
    pub payload: Box<RawValue>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_agent_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub from: Option<AgentId>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_agent_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub to: Option<AgentId>,
}

/// Deserialize a daemon-local `from`/`to` field leniently.
///
/// `from` and `to` are not part of the on-wire envelope schema
/// (`spec/WIRE_FORMAT.md` §6.2): they are populated by the daemon from the
/// authenticated TLS peer before an envelope reaches a handler or an IPC
/// client. A frame that carries them anyway is therefore treated like any
/// unknown field: a well-formed value is parsed for round-tripping, and a
/// malformed value (wrong JSON type, invalid Agent ID, or `null`) decodes as
/// `None` instead of failing the whole envelope. Nothing on this path is
/// trusted as identity — overwriting from authenticated key material happens
/// in the transport layer after decode.
fn deserialize_optional_agent_id<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<AgentId>, D::Error>
where
    D: Deserializer<'de>,
{
    // Consume the value whatever its JSON shape. A `String` deserializer
    // rejects `{}`/`[]` without consuming their tokens on the streaming
    // path, which fails the rest of the envelope; `Value` always consumes
    // exactly one value, so only a well-formed string yields an Agent ID
    // and every other shape decodes as `None`.
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(|raw| AgentId::parse(raw).ok()))
}

impl PartialEq for Envelope {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.kind == other.kind
            && self.ref_id == other.ref_id
            && self.payload.get() == other.payload.get()
            && self.from == other.from
            && self.to == other.to
    }
}

impl Envelope {
    /// Create a payload from a serde_json::Value by serializing it to raw JSON.
    pub fn raw_json(value: &Value) -> Box<RawValue> {
        RawValue::from_string(serde_json::to_string(value).expect("Value serializes to JSON"))
            .expect("valid JSON")
    }

    /// Parse the payload into a serde_json::Value (for inspection).
    pub fn payload_value(&self) -> Result<Value> {
        Ok(serde_json::from_str(self.payload.get())?)
    }

    /// Parse the payload into a typed struct.
    pub fn payload_as<T: serde::de::DeserializeOwned>(&self) -> Result<T> {
        Ok(serde_json::from_str(self.payload.get())?)
    }

    pub fn new(from: AgentId, to: AgentId, kind: MessageKind, payload: Value) -> Self {
        Self {
            id: Uuid::new_v4(),
            kind,
            ref_id: None,
            payload: Self::raw_json(&payload),
            from: Some(from),
            to: Some(to),
        }
    }

    pub fn response_to(
        request: &Envelope,
        from: AgentId,
        kind: MessageKind,
        payload: Value,
    ) -> Self {
        Self {
            id: Uuid::new_v4(),
            kind,
            ref_id: Some(request.id),
            payload: Self::raw_json(&payload),
            from: Some(from),
            to: request.from.clone(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.id.is_nil() {
            bail!("message id must be non-nil");
        }
        if self.id.get_version() != Some(uuid::Version::Random) {
            bail!("message id must be UUID v4");
        }
        if !self.payload.get().trim_start().starts_with('{') {
            bail!("payload must be a JSON object");
        }
        Ok(())
    }

    /// Compact `payload` when it contains literal line breaks (`\n` or `\r`).
    ///
    /// `spec/WIRE_FORMAT.md` §6.1 allows pretty-printed JSON on the QUIC wire,
    /// while `spec/IPC.md` §2 mandates newline-delimited JSON lines. Because
    /// `Box<RawValue>` preserves source whitespace verbatim, compacting on
    /// wire ingress ensures pretty-printed peer payloads never split IPC
    /// frames while staying zero-cost (one byte scan) for already-compact JSON.
    pub fn compact_payload(&mut self) -> Result<()> {
        let raw = self.payload.get();
        if !raw.as_bytes().iter().any(|&b| b == b'\n' || b == b'\r') {
            return Ok(());
        }
        let parsed: Value = serde_json::from_str(raw)?;
        self.payload = Self::raw_json(&parsed);
        Ok(())
    }

    /// Serialize for QUIC wire transport without cloning the payload.
    ///
    /// The wire format carries only `id`, `kind`, `payload`, and optional
    /// `ref`; daemon-local routing fields (`from`, `to`) are omitted.
    pub fn wire_encode(&self) -> Result<Vec<u8>> {
        #[derive(Serialize)]
        struct WireEnvelopeRef<'a> {
            id: Uuid,
            kind: &'a MessageKind,
            #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
            ref_id: Option<Uuid>,
            payload: &'a RawValue,
        }
        let wire = WireEnvelopeRef {
            id: self.id,
            kind: &self.kind,
            ref_id: self.ref_id,
            payload: &self.payload,
        };
        let json = serde_json::to_vec(&wire)?;
        if json.len() > MAX_MESSAGE_SIZE as usize {
            bail!(
                "message size {} exceeds maximum {MAX_MESSAGE_SIZE}",
                json.len()
            );
        }
        Ok(json)
    }
}

pub const MAX_MESSAGE_SIZE: u32 = 65536;

pub fn encode(envelope: &Envelope) -> Result<Vec<u8>> {
    let json = serde_json::to_vec(envelope)?;
    if json.len() > MAX_MESSAGE_SIZE as usize {
        bail!(
            "message size {} exceeds maximum {MAX_MESSAGE_SIZE}",
            json.len()
        );
    }
    Ok(json)
}

pub fn decode(data: &[u8]) -> Result<Envelope> {
    if data.len() > MAX_MESSAGE_SIZE as usize {
        bail!(
            "message size {} exceeds maximum {MAX_MESSAGE_SIZE}",
            data.len()
        );
    }
    let mut envelope: Envelope = serde_json::from_slice(data)?;
    envelope.compact_payload()?;
    Ok(envelope)
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
#[path = "envelope_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "envelope_from_to_tests.rs"]
mod from_to_tests;
