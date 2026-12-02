//! Pitch-preserving time stretch (WSOLA) for pace control, PRD FR-013.
//!
//! The engine's native duration control is preferred. Until an engine with
//! native control is selected (owner decision #184), this module is the default
//! pace path. Input and output are 24 kHz mono. The stretcher is streaming:
//! feed chunks with [`Stretcher::push`], then call [`Stretcher::finish`]. Its
//! internal buffer is bounded by the chunk size plus a few analysis windows.

use thiserror::Error;

/// Sample rate the stretcher is tuned for, in hertz (PRD FR-014).
pub const SAMPLE_RATE_HZ: u32 = 24_000;

/// Window length in samples (30 ms), tuned to cover the lowest speech pitch.
const WINDOW: usize = 720;
/// Synthesis hop in samples. Half the window, so a periodic Hann window sums to one.
const SYNTH_HOP: usize = WINDOW / 2;
/// Search radius in samples (15 ms) around the nominal analysis position.
const TOLERANCE: usize = 360;
/// Correlation compares every n-th sample, which halves search cost.
const CORR_STRIDE: usize = 2;
/// Scale between i16 and normalised f32 samples.
const I16_SCALE: f32 = 32_768.0;
/// Largest i16 value as f32.
const I16_MAX: f32 = 32_767.0;

/// Errors from pace validation.
#[derive(Debug, Clone, Copy, PartialEq, Error)]
pub enum PaceError {
    /// The value is NaN or infinite.
    #[error("pace must be a finite number")]
    NotFinite,
    /// The value is outside `[Pace::MIN, Pace::MAX]`.
    #[error("pace {value} is outside the range 0.5 to 2.0")]
    OutOfRange {
        /// The rejected value.
        value: f32,
    },
}

/// A validated speaking pace in `[0.5, 2.0]` (PRD FR-013).
///
/// The API rejects out-of-range values (HTTP 400 `invalid_request`) through
/// [`Pace::new`]. [`Pace::clamped`] exists only for internal adjustments such
/// as the local OTP slowdown, never for client input.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pace(f32);

impl Pace {
    /// Slowest allowed pace.
    pub const MIN: f32 = 0.5;
    /// Fastest allowed pace.
    pub const MAX: f32 = 2.0;
    /// Default pace.
    pub const DEFAULT: f32 = 1.0;

    /// Validate a client supplied pace. Out-of-range and non-finite values are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`PaceError::NotFinite`] for NaN or infinity and
    /// [`PaceError::OutOfRange`] for values outside `0.5..=2.0`.
    pub fn new(value: f32) -> Result<Self, PaceError> {
        if !value.is_finite() {
            return Err(PaceError::NotFinite);
        }
        if !(Self::MIN..=Self::MAX).contains(&value) {
            return Err(PaceError::OutOfRange { value });
        }
        Ok(Self(value))
    }

    /// Clamp an internally computed pace into range. NaN becomes the default.
    #[must_use]
    pub fn clamped(value: f32) -> Self {
        if value.is_nan() {
            return Self(Self::DEFAULT);
        }
        Self(value.clamp(Self::MIN, Self::MAX))
    }

    /// The pace as a number.
    #[must_use]
    pub fn get(self) -> f32 {
        self.0
    }
}

impl Default for Pace {
    fn default() -> Self {
        Self(Self::DEFAULT)
    }
}

impl TryFrom<f32> for Pace {
    type Error = PaceError;

    fn try_from(value: f32) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

/// Streaming WSOLA time stretcher. Output duration is input duration divided by pace.
#[derive(Debug)]
pub struct Stretcher {
    pace: f64,
    window: Vec<f32>,
    /// Unconsumed input. Index 0 is absolute sample `base`.
    buf: Vec<f32>,
    base: usize,
    /// Overlap-add accumulator for the next `WINDOW` output samples.
    acc: Vec<f32>,
    /// Absolute start of the previously chosen segment.
    prev_pos: Option<usize>,
    step: u64,
    total_in: usize,
    total_out: usize,
}

impl Stretcher {
    /// Create a stretcher for the given pace.
    #[must_use]
    pub fn new(pace: Pace) -> Self {
        #[allow(clippy::cast_precision_loss)]
        let window = (0..WINDOW)
            .map(|n| 0.5 * (1.0 - (2.0 * std::f32::consts::PI * n as f32 / WINDOW as f32).cos()))
            .collect();
        Self {
            pace: f64::from(pace.get()),
            window,
            buf: Vec::new(),
            base: 0,
            acc: vec![0.0; WINDOW],
            prev_pos: None,
            step: 0,
            total_in: 0,
            total_out: 0,
        }
    }

    fn is_identity(&self) -> bool {
        (self.pace - 1.0).abs() < f64::EPSILON
    }

    /// Feed a chunk of input and append any finished output to `out`.
    pub fn push(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.total_in += input.len();
        if self.is_identity() {
            out.extend_from_slice(input);
            self.total_out += input.len();
            return;
        }
        self.buf.extend_from_slice(input);
        self.run(out);
    }

