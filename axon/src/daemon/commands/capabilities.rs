//! `who_can` — a derived, cached view of connected peers' capabilities.
//!
//! On each query, manifests for connected enrolled peers are pulled via
//! `describe` exchanges only when missing or stale (TTL-gated); fresh cache
//! entries answer without network traffic. The cache is runtime-only and
//! advisory: it grants no authority and introduces no durable state.
//! Peers that fail a pull are named in the reply — partial results are never
//! silently incomplete.

use std::time::Duration;

use serde_json::json;
use tracing::{debug, warn};

use crate::ipc::{DaemonReply, ServiceMatch, ServiceSummary, bounded_who_can_reply};
use crate::manifest::{Manifest, ManifestCache};
use crate::message::{AgentId, Envelope, MessageKind};
use crate::transport::ConnectionId;

use super::DaemonContext;

/// Whole-exchange deadline for one `describe` capability pull.
pub(crate) const WHO_CAN_PULL_TIMEOUT: Duration = Duration::from_secs(5);

/// Cached manifests older than this are re-pulled on the next `who_can`.
pub(crate) const WHO_CAN_CACHE_TTL: Duration = Duration::from_secs(60);

pub(in crate::daemon) async fn handle(
    ctx: &DaemonContext,
    query: Option<String>,
    req_id: Option<String>,
) -> DaemonReply {
    // Backpressure: one `who_can` computation runs at a time. Concurrent
    // queries would stack unbounded concurrent pulls; queued queries instead
    // wait here, then re-read the now-fresh cache cheaply.
    let _gate = ctx.who_can_gate.lock().await;

    // Capability data is pulled over live TLS sessions, so only connected
    // enrolled peers are in scope; candidates cannot be messaged at all.
    // Snapshot each peer's installed connection ID so reconnects invalidate
    // superseded cache entries even when no query ran during the gap.
    let mut connected: Vec<(AgentId, ConnectionId)> = Vec::new();
    for agent_id in ctx.directory.enrolled_agent_ids().await {
        if let Some(conn_id) = ctx.transport.connection_id(&agent_id).await {
            connected.push((agent_id, conn_id));
        }
    }
    connected.sort_by(|a, b| a.0.cmp(&b.0));

    // Connection-scoped cache: entries for disconnected, revoked, or
    // reconnected peers are evicted here, so advisory `services` summaries
    // never outlive the installed connection that produced them.
    ctx.manifest_cache.retain_connected(&connected);

    // Refresh stale or missing entries concurrently; fresh entries answer
    // from cache without waking the network.
    let mut pulls = tokio::task::JoinSet::new();
    for (agent_id, conn_id) in &connected {
        if ctx
            .manifest_cache
            .fresh(agent_id, *conn_id, WHO_CAN_CACHE_TTL)
            .is_none()
        {
            let ctx = ctx.clone();
            let agent_id = agent_id.clone();
            pulls.spawn(async move { pull_manifest(&ctx, &agent_id).await });
        }
    }
    let mut unreachable: Vec<String> = Vec::new();
    while let Some(joined) = pulls.join_next().await {
        match joined {
            Ok(PullOutcome::Manifest(agent_id, responding_id, manifest)) => {
                // A pull can outlive its connection: only cache when the
                // responding connection is still the peer's installed slot.
                let current_id = ctx.transport.connection_id(&agent_id).await;
                if !record_pulled_manifest(
                    &ctx.manifest_cache,
                    agent_id.clone(),
                    responding_id,
                    current_id,
                    manifest,
                ) {
                    debug!(
                        peer = %agent_id,
                        "discarding capability pull for disconnected or superseded connection"
                    );
                }
            }
            Ok(PullOutcome::Declined(agent_id, responding_id)) => {
                // Evict any expired cached manifest on this connection so
                // `peers` stops surfacing withdrawn services immediately.
                if ctx.transport.connection_id(&agent_id).await == Some(responding_id) {
                    ctx.manifest_cache
                        .remove_if_connection(&agent_id, responding_id);
                }
                debug!(peer = %agent_id, "peer published no capability manifest");
            }
            Ok(PullOutcome::Unreachable(agent_id, responding_id)) => {
                // If a refresh failed over a still-live connection (e.g.
                // malformed manifest payload or `manifest_too_large`), evict
                // any expired cache entry on that connection so the peer is
                // never reported in both `matches` and `unreachable`.
                if let Some(conn_id) = responding_id
                    && ctx.transport.connection_id(&agent_id).await == Some(conn_id)
                {
                    ctx.manifest_cache.remove_if_connection(&agent_id, conn_id);
                }
                unreachable.push(agent_id.to_string());
            }
            Err(err) if err.is_panic() => warn!(error = %err, "capability pull task panicked"),
            Err(_) => {}
        }
    }

    let mut matches: Vec<ServiceMatch> = Vec::new();
    for (agent_id, _) in &connected {
        let Some(current_id) = ctx.transport.connection_id(agent_id).await else {
            continue;
        };
        // Read by current connection ID without a second TTL check: every
        // entry was either verified fresh before pulls or refreshed above
        // under `who_can_gate`, so an entry crossing 60s mid-query must not
        // be silently dropped from both `matches` and `unreachable`.
        let Some(manifest) = ctx.manifest_cache.get(agent_id, current_id) else {
            continue;
        };
        let services = match_services(query.as_deref(), &manifest);
        if services.is_empty() {
            continue;
        }
        matches.push(ServiceMatch {
            agent_id: agent_id.to_string(),
            services,
        });
    }
    matches.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    unreachable.sort();
    unreachable.dedup();

    bounded_who_can_reply(matches, unreachable, req_id)
}

