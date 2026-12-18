//! Human-readable and JSON formatters for CLI commands.

use anyhow::{Context, Result};
use serde_json::json;

use crate::app::doctor::DoctorReport;

use super::ipc_client::{PeersReply, StatusReply, WhoamiReply};

pub fn render_peers_human(reply: &PeersReply) -> String {
    if reply.peers.is_empty() {
        return if reply.truncated {
            "Peers omitted: the reply was truncated to fit the IPC line limit.".to_string()
        } else {
            "No peers.".to_string()
        };
    }

    let rows = build_peer_rows(&reply.peers);
    let widths = compute_peer_widths(&rows);
    let mut rendered = format_peer_table(&rows, widths);
    if reply.truncated {
        rendered.push_str("\n\nNote: reply truncated; some peers or peer details were omitted.");
    }
    rendered
}

fn build_peer_rows(peers: &[super::ipc_client::PeerEntry]) -> Vec<[String; 5]> {
    peers
        .iter()
        .map(|peer| {
            let locators = if peer.locators.is_empty() {
                "-".to_string()
            } else {
                peer.locators.join(",")
            };
            let display_name = peer.display_name.as_deref().unwrap_or("-").to_string();
            [
                peer.agent_id.clone(),
                peer.trust.clone(),
                peer.status.clone(),
                locators,
                display_name,
            ]
        })
        .collect()
}

fn compute_peer_widths(rows: &[[String; 5]]) -> [usize; 5] {
    let mut widths = [8usize, 5usize, 6usize, 8usize, 4usize];
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(cell.len());
        }
    }
    widths
}

fn format_peer_table(rows: &[[String; 5]], w: [usize; 5]) -> String {
    let mut out = format!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}\n{}  {}  {}  {}  {}\n",
        "AGENT_ID",
        "TRUST",
        "STATUS",
        "LOCATORS",
        "NAME",
        "-".repeat(w[0]),
        "-".repeat(w[1]),
        "-".repeat(w[2]),
        "-".repeat(w[3]),
        "-".repeat(w[4]),
        w0 = w[0],
        w1 = w[1],
        w2 = w[2],
        w3 = w[3],
        w4 = w[4]
    );
    for row in rows {
        out.push_str(&format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}\n",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            w0 = w[0],
            w1 = w[1],
            w2 = w[2],
            w3 = w[3],
            w4 = w[4]
        ));
    }
    out.trim_end().to_string()
}

pub fn render_status_human(reply: &StatusReply) -> String {
    let mut out = format!(
        "Uptime: {}s\nPeers Connected: {}\nMessages Sent: {}\nMessages Received: {}",
        reply.uptime_secs, reply.peers_connected, reply.messages_sent, reply.messages_received
    );
    if let Some(policy) = &reply.crypto_policy {
        out.push_str(&format!("\nCrypto Policy: {policy}"));
    }
    out
}

pub fn render_whoami_human(reply: &WhoamiReply) -> String {
    let name = reply.name.as_deref().unwrap_or("(unset)");
    let mut out = format!(
        "Agent ID: {}\nPublic Key: {}\nName: {}\nVersion: {}\nUptime: {}s",
        reply.agent_id, reply.public_key, name, reply.version, reply.uptime_secs
    );
    if let Some(pq_id) = &reply.pq_agent_id {
        out.push_str(&format!("\nPQ Agent ID: {pq_id}"));
    }
    if let Some(policy) = &reply.crypto_policy {
        out.push_str(&format!("\nCrypto Policy: {policy}"));
    }
    out
}

pub fn render_identity_human(uri: &str) -> String {
    format!("Your enrollment token (share with peers):\n{uri}")
}

pub struct IdentityJsonFields<'a> {
    pub agent_id: &'a str,
    pub pq_agent_id: &'a str,
    pub public_key: &'a str,
    pub addr: &'a str,
    pub port: u16,
    pub uri: &'a str,
    pub pq_uri: &'a str,
    pub legacy_uri: &'a str,
}

pub fn render_identity_json(fields: IdentityJsonFields<'_>) -> Result<String> {
    serde_json::to_string_pretty(&json!({
        "agent_id": fields.agent_id,
        "pq_agent_id": fields.pq_agent_id,
        "public_key": fields.public_key,
        "addr": fields.addr,
        "port": fields.port,
        "uri": fields.uri,
        "pq_uri": fields.pq_uri,
        "legacy_uri": fields.legacy_uri,
    }))
    .context("failed to encode identity output")
}

pub fn render_doctor_human(report: &DoctorReport) -> String {
    let marker = if report.ok { "✓" } else { "✗" };
    let mut out = format!(
        "Doctor: {marker} {}\nMode: {}\nState Root: {}",
        if report.ok { "PASS" } else { "FAIL" },
        report.mode,
        report.state_root
    );

    out.push_str("\n\nChecks:");
    for check in &report.checks {
        let check_marker = if check.ok { "✓" } else { "✗" };
        out.push_str(&format!(
            "\n  {check_marker} {}: {}",
            check.name, check.message
        ));
    }

    if !report.fixes_applied.is_empty() {
        out.push_str("\n\nFixes Applied:");
        for fix in &report.fixes_applied {
            out.push_str(&format!("\n  - {}: {}", fix.name, fix.message));
        }
    }

    out
}

#[cfg(test)]
#[path = "format_tests.rs"]
mod tests;