    /// Flush the tail. Total output length is exactly `round(total_in / pace)`.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        if !self.is_identity() {
            let target = self.target_len();
            let start = out.len();
            let already = self.total_out;
            let zeros = [0.0_f32; WINDOW];
            while self.total_out < target {
                self.buf.extend_from_slice(&zeros);
                self.run(out);
            }
            out.truncate(start + (target - already));
            self.total_out = target;
        }
        self.buf.clear();
        self.acc.fill(0.0);
    }

    /// Stretch a whole buffer in one call.
    #[must_use]
    pub fn stretch(pace: Pace, input: &[f32]) -> Vec<f32> {
        let mut s = Self::new(pace);
        let mut out = Vec::new();
        s.push(input, &mut out);
        s.finish(&mut out);
        out
    }

    /// Stretch 16-bit PCM. Rounds and saturates on the way back.
    #[must_use]
    pub fn stretch_i16(pace: Pace, input: &[i16]) -> Vec<i16> {
        let f: Vec<f32> = input.iter().map(|&s| f32::from(s) / I16_SCALE).collect();
        Self::stretch(pace, &f)
            .into_iter()
            .map(|v| {
                #[allow(clippy::cast_possible_truncation)]
                let s = (v * I16_SCALE).round().clamp(-I16_SCALE, I16_MAX) as i16;
                s
            })
            .collect()
    }

    /// Number of buffered input samples, for bounded-memory checks.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    fn target_len(&self) -> usize {
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let n = (self.total_in as f64 / self.pace).round() as usize;
        n
    }

    fn nominal(&self, step: u64) -> usize {
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let n = (step as f64 * SYNTH_HOP as f64 * self.pace).round() as usize;
        n
    }

    /// Run as many synthesis steps as the buffered input allows.
    fn run(&mut self, out: &mut Vec<f32>) {
        loop {
            let nominal = self.nominal(self.step);
            let cont = self.prev_pos.map(|p| p + SYNTH_HOP);
            let need = cont.map_or(0, |c| c.max(nominal + TOLERANCE)) + WINDOW;
            if self.base + self.buf.len() < need {
                return;
            }
            let pos = cont.map_or(0, |c| self.best_offset(nominal, c));
            self.overlap_add(pos);
            out.extend_from_slice(&self.acc[..SYNTH_HOP]);
            self.total_out += SYNTH_HOP;
            self.acc.copy_within(SYNTH_HOP.., 0);
            self.acc[WINDOW - SYNTH_HOP..].fill(0.0);
            self.prev_pos = Some(pos);
            self.step += 1;

            let next_nominal = self.nominal(self.step);
            let keep_from = (pos + SYNTH_HOP).min(next_nominal.saturating_sub(TOLERANCE));
            if keep_from > self.base {
                let drop = (keep_from - self.base).min(self.buf.len());
                self.buf.drain(..drop);
                self.base += drop;
            }
        }
    }

    /// Candidate start (within tolerance of `nominal`) whose segment best matches
    /// the natural continuation of the previous segment, starting at `cont`.
    fn best_offset(&self, nominal: usize, cont: usize) -> usize {
        let lo = nominal.saturating_sub(TOLERANCE).max(self.base);
        let hi = nominal + TOLERANCE;
        let target = &self.buf[cont - self.base..cont - self.base + WINDOW];
        let mut best = (f32::NEG_INFINITY, lo);
        for cand in lo..=hi {
            let seg = &self.buf[cand - self.base..cand - self.base + WINDOW];
            let mut dot = 0.0_f32;
            let mut energy = 1e-9_f32;
            for i in (0..WINDOW).step_by(CORR_STRIDE) {
                dot += target[i] * seg[i];
                energy += seg[i] * seg[i];
            }
            let score = dot / energy.sqrt();
            if score > best.0 {
                best = (score, cand);
            }
        }
        best.1
    }

    fn overlap_add(&mut self, pos: usize) {
        let seg = &self.buf[pos - self.base..pos - self.base + WINDOW];
        let first = self.prev_pos.is_none();
        for (i, (a, s)) in self.acc.iter_mut().zip(seg).enumerate() {
            // The first frame has nothing to cross-fade from, so skip its fade-in.
            let w = if first && i < SYNTH_HOP {
                1.0
            } else {
                self.window[i]
            };
            *a += w * s;
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
mod tests {
    use super::*;

    fn sine(freq: f32, secs: f32) -> Vec<f32> {
        let n = (secs * SAMPLE_RATE_HZ as f32) as usize;
        (0..n)
            .map(|i| {
                0.5 * (2.0 * std::f32::consts::PI * freq * i as f32 / SAMPLE_RATE_HZ as f32).sin()
            })
            .collect()
    }

    /// Voiced-speech-like signal: harmonics with slow amplitude modulation.
    fn voiced(secs: f32) -> Vec<f32> {
        let n = (secs * SAMPLE_RATE_HZ as f32) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE_HZ as f32;
                let env = 0.6 + 0.4 * (2.0 * std::f32::consts::PI * 3.0 * t).sin();
                let h: f32 = (1..=4)
                    .map(|k| (2.0 * std::f32::consts::PI * 140.0 * k as f32 * t).sin() / k as f32)
                    .sum();
                0.3 * env * h
            })
            .collect()
    }

    /// Frequency by interpolated positive-going zero crossings, ignoring the edges.
    fn estimate_hz(x: &[f32]) -> f32 {
        let margin = x.len() / 5;
        let x = &x[margin..x.len() - margin];
        let mut crossings = Vec::new();
        for i in 1..x.len() {
            if x[i - 1] < 0.0 && x[i] >= 0.0 {
                crossings.push(i as f32 - 1.0 + (-x[i - 1]) / (x[i] - x[i - 1]));
            }
        }
        let (Some(first), Some(last)) = (crossings.first(), crossings.last()) else {
            return 0.0;
        };
        (crossings.len() - 1) as f32 * SAMPLE_RATE_HZ as f32 / (last - first)
    }

    #[test]
    fn unit_audio_pace_range_durationwithin5pct() {
        let input = voiced(3.0);
        for step in 0..=15 {
            let pace_v = 0.5 + 0.1 * step as f32;
            let pace = Pace::new(pace_v).unwrap();
            let out = Stretcher::stretch(pace, &input);
            let expected = input.len() as f32 / pace.get();
            let err = (out.len() as f32 - expected).abs() / expected;
            assert!(err < 0.05, "pace {pace_v}: len {} vs {expected}", out.len());
        }
    }

    #[test]
    fn unit_audio_wsola_testtone_pitchshiftunder1pct() {
        let input = sine(220.0, 2.0);
        for pace_v in [0.5, 0.75, 0.85, 1.25, 1.5, 2.0] {
            let out = Stretcher::stretch(Pace::new(pace_v).unwrap(), &input);
            let hz = estimate_hz(&out);
            let shift = (hz - 220.0).abs() / 220.0;
            assert!(shift < 0.01, "pace {pace_v}: {hz} Hz, shift {shift}");
        }
    }

    #[test]
    fn unit_audio_pace_outofrange_validatedperspec() {
        for bad in [0.4, 0.499, 2.001, 2.5, -1.0, 0.0] {
            assert!(
                matches!(Pace::new(bad), Err(PaceError::OutOfRange { .. })),
                "{bad}"
            );
        }
        assert_eq!(Pace::new(f32::NAN), Err(PaceError::NotFinite));
        assert_eq!(Pace::new(f32::INFINITY), Err(PaceError::NotFinite));
        assert!((Pace::new(0.5).unwrap().get() - 0.5).abs() < f32::EPSILON);
        assert!((Pace::new(2.0).unwrap().get() - 2.0).abs() < f32::EPSILON);
        assert!((Pace::default().get() - 1.0).abs() < f32::EPSILON);
        assert!(Pace::try_from(2.5).is_err());
        // Internal clamping only, never for client input.
        assert!((Pace::clamped(0.3).get() - 0.5).abs() < f32::EPSILON);
        assert!((Pace::clamped(9.0).get() - 2.0).abs() < f32::EPSILON);
        assert!((Pace::clamped(f32::NAN).get() - 1.0).abs() < f32::EPSILON);
        assert!(PaceError::OutOfRange { value: 2.5 }
            .to_string()
            .contains("2.5"));
    }

    #[test]
    fn unit_audio_wsola_chunked_equals_oneshot_and_bounded() {
        let input = voiced(2.0);
        let pace = Pace::new(0.7).unwrap();
        let whole = Stretcher::stretch(pace, &input);
        let mut s = Stretcher::new(pace);
        let mut out = Vec::new();
        let mut max_buf = 0;
        for chunk in input.chunks(333) {
            s.push(chunk, &mut out);
            max_buf = max_buf.max(s.buffered());
        }
        s.finish(&mut out);
        assert_eq!(out, whole);
        assert!(max_buf < 333 + 4 * WINDOW, "buffer grew to {max_buf}");
    }

    #[test]
    fn unit_audio_wsola_pace_one_is_passthrough_and_empty_ok() {
        let input = voiced(0.1);
        assert_eq!(Stretcher::stretch(Pace::default(), &input), input);
        assert_eq!(
            Stretcher::stretch(Pace::new(1.5).unwrap(), &[]),
            Vec::<f32>::new()
        );
        let short = vec![0.1_f32; 10];
        assert_eq!(Stretcher::stretch(Pace::new(2.0).unwrap(), &short).len(), 5);
    }

    #[test]
    fn unit_audio_wsola_i16_roundtrip_length_and_saturation() {
        let input: Vec<i16> = voiced(1.0).iter().map(|v| (v * 32_767.0) as i16).collect();
        let out = Stretcher::stretch_i16(Pace::new(2.0).unwrap(), &input);
        assert_eq!(out.len(), input.len() / 2);
        let loud = vec![i16::MAX; 4000];
        let out = Stretcher::stretch_i16(Pace::new(0.5).unwrap(), &loud);
        assert_eq!(out.len(), 8000);
    }
}
