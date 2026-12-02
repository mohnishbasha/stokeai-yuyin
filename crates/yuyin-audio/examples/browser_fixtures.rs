//! Writes the browser decode fixtures (S3-T04, S3-T05; `TEST_PLAN` AU-17, AU-25).
//!
//! Usage: `cargo run -p yuyin-audio --example browser_fixtures -- <out-dir>`
//!
//! The audio is a synthetic 440 Hz sine tone, so no speech, voice or dataset is involved. It
//! goes through the real encoders in chunks that do not divide the tone length, the way the
//! gateway feeds them, and is written as `tone.ogg` (Opus in Ogg), `tone.wav` (streamed WAV,
//! header data length set to the maximum value), `tone.pcm` (raw s16le) and `tone.json`
//! (the parameters the Playwright specs assert against). Output is deterministic.

use std::error::Error;
use std::f32::consts::PI;
use std::path::PathBuf;

use yuyin_audio::encoder::{StreamEncoder, SAMPLE_RATE_HZ};
use yuyin_audio::opus::OggOpusEncoder;
use yuyin_audio::pcm::PcmEncoder;
use yuyin_audio::wav::WavEncoder;

/// Tone frequency in hertz.
const TONE_HZ: u32 = 440;
/// Tone length in samples: 1.5 s at 24 kHz.
const TONE_SAMPLES: u32 = 36_000;
/// Peak amplitude. A sine of this peak has an RMS of about 0.354.
const AMPLITUDE: f32 = 0.5;
/// Chunk size that does not divide the tone length, to exercise chunk joins.
const CHUNK: usize = 977;

#[allow(clippy::cast_precision_loss)]
fn tone() -> Vec<f32> {
    (0..TONE_SAMPLES)
        .map(|i| {
            let t = i as f32 / SAMPLE_RATE_HZ as f32;
            AMPLITUDE * (2.0 * PI * TONE_HZ as f32 * t).sin()
        })
        .collect()
}

fn encode_all(enc: &mut dyn StreamEncoder, samples: &[f32]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut out = Vec::new();
    for chunk in samples.chunks(CHUNK) {
        out.extend(enc.push_f32(chunk)?);
    }
    out.extend(enc.finish()?);
    Ok(out)
}

fn main() -> Result<(), Box<dyn Error>> {
    let dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .ok_or("usage: browser_fixtures <out-dir>")?,
    );
    std::fs::create_dir_all(&dir)?;
    let samples = tone();
    std::fs::write(
        dir.join("tone.ogg"),
        encode_all(&mut OggOpusEncoder::new()?, &samples)?,
    )?;
    std::fs::write(
        dir.join("tone.wav"),
        encode_all(&mut WavEncoder::new(), &samples)?,
    )?;
    std::fs::write(
        dir.join("tone.pcm"),
        encode_all(&mut PcmEncoder::new(), &samples)?,
    )?;
    let meta = format!(
        "{{\"sampleRate\":{SAMPLE_RATE_HZ},\"channels\":1,\"samples\":{TONE_SAMPLES},\"toneHz\":{TONE_HZ},\"amplitude\":{AMPLITUDE}}}\n"
    );
    std::fs::write(dir.join("tone.json"), meta)?;
    Ok(())
}
