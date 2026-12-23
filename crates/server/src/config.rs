//! Server configuration (TOML).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use phonarelay_protocol::voices::is_valid_name;
use serde::{Deserialize, Serialize};

/// Longest pause between sentences.
pub const MAX_SENTENCE_SILENCE_MS: u32 = 10_000;

/// The complete server configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    pub server: ServerSection,
    #[serde(default)]
    pub tls: Option<TlsSection>,
    pub enrollment: EnrollmentSection,
    #[serde(default)]
    pub voices: VoicesSection,
    #[serde(default)]
    pub speech: SpeechSection,
    #[serde(default)]
    pub scheduling: SchedulingSection,
    #[serde(default)]
    pub splitting: SplittingSection,
    #[serde(default)]
    pub api: ApiSection,
    #[serde(default)]
    pub openai: OpenAiSection,
    #[serde(default)]
    pub rate_limit: RateLimitSection,
    #[serde(default)]
    pub logging: LoggingSection,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSection {
    /// Address to listen on, e.g. "0.0.0.0:8444".
    pub bind: SocketAddr,
    /// Directory for the database (and logs unless configured otherwise).
    pub data_dir: PathBuf,
    /// Use the X-Forwarded-For header for client addresses (only behind a trusted proxy).
    #[serde(default)]
    pub trust_forwarded_for: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsSection {
    /// PEM certificate chain.
    pub cert: PathBuf,
    /// PEM private key.
    pub key: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentSection {
    /// Master password in plain text. Prefer `master_password_hash`.
    #[serde(default)]
    pub master_password: Option<String>,
    /// Argon2 hash of the master password (create one with `phonarelay-server hash-password`).
    #[serde(default)]
    pub master_password_hash: Option<String>,
    /// Peers that have not connected for this many days lose their token.
    #[serde(default = "default_ttl_days")]
    pub peer_token_ttl_days: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoicesSection {
    /// Directory of the voice files (default: <data_dir>/voices).
    #[serde(default)]
    pub directory: Option<PathBuf>,
    /// Piper voices the server downloads by itself when they are missing.
    #[serde(default = "default_install")]
    pub install: Vec<String>,
    /// The voice for requests that name none.
    #[serde(default = "default_voice")]
    pub default: String,
    /// The voice all peers are measured with (default: the default voice).
    #[serde(default)]
    pub benchmark: Option<String>,
    /// API requests may choose a voice.
    #[serde(default = "yes")]
    pub allow_request_override: bool,
    /// Other names for voices.
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpeechSection {
    /// Longest text a request may contain.
    #[serde(default = "default_max_text_chars")]
    pub max_text_chars: usize,
    /// Pause between sentences unless the request sets one.
    #[serde(default = "default_sentence_silence")]
    pub sentence_silence_ms: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiSection {
    /// API requests may choose or exclude peers (`peer`, `peer_mode`, `exclude_peer`).
    #[serde(default)]
    pub allow_peer_selection: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAiSection {
    /// Serve the OpenAI compatible endpoints under `/v1`.
    #[serde(default = "yes")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchedulingSection {
    /// How long a peer may take to accept a job offer.
    #[serde(default = "default_offer_timeout")]
    pub offer_timeout_secs: u64,
    /// How long a job may wait for a free peer.
    #[serde(default = "default_queue_timeout")]
    pub queue_timeout_secs: u64,
    /// How often a job is handed to another peer after failures.
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    /// A peer that sends no audio for this long has failed.
    #[serde(default = "default_stall_timeout")]
    pub stall_timeout_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplittingSection {
    /// Split long texts between sentences and let several peers speak the parts.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Only texts with at least this many characters are split.
    #[serde(default = "default_min_chars")]
    pub min_chars: usize,
    /// No part is shorter than this.
    #[serde(default = "default_min_part")]
    pub min_part_chars: usize,
    #[serde(default = "default_max_parts")]
    pub max_parts: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitSection {
    /// Sustained requests per minute and API token.
    #[serde(default = "default_rpm")]
    pub requests_per_minute: u32,
    /// Requests an API token may send in a burst.
    #[serde(default = "default_burst")]
    pub burst: u32,
    /// Jobs per API token that may be queued or running at once.
    #[serde(default = "default_active_jobs")]
    pub max_active_jobs_per_token: u32,
    /// Enrollment attempts per minute and client address.
    #[serde(default = "default_enroll_rpm")]
    pub enroll_attempts_per_minute: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingSection {
    /// trace, debug, info, warn or error (RUST_LOG overrides it).
    #[serde(default = "default_log_level")]
    pub level: String,
    /// "text" or "json".
    #[serde(default = "default_log_format")]
    pub format: String,
    /// Directory for daily rotated log files (default: <data_dir>/logs).
    #[serde(default)]
    pub dir: Option<PathBuf>,
}

fn yes() -> bool {
    true
}
fn default_install() -> Vec<String> {
    vec![default_voice()]
}
fn default_max_text_chars() -> usize {
    100_000
}
fn default_sentence_silence() -> u32 {
    200
}
fn default_ttl_days() -> u32 {
    14
}
fn default_voice() -> String {
    "en_US-lessac-medium".to_string()
}
fn default_offer_timeout() -> u64 {
    5
}
fn default_queue_timeout() -> u64 {
    300
}
fn default_max_attempts() -> u32 {
    3
}
fn default_stall_timeout() -> u64 {
    60
}
fn default_min_chars() -> usize {
    1_500
}
fn default_min_part() -> usize {
    500
}
fn default_max_parts() -> usize {
    8
}
fn default_rpm() -> u32 {
    120
}
fn default_burst() -> u32 {
    30
}
fn default_active_jobs() -> u32 {
    16
}
fn default_enroll_rpm() -> u32 {
    5
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_log_format() -> String {
    "text".to_string()
}

impl Default for VoicesSection {
    fn default() -> Self {
        Self {
            directory: None,
            install: default_install(),
            default: default_voice(),
            benchmark: None,
            allow_request_override: true,
            aliases: BTreeMap::new(),
        }
    }
}

impl Default for SpeechSection {
    fn default() -> Self {
        Self {
            max_text_chars: default_max_text_chars(),
            sentence_silence_ms: default_sentence_silence(),
        }
    }
}

impl Default for OpenAiSection {
    fn default() -> Self {
        Self { enabled: true }
    }
}

impl Default for SchedulingSection {
    fn default() -> Self {
        Self {
            offer_timeout_secs: default_offer_timeout(),
            queue_timeout_secs: default_queue_timeout(),
            max_attempts: default_max_attempts(),
            stall_timeout_secs: default_stall_timeout(),
        }
    }
}

impl Default for SplittingSection {
    fn default() -> Self {
        Self {
            enabled: true,
            min_chars: default_min_chars(),
            min_part_chars: default_min_part(),
            max_parts: default_max_parts(),
        }
    }
}

impl Default for RateLimitSection {
    fn default() -> Self {
        Self {
            requests_per_minute: default_rpm(),
            burst: default_burst(),
            max_active_jobs_per_token: default_active_jobs(),
            enroll_attempts_per_minute: default_enroll_rpm(),
        }
    }
}

impl Default for LoggingSection {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: default_log_format(),
            dir: None,
        }
    }
}

impl ServerConfig {
    /// Reads and validates a configuration file.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: ServerConfig = toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    /// Checks values that serde cannot check.
    pub fn validate(&self) -> anyhow::Result<()> {
        let e = &self.enrollment;
        match (&e.master_password, &e.master_password_hash) {
            (None, None) => bail!("enrollment: set master_password or master_password_hash"),
            (Some(_), Some(_)) => bail!("enrollment: set only one of master_password and master_password_hash"),
            (Some(p), None) if p.len() < 12 => {
                bail!("enrollment: the master password must be at least 12 characters long")
            }
            _ => {}
        }
        if e.peer_token_ttl_days == 0 {
            bail!("enrollment: peer_token_ttl_days must be at least 1");
        }
        let v = &self.voices;
        for name in v
            .install
            .iter()
            .chain([&v.default])
            .chain(&v.benchmark)
            .chain(v.aliases.values())
        {
            if !is_valid_name(name) {
                bail!("voices: '{name}' is not a voice name");
            }
        }
        if self.speech.max_text_chars == 0 {
            bail!("speech: max_text_chars must be at least 1");
        }
        if self.speech.sentence_silence_ms > MAX_SENTENCE_SILENCE_MS {
            bail!("speech: sentence_silence_ms must be at most {MAX_SENTENCE_SILENCE_MS}");
        }
        if self.scheduling.stall_timeout_secs == 0 {
            bail!("scheduling: stall_timeout_secs must be at least 1");
        }
        if self.splitting.max_parts == 0 || self.splitting.min_part_chars == 0 {
            bail!("splitting: max_parts and min_part_chars must be at least 1");
        }
        if self.rate_limit.requests_per_minute == 0 || self.rate_limit.burst == 0 {
            bail!("rate_limit: requests_per_minute and burst must be at least 1");
        }
        if !matches!(self.logging.format.as_str(), "text" | "json") {
            bail!("logging: format must be 'text' or 'json'");
        }
        Ok(())
    }

    pub fn voice_dir(&self) -> PathBuf {
        self.voices
            .directory
            .clone()
            .unwrap_or_else(|| self.server.data_dir.join("voices"))
    }

    pub fn database_path(&self) -> PathBuf {
        self.server.data_dir.join("phonarelay.sqlite3")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.logging
            .dir
            .clone()
            .unwrap_or_else(|| self.server.data_dir.join("logs"))
    }
}

/// A commented example configuration, written by `init-config`.
pub const EXAMPLE_CONFIG: &str = include_str!("../../../config/server.example.toml");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_is_valid() {
        let config: ServerConfig = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.validate().unwrap();
        assert!(config.voices.allow_request_override);
        assert_eq!(config.voices.install, ["en_US-lessac-medium"]);
        assert_eq!(config.voices.aliases["alloy"], "en_US-lessac-medium");
        assert_eq!(config.enrollment.peer_token_ttl_days, 14);
        assert!(config.openai.enabled);
    }

    #[test]
    fn openai_section_is_optional_and_can_be_disabled() {
        let example = EXAMPLE_CONFIG.replace("\r\n", "\n");
        let line = "\nenabled = true\n\n[scheduling]";
        assert!(example.contains("[openai]") && example.contains(line));
        let without = example.replace("[openai]", "").replace(line, "\n\n[scheduling]");
        let config: ServerConfig = toml::from_str(&without).unwrap();
        assert!(config.openai.enabled);
        let disabled = example.replace(line, "\nenabled = false\n\n[scheduling]");
        let config: ServerConfig = toml::from_str(&disabled).unwrap();
        assert!(!config.openai.enabled);
    }

    #[test]
    fn rejects_short_password_and_bad_voice_names() {
        let mut config: ServerConfig = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.enrollment.master_password = Some("short".into());
        assert!(config.validate().is_err());

        let mut config: ServerConfig = toml::from_str(EXAMPLE_CONFIG).unwrap();
        config.voices.default = "../nope".into();
        assert!(config.validate().is_err());
    }
}
