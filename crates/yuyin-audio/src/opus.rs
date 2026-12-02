//! Opus in Ogg encoder (PRD FR-014, RFC 6716, RFC 7845).
//!
//! 24 kHz mono, 20 ms frames, 32 kbps by default. The Ogg granule clock is
//! always 48 kHz (RFC 7845 section 4), so one 20 ms frame advances the granule
//! position by 960 whatever the input rate. Pages are flushed after at most
//! [`FRAMES_PER_PAGE`] frames (100 ms of audio) and at the end of every `push`,
//! so a player can start as soon as the first page arrives.

use crate::encoder::{EncodeError, StreamEncoder, CHANNELS, SAMPLE_RATE_HZ};
use crate::ogg::{OggError, PagePosition, PageWriter};
use opus::{Application, Bitrate, Channels, Encoder};

/// Samples per Opus frame at 24 kHz (20 ms).
pub const FRAME_SAMPLES: usize = 480;

/// Frame duration in milliseconds.
pub const FRAME_MS: u32 = 20;

/// Granule units (48 kHz clock) per frame.
const GRANULE_PER_FRAME: u64 = 960;

/// The most frames one Ogg page carries: 5 x 20 ms = 100 ms (PRD FR-014).
pub const FRAMES_PER_PAGE: usize = 5;

/// Default bitrate in bits per second (PRD FR-014).
pub const DEFAULT_BITRATE_BPS: i32 = 32_000;

/// Largest packet libopus can produce, with headroom.
const MAX_PACKET_BYTES: usize = 1500;

/// `Content-Type` of the Ogg Opus stream.
pub const CONTENT_TYPE: &str = "audio/ogg; codecs=opus";

/// Encoder settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusOptions {
    /// Target bitrate in bits per second.
    pub bitrate_bps: i32,
    /// Ogg logical stream serial number.
    pub serial: u32,
}

impl Default for OpusOptions {
    fn default() -> Self {
        Self {
            bitrate_bps: DEFAULT_BITRATE_BPS,
            serial: 0x5955_5900, // "YUY" + 0
        }
    }
}

/// Streaming Opus-in-Ogg encoder.
pub struct OggOpusEncoder {
    encoder: Encoder,
    pages: PageWriter,
    pending: Vec<i16>,
    /// Pre-skip in 48 kHz samples (`OpusHead`).
    pre_skip: u64,
    /// Samples (24 kHz) received from the caller.
    input_samples: u64,
    /// Frames encoded so far.
    frames: u64,
    headers_sent: bool,
    finished: bool,
}

impl std::fmt::Debug for OggOpusEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OggOpusEncoder")
            .field("frames", &self.frames)
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

fn codec(err: &opus::Error) -> EncodeError {
    EncodeError::Codec(err.description().to_string())
}

fn ogg(err: &OggError) -> EncodeError {
    EncodeError::Codec(err.to_string())
}

impl OggOpusEncoder {
    /// Creates an encoder with the default options (32 kbps).
    ///
    /// # Errors
    /// Returns [`EncodeError::Codec`] if libopus rejects the configuration.
    pub fn new() -> Result<Self, EncodeError> {
        Self::with_options(OpusOptions::default())
    }

    /// Creates an encoder with explicit options.
    ///
    /// # Errors
    /// Returns [`EncodeError::Codec`] if libopus rejects the configuration.
    pub fn with_options(options: OpusOptions) -> Result<Self, EncodeError> {
        let mut encoder = Encoder::new(SAMPLE_RATE_HZ, Channels::Mono, Application::Audio)
            .map_err(|e| codec(&e))?;
        encoder
            .set_bitrate(Bitrate::Bits(options.bitrate_bps))
            .map_err(|e| codec(&e))?;
        let lookahead = encoder.get_lookahead().map_err(|e| codec(&e))?;
        // Lookahead is in input samples (24 kHz); the header wants 48 kHz samples.
        let pre_skip = u64::try_from(lookahead).unwrap_or(0) * 48_000 / u64::from(SAMPLE_RATE_HZ);
        Ok(Self {
            encoder,
            pages: PageWriter::new(options.serial),
            pending: Vec::with_capacity(FRAME_SAMPLES * 2),
            pre_skip,
            input_samples: 0,
            frames: 0,
            headers_sent: false,
            finished: false,
        })
    }

    /// The pre-skip written to `OpusHead`, in 48 kHz samples.
    #[must_use]
    pub fn pre_skip(&self) -> u64 {
        self.pre_skip
    }

