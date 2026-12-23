//! Shared building blocks of phonarelay.
//!
//! * [`messages`]: the JSON control messages exchanged over the peer WebSocket.
//! * [`crypto`]: per-job end-to-end encryption between the server and one peer.
//! * [`codec`]: lossless compression of that audio.
//! * [`frames`]: the binary WebSocket frames that carry encrypted audio.
//! * [`voices`]: the Piper voices a server hands out.
//! * [`speech`]: what a peer is asked to say and what it reports back.

pub mod codec;
pub mod crypto;
pub mod frames;
pub mod messages;
pub mod speech;
pub mod voices;

/// Version of the peer protocol. Bumped on incompatible changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// HTTP path of the peer WebSocket endpoint.
pub const PEER_CONNECT_PATH: &str = "/api/v1/peers/connect";

/// HTTP path of the enrollment endpoint.
pub const PEER_ENROLL_PATH: &str = "/api/v1/peers/enroll";

/// HTTP path below which peers download voices: `<path>/<voice>/model` and `<path>/<voice>/config`.
pub const PEER_VOICES_PATH: &str = "/api/v1/peers/voices";

/// Prefix of tokens issued to peers.
pub const PEER_TOKEN_PREFIX: &str = "prp_";

/// Prefix of tokens issued to API callers.
pub const API_TOKEN_PREFIX: &str = "pra_";
