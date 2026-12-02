//! Streamed WAV output: a 44-byte header followed by s16le samples (PRD FR-014).
//!
//! The length of a streamed response is not known when the header is sent, so
//! the RIFF size and the `data` chunk size are both set to the maximum value,
//! [`STREAM_LENGTH`] (`0xFFFF_FFFF`). Players read until the stream ends.
//! Consequently the bytes are not a strictly valid file: tools that trust the
//! sizes report an absurd duration. ffmpeg, browsers (Web Audio
//! `decodeAudioData`) and common players treat the maximum value as "unknown
//! length" and decode to end of stream. Clients that need a seekable file
//! should rewrite the two size fields after download, or use PCM.

use crate::encoder::{EncodeError, StreamEncoder, CHANNELS, SAMPLE_RATE_HZ};
use crate::pcm::write_s16le;

/// `Content-Type` for WAV responses.
pub const WAV_CONTENT_TYPE: &str = "audio/wav";

/// Value written to both the RIFF size and the `data` size of a streamed WAV.
pub const STREAM_LENGTH: u32 = u32::MAX;

/// Bits per sample (s16).
const BITS_PER_SAMPLE: u16 = 16;
/// Size of the `fmt ` chunk body for PCM.
const FMT_CHUNK_LEN: u32 = 16;
/// WAVE format tag for integer PCM.
const FORMAT_PCM: u16 = 1;
/// Length of the header produced by [`streaming_header`].
pub const HEADER_LEN: usize = 44;

/// Builds the 44-byte streaming WAV header (24 kHz, mono, 16-bit).
#[must_use]
pub fn streaming_header() -> [u8; HEADER_LEN] {
    let block_align = CHANNELS * BITS_PER_SAMPLE / 8;
    let byte_rate = SAMPLE_RATE_HZ * u32::from(block_align);
    let mut h = Vec::with_capacity(HEADER_LEN);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&STREAM_LENGTH.to_le_bytes());
    h.extend_from_slice(b"WAVE");
    h.extend_from_slice(b"fmt ");
    h.extend_from_slice(&FMT_CHUNK_LEN.to_le_bytes());
    h.extend_from_slice(&FORMAT_PCM.to_le_bytes());
    h.extend_from_slice(&CHANNELS.to_le_bytes());
    h.extend_from_slice(&SAMPLE_RATE_HZ.to_le_bytes());
    h.extend_from_slice(&byte_rate.to_le_bytes());
    h.extend_from_slice(&block_align.to_le_bytes());
    h.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&STREAM_LENGTH.to_le_bytes());
    let mut out = [0_u8; HEADER_LEN];
    out.copy_from_slice(&h);
    out
}

/// Streaming WAV encoder. The header is emitted with the first output call.
#[derive(Debug, Default)]
pub struct WavEncoder {
    header_sent: bool,
    finished: bool,
}

impl WavEncoder {
    /// Creates a new encoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn take_header(&mut self, out: &mut Vec<u8>) {
        if !self.header_sent {
            self.header_sent = true;
            out.extend_from_slice(&streaming_header());
        }
    }
}

impl StreamEncoder for WavEncoder {
    fn content_type(&self) -> &'static str {
        WAV_CONTENT_TYPE
    }

    fn push_i16(&mut self, samples: &[i16]) -> Result<Vec<u8>, EncodeError> {
        if self.finished {
            return Err(EncodeError::Finished);
        }
        let mut out = Vec::new();
        self.take_header(&mut out);
        write_s16le(samples, &mut out);
        Ok(out)
    }

    /// Returns the header if no audio was pushed, so an empty stream is still a WAV.
    fn finish(&mut self) -> Result<Vec<u8>, EncodeError> {
        if self.finished {
            return Err(EncodeError::Finished);
        }
        self.finished = true;
        let mut out = Vec::new();
        self.take_header(&mut out);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(b: &[u8], i: usize) -> u32 {
        u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
    }

    fn u16_at(b: &[u8], i: usize) -> u16 {
        u16::from_le_bytes([b[i], b[i + 1]])
    }

    #[test]
    fn unit_audio_wav_header_streaming_max_data_length() {
        let h = streaming_header();
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32_at(&h, 4), 0xFFFF_FFFF);
        assert_eq!(&h[8..16], b"WAVEfmt ");
        assert_eq!(u32_at(&h, 16), 16);
        assert_eq!(u16_at(&h, 20), 1);
        assert_eq!(u16_at(&h, 22), 1);
        assert_eq!(u32_at(&h, 24), 24_000);
        assert_eq!(u32_at(&h, 28), 48_000);
        assert_eq!(u16_at(&h, 32), 2);
        assert_eq!(u16_at(&h, 34), 16);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(u32_at(&h, 40), 0xFFFF_FFFF);
    }

    #[test]
    fn unit_audio_wav_encoder_header_once_then_samples() {
        let mut enc = WavEncoder::new();
        let first = enc.push_i16(&[1, -2]).unwrap();
        assert_eq!(&first[..HEADER_LEN], &streaming_header());
        assert_eq!(&first[HEADER_LEN..], &[1, 0, 0xFE, 0xFF]);
        let second = enc.push_i16(&[3]).unwrap();
        assert_eq!(second, vec![3, 0]);
        assert_eq!(enc.finish().unwrap(), Vec::<u8>::new());
        assert!(matches!(enc.push_i16(&[1]), Err(EncodeError::Finished)));
        assert_eq!(enc.content_type(), "audio/wav");
    }

    #[test]
    fn unit_audio_wav_empty_stream_still_has_header() {
        let mut enc = WavEncoder::new();
        assert_eq!(enc.finish().unwrap().len(), HEADER_LEN);
    }
}
