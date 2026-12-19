//! Wire protocol compliance tests.
//!
//! Each test verifies a specific requirement from `spec/SPEC.md` or
//! `spec/MESSAGE_TYPES.md` (v2). Tests are grouped by spec section.

use axon::message::*;
use serde_json::{Value, json};

mod common;

#[path = "spec_compliance/cli_help.rs"]
mod cli_help;
#[path = "spec_compliance/envelope.rs"]
mod envelope;
#[path = "spec_compliance/ipc_errors.rs"]
mod ipc_errors;
#[path = "spec_compliance/stream_mapping.rs"]
mod stream_mapping;
#[path = "spec_compliance/wire_format/mod.rs"]
mod wire_format;

// =========================================================================
// Helpers
// =========================================================================

pub(crate) fn agent_a() -> AgentId {
    AgentId::parse("pq1.aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap()
}

pub(crate) fn agent_b() -> AgentId {
    AgentId::parse("pq1.bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbba").unwrap()
}

pub(crate) fn to_json(env: &Envelope) -> Value {
    serde_json::to_value(env).unwrap()
}
