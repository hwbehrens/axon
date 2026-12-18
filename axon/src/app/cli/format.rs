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

    let mut rows: Vec<[String; 5]> = Vec::with_capacity(reply.peers.len());
    for peer in &reply.peers {
        let locators = if peer.locators.is_empty() {
            "-".to_string()
        } else {
            peer.locators.join(",")
        };
        let display_name = peer.display_name.as_deref().unwrap_or("-").to_string();
        rows.push([
            peer.agent_id.clone(),
            peer.trust.clone(),
            peer.status.clone(),
            locators,
            display_name,
        ]);
    }

    let mut widths = [8usize, 5usize, 6usize, 8usize, 4usize];
    for row in &rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(cell.len());
        }
    }

    let mut out = String::new();
    out.push_str(&format!(
        "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}\n",
        "AGENT_ID",
        "TRUST",
        "STATUS",
        "LOCATORS",
        "NAME",
        w0 = widths[0],
        w1 = widths[1],
        w2 = widths[2],
        w3 = widths[3],
        w4 = widths[4]
    ));

    out.push_str(&format!(
        "{}  {}  {}  {}  {}\n",
        "-".repeat(widths[0]),
        "-".repeat(widths[1]),
        "-".repeat(widths[2]),
        "-".repeat(widths[3]),
        "-".repeat(widths[4])
    ));

    for row in rows {
        out.push_str(&format!(
            "{:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}  {:<w4$}\n",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
            w4 = widths[4]
        ));
    }

    let mut rendered = out.trim_end().to_string();
    if reply.truncated {
        rendered.push_str("\n\nNote: reply truncated; some peers or peer details were omitted.");
    }
    rendered
}

pub fn render_status_human(reply: &StatusReply) -> String {
    format!(
        "Uptime: {}s\nPeers Connected: {}\nMessages Sent: {}\nMessages Received: {}",
        reply.uptime_secs, reply.peers_connected, reply.messages_sent, reply.messages_received
    )
}

pub fn render_whoami_human(reply: &WhoamiReply) -> String {
    let name = reply.name.as_deref().unwrap_or("(unset)");
    format!(
        "Agent ID: {}\nPublic Key: {}\nName: {}\nVersion: {}\nUptime: {}s",
        reply.agent_id, reply.public_key, name, reply.version, reply.uptime_secs
    )
}

pub fn render_identity_human(uri: &str) -> String {
    format!("Your enrollment token (share with peers):\n{uri}")
}

pub fn render_identity_json(
    agent_id: &str,
    public_key: &str,
    addr: &str,
    port: u16,
    uri: &str,
) -> Result<String> {
    serde_json::to_string_pretty(&json!({
        "agent_id": agent_id,
        "public_key": public_key,
        "addr": addr,
        "port": port,
        "uri": uri,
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
