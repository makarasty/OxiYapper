use super::SAMPLE_RATE;
use std::f32::consts::{PI, TAU};

/// Vowel formants (F1, F2, F3 in Hz) of /a i u e o/, one per syllable in turn.
const VOWELS: [[f32; 3]; 5] = [
    [730.0, 1090.0, 2440.0],
    [270.0, 2290.0, 3010.0],
    [300.0, 870.0, 2240.0],
    [530.0, 1840.0, 2480.0],
    [570.0, 840.0, 2410.0],
];

/// `len` samples at 16 kHz of a made-up voice with a linear RMS of `rms`, for the speech-gate
/// tests: a glottal pulse train (a 110-140 Hz pitch) through three vowel formants that change every
/// syllable, in 5 Hz syllables. earshot 2 scores a bare tone as silence (2026-12-10), so the tests
/// need something voice-like; it is computed, no recording of anyone is in it (AGENTS rule 4).
#[doc(hidden)]
#[must_use]
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test-signal arithmetic on sample counts far below 2^24"
)]
pub fn synthetic_voice(len: usize, rms: f32) -> Vec<f32> {
    let rate = SAMPLE_RATE as f32;
    // Two-pole resonators of 80 Hz bandwidth; state: last input, last two outputs.
    let r = (-PI * 80.0 / rate).exp();
    let mut filters = [[0.0_f32; 3]; 3];
    let mut phase = 0.0_f32;
    let mut out: Vec<f32> = (0..len)
        .map(|i| {
            let t = i as f32 / rate;
            phase = (phase + (125.0 + 15.0 * (TAU * 1.3 * t).sin()) / rate).fract();
            // Rosenberg-like pulse: open 60 % of the period, then a sharp close.
            let src = if phase < 0.6 {
                (PI * phase / 0.6).sin().powi(2)
            } else {
                0.0
            };
            let vowel = VOWELS[(t * 5.0) as usize % VOWELS.len()];
            let mut y = 0.0;
            for (f, s) in vowel.iter().zip(&mut filters) {
                let v = src - s[0] + 2.0 * r * (TAU * f / rate).cos() * s[1] - r * r * s[2];
                *s = [src, v, s[1]];
                y += v * (1.0 - r);
            }
            y * (PI * (t * 5.0).fract()).sin().sqrt()
        })
        .collect();
    let now = (out.iter().map(|x| x * x).sum::<f32>() / len.max(1) as f32).sqrt();
    let gain = rms / now.max(1e-9);
    for x in &mut out {
        *x *= gain;
    }
    out
}