    /// Builds the `OpusHead` and `OpusTags` pages (RFC 7845 section 5).
    fn write_headers(&mut self, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        let mut head = Vec::with_capacity(19);
        head.extend_from_slice(b"OpusHead");
        head.push(1); // version
        #[allow(clippy::cast_possible_truncation)]
        head.push(CHANNELS as u8);
        let pre_skip = u16::try_from(self.pre_skip).unwrap_or(u16::MAX);
        head.extend_from_slice(&pre_skip.to_le_bytes());
        head.extend_from_slice(&SAMPLE_RATE_HZ.to_le_bytes()); // informational input rate
        head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        head.push(0); // channel mapping family 0
        let vendor = b"yuyin";
        let mut tags = Vec::new();
        tags.extend_from_slice(b"OpusTags");
        #[allow(clippy::cast_possible_truncation)]
        tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        tags.extend_from_slice(vendor);
        tags.extend_from_slice(&0u32.to_le_bytes()); // no user comments
        self.pages
            .write_page(out, &[&head], 0, PagePosition::First)
            .map_err(|e| ogg(&e))?;
        self.pages
            .write_page(out, &[&tags], 0, PagePosition::Middle)
            .map_err(|e| ogg(&e))
    }

    fn encode_frame(&mut self, frame: &[i16]) -> Result<Vec<u8>, EncodeError> {
        let mut buf = vec![0u8; MAX_PACKET_BYTES];
        let n = self
            .encoder
            .encode(frame, &mut buf)
            .map_err(|e| codec(&e))?;
        buf.truncate(n);
        self.frames += 1;
        Ok(buf)
    }

    /// Writes `packets` as pages of at most [`FRAMES_PER_PAGE`] frames.
    ///
    /// `granule_cap` limits the granule of the final page (end trimming).
    /// `first_frame` is the frame count before the first packet.
    fn write_packets(
        &mut self,
        out: &mut Vec<u8>,
        packets: &[Vec<u8>],
        first_frame: u64,
        end: Option<u64>,
    ) -> Result<(), EncodeError> {
        let chunks: Vec<&[Vec<u8>]> = packets.chunks(FRAMES_PER_PAGE).collect();
        let last = chunks.len().saturating_sub(1);
        let mut frame_no = first_frame;
        for (i, chunk) in chunks.iter().enumerate() {
            frame_no += chunk.len() as u64;
            let refs: Vec<&[u8]> = chunk.iter().map(Vec::as_slice).collect();
            let is_last = end.is_some() && i == last;
            let mut granule = self.pre_skip + frame_no * GRANULE_PER_FRAME;
            if let (true, Some(cap)) = (is_last, end) {
                granule = granule.min(cap);
            }
            let position = if is_last {
                PagePosition::Last
            } else {
                PagePosition::Middle
            };
            self.pages
                .write_page(out, &refs, granule, position)
                .map_err(|e| ogg(&e))?;
        }
        Ok(())
    }
}

