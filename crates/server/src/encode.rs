//! Turning 16-bit mono audio into the formats callers ask for.
//!
//! Every encoder works incrementally, so speech can be sent while it is produced.
//! Only FLAC and the exact WAV header need the whole audio first.

use std::ffi::c_int;

use anyhow::{Context, anyhow, bail};
use mp3lame_encoder::{Bitrate, Builder, FlushGap, MonoPcm, Quality};
use ogg::writing::{PacketWriteEndInfo, PacketWriter};

/// An audio format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    Wav,
    Mp3,
    Opus,
    Flac,
    /// Raw 16-bit little-endian samples.
    Pcm,
}

impl AudioFormat {
    pub const NAMES: &'static str = "wav, mp3, opus, flac or pcm";

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "wav" => Some(Self::Wav),
            "mp3" => Some(Self::Mp3),
            "opus" | "ogg" => Some(Self::Opus),
            "flac" => Some(Self::Flac),
            "pcm" => Some(Self::Pcm),
            _ => None,
        }
    }

    pub fn content_type(self, sample_rate: u32) -> String {
        match self {
            Self::Wav => "audio/wav".into(),
            Self::Mp3 => "audio/mpeg".into(),
            Self::Opus => "audio/ogg; codecs=opus".into(),
            Self::Flac => "audio/flac".into(),
            Self::Pcm => format!("audio/pcm; rate={sample_rate}; channels=1"),
        }
    }
}

/// A WAV header. `data_len` is `None` while the length is not known yet.
fn wav_header(sample_rate: u32, data_len: Option<u32>) -> Vec<u8> {
    let data_len = data_len.unwrap_or(u32::MAX - 36);
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(data_len.saturating_add(36)).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&sample_rate.to_le_bytes());
    h.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_len.to_le_bytes());
    h
}

fn to_bytes(pcm: &[i16]) -> Vec<u8> {
    phonarelay_protocol::frames::pcm_to_bytes(pcm)
}

/// An incremental encoder. Call `push` for every piece of audio, then `finish`.
pub enum Encoder {
    /// WAV with a header that is still to be sent.
    Wav {
        sample_rate: u32,
        started: bool,
    },
    Pcm {
        resampler: Option<Resampler>,
    },
    Mp3(Box<mp3lame_encoder::Encoder>),
    Opus(Box<OpusStream>),
    Flac {
        sample_rate: u32,
        samples: Vec<i32>,
    },
}

impl Encoder {
    pub fn new(format: AudioFormat, sample_rate: u32) -> anyhow::Result<Self> {
        Ok(match format {
            AudioFormat::Wav => Self::Wav {
                sample_rate,
                started: false,
            },
            AudioFormat::Pcm => Self::Pcm { resampler: None },
            AudioFormat::Mp3 => Self::Mp3(Box::new(mp3_encoder(sample_rate)?)),
            AudioFormat::Opus => Self::Opus(Box::new(OpusStream::new(sample_rate)?)),
            AudioFormat::Flac => Self::Flac {
                sample_rate,
                samples: Vec::new(),
            },
        })
    }

    /// Raw samples at another rate than the voice's own.
    pub fn pcm_at(from: u32, to: u32) -> Self {
        Self::Pcm {
            resampler: (from != to).then(|| Resampler::new(from, to)),
        }
    }

    pub fn push(&mut self, pcm: &[i16]) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Wav { sample_rate, started } => {
                let mut out = if std::mem::replace(started, true) {
                    Vec::new()
                } else {
                    wav_header(*sample_rate, None)
                };
                out.extend(to_bytes(pcm));
                Ok(out)
            }
            Self::Pcm { resampler } => Ok(match resampler {
                Some(resampler) => to_bytes(&resampler.push(pcm)),
                None => to_bytes(pcm),
            }),
            Self::Mp3(encoder) => {
                let mut out = Vec::with_capacity(mp3lame_encoder::max_required_buffer_size(pcm.len()));
                encoder
                    .encode_to_vec(MonoPcm(pcm), &mut out)
                    .map_err(|e| anyhow!("MP3 encoding failed: {e}"))?;
                Ok(out)
            }
            Self::Opus(stream) => stream.push(pcm),
            Self::Flac { samples, .. } => {
                samples.extend(pcm.iter().map(|&s| i32::from(s)));
                Ok(Vec::new())
            }
        }
    }

    pub fn finish(self) -> anyhow::Result<Vec<u8>> {
        match self {
            Self::Wav { sample_rate, started } => Ok(if started {
                Vec::new()
            } else {
                wav_header(sample_rate, Some(0))
            }),
            Self::Pcm { resampler } => Ok(resampler.map_or_else(Vec::new, |r| to_bytes(&r.finish()))),
            Self::Mp3(mut encoder) => {
                let mut out = Vec::with_capacity(8192);
                encoder
                    .flush_to_vec::<FlushGap>(&mut out)
                    .map_err(|e| anyhow!("MP3 encoding failed: {e}"))?;
                Ok(out)
            }
            Self::Opus(stream) => stream.finish(),
            Self::Flac { sample_rate, samples } => flac(sample_rate, &samples),
        }
    }
}

