//! Voices the server hands out to its peers.
//!
//! A Piper voice is two files: the ONNX model and its JSON configuration. The
//! server owns them; peers download both from the server and verify the hashes.

use serde::{Deserialize, Serialize};

/// Everything a peer needs to download, verify and use a voice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceSpec {
    /// Name of the voice, e.g. "en_US-lessac-medium".
    pub name: String,
    /// Lower-case hex SHA-256 of the ONNX model.
    pub model_sha256: String,
    /// Size of the ONNX model in bytes.
    pub model_size: u64,
    /// Lower-case hex SHA-256 of the JSON configuration.
    pub config_sha256: String,
    /// Size of the JSON configuration in bytes.
    pub config_size: u64,
    /// Sample rate of the audio the voice produces.
    pub sample_rate: u32,
}

impl VoiceSpec {
    /// File name of the model in the peer's voice directory. It contains the
    /// hashes, so a voice that was replaced on the server gets a new file.
    pub fn model_file_name(&self) -> String {
        format!("{}.onnx", self.file_stem())
    }

    /// File name of the configuration in the peer's voice directory.
    pub fn config_file_name(&self) -> String {
        format!("{}.onnx.json", self.file_stem())
    }

    pub fn total_size(&self) -> u64 {
        self.model_size.saturating_add(self.config_size)
    }

    fn file_stem(&self) -> String {
        let prefix = |hash: &str| {
            hash.chars()
                .filter(char::is_ascii_hexdigit)
                .take(12)
                .collect::<String>()
        };
        format!(
            "{}-{}-{}",
            sanitize(&self.name),
            prefix(&self.model_sha256),
            prefix(&self.config_sha256)
        )
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .take(100)
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// True if `name` can be used as a voice name (and as a file name on the server).
pub fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 100
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(name: &str, hash: char) -> VoiceSpec {
        VoiceSpec {
            name: name.into(),
            model_sha256: hash.to_string().repeat(64),
            model_size: 10,
            config_sha256: "b".repeat(64),
            config_size: 5,
            sample_rate: 22_050,
        }
    }

    #[test]
    fn file_names_are_safe_and_follow_the_content() {
        let evil = spec("../evil", 'a');
        assert_eq!(evil.model_file_name(), "___evil-aaaaaaaaaaaa-bbbbbbbbbbbb.onnx");
        assert_eq!(evil.config_file_name(), format!("{}.json", evil.model_file_name()));
        let mut odd_hash = spec("x", 'a');
        odd_hash.model_sha256 = "../../..".into();
        assert!(!odd_hash.model_file_name().contains('/'));
        assert_ne!(spec("x", 'a').model_file_name(), spec("x", 'c').model_file_name());
        assert_eq!(evil.total_size(), 15);
    }

    #[test]
    fn names() {
        assert!(is_valid_name("en_US-lessac-medium"));
        assert!(is_valid_name("pt_PT-tugão-medium"));
        for bad in ["", ".hidden", "a/b", "a\\b", "..", "a b", "x."] {
            assert!(!is_valid_name(bad), "{bad}");
        }
    }
}
