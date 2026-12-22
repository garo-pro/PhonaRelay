//! What a peer is asked to say, and what it reports when it is done.

use serde::{Deserialize, Serialize};

/// How to say the text. Unset values mean the voice's own defaults.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpeechOptions {
    /// Speaker number of a multi-speaker voice.
    pub speaker: Option<u32>,
    /// Duration factor relative to the voice's own pace: 0.5 is twice as fast, 2.0 half as fast.
    pub length_scale: Option<f32>,
    /// Variation of the voice.
    pub noise_scale: Option<f32>,
    /// Variation of the phoneme lengths.
    pub noise_w_scale: Option<f32>,
    /// Pause added between two sentences.
    pub sentence_silence_ms: u32,
}

/// The content of a job (or of one part of a split job), sent encrypted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeechTask {
    pub text: String,
    pub options: SpeechOptions,
}

/// The report that ends a job. The audio itself was sent before it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechResult {
    pub sample_rate: u32,
    /// Number of samples sent; lets the server notice missing audio.
    pub sample_count: u64,
    /// Wall-clock time the peer spent speaking, in milliseconds.
    pub processing_ms: u64,
    /// Time from receiving the text to the first audio.
    pub first_audio_ms: Option<u64>,
}

/// Length of `samples` mono samples in milliseconds.
pub fn duration_ms(samples: u64, sample_rate: u32) -> u64 {
    samples.saturating_mul(1000) / u64::from(sample_rate.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration_ms(22_050, 22_050), 1000);
        assert_eq!(duration_ms(8_000, 16_000), 500);
        assert_eq!(duration_ms(5, 0), 5000);
    }
}
