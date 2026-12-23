//! Lossless compression of the speech a peer sends to the server.
//!
//! Speech takes 44 kB per second as plain samples, and over a home connection sending
//! it easily takes as long as producing it. This saves about a third at next to no
//! cost: every block of samples is predicted from the samples before it, and the
//! small differences are written with Rice codes, the way FLAC does it.
//!
//! Layout, bits filled from the highest: the number of samples (32 bits), then blocks
//! of [`BLOCK`] samples: the predictor's order (2 bits), the Rice parameter (4 bits) and
//! one code per sample. A code is the difference in zigzag order (0, -1, 1, -2, ...), cut
//! into the part above the parameter in unary (ones, then a zero) and the bits below.

/// Samples per block. Speech changes quickly, so short blocks are worth their headers.
const BLOCK: usize = 128;

/// A unary part of this length is followed by the whole value in 20 bits.
const ESCAPE: u32 = 24;
const ESCAPE_BITS: u32 = 20;

const MAX_PARAMETER: u32 = 15;

#[derive(Default)]
struct BitWriter {
    out: Vec<u8>,
    /// Bits not written yet, in the lowest `count` bits.
    pending: u64,
    count: u32,
}

impl BitWriter {
    /// Writes the lowest `bits` bits of `value`, at most 32.
    fn put(&mut self, value: u32, bits: u32) {
        self.pending = self.pending << bits | u64::from(value);
        self.count += bits;
        while self.count >= 8 {
            self.count -= 8;
            self.out.push((self.pending >> self.count) as u8);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            self.put(0, 8 - self.count);
        }
        self.out
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pending: u64,
    count: u32,
}

impl BitReader<'_> {
    fn get(&mut self, bits: u32) -> Option<u32> {
        while self.count < bits {
            let (&byte, rest) = self.data.split_first()?;
            self.data = rest;
            self.pending = self.pending << 8 | u64::from(byte);
            self.count += 8;
        }
        self.count -= bits;
        Some((self.pending >> self.count & ((1 << bits) - 1)) as u32)
    }
}

/// What the samples before (the last one first) let expect.
fn predict(order: usize, before: [i32; 3]) -> i32 {
    match order {
        0 => 0,
        1 => before[0],
        2 => 2 * before[0] - before[1],
        _ => 3 * (before[0] - before[1]) + before[2],
    }
}

fn zigzag(difference: i32) -> u32 {
    (difference << 1 ^ difference >> 31) as u32
}

/// Compresses samples.
pub fn compress(samples: &[i16]) -> Vec<u8> {
    let mut writer = BitWriter {
        out: Vec::with_capacity(samples.len() * 3 / 2 + 16),
        ..BitWriter::default()
    };
    writer.put(samples.len() as u32, 32);
    let mut before = [0i32; 3];
    for block in samples.chunks(BLOCK) {
        let mut codes = [[0u32; BLOCK]; 4];
        let mut sums = [0u64; 4];
        for (i, &sample) in block.iter().enumerate() {
            let sample = i32::from(sample);
            for order in 0..4 {
                let code = zigzag(sample - predict(order, before));
                codes[order][i] = code;
                sums[order] += u64::from(code);
            }
            before = [sample, before[0], before[1]];
        }
        let order = (0..4).min_by_key(|&o| sums[o]).unwrap_or(0);
        let codes = &codes[order][..block.len()];
        // The best parameter is close to the logarithm of the average.
        let guess = (sums[order] / block.len() as u64).max(1).ilog2();
        let size = |parameter: u32| -> u64 {
            codes
                .iter()
                .map(|c| u64::from((c >> parameter).min(ESCAPE + ESCAPE_BITS) + parameter))
                .sum()
        };
        let parameter = (guess.saturating_sub(1)..=guess + 1)
            .map(|p| p.min(MAX_PARAMETER))
            .min_by_key(|&p| size(p))
            .unwrap_or(0);
        writer.put(order as u32, 2);
        writer.put(parameter, 4);
        for &code in codes {
            let high = code >> parameter;
            if high < ESCAPE {
                writer.put(((1 << high) - 1) << 1, high + 1);
                writer.put(code & ((1 << parameter) - 1), parameter);
            } else {
                writer.put((1 << ESCAPE) - 1, ESCAPE);
                writer.put(code, ESCAPE_BITS);
            }
        }
    }
    writer.finish()
}

/// Restores compressed samples. Returns `None` for anything `compress` did not produce.
pub fn decompress(data: &[u8]) -> Option<Vec<i16>> {
    let mut reader = BitReader {
        data,
        pending: 0,
        count: 0,
    };
    let len = reader.get(32)? as usize;
    // Every sample takes at least one bit, so a wrong length cannot take much memory.
    if len > data.len().saturating_mul(8) {
        return None;
    }
    let mut samples = Vec::with_capacity(len);
    let mut before = [0i32; 3];
    while samples.len() < len {
        let order = reader.get(2)? as usize;
        let parameter = reader.get(4)?;
        for _ in 0..BLOCK.min(len - samples.len()) {
            let mut high = 0;
            while high < ESCAPE && reader.get(1)? == 1 {
                high += 1;
            }
            let code = if high < ESCAPE {
                high << parameter | reader.get(parameter)?
            } else {
                reader.get(ESCAPE_BITS)?
            };
            let difference = (code >> 1) as i32 ^ -((code & 1) as i32);
            let sample = i16::try_from(predict(order, before) + difference).ok()?;
            samples.push(sample);
            before = [i32::from(sample), before[0], before[1]];
        }
    }
    reader.data.is_empty().then_some(samples)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tone that swells, with some noise: about as predictable as speech.
    fn tone(len: usize) -> Vec<i16> {
        let mut noise = 1u32;
        (0..len)
            .map(|i| {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let t = i as f64 / 22_050.0;
                let swell = (t * 3.0).sin().abs() * 9_000.0;
                ((t * 180.0 * std::f64::consts::TAU).sin() * swell) as i16 + (noise >> 26) as i16
            })
            .collect()
    }

    #[test]
    fn samples_come_back_exactly() {
        let extremes: Vec<i16> = (0..1000)
            .map(|i| if i % 2 == 0 { i16::MIN } else { i16::MAX })
            .collect();
        for samples in [
            vec![],
            vec![-1],
            vec![0; 5_000],
            tone(BLOCK),
            tone(BLOCK + 1),
            tone(50_000),
            extremes,
        ] {
            assert_eq!(decompress(&compress(&samples)), Some(samples));
        }
    }

    #[test]
    fn speech_like_audio_shrinks() {
        let samples = tone(50_000);
        assert!(compress(&samples).len() < samples.len() * 2 * 6 / 10);
        assert!(compress(&vec![0; 50_000]).len() < 7_000);
    }

    #[test]
    fn rejects_garbage() {
        let good = compress(&tone(1_000));
        assert_eq!(decompress(&good[..good.len() - 1]), None);
        assert_eq!(decompress(&[good.clone(), vec![0]].concat()), None);
        assert_eq!(decompress(&[0xff; 64]), None);
        assert_eq!(decompress(&[1]), None);
    }
}
