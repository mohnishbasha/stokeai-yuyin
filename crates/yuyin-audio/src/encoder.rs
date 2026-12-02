//! Streaming encoder contract shared by every output format.
//!
//! The gateway pipeline pushes PCM chunks as the engine yields them and
//! writes the returned bytes to the client. Implementations: [`crate::pcm`]
//! (raw s16le), [`crate::wav`] (streamed WAV), and the Opus-in-Ogg encoder.

use thiserror::Error;

/// Sample rate of all Yuyin audio in hertz (PRD FR-014).
pub const SAMPLE_RATE_HZ: u32 = 24_000;

/// Channel count of all Yuyin audio (PRD FR-014, mono).
pub const CHANNELS: u16 = 1;

/// Errors an encoder can return.
#[derive(Debug, Error)]
pub enum EncodeError {
    /// `push` or `finish` was called after the stream was finished.
    #[error("encoder already finished")]
    Finished,
    /// A format specific failure, with a message that never contains request text.
    #[error("encoder failure: {0}")]
    Codec(String),
}

/// A streaming audio encoder: PCM in, container bytes out.
///
/// Input is 24 kHz mono. Each call returns the bytes that are ready to send;
/// the vector may be empty when the encoder is buffering a partial frame.
pub trait StreamEncoder: Send {
    /// The HTTP `Content-Type` for this format.
    fn content_type(&self) -> &'static str;

    /// Pushes signed 16-bit samples and returns bytes ready to send.
    ///
    /// # Errors
    /// Returns [`EncodeError::Finished`] after [`StreamEncoder::finish`].
    fn push_i16(&mut self, samples: &[i16]) -> Result<Vec<u8>, EncodeError>;

    /// Pushes float samples nominally in `[-1.0, 1.0]` and returns bytes ready to send.
    ///
    /// The default converts with [`crate::pcm::f32_to_i16`] (clip, no wraparound,
    /// NaN becomes silence) and calls [`StreamEncoder::push_i16`]. Encoders that
    /// consume floats natively may override it.
    ///
    /// # Errors
    /// Returns [`EncodeError::Finished`] after [`StreamEncoder::finish`].
    fn push_f32(&mut self, samples: &[f32]) -> Result<Vec<u8>, EncodeError> {
        let converted: Vec<i16> = samples
            .iter()
            .copied()
            .map(crate::pcm::f32_to_i16)
            .collect();
        self.push_i16(&converted)
    }

    /// Ends the stream and returns any trailing bytes (possibly empty).
    ///
    /// # Errors
    /// Returns [`EncodeError::Finished`] if called twice.
    fn finish(&mut self) -> Result<Vec<u8>, EncodeError>;
}
