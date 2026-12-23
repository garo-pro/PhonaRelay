//! JSON control messages of the peer WebSocket and the enrollment endpoint.
//!
//! Flow of one job:
//!
//! 1. server -> peer: [`ServerMessage::Offer`] ("are you there and free?"), and right
//!    behind it [`ServerMessage::Text`] (what to say, encrypted), without waiting for the
//!    answer in between
//! 2. peer -> server: [`PeerMessage::OfferReply`]. A peer that declines ignores the text
//! 3. with an accepted offer, the peer starts to speak
//! 4. peer -> server: any number of binary audio frames ([`crate::frames`])
//! 5. peer -> server: [`PeerMessage::JobFinished`] or [`PeerMessage::JobFailed`]
//!
//! The server's list of voices arrives with [`ServerMessage::Welcome`] and again
//! with [`ServerMessage::Voices`] whenever it changes. Peers download what they
//! are missing below [`crate::PEER_VOICES_PATH`].

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::voices::VoiceSpec;

/// The compute backend a peer uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Cpu,
    DirectMl,
}

impl Backend {
    pub const ALL: [Backend; 2] = [Backend::DirectMl, Backend::Cpu];

    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Cpu => "cpu",
            Backend::DirectMl => "directml",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Backend::Cpu => "CPU",
            Backend::DirectMl => "DirectML (GPU)",
        }
    }
}

impl std::fmt::Display for Backend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Backend {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "cpu" => Ok(Backend::Cpu),
            "directml" => Ok(Backend::DirectMl),
            other => Err(format!("unknown backend: {other}")),
        }
    }
}

/// A graphics device as seen by the peer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    /// True for integrated GPUs.
    pub integrated: bool,
    pub memory_total: u64,
}

/// Hardware description sent by a peer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub cpu_name: String,
    pub cpu_threads: u32,
    pub memory_total: u64,
    pub gpus: Vec<GpuInfo>,
    /// Backend the peer speaks with.
    pub backend: Backend,
    /// Human readable name of the device doing the work, e.g. "NVIDIA GeForce RTX 4070".
    pub accelerator: String,
}

/// Result of a benchmark run on the peer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkResult {
    /// Voice the benchmark text was spoken with.
    pub voice: String,
    pub backend: Backend,
    /// Length of the speech that was produced.
    pub audio_ms: u64,
    /// Time needed to produce it (voice already loaded).
    pub processing_ms: u64,
}

impl BenchmarkResult {
    /// How many times faster than real time the peer is. This is the basis of
    /// the speech score.
    pub fn speed(&self) -> f64 {
        self.audio_ms as f64 / self.processing_ms.max(1) as f64
    }
}

/// Asks a peer to measure its speed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkRequest {
    /// Voice to benchmark. The same one for every peer, so that scores can be compared.
    pub voice: VoiceSpec,
}

/// Response body of the peers' voice list ([`crate::PEER_VOICES_PATH`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceList {
    pub voices: Vec<VoiceSpec>,
    /// The voice every peer is measured with. `None` while the server has no voices.
    pub benchmark: Option<VoiceSpec>,
}

/// Request body of the enrollment endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub master_password: String,
    pub name: String,
    /// The peer's X25519 public key (URL-safe base64).
    pub public_key: String,
    pub client_version: String,
}

/// Response body of the enrollment endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnrollResponse {
    pub peer_id: Uuid,
    pub token: String,
    pub token_ttl_days: u32,
}

/// Messages sent from a peer to the server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerMessage {
    /// First message after connecting.
    Hello {
        protocol_version: u32,
        client_version: String,
        device: DeviceInfo,
        /// Model hashes of the voices available on disk.
        voices: Vec<String>,
        busy: bool,
        /// The peer can send audio as [`crate::speech::encode_audio`] prepares it. Peers
        /// older than this field cannot.
        #[serde(default)]
        coded_audio: bool,
        /// The peer understands [`ServerMessage::Score`]. Peers older than this field do not.
        #[serde(default)]
        wants_score: bool,
    },
    /// The set of voices on disk changed (download finished or voice removed).
    Voices { voices: Vec<String> },
    /// A benchmark finished.
    Benchmark { result: BenchmarkResult },
    /// Answer to [`ServerMessage::Offer`].
    OfferReply {
        job_id: Uuid,
        accept: bool,
        reason: Option<String>,
    },
    /// The job is done and all its audio was sent. `sealed` holds a [`crate::speech::SpeechResult`],
    /// sealed as the last chunk of the audio stream.
    JobFinished { job_id: Uuid, seq: u32, sealed: String },
    /// The job failed on this peer.
    JobFailed {
        job_id: Uuid,
        error: String,
        /// False when the text itself is the problem and retrying elsewhere is pointless.
        retryable: bool,
    },
}

