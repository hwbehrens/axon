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
    // Backpressure: one `who_can` computation runs at a time; queued queries
    // wait here and then answer cheaply from the freshly populated cache.
    let _gate = ctx.who_can_gate.lock().await;

    let connected = connected_enrolled_peers(ctx).await;
    ctx.manifest_cache.retain_connected(&connected);

    let mut pulls = spawn_stale_pulls(ctx, &connected);
    let mut unreachable = collect_pull_outcomes(ctx, &mut pulls).await;
    let mut matches = build_service_matches(ctx, &connected, query.as_deref()).await;

    matches.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    unreachable.sort();
    unreachable.dedup();
    bounded_who_can_reply(matches, unreachable, req_id)
}

async fn connected_enrolled_peers(ctx: &DaemonContext) -> Vec<(AgentId, ConnectionId)> {
    let mut connected = Vec::new();
    for agent_id in ctx.directory.enrolled_agent_ids().await {
        if let Some(conn_id) = ctx.transport.connection_id(&agent_id).await {
            connected.push((agent_id, conn_id));
        }
    }
    connected.sort_by(|a, b| a.0.cmp(&b.0));
    connected
}

fn spawn_stale_pulls(
    ctx: &DaemonContext,
    connected: &[(AgentId, ConnectionId)],
) -> tokio::task::JoinSet<PullOutcome> {
    let mut pulls = tokio::task::JoinSet::new();
    for (agent_id, conn_id) in connected {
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
    pulls
}

async fn collect_pull_outcomes(
    ctx: &DaemonContext,
    pulls: &mut tokio::task::JoinSet<PullOutcome>,
) -> Vec<String> {
    let mut unreachable = Vec::new();
    while let Some(joined) = pulls.join_next().await {
        match joined {
            Ok(PullOutcome::Manifest(agent_id, responding_id, manifest)) => {
                let current_id = ctx.transport.connection_id(&agent_id).await;
                if !record_pulled_manifest(
                    &ctx.manifest_cache,
                    &agent_id,
                    (responding_id, current_id),
                    manifest,
                ) {
                    debug!(
                        peer = %agent_id,
                        "discarding capability pull for disconnected or superseded connection"
                    );
                }
            }
            Ok(PullOutcome::Declined(agent_id, responding_id)) => {
                evict_if_current(ctx, &agent_id, responding_id).await;
                debug!(peer = %agent_id, "peer published no capability manifest");
            }
            Ok(PullOutcome::Unreachable(agent_id, responding_id)) => {
                if let Some(conn_id) = responding_id {
                    evict_if_current(ctx, &agent_id, conn_id).await;
                }
                unreachable.push(agent_id.to_string());
            }
            Err(err) if err.is_panic() => warn!(error = %err, "capability pull task panicked"),
            Err(_) => {}
        }
    }
    unreachable
}

async fn evict_if_current(ctx: &DaemonContext, agent_id: &AgentId, conn_id: ConnectionId) {
    if ctx.transport.connection_id(agent_id).await == Some(conn_id) {
        ctx.manifest_cache.remove_if_connection(agent_id, conn_id);
    }
}

async fn build_service_matches(
    ctx: &DaemonContext,
    connected: &[(AgentId, ConnectionId)],
    query: Option<&str>,
) -> Vec<ServiceMatch> {
    let mut matches = Vec::new();
    for (agent_id, _) in connected {
        let Some(current_id) = ctx.transport.connection_id(agent_id).await else {
            continue;
        };
        let Some(manifest) = ctx.manifest_cache.get(agent_id, current_id) else {
            continue;
        };
        let services = match_services(query, &manifest);
        if !services.is_empty() {
            matches.push(ServiceMatch {
                agent_id: agent_id.to_string(),
                services,
            });
        }
    }
    matches
}

/// Insert a pulled manifest only if `responding_id` still matches `current_id`.
/// Returns `true` if cached, `false` if discarded as stale.
pub(super) fn record_pulled_manifest(
    cache: &ManifestCache,
    agent_id: &AgentId,
    instances: (ConnectionId, Option<ConnectionId>),
    manifest: Manifest,
) -> bool {
    let (responding_id, current_id) = instances;
    if current_id != Some(responding_id) {
        return false;
    }
    cache.insert(agent_id.clone(), responding_id, manifest);
    true
}

enum PullOutcome {
    Manifest(AgentId, ConnectionId, Manifest),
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
    let Ok((Some(response), responding_id)) = ctx
        .transport
        .send_to_with_instance(agent_id, envelope, WHO_CAN_PULL_TIMEOUT)
        .await
    else {
        return PullOutcome::Unreachable(agent_id.clone(), None);
    };
    classify_describe_response(agent_id, responding_id, response)
}

fn classify_describe_response(
    agent_id: &AgentId,
    responding_id: ConnectionId,
    response: Envelope,
) -> PullOutcome {
    match response.kind {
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
    }
}

/// Case-insensitive substring match over service id and description.
fn match_services(query: Option<&str>, manifest: &Manifest) -> Vec<ServiceSummary> {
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
