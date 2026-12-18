use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::line_reader::{ReadLineOutcome, read_bounded_line};
use super::protocol::{
    CommandEvent, EncodedLine, IpcCommand, IpcErrorCode, MAX_IPC_LINE_LENGTH, MAX_REQ_ID_BYTES,
    error_reply_line,
};

/// Maximum time the handler may spend draining an overlong line before the
/// client is closed. The drain exists so the queued `command_too_large`
/// error survives the connection close (an abrupt close with unread inbound
/// data sends RST and discards it); without a deadline a client that pauses
/// mid-line would hold one of the bounded IPC client slots indefinitely,
/// and server shutdown could not interrupt it.
pub(super) const IPC_OVERLONG_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Encode a terminal error line through the shared outbound encoder so
/// even malformed-command replies respect the framed limit (spec/IPC.md
/// §2). The req_id echo is dropped (not truncated) if it would overflow —
/// it is bounded at ingress anyway; this is defense in depth.
fn build_error_line(error: IpcErrorCode, req_id: Option<String>) -> Option<EncodedLine> {
    error_reply_line(error, req_id).ok()
}

/// Extract the req_id to echo from an UNPARSEABLE line. Only in-bound
/// req_ids are echoed: the line already failed validation, and an
/// unbounded echo could produce an oversized error frame.
fn extract_req_id(line: &str) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(line).ok()?;
    parsed
        .get("req_id")
        .and_then(Value::as_str)
        .filter(|req_id| req_id.len() <= MAX_REQ_ID_BYTES)
        .map(str::to_string)
}

fn try_queue_error(
    out_tx: &mpsc::Sender<EncodedLine>,
    error: IpcErrorCode,
    req_id: Option<String>,
) -> bool {
    match build_error_line(error, req_id) {
        Some(line) => out_tx.try_send(line).is_ok(),
        None => {
            tracing::warn!("failed to encode IPC error line; dropping it");
            false
        }
    }
}

#[derive(Clone, Copy)]
enum WriterCloseMode {
    Immediate,
    FlushQueued,
}

async fn write_framed_line(
    write_half: &mut tokio::net::unix::OwnedWriteHalf,
    line: &EncodedLine,
) -> bool {
    write_half.write_all(line.as_bytes()).await.is_ok() && write_half.write_all(b"\n").await.is_ok()
}

fn spawn_writer(
    mut write_half: tokio::net::unix::OwnedWriteHalf,
    mut out_rx: mpsc::Receiver<EncodedLine>,
    writer_cancel: CancellationToken,
    mut writer_close_rx: oneshot::Receiver<WriterCloseMode>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut close_mode = WriterCloseMode::Immediate;
        loop {
            tokio::select! {
                _ = writer_cancel.cancelled() => break,
                mode = &mut writer_close_rx => {
                    close_mode = mode.unwrap_or(WriterCloseMode::Immediate);
                    break;
                }
                maybe_line = out_rx.recv() => {
                    let Some(line) = maybe_line else { break };
                    if !write_framed_line(&mut write_half, &line).await {
                        break;
                    }
                }
            }
        }

        if matches!(close_mode, WriterCloseMode::FlushQueued) {
            while let Ok(line) = out_rx.try_recv() {
                if !write_framed_line(&mut write_half, &line).await {
                    break;
                }
            }
        }

        let _ = write_half.shutdown().await;
    })
}

async fn drain_overlong_line(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
    client_id: u64,
    cancel: &CancellationToken,
) {
    let mut drained = 0usize;
    let deadline =
        tokio::time::sleep_until(tokio::time::Instant::now() + IPC_OVERLONG_DRAIN_TIMEOUT);
    tokio::pin!(deadline);
    loop {
        let available_len = tokio::select! {
            _ = cancel.cancelled() => break,
            _ = &mut deadline => {
                tracing::warn!(client_id, "timed out draining overlong IPC line");
                break;
            }
            read_result = reader.fill_buf() => match read_result {
                Ok([]) | Err(_) => break,
                Ok(chunk) => match chunk.iter().position(|&b| b == b'\n') {
                    Some(pos) => {
                        reader.consume(pos + 1);
                        break;
                    }
                    None => chunk.len(),
                },
            }
        };
        drained += available_len;
        reader.consume(available_len);
        if drained > MAX_IPC_LINE_LENGTH {
            break;
        }
    }
}