/// Encodes complete audio.
pub fn encode(format: AudioFormat, sample_rate: u32, pcm: &[i16]) -> anyhow::Result<Vec<u8>> {
    if format == AudioFormat::Wav {
        let len = u32::try_from(pcm.len() * 2).context("the audio is too long for a WAV file")?;
        let mut out = wav_header(sample_rate, Some(len));
        out.extend(to_bytes(pcm));
        return Ok(out);
    }
    let mut encoder = Encoder::new(format, sample_rate)?;
    let mut out = encoder.push(pcm)?;
    out.extend(encoder.finish()?);
    Ok(out)
}

fn mp3_encoder(sample_rate: u32) -> anyhow::Result<mp3lame_encoder::Encoder> {
    let fail = |e: mp3lame_encoder::BuildError| anyhow!("the MP3 encoder does not support this audio: {e}");
    let mut builder = Builder::new().context("the MP3 encoder could not be started")?;
    builder.set_num_channels(1).map_err(fail)?;
    builder.set_sample_rate(sample_rate).map_err(fail)?;
    builder
        .set_brate(if sample_rate > 24_000 {
            Bitrate::Kbps96
        } else {
            Bitrate::Kbps64
        })
        .map_err(fail)?;
    builder.set_quality(Quality::Good).map_err(fail)?;
    // The tag would have to be filled in afterwards, which a stream cannot do.
    builder.set_to_write_vbr_tag(false).map_err(fail)?;
    builder.build().map_err(fail)
}

fn flac(sample_rate: u32, samples: &[i32]) -> anyhow::Result<Vec<u8>> {
    use flacenc::component::BitRepr;
    use flacenc::error::Verify;
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, e)| anyhow!("FLAC settings: {e}"))?;
    let source = flacenc::source::MemSource::from_samples(samples, 1, 16, sample_rate as usize);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|e| anyhow!("FLAC encoding failed: {e:?}"))?;
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream
        .write(&mut sink)
        .map_err(|e| anyhow!("FLAC encoding failed: {e:?}"))?;
    let mut out = sink.as_slice().to_vec();
    // flacenc counts the shorter last block as the smallest one. The format leaves it out,
    // and strict decoders otherwise expect blocks of varying size.
    if out.len() >= 12 && out.starts_with(b"fLaC") {
        out.copy_within(10..12, 8);
    }
    Ok(out)
}

/// Opus frames of 20 ms in an Ogg container.
pub struct OpusStream {
    encoder: OpusEncoder,
    resampler: Option<Resampler>,
    /// Samples per frame at the encoder's rate, and how many 48 kHz samples that is.
    frame: usize,
    factor_48k: u64,
    pending: Vec<i16>,
    writer: PacketWriter<'static, Vec<u8>>,
    /// The last packet is held back, because the end has to be marked on it.
    held: Option<Vec<u8>>,
    packets: u64,
    samples_in: u64,
    pre_skip: u64,
}

const OGG_SERIAL: u32 = 0x5048_4f4e;

