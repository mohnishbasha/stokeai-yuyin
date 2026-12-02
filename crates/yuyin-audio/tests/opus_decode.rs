#![allow(
    clippy::expect_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::print_stderr,
    missing_docs
)]
//! Integration: decode the Ogg Opus stream with a reference decoder (libopus, via
//! an independent Ogg reader) and check duration (FR-014 AC-1). If ffprobe is on
//! PATH the stream is also validated by ffmpeg's demuxer (a partial stand-in for
//! the manual "plays in browsers and players" check, which is not automated).

use std::io::Cursor;
use std::process::Command;
use yuyin_audio::encoder::{StreamEncoder, SAMPLE_RATE_HZ};
use yuyin_audio::opus::OggOpusEncoder;

fn sweep(seconds: f32) -> Vec<i16> {
    let n = (seconds * SAMPLE_RATE_HZ as f32) as usize;
    (0..n)
        .map(|i| {
            let t = i as f32 / SAMPLE_RATE_HZ as f32;
            let f = 200.0 + 1_800.0 * t / seconds;
            ((t * f * std::f32::consts::TAU).sin() * 10_000.0) as i16
        })
        .collect()
}

fn encode(samples: &[i16]) -> Vec<u8> {
    let mut enc = OggOpusEncoder::new().expect("encoder");
    let mut out = Vec::new();
    for chunk in samples.chunks(2_400) {
        out.extend(enc.push_i16(chunk).expect("push"));
    }
    out.extend(enc.finish().expect("finish"));
    out
}

/// Decodes with libopus. Returns (samples at 24 kHz after pre-skip trimming, header channels).
fn reference_decode(bytes: &[u8]) -> (usize, u8) {
    let mut reader = ogg::PacketReader::new(Cursor::new(bytes));
    let head = reader.read_packet_expected().expect("head");
    assert_eq!(&head.data[..8], b"OpusHead");
    let channels = head.data[9];
    let pre_skip = u16::from_le_bytes([head.data[10], head.data[11]]) as usize;
    let rate = u32::from_le_bytes(head.data[12..16].try_into().expect("rate"));
    assert_eq!(rate, 24_000);
    let tags = reader.read_packet_expected().expect("tags");
    assert_eq!(&tags.data[..8], b"OpusTags");
    let mut dec = opus::Decoder::new(24_000, opus::Channels::Mono).expect("decoder");
    let mut pcm = vec![0i16; 5_760];
    let mut total = 0usize;
    let mut final_granule = 0u64;
    while let Some(pkt) = reader.read_packet().expect("packet") {
        total += dec.decode(&pkt.data, &mut pcm, false).expect("decode");
        if pkt.last_in_stream() {
            final_granule = pkt.absgp_page();
        }
    }
    // Granule clock is 48 kHz; trimmed length per RFC 7845 section 4.4.
    let trimmed_48k = (final_granule as usize).saturating_sub(pre_skip);
    assert!(
        total >= trimmed_48k / 2,
        "decoded fewer samples than the granule position says"
    );
    (trimmed_48k / 2, channels)
}

#[test]
fn integration_audio_opus_referencedecoder_durationwithin2pct() {
    for seconds in [0.5f32, 2.0, 7.3] {
        let input = sweep(seconds);
        let bytes = encode(&input);
        let (samples, channels) = reference_decode(&bytes);
        assert_eq!(channels, 1);
        let expected = input.len() as f64 / 24_000.0;
        let actual = samples as f64 / 24_000.0;
        let err = (actual - expected).abs() / expected;
        assert!(err <= 0.02, "{seconds}s: expected {expected}, got {actual}");
    }
}

#[test]
fn integration_audio_opus_ffprobe_validates_stream() {
    let Ok(version) = Command::new("ffprobe").arg("-version").output() else {
        eprintln!("ffprobe not on PATH, skipping");
        return;
    };
    assert!(version.status.success());
    let input = sweep(3.0);
    let bytes = encode(&input);
    // A file, not a pipe: ffprobe only reports Ogg duration for seekable input.
    let path = std::env::temp_dir().join(format!("yuyin-opus-{}.ogg", std::process::id()));
    std::fs::write(&path, &bytes).expect("write temp file");
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name,sample_rate,channels:format=duration,format_name",
            "-of",
            "default=nw=1",
        ])
        .arg(&path)
        .output()
        .expect("ffprobe");
    let _ = std::fs::remove_file(&path);
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "ffprobe failed: {err}");
    assert!(err.trim().is_empty(), "ffprobe warnings: {err}");
    assert!(text.contains("codec_name=opus"), "{text}");
    assert!(text.contains("channels=1"), "{text}");
    assert!(text.contains("format_name=ogg"), "{text}");
    let dur: f64 = text
        .lines()
        .find_map(|l| l.strip_prefix("duration="))
        .and_then(|d| d.parse().ok())
        .expect("duration");
    assert!((dur - 3.0).abs() / 3.0 <= 0.02, "duration {dur}");
}