/// Insert a pulled manifest only if `responding_id` still matches the peer's
/// currently installed connection. Returns `true` if cached, `false` if the
/// pull was discarded as stale.
pub(super) fn record_pulled_manifest(
    cache: &ManifestCache,
    agent_id: AgentId,
    responding_id: ConnectionId,
    current_id: Option<ConnectionId>,
    manifest: Manifest,
) -> bool {
    if current_id != Some(responding_id) {
        return false;
    }
    cache.insert(agent_id, responding_id, manifest);
    true
}

enum PullOutcome {
    Manifest(AgentId, ConnectionId, Manifest),
    /// The peer answered but published no usable manifest (e.g. an explicit
    /// `no_manifest` error). Reported as "no services", not unreachable.
    Declined(AgentId, ConnectionId),
    Unreachable(AgentId, Option<ConnectionId>),
}

async fn pull_manifest(ctx: &DaemonContext, agent_id: &AgentId) -> PullOutcome {
    let envelope = Envelope::new(
        ctx.local_agent_id.clone(),
        agent_id.clone(),
        MessageKind::Describe,
        json!({}),
    );
    match ctx
        .transport
        .send_to_with_instance(agent_id, envelope, WHO_CAN_PULL_TIMEOUT)
        .await
    {
        Ok((Some(response), responding_id)) => match response.kind {
            MessageKind::Response => match response.payload_as::<Manifest>() {
                Ok(manifest) => PullOutcome::Manifest(agent_id.clone(), responding_id, manifest),
                Err(_) => PullOutcome::Unreachable(agent_id.clone(), Some(responding_id)),
            },
            MessageKind::Error => {
                let code = response.payload_value().ok().and_then(|payload| {
                    payload
                        .get("code")
                        .and_then(|code| code.as_str())
                        .map(String::from)
                });
                match code.as_deref() {
                    Some("no_manifest") | Some("unsupported_kind") => {
                        PullOutcome::Declined(agent_id.clone(), responding_id)
                    }
                    _ => PullOutcome::Unreachable(agent_id.clone(), Some(responding_id)),
                }
            }
            _ => PullOutcome::Unreachable(agent_id.clone(), Some(responding_id)),
        },
        Ok((None, responding_id)) => {
            PullOutcome::Unreachable(agent_id.clone(), Some(responding_id))
        }
        Err(_) => PullOutcome::Unreachable(agent_id.clone(), None),
    }
}

/// Case-insensitive substring match over service id and description. The
/// query is trimmed and lowercased here; absent or whitespace-only queries
/// list every service.
fn match_services(query: Option<&str>, manifest: &Manifest) -> Vec<ServiceSummary> {
    // Unicode-aware lowercasing on both sides: manifest ids and descriptions
    // may contain non-ASCII text (only whitespace/control characters are
    // excluded), so ASCII-only folding would miss legitimate matches.
    let needle = query
        .map(|q| q.trim().to_lowercase())
        .filter(|q| !q.is_empty());
    manifest
        .services
        .iter()
        .filter(|service| match &needle {
            None => true,
            Some(needle) => {
                service.id.to_lowercase().contains(needle.as_str())
                    || service.description.to_lowercase().contains(needle.as_str())
            }
        })
        .map(|service| ServiceSummary {
            id: service.id.clone(),
            description: service.description.clone(),
        })
        .collect()
}

#[cfg(test)]
#[path = "capabilities_tests.rs"]
mod tests;
