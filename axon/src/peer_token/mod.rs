use anyhow::{Result, anyhow};

use crate::message::AgentId;
use crate::peer_directory::PeerLocator;

const SCHEME_PREFIX: &str = "axon://";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPeerToken {
    pub addr: String,
    pub locator: PeerLocator,
    pub agent_id: AgentId,
}

/// Encode a post-quantum peer enrollment token (`axon://pq1.<52b32>@<host>:<port>`).
///
/// The 256-bit `pq1` Agent ID commits to the peer's full 1,952-byte ML-DSA-65
/// verifying key, keeping tokens compact (~80 bytes) while providing 128-bit
/// quantum preimage resistance.
pub fn encode(agent_id: &str, addr: &str) -> Result<String> {
    let parsed = AgentId::parse(agent_id)?;
    parse_addr(addr)?;
    Ok(format!("{SCHEME_PREFIX}{parsed}@{}", addr.trim()))
}

pub fn decode(token: &str) -> Result<DecodedPeerToken> {
    let rest = token
        .strip_prefix(SCHEME_PREFIX)
        .ok_or_else(|| anyhow!("peer token must start with '{SCHEME_PREFIX}'"))?;
    let (identity_part, addr_raw) = rest
        .split_once('@')
        .ok_or_else(|| anyhow!("peer token must contain '@' between agent_id and addr"))?;
    if identity_part.is_empty() {
        anyhow::bail!("peer token agent_id segment is empty");
    }
    let locator = parse_addr(addr_raw)?;
    let agent_id = AgentId::parse(identity_part)?;

    Ok(DecodedPeerToken {
        addr: addr_raw.trim().to_string(),
        locator,
        agent_id,
    })
}

/// Validate the address segment with the SAME parser the enrollment path
/// uses (`PeerLocator::parse`). Keeping a looser local check admitted
/// tokens whose address could never be enrolled, so a user could hold a
/// syntactically valid token that failed at `add_peer` time; one authority
/// makes encode, decode, and enrollment agree.
fn parse_addr(addr: &str) -> Result<PeerLocator> {
    PeerLocator::parse(addr).map_err(|err| anyhow!("peer token addr is invalid: {err}"))
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
