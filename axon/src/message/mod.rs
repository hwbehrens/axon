mod envelope;

pub use envelope::{
    AgentId, Envelope, MAX_MESSAGE_SIZE, MLDSA65_PUBKEY_LEN, MessageKind, decode, encode,
    now_millis,
};
