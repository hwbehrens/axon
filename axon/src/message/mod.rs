mod envelope;

pub use envelope::{
    AgentId, Envelope, HYBRID_ED25519_MLDSA65_PUBKEY_LEN, IdentityScheme, MAX_MESSAGE_SIZE,
    MessageKind, decode, encode, now_millis,
};
