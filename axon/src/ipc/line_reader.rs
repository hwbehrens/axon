//! Bounded line-delimited framing reader shared by the daemon IPC server and
//! the CLI IPC client (spec/IPC.md §2).
//!
//! Enforces the 65,536-byte line limit (including the trailing `\n`) *before*
//! extending the caller's buffer, so a faulty or hostile peer cannot force an
//! unbounded allocation by withholding a newline.

use std::io;

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// Outcome of reading one framed IPC line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadLineOutcome {
    /// Complete `\n`-terminated line read into `buf` (excluding the trailing
    /// `\n`), with `buf.len() + 1 <= max_len`.
    Line,
    /// Clean EOF reached before any bytes of a new line were read.
    Eof,
    /// EOF reached after reading partial bytes with no terminating `\n`.
    IncompleteEof,
    /// The line (including its terminating `\n`) exceeds `max_len`.
    ///
    /// When `newline_consumed` is `true`, the overlong line's trailing `\n`
    /// has already been consumed from the reader. When `false`, unread bytes
    /// of the overlong line remain in the stream.
    TooLarge { newline_consumed: bool },
}

/// Read one `\n`-terminated line into `buf`, enforcing `max_len` (inclusive
/// of the trailing `\n`) before extending `buf`.
pub async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_len: usize,
) -> io::Result<ReadLineOutcome> {
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if buf.is_empty() {
                ReadLineOutcome::Eof
            } else {
                ReadLineOutcome::IncompleteEof
            });
        }

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if buf.len() + pos + 1 > max_len {
                reader.consume(pos + 1);
                return Ok(ReadLineOutcome::TooLarge {
                    newline_consumed: true,
                });
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            return Ok(ReadLineOutcome::Line);
        }

        let len = available.len();
        // Reserve one byte for the newline that must eventually terminate
        // the line (spec/IPC.md §2: limit includes the trailing `\n`).
        if buf.len() + len + 1 > max_len {
            reader.consume(len);
            return Ok(ReadLineOutcome::TooLarge {
                newline_consumed: false,
            });
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

#[cfg(test)]
#[path = "line_reader_tests.rs"]
mod tests;