impl StreamEncoder for OggOpusEncoder {
    fn content_type(&self) -> &'static str {
        CONTENT_TYPE
    }

    fn push_i16(&mut self, samples: &[i16]) -> Result<Vec<u8>, EncodeError> {
        if self.finished {
            return Err(EncodeError::Finished);
        }
        let mut out = Vec::new();
        if !self.headers_sent {
            self.write_headers(&mut out)?;
            self.headers_sent = true;
        }
        self.input_samples += samples.len() as u64;
        self.pending.extend_from_slice(samples);
        let first_frame = self.frames;
        let mut packets = Vec::new();
        let mut consumed = 0;
        while self.pending.len() - consumed >= FRAME_SAMPLES {
            let frame = self.pending[consumed..consumed + FRAME_SAMPLES].to_vec();
            packets.push(self.encode_frame(&frame)?);
            consumed += FRAME_SAMPLES;
        }
        self.pending.drain(..consumed);
        self.write_packets(&mut out, &packets, first_frame, None)?;
        Ok(out)
    }

    fn finish(&mut self) -> Result<Vec<u8>, EncodeError> {
        if self.finished {
            return Err(EncodeError::Finished);
        }
        self.finished = true;
        let mut out = Vec::new();
        if !self.headers_sent {
            self.write_headers(&mut out)?;
            self.headers_sent = true;
        }
        let first_frame = self.frames;
        let mut packets = Vec::new();
        // Pad the partial frame with silence, then keep feeding silence until the
        // encoder has emitted every input sample (its lookahead delays the tail).
        let mut tail = std::mem::take(&mut self.pending);
        let lookahead = self.pre_skip / 2;
        loop {
            let covered = (self.frames + packets.len() as u64) * FRAME_SAMPLES as u64;
            if tail.is_empty() && covered >= self.input_samples + lookahead {
                break;
            }
            tail.resize(FRAME_SAMPLES, 0);
            let frame: Vec<i16> = tail.drain(..FRAME_SAMPLES).collect();
            packets.push(self.encode_frame(&frame)?);
        }
        // Final granule: pre-skip plus every real input sample on the 48 kHz clock,
        // so the decoder trims the padding exactly.
        let end = self.pre_skip + self.input_samples * 2;
        if packets.is_empty() {
            let granule = self.pre_skip + self.frames * GRANULE_PER_FRAME;
            self.pages
                .write_page(&mut out, &[], granule.min(end), PagePosition::Last)
                .map_err(|e| ogg(&e))?;
        } else {
            self.write_packets(&mut out, &packets, first_frame, Some(end))?;
        }
        Ok(out)
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
mod tests {
    use super::*;
    use crate::ogg::parse_pages;

    fn sine(samples: usize) -> Vec<i16> {
        (0..samples)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE_HZ as f32;
                ((t * 440.0 * std::f32::consts::TAU).sin() * 12_000.0) as i16
            })
            .collect()
    }

    fn encode_all(samples: &[i16], chunk: usize) -> Vec<u8> {
        let mut enc = OggOpusEncoder::new().expect("encoder");
        let mut out = Vec::new();
        for c in samples.chunks(chunk) {
            out.extend(enc.push_i16(c).expect("push"));
        }
        out.extend(enc.finish().expect("finish"));
        out
    }

    #[test]
    fn unit_audio_opus_content_type_is_ogg_opus() {
        let enc = OggOpusEncoder::new().expect("encoder");
        assert_eq!(enc.content_type(), "audio/ogg; codecs=opus");
    }

    #[test]
    fn unit_audio_ogg_headers_opushead_opustags_rfc7845() {
        let bytes = encode_all(&sine(24_000), 4_800);
        let pages = parse_pages(&bytes).expect("pages");
        assert_eq!(pages[0].flags & 0x02, 0x02, "first page is BOS");
        let head = &pages[0].packets[0];
        assert_eq!(&head[..8], b"OpusHead");
        assert_eq!(head[8], 1, "version");
        assert_eq!(head[9], 1, "mono");
        let pre_skip = u16::from_le_bytes([head[10], head[11]]);
        assert!(pre_skip > 0, "pre-skip covers encoder lookahead");
        assert_eq!(
            u32::from_le_bytes([head[12], head[13], head[14], head[15]]),
            24_000
        );
        assert_eq!(head[18], 0, "mapping family 0");
        assert_eq!(pages[0].granule, 0);
        assert_eq!(pages[0].packets.len(), 1, "OpusHead alone on its page");
        assert_eq!(&pages[1].packets[0][..8], b"OpusTags");
        assert_eq!(pages[1].packets.len(), 1, "OpusTags alone on its page");
        assert_eq!(pages[1].granule, 0);
        assert!(pages.iter().all(|p| p.crc_ok));
        assert!(pages
            .iter()
            .enumerate()
            .all(|(i, p)| p.sequence as usize == i));
    }

    #[test]
    fn unit_audio_ogg_granule_positions_preskip_48khz() {
        let n = 24_000 + 100; // 1 s plus a partial frame
        let bytes = encode_all(&sine(n), 1_000);
        let pages = parse_pages(&bytes).expect("pages");
        let pre_skip = u64::from(u16::from_le_bytes([
            pages[0].packets[0][10],
            pages[0].packets[0][11],
        ]));
        let audio: Vec<_> = pages.iter().skip(2).collect();
        // Non-final pages: granule = pre-skip + 960 per frame so far.
        let mut frames = 0u64;
        for p in &audio[..audio.len() - 1] {
            frames += p.packets.len() as u64;
            assert_eq!(p.granule, pre_skip + frames * 960);
        }
        let last = audio[audio.len() - 1];
        assert_eq!(last.flags & 0x04, 0x04, "last page is EOS");
        // Duration after pre-skip equals the input on the 48 kHz clock.
        assert_eq!(last.granule, pre_skip + n as u64 * 2);
    }

    #[test]
    fn unit_audio_opus_frame_size_20ms() {
        let bytes = encode_all(&sine(24_000), 24_000);
        let pages = parse_pages(&bytes).expect("pages");
        let dec = opus::Decoder::new(24_000, Channels::Mono).expect("decoder");
        for p in pages.iter().skip(2) {
            for pkt in &p.packets {
                let n = dec.get_nb_samples(pkt).expect("nb samples");
                assert_eq!(n, FRAME_SAMPLES, "every packet is 20 ms at 24 kHz");
            }
        }
    }

    #[test]
    fn unit_audio_opus_default_bitrate_32kbps() {
        let seconds = 5;
        // Noise-modulated tone so the encoder has real work to do.
        let mut x = 1u32;
        let samples: Vec<i16> = sine(24_000 * seconds)
            .into_iter()
            .map(|s| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                s / 2 + ((x >> 24) as i16 - 128) * 8
            })
            .collect();
        let bytes = encode_all(&samples, 4_800);
        let pages = parse_pages(&bytes).expect("pages");
        let payload: usize = pages
            .iter()
            .skip(2)
            .flat_map(|p| p.packets.iter())
            .map(Vec::len)
            .sum();
        let bps = payload as f64 * 8.0 / f64::from(seconds as u32);
        assert!(
            (24_000.0..=40_000.0).contains(&bps),
            "average bitrate {bps} not about 32 kbps"
        );
    }

    #[test]
    fn unit_audio_opus_ogg_pages_flushed_within_100ms() {
        // One big push: pages must still be split at 100 ms.
        let bytes = encode_all(&sine(24_000 * 3), 24_000 * 3);
        let pages = parse_pages(&bytes).expect("pages");
        for p in pages.iter().skip(2) {
            assert!(
                p.packets.len() as u32 * FRAME_MS <= 100,
                "page holds {} ms",
                p.packets.len() as u32 * FRAME_MS
            );
        }
        // Tiny pushes: every completed frame leaves in the same call, never held.
        let mut enc = OggOpusEncoder::new().expect("encoder");
        let mut audio_packets = 0usize;
        let mut pushed = 0usize;
        for chunk in sine(24_000).chunks(97) {
            pushed += chunk.len();
            let out = enc.push_i16(chunk).expect("push");
            let pages = parse_pages(&out).expect("pages");
            audio_packets += pages
                .iter()
                .flat_map(|p| p.packets.iter())
                .filter(|p| !p.starts_with(b"Opus"))
                .count();
            assert_eq!(audio_packets, pushed / FRAME_SAMPLES);
        }
    }

    #[test]
    fn unit_audio_ogg_first_push_returns_headers_and_audio_progressively() {
        let mut enc = OggOpusEncoder::new().expect("encoder");
        let first = enc.push_i16(&sine(FRAME_SAMPLES * 2)).expect("push");
        let pages = parse_pages(&first).expect("pages");
        assert!(pages.len() >= 3, "OpusHead, OpusTags, and an audio page");
        assert_eq!(pages[2].packets.len(), 2);
    }

    #[test]
    fn unit_audio_opus_empty_stream_is_valid() {
        let mut enc = OggOpusEncoder::new().expect("encoder");
        let out = enc.finish().expect("finish");
        let pages = parse_pages(&out).expect("pages");
        assert!(pages.len() >= 3);
        assert!(pages.iter().all(|p| p.crc_ok));
        assert_eq!(pages.last().expect("last").flags & 0x04, 0x04);
    }

    #[test]
    fn unit_audio_opus_encoder_push_or_finish_after_finish_errors() {
        let mut enc = OggOpusEncoder::new().expect("encoder");
        enc.finish().expect("finish");
        assert!(matches!(enc.push_i16(&[0; 10]), Err(EncodeError::Finished)));
        assert!(matches!(enc.finish(), Err(EncodeError::Finished)));
    }

    #[test]
    fn unit_audio_opus_push_f32_nan_and_clipping_do_not_panic() {
        let mut enc = OggOpusEncoder::new().expect("encoder");
        let samples = [f32::NAN, f32::INFINITY, -f32::INFINITY, 5.0, -5.0, 0.0];
        let mut data = Vec::new();
        for _ in 0..200 {
            data.extend_from_slice(&samples);
        }
        enc.push_f32(&data).expect("push");
        enc.finish().expect("finish");
    }
}