impl OpusStream {
    fn new(sample_rate: u32) -> anyhow::Result<Self> {
        let rate = [8_000, 12_000, 16_000, 24_000, 48_000]
            .into_iter()
            .find(|r| *r >= sample_rate)
            .unwrap_or(48_000);
        let encoder = OpusEncoder::new(rate)?;
        let factor_48k = u64::from(48_000 / rate);
        let pre_skip = encoder.lookahead()? * factor_48k;
        let mut writer = PacketWriter::new(Vec::new());
        let mut head = b"OpusHead\x01\x01".to_vec();
        head.extend_from_slice(&u16::try_from(pre_skip)?.to_le_bytes());
        head.extend_from_slice(&sample_rate.to_le_bytes());
        head.extend_from_slice(&[0, 0, 0]);
        writer.write_packet(head, OGG_SERIAL, PacketWriteEndInfo::EndPage, 0)?;
        let vendor = b"PhonaRelay";
        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes());
        writer.write_packet(tags, OGG_SERIAL, PacketWriteEndInfo::EndPage, 0)?;
        Ok(Self {
            encoder,
            resampler: (rate != sample_rate).then(|| Resampler::new(sample_rate, rate)),
            frame: (rate / 50) as usize,
            factor_48k,
            pending: Vec::new(),
            writer,
            held: None,
            packets: 0,
            samples_in: 0,
            pre_skip,
        })
    }

    fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(self.writer.inner_mut())
    }

    fn encode_pending(&mut self) -> anyhow::Result<()> {
        let full = self.pending.len() / self.frame * self.frame;
        let frames: Vec<i16> = self.pending.drain(..full).collect();
        for frame in frames.chunks(self.frame) {
            let packet = self.encoder.encode(frame)?;
            if let Some(held) = self.held.replace(packet) {
                self.packets += 1;
                let position = self.packets * self.frame as u64 * self.factor_48k;
                // One page per second keeps both the overhead and the delay small.
                let end = if self.packets.is_multiple_of(50) {
                    PacketWriteEndInfo::EndPage
                } else {
                    PacketWriteEndInfo::NormalPacket
                };
                self.writer.write_packet(held, OGG_SERIAL, end, position)?;
            }
        }
        Ok(())
    }

    fn add(&mut self, pcm: &[i16]) {
        self.samples_in += pcm.len() as u64;
        self.pending.extend_from_slice(pcm);
    }

    fn push(&mut self, pcm: &[i16]) -> anyhow::Result<Vec<u8>> {
        match &mut self.resampler {
            Some(resampler) => {
                let pcm = resampler.push(pcm);
                self.add(&pcm);
            }
            None => self.add(pcm),
        }
        self.encode_pending()?;
        Ok(self.take_output())
    }

    fn finish(mut self) -> anyhow::Result<Vec<u8>> {
        if let Some(resampler) = self.resampler.take() {
            let rest = resampler.finish();
            self.add(&rest);
        }
        // Pad with silence until the encoder has given back everything it delays.
        let end = self.samples_in * self.factor_48k + self.pre_skip;
        let frame_48k = self.frame as u64 * self.factor_48k;
        let needed = usize::try_from(end.div_ceil(frame_48k).max(1) - self.packets - u64::from(self.held.is_some()))?;
        self.pending.resize(needed * self.frame, 0);
        self.encode_pending()?;
        if let Some(last) = self.held.take() {
            self.writer
                .write_packet(last, OGG_SERIAL, PacketWriteEndInfo::EndStream, end)?;
        }
        Ok(self.take_output())
    }
}

/// A safe wrapper around libopus' encoder.
struct OpusEncoder(*mut opusic_sys::OpusEncoder);

// SAFETY: the encoder is plain memory without ties to a thread, and only used through `&mut`.
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    fn new(rate: u32) -> anyhow::Result<Self> {
        let mut error: c_int = 0;
        // SAFETY: valid arguments; the result is checked before use.
        let ptr =
            unsafe { opusic_sys::opus_encoder_create(rate as i32, 1, opusic_sys::OPUS_APPLICATION_AUDIO, &mut error) };
        if ptr.is_null() || error != opusic_sys::OPUS_OK {
            bail!("the Opus encoder could not be started (error {error})");
        }
        let encoder = Self(ptr);
        // SAFETY: a live encoder and an integer argument, as this request expects.
        let rc = unsafe { opusic_sys::opus_encoder_ctl(ptr, opusic_sys::OPUS_SET_BITRATE_REQUEST, 48_000 as c_int) };
        if rc != opusic_sys::OPUS_OK {
            bail!("the Opus encoder refused its bitrate (error {rc})");
        }
        Ok(encoder)
    }

    fn lookahead(&self) -> anyhow::Result<u64> {
        let mut value: i32 = 0;
        // SAFETY: a live encoder and a pointer to an i32, as this request expects.
        let rc = unsafe {
            opusic_sys::opus_encoder_ctl(self.0, opusic_sys::OPUS_GET_LOOKAHEAD_REQUEST, &mut value as *mut i32)
        };
        if rc != opusic_sys::OPUS_OK {
            bail!("the Opus encoder did not report its delay (error {rc})");
        }
        Ok(u64::try_from(value)?)
    }

    fn encode(&mut self, frame: &[i16]) -> anyhow::Result<Vec<u8>> {
        let mut packet = vec![0u8; 1500];
        // SAFETY: both buffers are valid for the given lengths; the frame length is a legal 20 ms.
        let n = unsafe {
            opusic_sys::opus_encode(
                self.0,
                frame.as_ptr(),
                frame.len() as c_int,
                packet.as_mut_ptr(),
                packet.len() as i32,
            )
        };
        packet.truncate(usize::try_from(n).map_err(|_| anyhow!("Opus encoding failed (error {n})"))?);
        Ok(packet)
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        // SAFETY: created by opus_encoder_create and dropped once.
        unsafe { opusic_sys::opus_encoder_destroy(self.0) };
    }
}

