//! Which of two recordings on one clock heard a sound first.

use std::ops::Range;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

use super::resample::SPEECH_RATE;

/// The furthest apart in time two kiosks can hear the same voice: sound
/// crosses about 20 m in this long, and kiosks further apart than that do
/// not hear each other's codes.
pub(super) const MAX_DELAY: f64 = 0.060;

/// How much later `other` heard the sound in `reference[window]` than
/// `reference` did, in seconds; negative when it heard it sooner. Both are
/// 16 kHz recordings, and an instant is `lead` seconds later in `other`'s
/// own time than in `reference`'s.
pub(super) fn delay(reference: &[i16], window: Range<usize>, other: &[i16], lead: f64) -> f64 {
    let rate = f64::from(SPEECH_RATE);
    let reference = &emphasised(reference)[window.clone()];
    let other = emphasised(other);
    let shift = (lead * rate).round() as isize + window.start as isize;
    let reach = (MAX_DELAY * rate) as isize;

    let similarity: Vec<f32> = (-reach..=reach)
        .map(|lag| {
            let (mut product, mut energy) = (0.0, 0.0);
            for (index, &sample) in reference.iter().enumerate() {
                let at = index as isize + shift + lag;
                if let Some(&heard) = usize::try_from(at).ok().and_then(|at| other.get(at)) {
                    product += sample * heard;
                    energy += heard * heard;
                }
            }
            if energy > 0.0 {
                product / energy.sqrt()
            } else {
                0.0
            }
        })
        .collect();

    let best = (0..similarity.len())
        .max_by(|&a, &b| similarity[a].total_cmp(&similarity[b]))
        .unwrap();
    let mut lag = (best as isize - reach) as f64;
    if best > 0 && best + 1 < similarity.len() {
        let (before, at, after) = (
            f64::from(similarity[best - 1]),
            f64::from(similarity[best]),
            f64::from(similarity[best + 1]),
        );
        let curvature = before - 2.0 * at + after;
        if curvature < 0.0 {
            lag += 0.5 * (before - after) / curvature;
        }
    }
    (shift - window.start as isize) as f64 / rate + lag / rate - lead
}

/// How far either side [`likeness`] looks for where the recordings line up
/// by chance.
const LIKENESS_REACH: f64 = 0.3;

/// How sharply `other` lines up with `reference[window]` within
/// [`MAX_DELAY`] of `lead`: the strongest correlation there over the median
/// of those up to [`LIKENESS_REACH`] either side. Two kiosks that heard the
/// same words line up sharply where sound puts them; different words line up
/// nowhere in particular.
pub(super) fn likeness(reference: &[i16], window: Range<usize>, other: &[i16], lead: f64) -> f64 {
    let rate = f64::from(SPEECH_RATE);
    let reference = &emphasised(reference)[window.clone()];
    let other = emphasised(other);
    let reach = (LIKENESS_REACH * rate) as isize;
    let near = (MAX_DELAY * rate) as isize;
    let first = (lead * rate).round() as isize + window.start as isize - reach;
    let span = reference.len() + 2 * reach as usize;
    let size = (span + reference.len()).next_power_of_two();
    let mut planner = FftPlanner::new();
    let forward = planner.plan_fft_forward(size);
    let spectrum = |samples: &mut dyn Iterator<Item = f32>| {
        let mut spectrum: Vec<Complex<f32>> = samples.map(Complex::from).collect();
        spectrum.resize(size, Complex::default());
        forward.process(&mut spectrum);
        spectrum
    };
    let heard = spectrum(&mut (0..span as isize).map(|index| {
        let at = usize::try_from(first + index).ok();
        at.and_then(|at| other.get(at)).copied().unwrap_or(0.0)
    }));
    let said = spectrum(&mut reference.iter().copied());
    let mut product: Vec<Complex<f32>> =
        heard.iter().zip(&said).map(|(h, s)| h * s.conj()).collect();
    planner.plan_fft_inverse(size).process(&mut product);
    let (mut close, mut away) = (0.0_f64, Vec::new());
    for (index, value) in product[..=2 * reach as usize].iter().enumerate() {
        let lag = index as isize - reach;
        let value = f64::from(value.norm());
        if lag.abs() <= near {
            close = close.max(value);
        } else {
            away.push(value);
        }
    }
    let middle = away.len() / 2;
    let (_, &mut median, _) = away.select_nth_unstable_by(middle, f64::total_cmp);
    if median > 0.0 { close / median } else { 0.0 }
}

/// The recording with its low frequencies turned down by the usual speech
/// pre-emphasis, so that the match follows the detail of speech and not
/// room rumble.
fn emphasised(recording: &[i16]) -> Vec<f32> {
    let mut previous = 0.0;
    recording
        .iter()
        .map(|&sample| {
            let sample = f32::from(sample);
            let emphasised = sample - 0.97 * previous;
            previous = sample;
            emphasised
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::sounds::add_sound;
    use crate::voice::sounds::noise;

    /// Something like a spoken word: noise that swells and fades.
    fn word() -> Vec<f64> {
        let mut noise = noise(3);
        let mut smooth = 0.0;
        (0..12_000)
            .map(|index| {
                smooth = 0.7 * smooth + 0.3 * noise();
                let swell = (std::f64::consts::PI * index as f64 / 12_000.0).sin();
                smooth * swell * (std::f64::consts::TAU * index as f64 / 3_000.0).sin().abs()
            })
            .collect()
    }

    /// A two-second recording that hears the word `at` seconds in.
    fn recording(at: f64, gain: f64, seed: u64) -> Vec<i16> {
        let mut noise = noise(seed);
        let mut recording: Vec<f64> = (0..32_000).map(|_| 40.0 * noise()).collect();
        add_sound(&word(), SPEECH_RATE, at, &mut recording, gain);
        recording.iter().map(|&s| s.round() as i16).collect()
    }

    #[test]
    fn the_same_words_are_alike_and_different_ones_are_not() {
        let near = recording(0.6, 9_000.0, 1);
        let far = recording(0.61 + 0.2, 2_000.0, 2);
        let alike = likeness(&near, 8_000..24_000, &far, 0.2);
        let mut said = noise(8);
        let mut other: Vec<f64> = (0..32_000).map(|_| 40.0 * said()).collect();
        let mut words = noise(9);
        let different: Vec<f64> = (0..12_000).map(|_| 9_000.0 * words()).collect();
        add_sound(&different, SPEECH_RATE, 0.8, &mut other, 1.0);
        let other: Vec<i16> = other.iter().map(|&s| s.round() as i16).collect();
        let unlike = likeness(&near, 8_000..24_000, &other, 0.2);
        assert!(alike > 3.0 * unlike, "{alike} {unlike}");
    }

    #[test]
    fn the_later_recording_is_behind_by_the_extra_distance() {
        let near = recording(0.6, 9_000.0, 1);
        for (extra, lead) in [
            (0.0102, 0.0),
            (0.0102, 0.33),
            (-0.0041, -0.2501),
            (0.03, 0.9),
        ] {
            // The far kiosk hears it `extra` later, on a clock `lead` ahead.
            let far = recording(0.6 + extra + lead, 2_000.0, 2);
            let found = delay(&near, 8_000..24_000, &far, lead);
            assert!((found - extra).abs() < 0.0001, "{extra} {lead}: {found}");
        }
    }
}
