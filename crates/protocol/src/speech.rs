//! What a peer is asked to say, and what it reports when it is done.

use serde::{Deserialize, Serialize};

use crate::codec;
use crate::frames::{bytes_to_pcm, pcm_to_bytes};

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
    /// Somebody listens while the text is spoken: the start of a sentence matters more
    /// than its end. Peers older than this field ignore it and send whole sentences.
    #[serde(default)]
    pub stream: bool,
    /// The server understands [`encode_audio`]. Otherwise the peer sends plain samples.
    #[serde(default)]
    pub coded_audio: bool,
}

/// How the audio in a message follows after its first byte.
const PLAIN: u8 = 0;
const COMPRESSED: u8 = 1;

/// Prepares audio for a server that asked for [`SpeechTask::coded_audio`]: a byte with the
/// format, then the samples as plain little-endian or compressed ([`codec`]), whichever is
/// smaller.
pub fn encode_audio(samples: &[i16]) -> Vec<u8> {
    let compressed = codec::compress(samples);
    let (format, content) = if compressed.len() < samples.len() * 2 {
        (COMPRESSED, compressed)
    } else {
        (PLAIN, pcm_to_bytes(samples))
    };
    let mut out = Vec::with_capacity(content.len() + 1);
    out.push(format);
    out.extend_from_slice(&content);
    out
}

/// Reads what [`encode_audio`] wrote. Returns `None` if it is damaged or in an unknown format.
pub fn decode_audio(data: &[u8]) -> Option<Vec<i16>> {
    match data.split_first()? {
        (&PLAIN, samples) if samples.len().is_multiple_of(2) => Some(bytes_to_pcm(samples)),
        (&COMPRESSED, content) => codec::decompress(content),
        _ => None,
    }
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

    #[test]
    fn coded_audio_round_trip() {
        let quiet = vec![3i16; 400];
        // Nothing to predict here, so it stays plain.
        let loud: Vec<i16> = (0..400i32).map(|i| (i * i * 7_919) as i16).collect();
        for (samples, format) in [(quiet, COMPRESSED), (loud, PLAIN), (vec![], PLAIN)] {
            let coded = encode_audio(&samples);
            assert_eq!(coded[0], format);
            assert_eq!(decode_audio(&coded), Some(samples));
        }
        assert_eq!(decode_audio(&[]), None);
        assert_eq!(decode_audio(&[PLAIN, 1]), None);
        assert_eq!(decode_audio(&[9, 1, 2]), None);
    }

    #[test]
    fn tasks_of_older_servers_still_parse() {
        let json = r#"{"text":"Hi.","options":{"speaker":null,"length_scale":null,"noise_scale":null,"noise_w_scale":null,"sentence_silence_ms":200}}"#;
        let task: SpeechTask = serde_json::from_str(json).unwrap();
        assert!(!task.stream && !task.coded_audio);
    }
}
