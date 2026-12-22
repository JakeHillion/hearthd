//! Sounds for tests to put in recordings.

use super::resample::blackman;
use super::resample::sinc;

/// Add `sound` to `recording` starting `delay` seconds in, which need not
/// be a whole number of samples. Only for sounds well below half the sample
/// rate.
pub(super) fn add_sound(sound: &[f64], rate: u32, delay: f64, recording: &mut [f64], gain: f64) {
    let delay = delay * f64::from(rate);
    let whole = delay.floor() as isize;
    let fraction = delay - delay.floor();
    // Shift by the fraction with a short windowed sinc.
    for (index, slot) in recording.iter_mut().enumerate() {
        let position = index as isize - whole;
        let mut sample = 0.0;
        for tap in -16..=16_isize {
            let source = position - tap;
            if (0..sound.len() as isize).contains(&source) {
                let distance = tap as f64 - fraction;
                sample += sound[source as usize] * sinc(distance) * blackman(distance / 17.0);
            }
        }
        *slot += gain * sample;
    }
}

/// Repeatable noise in `-1.0..1.0`.
pub(super) fn noise(seed: u64) -> impl FnMut() -> f64 {
    let mut state = seed | 1;
    move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) as f64 / (1_u64 << 52) as f64 - 1.0
    }
}