/// Reason a peer gives when it declines an offer because the voice is missing.
/// The peer starts downloading the voice at the same time.
pub const DECLINE_VOICE_MISSING: &str = "voice_missing";

/// Reason a peer gives when it is already working.
pub const DECLINE_BUSY: &str = "busy";

/// Messages sent from the server to a peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Answer to [`PeerMessage::Hello`].
    Welcome {
        peer_id: Uuid,
        server_version: String,
        /// Every voice the server offers.
        voices: Vec<VoiceSpec>,
        /// The server has no valid score for this peer yet.
        benchmark: Option<BenchmarkRequest>,
        /// The score the server already has for this peer. Servers older than this field
        /// do not send it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        score: Option<f64>,
    },
    /// The peer's score changed after a job. Only sent to peers that want it.
    Score { score: f64 },
    /// The server's voices changed. Replaces the previous list.
    Voices { voices: Vec<VoiceSpec> },
    /// "Are you there and free?" for a job.
    Offer {
        job_id: Uuid,
        voice: VoiceSpec,
        /// Length of the text in characters.
        text_chars: u64,
    },
    /// The text of the job that was just offered.
    Text {
        job_id: Uuid,
        /// Server's ephemeral X25519 public key (URL-safe base64).
        ephemeral_public_key: String,
        /// Sealed JSON of a [`crate::speech::SpeechTask`] (URL-safe base64).
        sealed: String,
    },
    /// Stop working on a job.
    Cancel { job_id: Uuid },
    /// Please run a benchmark.
    RunBenchmark { request: BenchmarkRequest },
    /// The peer was revoked and must enroll again.
    Revoked,
}

/// Encodes sealed bytes for a JSON field.
pub fn encode_sealed(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Decodes a sealed JSON field.
pub fn decode_sealed(text: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_are_tagged() {
        let msg = PeerMessage::OfferReply {
            job_id: Uuid::nil(),
            accept: true,
            reason: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"offer_reply\""));
        let back: PeerMessage = serde_json::from_str(&json).unwrap();
        assert!(matches!(back, PeerMessage::OfferReply { accept: true, .. }));
    }

    #[test]
    fn hello_of_older_peers_still_parses() {
        let json = r#"{"type":"hello","protocol_version":1,"client_version":"0.1.0","device":{"hostname":"h","os":"o","arch":"a","cpu_name":"c","cpu_threads":8,"memory_total":0,"gpus":[],"backend":"cpu","accelerator":"c"},"voices":[],"busy":false}"#;
        let hello: PeerMessage = serde_json::from_str(json).unwrap();
        assert!(matches!(
            hello,
            PeerMessage::Hello {
                coded_audio: false,
                wants_score: false,
                ..
            }
        ));
    }

    #[test]
    fn welcome_of_older_servers_still_parses() {
        let json = r#"{"type":"welcome","peer_id":"00000000-0000-0000-0000-000000000000","server_version":"0.1.0","voices":[],"benchmark":null}"#;
        let welcome: ServerMessage = serde_json::from_str(json).unwrap();
        assert!(matches!(welcome, ServerMessage::Welcome { score: None, .. }));
    }

    #[test]
    fn backends_round_trip() {
        for backend in Backend::ALL {
            assert_eq!(backend.as_str().parse::<Backend>().unwrap(), backend);
            assert_eq!(serde_json::to_string(&backend).unwrap(), format!("\"{backend}\""));
        }
        assert!("cuda".parse::<Backend>().is_err());
    }

    #[test]
    fn benchmark_speed() {
        let b = BenchmarkResult {
            voice: "en_US-lessac-medium".into(),
            backend: Backend::Cpu,
            audio_ms: 11_000,
            processing_ms: 1_000,
        };
        assert!((b.speed() - 11.0).abs() < f64::EPSILON);
    }
}
