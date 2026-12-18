//! Local Unix-domain-socket IPC protocol and server (`spec/IPC.md`).
//!
//! Outbound frames are typed as [`EncodedLine`] (constructible only through
//! [`encode_reply_line`] / [`error_reply_line`]), variable-length `peers` and
//! `who_can` replies are bounded by construction in `bounds.rs`, and replies
//! enqueue with `try_send` so lagging clients disconnect instead of stalling
//! the daemon loop.

mod auth;
mod bind;
mod bounds;
mod client_handler;
mod line_reader;
mod protocol;
mod server;

#[cfg(test)]
#[path = "client_handler_tests.rs"]
mod client_handler_tests;

pub use bounds::{bounded_peers_reply, bounded_who_can_reply};
pub use line_reader::{ReadLineOutcome, read_bounded_line};
pub use protocol::{
    CommandEvent, DaemonReply, EncodedLine, IpcCommand, IpcErrorCode, IpcReplyKind, IpcSendKind,
    MAX_IPC_LINE_LENGTH, MAX_REQ_ID_BYTES, PeerSummary, ServiceMatch, ServiceSummary, WhoamiInfo,
    encode_reply_line, error_reply_line,
};
pub use server::{IpcServer, IpcServerConfig, RequestEventError};
