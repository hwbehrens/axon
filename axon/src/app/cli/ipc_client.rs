use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use axon::config::AxonPaths;
use axon::ipc::{IpcCommand, IpcSendKind, MAX_IPC_LINE_LENGTH, ReadLineOutcome, read_bounded_line};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseMode {
    Generic,
    Request,
}

/// Enforce the client side of the IPC line limit BEFORE connecting.
///
/// The 65,536-byte limit INCLUDES the trailing newline (spec/IPC.md §2):
/// a body of exactly 65,536 bytes plus newline is a 65,537-byte frame the
/// daemon must reject.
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

pub fn daemon_reply_exit_code(response: &Value, mode: ResponseMode) -> ExitCode {
    match response.get("ok").and_then(Value::as_bool) {
        Some(false) => {
            if response.get("error").and_then(Value::as_str) == Some("timeout") {
                return ExitCode::from(3);
            }
            return ExitCode::from(2);
        }
        Some(true) => {}
        None => return ExitCode::from(1),
    }

    if mode == ResponseMode::Request
        && response
            .get("response")
            .and_then(|inner| inner.get("kind"))
            .and_then(Value::as_str)
            == Some("error")
    {
        return ExitCode::from(2);
    }

    ExitCode::SUCCESS
}

pub fn render_json(value: &Value) -> Result<String> {
    serde_json::to_string_pretty(value).context("failed to encode response output")
}

/// Validate a decoded daemon reply against the required fields for `command`
/// (spec/IPC.md §4, §5).
///
/// Unknown fields are preserved on the caller's [`Value`] for forward-
/// compatible `--json` output; missing or wrong-typed required fields fail
/// closed as a local IPC error instead of masquerading as success.
pub fn validate_daemon_reply(command: &IpcCommand, response: &Value) -> Result<()> {
    let Some(object) = response.as_object() else {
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
        return Ok(());
    }

    match command {
        IpcCommand::Status { .. } => {
            validate_shape::<StatusReplyShape>(response, "status")?;
        }
        IpcCommand::Whoami { .. } => {
            validate_shape::<WhoamiReplyShape>(response, "whoami")?;
        }
        IpcCommand::Peers { .. } => {
            validate_shape::<PeersReplyShape>(response, "peers")?;
        }
        IpcCommand::AddPeer { .. } | IpcCommand::RemovePeer { .. } => {
            validate_shape::<PeerChangedReplyShape>(response, command.cmd_name())?;
        }
        IpcCommand::Send {
            kind: IpcSendKind::Message,
            ..
        } => {
            validate_shape::<SendMessageReplyShape>(response, "send(message)")?;
        }
        IpcCommand::Send {
            kind: IpcSendKind::Request | IpcSendKind::Describe,
            ..
        } => {
            validate_shape::<SendRequestReplyShape>(response, "send(request)")?;
        }
        IpcCommand::WhoCan { .. } => {
            validate_shape::<WhoCanReplyShape>(response, "who_can")?;
        }
        IpcCommand::Serve { .. } => {
            validate_shape::<ServingReplyShape>(response, "serve")?;
        }
        IpcCommand::Reply { .. } => {
            validate_shape::<RepliedReplyShape>(response, "reply")?;
        }
    }
    Ok(())
}

fn validate_shape<T: for<'de> Deserialize<'de>>(response: &Value, command: &str) -> Result<()> {
    serde_json::from_value::<T>(response.clone())
        .map(|_| ())
        .with_context(|| format!("malformed daemon reply for '{command}'"))
}

#[derive(Deserialize)]
struct StatusReplyShape {
    #[allow(dead_code)]
    uptime_secs: u64,
    #[allow(dead_code)]
    peers_connected: u64,
    #[allow(dead_code)]
    messages_sent: u64,
    #[allow(dead_code)]
    messages_received: u64,
}

#[derive(Deserialize)]
struct WhoamiReplyShape {
    #[allow(dead_code)]
    agent_id: String,
    #[allow(dead_code)]
    public_key: String,
    #[allow(dead_code)]
    #[serde(default)]
    name: Option<String>,
    #[allow(dead_code)]
    version: String,
    #[allow(dead_code)]
    uptime_secs: u64,
}

#[derive(Deserialize)]
struct PeerEntryShape {
    #[allow(dead_code)]
    agent_id: String,
    #[allow(dead_code)]
    public_key: String,
    #[allow(dead_code)]
    trust: String,
    #[allow(dead_code)]
    locators: Vec<String>,
    #[allow(dead_code)]
    status: String,
}

#[derive(Deserialize)]
struct PeersReplyShape {
    #[allow(dead_code)]
    peers: Vec<PeerEntryShape>,
    #[allow(dead_code)]
    #[serde(default)]
    truncated: Option<bool>,
}

#[derive(Deserialize)]
struct PeerChangedReplyShape {
    #[allow(dead_code)]
    agent_id: String,
}

#[derive(Deserialize)]
struct SendMessageReplyShape {
    #[allow(dead_code)]
    msg_id: String,
}

#[derive(Deserialize)]
struct EmbeddedResponseShape {
    #[allow(dead_code)]
    kind: String,
}

#[derive(Deserialize)]
struct SendRequestReplyShape {
    #[allow(dead_code)]
    msg_id: String,
    #[allow(dead_code)]
    response: EmbeddedResponseShape,
}

#[derive(Deserialize)]
struct WhoCanReplyShape {
    #[allow(dead_code)]
    matches: Vec<Value>,
    #[allow(dead_code)]
    unreachable: Vec<String>,
}

#[derive(Deserialize)]
struct ServingReplyShape {
    #[allow(dead_code)]
    serving: bool,
}

#[derive(Deserialize)]
struct RepliedReplyShape {
    #[allow(dead_code)]
    request_id: String,
}

pub async fn send_ipc(paths: &AxonPaths, command: &IpcCommand) -> Result<Value> {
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
        validate_daemon_reply(command, &decoded)?;
        tracing::debug!("received IPC command response");
        return Ok(decoded);
    }
}

#[cfg(test)]
#[path = "ipc_client_tests.rs"]
mod tests;
