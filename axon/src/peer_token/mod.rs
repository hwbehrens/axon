use anyhow::{Context, Result, anyhow};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};

use crate::message::AgentId;
use crate::peer_directory::PeerLocator;

const SCHEME_PREFIX: &str = "axon://";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPeerToken {
    pub pubkey: String,
    pub addr: String,
    pub locator: PeerLocator,
    pub agent_id: AgentId,
}

pub fn encode(pubkey_base64: &str, addr: &str) -> Result<String> {
    let key_bytes = STANDARD
        .decode(pubkey_base64.trim())
        .context("public_key is not valid base64")?;
    ensure_pubkey_length(&key_bytes)?;
    parse_addr(addr)?;
    let key_url = URL_SAFE_NO_PAD.encode(key_bytes);
    Ok(format!("{SCHEME_PREFIX}{key_url}@{}", addr.trim()))
}

/// Encode a hybrid post-quantum peer token (`axon://pq1.<52b32>@<host>:<port>`).
///
/// The 256-bit `pq1` Agent ID commits to the full 1,984-byte composite
/// Ed25519 + ML-DSA-65 public key, keeping tokens compact (~80 bytes) while
/// providing 128-bit quantum preimage resistance.
pub fn encode_pq(pq_agent_id: &str, addr: &str) -> Result<String> {
    let parsed = AgentId::parse(pq_agent_id)?;
    if !parsed.is_pqc() {
        anyhow::bail!("expected a pq1 Agent ID, got {parsed}");
    }
    parse_addr(addr)?;
    Ok(format!("{SCHEME_PREFIX}{parsed}@{}", addr.trim()))
}

pub fn decode(token: &str) -> Result<DecodedPeerToken> {
    let rest = token
        .strip_prefix(SCHEME_PREFIX)
        .ok_or_else(|| anyhow!("peer token must start with '{SCHEME_PREFIX}'"))?;
    let (identity_part, addr_raw) = rest
        .split_once('@')
        .ok_or_else(|| anyhow!("peer token must contain '@' between pubkey and addr"))?;
    if identity_part.is_empty() {
        anyhow::bail!("peer token pubkey segment is empty");
    }
    let locator = parse_addr(addr_raw)?;

    if identity_part
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pq1."))
    {
        let agent_id = AgentId::parse(identity_part)?;
        return Ok(DecodedPeerToken {
            pubkey: String::new(),
            addr: addr_raw.trim().to_string(),
            locator,
            agent_id,
        });
    }

    let key_bytes = URL_SAFE_NO_PAD
        .decode(identity_part)
        .context("peer token pubkey is not valid base64url")?;
    let (pubkey, agent_id) = decode_pubkey_bytes(&key_bytes)?;

    Ok(DecodedPeerToken {
        pubkey,
        addr: addr_raw.trim().to_string(),
        locator,
        agent_id,
    })
}

pub fn derive_agent_id_from_pubkey_base64(pubkey_base64: &str) -> Result<AgentId> {
    let key_bytes = STANDARD
        .decode(pubkey_base64.trim())
        .context("pubkey is not valid base64")?;
    let (_, agent_id) = decode_pubkey_bytes(&key_bytes)?;
    Ok(agent_id)
}

fn ensure_pubkey_length(key_bytes: &[u8]) -> Result<()> {
    if key_bytes.len() != 32 {
        anyhow::bail!(
            "peer token pubkey must decode to 32 bytes, got {}",
            key_bytes.len()
        );
    }
    Ok(())
}

fn decode_pubkey_bytes(key_bytes: &[u8]) -> Result<(String, AgentId)> {
    ensure_pubkey_length(key_bytes)?;
    let pubkey = STANDARD.encode(key_bytes);
    let agent_id = derive_agent_id(key_bytes);
    Ok((pubkey, agent_id))
}

/// Validate the address segment with the SAME parser the enrollment path
/// uses (`PeerLocator::parse`). Keeping a looser local check admitted
/// tokens whose address could never be enrolled, so a user could hold a
/// syntactically valid token that failed at `add_peer` time; one authority
/// makes encode, decode, and enrollment agree.
fn parse_addr(addr: &str) -> Result<PeerLocator> {
    PeerLocator::parse(addr).map_err(|err| anyhow!("peer token addr is invalid: {err}"))
}

fn derive_agent_id(key_bytes: &[u8]) -> AgentId {
    AgentId::from_pubkey_bytes(key_bytes)
        .expect("peer token public key length is validated before derivation")
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
