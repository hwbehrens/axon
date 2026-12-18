//! Typed, bounded Unix-socket IPC client for the AXON CLI.
//!
//! Sends serialized [`IpcCommand`] values, reads replies with the shared
//! [`read_bounded_line`] frame bound before allocation grows, skips
//! unsolicited broadcast events, validates boolean `ok` and typed success
//! fields, and preserves the raw JSON [`Value`] so `--json` output retains
//! unknown forward-compatible fields.

use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use axon::config::AxonPaths;
use axon::ipc::{
    IpcCommand, IpcReplyKind, MAX_IPC_LINE_LENGTH, ReadLineOutcome, read_bounded_line,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Validated outcome of one CLI IPC exchange.
///
/// Both variants retain the raw JSON `Value` so `--json` preserves unknown
/// forward-compatible fields without losing type safety on the human rendering
/// and exit-code paths.
#[derive(Debug)]
pub enum DaemonOutcome<T> {
    Ok { raw: Value, data: T },
    Err { raw: Value, exit_code: ExitCode },
}

#[derive(Debug, Deserialize)]
pub struct StatusReply {
    pub uptime_secs: u64,
    pub peers_connected: u64,
    pub messages_sent: u64,
    pub messages_received: u64,
    #[serde(default)]
    pub crypto_policy: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WhoamiReply {
    pub agent_id: String,
    pub public_key: String,
    #[serde(default)]
    pub pq_agent_id: Option<String>,
    #[serde(default)]
    pub crypto_policy: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    pub version: String,
    pub uptime_secs: u64,
}

#[derive(Debug, Deserialize)]
pub struct PeerEntry {
    pub agent_id: String,
    #[allow(dead_code)]
    pub public_key: String,
    pub trust: String,
    pub locators: Vec<String>,
    pub status: String,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PeersReply {
    pub peers: Vec<PeerEntry>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct PeerChangedReply {
    #[allow(dead_code)]
    pub agent_id: String,
}

#[derive(Debug, Deserialize)]
pub struct SendMessageReply {
    #[allow(dead_code)]
    pub msg_id: String,
}

#[derive(Debug, Deserialize)]
pub struct EmbeddedResponse {
    pub kind: IpcReplyKind,
}

#[derive(Debug, Deserialize)]
pub struct SendRequestReply {
    #[allow(dead_code)]
    pub msg_id: String,
    pub response: EmbeddedResponse,
}

impl SendRequestReply {
    pub fn exit_code(&self) -> ExitCode {
        match self.response.kind {
            IpcReplyKind::Error => ExitCode::from(2),
            IpcReplyKind::Response => ExitCode::SUCCESS,
        }
    }
}

/// Enforce the client side of the IPC line limit BEFORE connecting
/// (spec/IPC.md §2: 65,536 bytes inclusive of the trailing newline).
pub fn validate_command_line(line: &str) -> Result<()> {
    if line.len() + 1 > MAX_IPC_LINE_LENGTH {
        bail!(
            "IPC command size ({} bytes plus newline) exceeds the 64KB limit",
            line.len()
        );
    }
    Ok(())
}

pub fn is_unsolicited_event(decoded: &Value) -> bool {
    decoded.get("event").is_some() && decoded.get("ok").is_none()
}

pub fn render_json(value: &Value) -> Result<String> {
    serde_json::to_string_pretty(value).context("failed to encode response output")
}

/// Parse and validate a decoded daemon reply into [`DaemonOutcome<T>`].
///
/// Missing or non-boolean `ok`, missing error codes on failure, or missing /
/// wrong-typed required fields on success fail closed as a local IPC error
/// (exit code 1) instead of masquerading as success.
pub fn parse_daemon_reply<T: DeserializeOwned>(
    command_name: &str,
    raw: Value,
) -> Result<DaemonOutcome<T>> {
    let Some(object) = raw.as_object() else {
        bail!("malformed daemon reply: expected a JSON object");
    };
    let Some(ok) = object.get("ok").and_then(Value::as_bool) else {
        bail!("malformed daemon reply: missing boolean 'ok' field");
    };
    if !ok {
        let error = object
            .get("error")
            .and_then(Value::as_str)
            .filter(|code| !code.is_empty())
            .ok_or_else(|| anyhow!("malformed daemon error reply: missing 'error' string"))?;
        if let Some(message) = object.get("message")
            && !message.is_string()
        {
            bail!("malformed daemon error reply for '{error}': 'message' must be a string");
        }
        let exit_code = if error == "timeout" {
            ExitCode::from(3)
        } else {
            ExitCode::from(2)
        };
        return Ok(DaemonOutcome::Err { raw, exit_code });
    }

    let data: T = serde_json::from_value(raw.clone())
        .with_context(|| format!("malformed daemon reply for '{command_name}'"))?;
    Ok(DaemonOutcome::Ok { raw, data })
}

pub async fn send_typed<T: DeserializeOwned>(
    paths: &AxonPaths,
    command: &IpcCommand,
) -> Result<DaemonOutcome<T>> {
    let line = serde_json::to_string(command).context("failed to serialize IPC command")?;
    validate_command_line(&line)?;

    tracing::debug!(socket = %paths.socket.display(), "connecting to daemon IPC socket");

    let mut stream = UnixStream::connect(&paths.socket).await.with_context(|| {
        format!(
            "failed to connect to daemon socket: {}. Is the daemon running?",
            paths.socket.display()
        )
    })?;

    tracing::debug!(cmd_bytes = line.len(), "sending IPC command");

    stream
        .write_all(line.as_bytes())
        .await
        .context("failed to write IPC command")?;
    stream
        .write_all(b"\n")
        .await
        .context("failed to write IPC newline")?;

    let mut reader = BufReader::new(stream);
    let mut response = Vec::new();
    loop {
        match read_bounded_line(&mut reader, &mut response, MAX_IPC_LINE_LENGTH)
            .await
            .context("failed to read IPC response")?
        {
            ReadLineOutcome::Eof => {
                return Err(anyhow!(
                    "daemon closed connection without a command response"
                ));
            }
            ReadLineOutcome::IncompleteEof => {
                return Err(anyhow!(
                    "daemon closed connection with an unterminated IPC response line"
                ));
            }
            ReadLineOutcome::TooLarge { .. } => {
                return Err(anyhow!(
                    "IPC response exceeds the {MAX_IPC_LINE_LENGTH}-byte line limit"
                ));
            }
            ReadLineOutcome::Line => {}
        }

        let line = std::str::from_utf8(&response)
            .context("failed to decode IPC response as UTF-8")?
            .trim();
        if line.is_empty() {
            continue;
        }

        let decoded: Value = serde_json::from_str(line).context("failed to decode IPC response")?;
        if is_unsolicited_event(&decoded) {
            tracing::debug!("skipping unsolicited IPC event");
            continue;
        }
        tracing::debug!("received IPC command response");
        return parse_daemon_reply(command.cmd_name(), decoded);
    }
}

#[cfg(test)]
#[path = "ipc_client_tests.rs"]
mod tests;
