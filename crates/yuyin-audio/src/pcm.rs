//! Raw PCM output: signed 16-bit little-endian, 24 kHz mono, no header (PRD FR-014).

use crate::encoder::{EncodeError, StreamEncoder};

/// `Content-Type` for raw PCM responses.
pub const PCM_CONTENT_TYPE: &str = "audio/pcm;rate=24000";

/// Converts one float sample to s16.
///
/// Scales by 32767, rounds to nearest (ties away from zero), and clips to
/// `[-32767, 32767]`, so out-of-range input never wraps. NaN maps to 0 and
/// infinities clip.
#[must_use]
pub fn f32_to_i16(sample: f32) -> i16 {
    if sample.is_nan() {
        return 0;
    }
    let max = f32::from(i16::MAX);
    let clipped = (sample * max).round().clamp(-max, max);
    // Range is clamped above, so the cast cannot truncate or wrap.
    #[allow(clippy::cast_possible_truncation)]
    {
        clipped as i16
    }
}

/// Appends samples to `out` as little-endian bytes.
pub fn write_s16le(samples: &[i16], out: &mut Vec<u8>) {
    out.reserve(samples.len() * 2);
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
}

/// Streaming raw PCM encoder (s16le, no header).
#[derive(Debug, Default)]
pub struct PcmEncoder {
    finished: bool,
}

impl PcmEncoder {
    /// Creates a new encoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl StreamEncoder for PcmEncoder {
    fn content_type(&self) -> &'static str {
        PCM_CONTENT_TYPE
    }

    fn push_i16(&mut self, samples: &[i16]) -> Result<Vec<u8>, EncodeError> {
        if self.finished {
            return Err(EncodeError::Finished);
        }
        let mut out = Vec::new();
        write_s16le(samples, &mut out);
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<u8>, EncodeError> {
        if self.finished {
            return Err(EncodeError::Finished);
        }
        self.finished = true;
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_audio_pcm_s16le_samples_exact() {
        let cases = [
            (0.0_f32, 0_i16),
            (1.0, 32767),
            (-1.0, -32767),
            (0.5, 16384),
            (-0.5, -16384),
            (f32::NAN, 0),
        ];
        for (input, want) in cases {
            assert_eq!(f32_to_i16(input), want, "input {input}");
        }
        let mut enc = PcmEncoder::new();
        let bytes = enc.push_f32(&[0.5, -1.0]).unwrap();
        assert_eq!(bytes, vec![0x00, 0x40, 0x01, 0x80]);
        assert_eq!(enc.finish().unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn unit_audio_pcm_clipping_no_wraparound() {
        assert_eq!(f32_to_i16(1.5), 32767);
        assert_eq!(f32_to_i16(-1.5), -32767);
        assert_eq!(f32_to_i16(1e30), 32767);
        assert_eq!(f32_to_i16(f32::INFINITY), 32767);
        assert_eq!(f32_to_i16(f32::NEG_INFINITY), -32767);
    }

    #[test]
    fn unit_audio_pcm_push_after_finish_errors() {
        let mut enc = PcmEncoder::new();
        enc.finish().unwrap();
        assert!(matches!(enc.push_i16(&[1]), Err(EncodeError::Finished)));
        assert!(matches!(enc.finish(), Err(EncodeError::Finished)));
        assert_eq!(enc.content_type(), "audio/pcm;rate=24000");
    }
}