pub(super) async fn handle_client(
    socket: UnixStream,
    client_id: u64,
    out_tx: mpsc::Sender<EncodedLine>,
    out_rx: mpsc::Receiver<EncodedLine>,
    cmd_tx: mpsc::Sender<CommandEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let (read_half, write_half) = socket.into_split();
    let (writer_close_tx, writer_close_rx) = oneshot::channel::<WriterCloseMode>();
    let mut writer_handle = spawn_writer(write_half, out_rx, cancel.clone(), writer_close_rx);

    let mut reader = BufReader::new(read_half);
    // Start compact (1 KiB) instead of eagerly reserving 64 KiB per idle
    // client; `read_bounded_line` still enforces MAX_IPC_LINE_LENGTH before
    // growing `buf`.
    let mut buf = Vec::with_capacity(1024);
    let mut writer_close_mode = WriterCloseMode::Immediate;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let outcome = tokio::select! {
            _ = cancel.cancelled() => break,
            result = read_bounded_line(&mut reader, &mut buf, MAX_IPC_LINE_LENGTH) => {
                result.context("failed reading IPC")?
            }
        };

        match outcome {
            ReadLineOutcome::TooLarge { newline_consumed } => {
                if try_queue_error(&out_tx, IpcErrorCode::CommandTooLarge, None) {
                    writer_close_mode = WriterCloseMode::FlushQueued;
                }
                if !newline_consumed {
                    drain_overlong_line(&mut reader, client_id, &cancel).await;
                }
                break;
            }
            ReadLineOutcome::Eof => {
                writer_close_mode = WriterCloseMode::FlushQueued;
                break;
            }
            ReadLineOutcome::IncompleteEof => break,
            ReadLineOutcome::Line => {}
        }

        if !dispatch_raw_line(&buf, client_id, &out_tx, &cmd_tx, &cancel).await? {
            break;
        }
    }

    let _ = writer_close_tx.send(writer_close_mode);
    if tokio::time::timeout(Duration::from_secs(1), &mut writer_handle)
        .await
        .is_err()
    {
        writer_handle.abort();
        tracing::warn!(
            client_id,
            "timed out waiting for IPC client writer shutdown"
        );
    }

    cancel.cancel();
    Ok(())
}

async fn dispatch_raw_line(
    buf: &[u8],
    client_id: u64,
    out_tx: &mpsc::Sender<EncodedLine>,
    cmd_tx: &mpsc::Sender<CommandEvent>,
    cancel: &CancellationToken,
) -> Result<bool> {
    let Ok(line) = std::str::from_utf8(buf) else {
        return Ok(try_queue_error(out_tx, IpcErrorCode::InvalidCommand, None));
    };
    // `IpcCommand` validates `req_id.len() <= MAX_REQ_ID_BYTES` during
    // deserialization, and `extract_req_id` filters oversized echoes when
    // replying to malformed lines.
    let command = match serde_json::from_str::<IpcCommand>(line) {
        Ok(command) => command,
        Err(_) => {
            return Ok(try_queue_error(
                out_tx,
                IpcErrorCode::InvalidCommand,
                extract_req_id(line),
            ));
        }
    };
    tokio::select! {
        _ = cancel.cancelled() => Ok(false),
        result = cmd_tx.send(CommandEvent { client_id, command }) => {
            result.map_err(|_| anyhow::anyhow!("daemon command channel closed"))?;
            Ok(true)
        }
    }
}
