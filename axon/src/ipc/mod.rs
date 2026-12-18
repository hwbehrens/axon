//! Local Unix-domain-socket IPC protocol and server (`spec/IPC.md`).
//!
//! # Load-bearing invariants
//! - Every outbound frame passes [`encode_reply_line`] or [`error_reply_line`],
//!   enforcing [`MAX_IPC_LINE_LENGTH`] (64 KiB including `\n`) and rejecting
//!   embedded `\n`/`\r`. Oversized replies fail explicitly with
//!   `message_too_large`; variable-length `peers`/`who_can` replies are
//!   bounded by construction in `bounds.rs` with an explicit `truncated` flag.
//! - `req_id` is capped at [`MAX_REQ_ID_BYTES`] on ingress and never echoed
//!   when oversized so error frames cannot exceed the line limit.
//! - Replies enqueue with `try_send`; overflowing a client's bounded queue
//!   disconnects that lagging client rather than stalling the daemon loop.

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
    CommandEvent, DaemonReply, IpcCommand, IpcErrorCode, IpcReplyKind, IpcSendKind,
    MAX_IPC_LINE_LENGTH, MAX_REQ_ID_BYTES, PeerSummary, ServiceMatch, ServiceSummary, WhoamiInfo,
    encode_reply_line, error_reply_line,
};
pub use server::{IpcServer, IpcServerConfig, RequestEventError};
