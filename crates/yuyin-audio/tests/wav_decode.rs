//! Decodes streamed WAV and PCM output with independent decoders.
//!
//! `hound` is the automated check everywhere. ffmpeg is used when it is on
//! PATH and the test prints a skip reason otherwise (CI has no ffmpeg).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    clippy::cast_precision_loss
)]

use std::io::Write;
use std::process::{Command, Stdio};

use yuyin_audio::encoder::{StreamEncoder, SAMPLE_RATE_HZ};
use yuyin_audio::pcm::PcmEncoder;
use yuyin_audio::wav::{WavEncoder, HEADER_LEN};

const TONE_HZ: f32 = 440.0;
const TONE_SAMPLES: usize = 24_000;
/// Chunk size that does not divide the tone length, to exercise chunk joins.
const CHUNK: usize = 977;

fn tone() -> Vec<f32> {
    (0..TONE_SAMPLES)
        .map(|i| {
            let t = i as f32 / SAMPLE_RATE_HZ as f32;
            0.5 * (2.0 * std::f32::consts::PI * TONE_HZ * t).sin()
        })
        .collect()
}

fn encode_all(enc: &mut dyn StreamEncoder, samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in samples.chunks(CHUNK) {
        out.extend(enc.push_f32(chunk).unwrap());
    }
    out.extend(enc.finish().unwrap());
    out
}

#[test]
fn unit_audio_wav_decodes_24khz_mono_16bit() {
    // hound is a strict reader and rejects the unknown-length marker (it is odd,
    // so it is not a multiple of the sample size). This is the documented client
    // fix: rewrite the two size fields to the real length, then decode.
    let samples = tone();
    let mut bytes = encode_all(&mut WavEncoder::new(), &samples);
    assert!(hound::WavReader::new(std::io::Cursor::new(bytes.clone())).is_err());
    let data_len = u32::try_from(bytes.len() - HEADER_LEN).unwrap();
    bytes[4..8].copy_from_slice(&(data_len + 36).to_le_bytes());
    bytes[40..44].copy_from_slice(&data_len.to_le_bytes());
    let mut reader = hound::WavReader::new(std::io::Cursor::new(bytes)).unwrap();
    let spec = reader.spec();
    assert_eq!(spec.sample_rate, 24_000);
    assert_eq!(spec.channels, 1);
    assert_eq!(spec.bits_per_sample, 16);
    let decoded: Vec<i16> = reader.samples::<i16>().map(Result::unwrap).collect();
    assert_eq!(decoded.len(), samples.len());
}

#[test]
fn unit_audio_pcm_wav_same_duration() {
    let samples = tone();
    let pcm = encode_all(&mut PcmEncoder::new(), &samples);
    let wav = encode_all(&mut WavEncoder::new(), &samples);
    assert_eq!(pcm.len(), samples.len() * 2);
    assert_eq!(wav.len(), pcm.len() + HEADER_LEN);
    assert_eq!(&wav[HEADER_LEN..], &pcm[..]);
}

/// Runs ffmpeg decoding stdin to s16le and returns the raw samples, or `None` if ffmpeg is absent.
fn ffmpeg_decode(input_args: &[&str], bytes: &[u8]) -> Option<Vec<u8>> {
    let spawned = Command::new("ffmpeg")
        .args(["-v", "error"])
        .args(input_args)
        .args([
            "-i", "pipe:0", "-f", "s16le", "-ac", "1", "-ar", "24000", "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = spawned.ok()?;
    let mut stdin = child.stdin.take().unwrap();
    let input = bytes.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let output = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(output.stdout)
}

#[test]
fn integration_audio_wav_ffmpegdecode_succeeds() {
    let samples = tone();
    let wav = encode_all(&mut WavEncoder::new(), &samples);
    let Some(decoded) = ffmpeg_decode(&["-f", "wav"], &wav) else {
        println!("SKIPPED: ffmpeg not found on PATH; hound test covers decoding");
        return;
    };
    assert_eq!(decoded.len(), samples.len() * 2, "ffmpeg sample count");
    let pcm = encode_all(&mut PcmEncoder::new(), &samples);
    assert_eq!(decoded, pcm, "ffmpeg output equals encoder PCM");
}

#[test]
fn integration_audio_pcm_ffmpegdecode_succeeds() {
    let samples = tone();
    let pcm = encode_all(&mut PcmEncoder::new(), &samples);
    let Some(decoded) = ffmpeg_decode(&["-f", "s16le", "-ar", "24000", "-ac", "1"], &pcm) else {
        println!("SKIPPED: ffmpeg not found on PATH");
        return;
    };
    assert_eq!(decoded, pcm);
}