/// Changes the sample rate with a windowed sinc filter, piece by piece.
pub struct Resampler {
    from: u64,
    to: u64,
    /// Input that later output still needs; `offset` is the position of its first sample.
    input: Vec<i16>,
    offset: i64,
    next_out: u64,
    /// Highest frequency to keep, relative to the input's.
    cutoff: f64,
    half_width: i64,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        // Lowering the rate has to remove everything the new rate cannot hold.
        let cutoff = if to < from {
            0.95 * f64::from(to) / f64::from(from)
        } else {
            1.0
        };
        Self {
            cutoff,
            half_width: (16.0 / cutoff).ceil() as i64,
            from: from.into(),
            to: to.into(),
            input: Vec::new(),
            offset: 0,
            next_out: 0,
        }
    }

    fn sample(&self, position: f64) -> i16 {
        let center = position.floor() as i64;
        let mut sum = 0.0;
        let mut weights = 0.0;
        for i in center - self.half_width + 1..=center + self.half_width {
            let x = position - i as f64;
            let window = 0.5 + 0.5 * (std::f64::consts::PI * x / self.half_width as f64).cos();
            let angle = std::f64::consts::PI * x * self.cutoff;
            let weight = window * if angle.abs() < 1e-9 { 1.0 } else { angle.sin() / angle };
            weights += weight;
            let value = usize::try_from(i - self.offset).ok().and_then(|i| self.input.get(i));
            sum += weight * f64::from(value.copied().unwrap_or(0));
        }
        (sum / weights).round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
    }

    /// Produces output up to the input position `end`.
    fn run(&mut self, end: i64) -> Vec<i16> {
        let mut out = Vec::new();
        loop {
            let scaled = self.next_out * self.from;
            if (scaled / self.to) as i64 >= end {
                break;
            }
            let position = (scaled / self.to) as f64 + (scaled % self.to) as f64 / self.to as f64;
            out.push(self.sample(position));
            self.next_out += 1;
        }
        let keep_from = (self.next_out * self.from / self.to) as i64 - self.half_width;
        let drop = usize::try_from(keep_from - self.offset)
            .unwrap_or(0)
            .min(self.input.len());
        self.input.drain(..drop);
        self.offset += drop as i64;
        out
    }

    fn push(&mut self, pcm: &[i16]) -> Vec<i16> {
        self.input.extend_from_slice(pcm);
        self.run(self.offset + self.input.len() as i64 - self.half_width)
    }

    fn finish(mut self) -> Vec<i16> {
        self.run(self.offset + self.input.len() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::codecs::audio::AudioDecoderOptions;
    use symphonia::core::codecs::registry::CodecRegistry;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::formats::{FormatOptions, TrackType};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;

    const TONE: f64 = 440.0;

    fn tone(rate: u32, seconds: f64) -> Vec<i16> {
        (0..(f64::from(rate) * seconds) as usize)
            .map(|i| ((i as f64 * TONE * std::f64::consts::TAU / f64::from(rate)).sin() * 12_000.0) as i16)
            .collect()
    }

    /// Decodes a file with an independent decoder: sample rate and samples.
    fn decode(data: Vec<u8>) -> (u32, Vec<f32>) {
        let mut codecs = CodecRegistry::new();
        symphonia::default::register_enabled_codecs(&mut codecs);
        codecs.register_audio_decoder::<symphonia_adapter_libopus::OpusDecoder>();
        let source = MediaSourceStream::new(Box::new(std::io::Cursor::new(data)), Default::default());
        let mut format = symphonia::default::get_probe()
            .probe(
                &Hint::new(),
                source,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .unwrap();
        let track = format.default_track(TrackType::Audio).unwrap();
        let params = track.codec_params.as_ref().unwrap().audio().unwrap().clone();
        let mut decoder = codecs
            .make_audio_decoder(&params, &AudioDecoderOptions::default())
            .unwrap();
        let mut samples = Vec::new();
        while let Ok(Some(packet)) = format.next_packet() {
            let buffer = decoder.decode(&packet).unwrap();
            let mut piece: Vec<f32> = Vec::new();
            buffer.copy_to_vec_interleaved(&mut piece);
            samples.extend(piece);
        }
        (params.sample_rate.unwrap(), samples)
    }

    /// Frequency measured by counting zero crossings in the middle of the audio.
    fn frequency(rate: u32, samples: &[f32]) -> f64 {
        let middle = &samples[samples.len() / 4..samples.len() * 3 / 4];
        let crossings = middle.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count();
        crossings as f64 / 2.0 / (middle.len() as f64 / f64::from(rate))
    }

    fn check(format: AudioFormat, rate: u32) {
        let pcm = tone(rate, 2.0);
        // In uneven pieces, as sentences arrive.
        let mut encoder = Encoder::new(format, rate).unwrap();
        let mut streamed = Vec::new();
        for piece in pcm.chunks(7_777) {
            streamed.extend(encoder.push(piece).unwrap());
        }
        streamed.extend(encoder.finish().unwrap());
        for data in [streamed, encode(format, rate, &pcm).unwrap()] {
            let (out_rate, samples) = decode(data);
            let seconds = samples.len() as f64 / f64::from(out_rate);
            assert!((seconds - 2.0).abs() < 0.15, "{format:?} {rate}: {seconds} s");
            let hz = frequency(out_rate, &samples);
            assert!((hz - TONE).abs() < 3.0, "{format:?} {rate}: {hz} Hz");
            let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
            assert!((0.3..0.45).contains(&peak), "{format:?} {rate}: peak {peak}");
        }
    }

    #[test]
    fn every_format_decodes_to_the_same_sound() {
        for rate in [16_000, 22_050, 44_100] {
            for format in [AudioFormat::Mp3, AudioFormat::Opus, AudioFormat::Flac] {
                check(format, rate);
            }
        }
        let wav = encode(AudioFormat::Wav, 22_050, &tone(22_050, 1.0)).unwrap();
        let (rate, samples) = decode(wav);
        assert_eq!((rate, samples.len()), (22_050, 22_050));
    }

    #[test]
    fn raw_formats_are_exact() {
        assert_eq!(encode(AudioFormat::Pcm, 16_000, &[1, -2]).unwrap(), [1, 0, 0xfe, 0xff]);
        let mut encoder = Encoder::new(AudioFormat::Wav, 16_000).unwrap();
        assert_eq!(encoder.push(&[5]).unwrap().len(), 46);
        assert_eq!(encoder.push(&[6]).unwrap(), [6, 0]);
        assert!(encoder.finish().unwrap().is_empty());
    }

    #[test]
    fn empty_audio_is_still_a_file() {
        for format in [AudioFormat::Wav, AudioFormat::Mp3, AudioFormat::Opus, AudioFormat::Flac] {
            encode(format, 22_050, &[]).unwrap_or_else(|e| panic!("{format:?}: {e:#}"));
        }
    }

    #[test]
    fn resampling_in_pieces_equals_resampling_at_once() {
        let pcm = tone(22_050, 0.5);
        let mut whole = Resampler::new(22_050, 24_000);
        let mut expected = whole.push(&pcm);
        expected.extend(whole.finish());
        assert_eq!(expected.len(), 12_000);
        let mut pieces = Resampler::new(22_050, 24_000);
        let mut actual = Vec::new();
        for piece in pcm.chunks(13) {
            actual.extend(pieces.push(piece));
        }
        actual.extend(pieces.finish());
        assert_eq!(actual, expected);
    }

    #[test]
    fn lowering_the_rate_keeps_speech_and_removes_what_does_not_fit() {
        let convert = |hz: f64| {
            let pcm: Vec<i16> = (0..22_050)
                .map(|i| ((f64::from(i) * hz * std::f64::consts::TAU / 44_100.0).sin() * 12_000.0) as i16)
                .collect();
            let mut encoder = Encoder::pcm_at(44_100, 24_000);
            let mut bytes = encoder.push(&pcm).unwrap();
            bytes.extend(encoder.finish().unwrap());
            let out = phonarelay_protocol::frames::bytes_to_pcm(&bytes);
            assert_eq!(out.len(), 12_000);
            out[1000..11_000].iter().map(|s| s.unsigned_abs()).max().unwrap()
        };
        assert!((11_500..12_500).contains(&convert(440.0)));
        assert!(convert(18_000.0) < 200);
    }
}
