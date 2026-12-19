//! Fast read-only control commands (`peers`, `status`, `whoami`).

use std::sync::atomic::Ordering;

use crate::ipc::{DaemonReply, PeerSummary, bounded_peers_reply};
use crate::peer_directory::PeerTrust;

use super::DaemonContext;

pub(in crate::daemon) async fn handle_peers(
    ctx: &DaemonContext,
    req_id: Option<String>,
) -> DaemonReply {
    let mut peers = Vec::new();
    for peer in ctx.directory.list().await {
        let conn_id = ctx.transport.connection_id(peer.identity.agent_id()).await;
        let connected = conn_id.is_some();
        let trust = match peer.trust {
            PeerTrust::Candidate => "candidate",
            PeerTrust::Enrolled => "enrolled",
        };
        let status = match (peer.trust, connected) {
            (PeerTrust::Candidate, _) => "discovered",
            (PeerTrust::Enrolled, true) => "connected",
            (PeerTrust::Enrolled, false) => "disconnected",
        };
        let mut locators: Vec<_> = peer
            .configured_locators
            .iter()
            .map(ToString::to_string)
            .collect();
        locators.extend(peer.observed_endpoints.iter().map(ToString::to_string));
        locators.sort();
        locators.dedup();
        // Advisory summary, visible only while the peer's current connection
        // matches the cached manifest's connection ID.
        let services = if let Some(conn_id) = conn_id {
            ctx.manifest_cache
                .get(peer.identity.agent_id(), conn_id)
                .map(|manifest| {
                    manifest
                        .services()
                        .iter()
                        .map(|service| service.id.clone())
                        .collect::<Vec<_>>()
                })
        } else {
            None
        };
        peers.push(PeerSummary {
            agent_id: peer.identity.agent_id().to_string(),
            public_key: peer.identity.public_key().to_string(),
            trust,
            locators,
            status,
            rtt_ms: None,
            display_name: peer.display_name.map(Into::into),
            services,
        });
    }
    bounded_peers_reply(peers, req_id)
}

pub(in crate::daemon) async fn handle_status(
    ctx: &DaemonContext,
    req_id: Option<String>,
) -> DaemonReply {
    DaemonReply::Status {
        ok: true,
        uptime_secs: ctx.start.elapsed().as_secs(),
        peers_connected: ctx.transport.connected_count().await,
        messages_sent: ctx.counters.sent.load(Ordering::Relaxed),
        messages_received: ctx.counters.received.load(Ordering::Relaxed),
        crypto_policy: Some(ctx.transport.crypto_policy().as_str()),
        req_id,
    }
}

pub(in crate::daemon) fn handle_whoami(ctx: &DaemonContext, req_id: Option<String>) -> DaemonReply {
    DaemonReply::Whoami {
        ok: true,
        info: ctx.ipc.whoami_info(),
        req_id,
    }
}
