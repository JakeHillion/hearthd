//! The codes kiosks loop so that their recordings can be lined up.
//!
//! Kiosks loop their codes quietly, several at once while others listen. The
//! 64 codes are the small Kasami set of length 4095: any two correlate at
//! most 65/4095 with each other or with themselves out of step, so each is
//! found apart from the rest, and a whole period's correlation lifts it from
//! well below the room's noise. Chips are root-raised-cosine pulses at 6000 a second on
//! a 12 kHz carrier, which keeps the codes within 8.25–15.75 kHz: below the
//! 17 kHz that Portals filter their microphones at, and above most of what
//! a voice puts out. Kiosks generate exactly these, so they change on both
//! sides or not at all.

use std::f64::consts::PI;
use std::f64::consts::SQRT_2;
use std::f64::consts::TAU;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;

use super::resample::blackman;
use super::resample::sinc;

/// Chips in a period.
const LENGTH: usize = 4095;
/// How many codes there are.
pub(super) const CODES: usize = 64;
const CHIP_RATE: f64 = 6_000.0;
const CARRIER_HZ: f64 = 12_000.0;
const ROLL_OFF: f64 = 0.25;
/// How many chips either side of its centre a pulse is cut off at.
const PULSE_REACH: f64 = 6.0;

/// How long a code takes to repeat, in seconds.
pub(super) const PERIOD: f64 = LENGTH as f64 / CHIP_RATE;

/// Recordings are shifted down to sit around 0 Hz and searched at no less
/// than this rate, which holds the codes' 7.5 kHz width with room for the
/// filter to roll off before what decimating folds back.
const BASEBAND_HZ: u32 = 12_000;

/// How far either side of the carrier recordings are kept: the codes reach
/// 3.75 kHz, and a little more lets the filter roll off outside them.
const BAND_HZ: f64 = 4_500.0;

/// How likely noise alone is to pass for a code anywhere in one search of a
/// recording, were the noise Gaussian. Real recordings' tails are a little
/// heavier: searched for codes nobody played, Portals' and the Samsung's
/// recordings reached 6.5 standard deviations, where Gaussian noise would
/// reach about 5. This puts the bar at about 7.7, where the faintest code a
/// kiosk has heard so far reached 9.3.
const FALSE_ALARM: f64 = 1e-8;

/// Whether a recording at `rate` can hold the codes, which reach 15.75 kHz.
pub(super) fn carried_at(rate: u32) -> bool {
    rate >= 32_000
}

/// The chips of code `index` as bits: the exclusive or of a 12-stage shift
/// register that every code shares and a 6-stage one started from the
/// index, least significant bit first.
fn bits(index: usize) -> impl Iterator<Item = u8> {
    let mut long: u16 = 1;
    let mut short = index as u16 & 0x3f;
    (0..LENGTH).map(move |_| {
        let bit = (long ^ short) as u8 & 1;
        long = long >> 1 | ((long ^ long >> 1 ^ long >> 4 ^ long >> 6) & 1) << 11;
        short = short >> 1 | ((short ^ short >> 5) & 1) << 5;
        bit
    })
}

/// Code `index` as chip values, `+1.0` for a zero bit and `-1.0` for a one.
fn chips(index: usize) -> Vec<f64> {
    bits(index)
        .map(|bit| if bit == 0 { 1.0 } else { -1.0 })
        .collect()
}

/// The root-raised-cosine pulse, `chips` from its centre.
fn pulse(chips: f64) -> f64 {
    let beta = ROLL_OFF;
    if chips.abs() < 1e-9 {
        return 1.0 - beta + 4.0 * beta / PI;
    }
    if ((4.0 * beta * chips).abs() - 1.0).abs() < 1e-9 {
        let angle = PI / (4.0 * beta);
        return beta / SQRT_2 * ((1.0 + 2.0 / PI) * angle.sin() + (1.0 - 2.0 / PI) * angle.cos());
    }
    let x = PI * chips;
    ((x * (1.0 - beta)).sin() + 4.0 * beta * chips * (x * (1.0 + beta)).cos())
        / (x * (1.0 - (4.0 * beta * chips).powi(2)))
}

/// The looped code before it is put on the carrier, `at` chips into a
/// period.
fn waveform(chips: &[f64], at: f64) -> f64 {
    let at = at.rem_euclid(LENGTH as f64);
    let first = (at - PULSE_REACH).ceil() as isize;
    let last = (at + PULSE_REACH).floor() as isize;
    (first..=last)
        .map(|chip| chips[chip.rem_euclid(LENGTH as isize) as usize] * pulse(at - chip as f64))
        .sum()
}

/// One code, to be searched for as it looks once shifted down and decimated.
struct Reference {
    index: usize,
    chips: Vec<f64>,
    /// How strongly the looped code correlates with itself so many baseband
    /// samples out of step, as a fraction of in step: what its pulses'
    /// skirts and its chips' sequence leave beside every path it arrives
    /// by.
    sidelobes: Vec<f64>,
}

/// Finds codes in recordings made at one sample rate.
pub(super) struct Matcher {
    rate: f64,
    decimation: usize,
    lowpass: Vec<f64>,
    /// Baseband samples per chip.
    per_chip: f64,
    references: Vec<Reference>,
}

impl Matcher {
    /// A matcher for recordings at `rate` of the codes with `indexes`.
    pub(super) fn new(rate: u32, indexes: &[usize]) -> Self {
        let decimation = (rate / BASEBAND_HZ) as usize;
        // Only the codes' own band, in cycles per input sample: a lag's
        // correlation is judged against the energy it was taken over, which
        // must not count sound the codes never overlap. Thirty baseband
        // samples either side make the window's skirt narrower than the
        // margin.
        let cutoff = BAND_HZ / f64::from(rate);
        let half = 30 * decimation as isize;
        let lowpass = (-half..=half)
            .map(|tap| {
                let tap = tap as f64;
                2.0 * cutoff * sinc(2.0 * cutoff * tap) * blackman(tap / half as f64)
            })
            .collect();
        let per_chip = f64::from(rate) / decimation as f64 / CHIP_RATE;
        let references = indexes
            .iter()
            .map(|&index| {
                let chips = chips(index);
                Reference {
                    index,
                    sidelobes: sidelobes(&chips, per_chip),
                    chips,
                }
            })
            .collect();
        Self {
            rate: f64::from(rate),
            decimation,
            lowpass,
            per_chip,
            references,
        }
    }

    /// When each of `sought`, a code index and when it is expected, starts
    /// a period in `audio`: the start nearest to when it is expected, in
    /// seconds from the first sample. Each is correlated over `periods` of
    /// it at once, which `audio` should hold.
    pub(super) fn find(
        &self,
        audio: &[i16],
        sought: &[(usize, f64)],
        periods: usize,
    ) -> Vec<Option<f64>> {
        let rate = self.rate / self.decimation as f64;
        let indexes: Vec<usize> = sought.iter().map(|&(index, _)| index).collect();
        let peaks = self.search(audio, &indexes, periods);
        peaks
            .iter()
            .zip(sought)
            .map(|(peak, &(_, expected))| {
                let at = (*peak)? / rate;
                Some(at - ((at - expected) / PERIOD).round() * PERIOD)
            })
            .collect()
    }

    /// Where in `audio` each of `sought` peaks, in baseband samples, when
    /// correlated over `periods` of it. A code repeats exactly, so its
    /// correlation grows with every period taken while the noise's grows
    /// only with the root of their number.
    fn search(&self, audio: &[i16], sought: &[usize], periods: usize) -> Vec<Option<f64>> {
        let mut found = vec![None; sought.len()];
        let baseband = self.baseband(audio);
        // A period is rarely a whole number of baseband samples, and the
        // fraction left off barely changes the correlation.
        let length = (periods.max(1) as f64 * LENGTH as f64 * self.per_chip) as usize;
        if baseband.len() < length + 2 {
            return found;
        }
        let size = baseband.len().next_power_of_two();
        let lags = baseband.len() - length + 1;
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(size);
        let inverse = planner.plan_fft_inverse(size);
        let spectrum = |samples: &[Complex<f64>]| {
            let mut spectrum = samples.to_vec();
            spectrum.resize(size, Complex::default());
            forward.process(&mut spectrum);
            spectrum
        };
        // Each lag's correlation over the root of the energy it was taken
        // over, so that a bang is no likelier than quiet to pass for a code.
        let correlate =
            |heard: &[Complex<f64>], baseband: &[Complex<f64>], reference: &Reference| {
                let template: Vec<Complex<f64>> = (0..length)
                    .map(|sample| {
                        Complex::from(waveform(&reference.chips, sample as f64 / self.per_chip))
                    })
                    .collect();
                let mut product: Vec<Complex<f64>> = heard
                    .iter()
                    .zip(spectrum(&template))
                    .map(|(heard, template)| heard * template.conj())
                    .collect();
                inverse.process(&mut product);
                let mut energy = vec![0.0];
                for sample in baseband {
                    energy.push(energy.last().unwrap() + sample.norm_sqr());
                }
                product[..lags]
                    .iter()
                    .enumerate()
                    .map(|(lag, product)| {
                        let energy = energy[lag + length] - energy[lag];
                        if energy > 0.0 {
                            product.norm() / energy.sqrt()
                        } else {
                            0.0
                        }
                    })
                    .collect::<Vec<f64>>()
            };

        let period = LENGTH as f64 * self.per_chip;
        let heard = spectrum(&baseband);
        for (slot, &index) in sought.iter().enumerate() {
            let reference = self.reference(index);
            let magnitude = correlate(&heard, &baseband, reference);
            found[slot] = peak(&magnitude, period, &reference.sidelobes);
        }
        found
    }

    fn reference(&self, index: usize) -> &Reference {
        self.references
            .iter()
            .find(|reference| reference.index == index)
            .expect("a matcher is only asked for the codes it was made for")
    }

    /// `audio` with the codes' band shifted down around 0 Hz, low-passed
    /// and decimated. Sample `n` here is sample `n * decimation` there.
    fn baseband(&self, audio: &[i16]) -> Vec<Complex<f64>> {
        let shifted: Vec<Complex<f64>> = audio
            .iter()
            .enumerate()
            .map(|(index, &sample)| {
                let angle = TAU * CARRIER_HZ * index as f64 / self.rate;
                Complex::from_polar(f64::from(sample), -angle)
            })
            .collect();
        let half = self.lowpass.len() / 2;
        (0..audio.len() / self.decimation)
            .map(|index| {
                let middle = index * self.decimation;
                let first = middle.saturating_sub(half);
                let last = (middle + half + 1).min(shifted.len());
                let taps = &self.lowpass[first + half - middle..];
                shifted[first..last]
                    .iter()
                    .zip(taps)
                    .map(|(&sample, &tap)| sample * tap)
                    .sum()
            })
            .collect()
    }
}

/// The direct path of the code whose correlation with a recording at every
/// lag is `magnitude`, in baseband samples: the earliest peak that neither
/// noise nor the strongest path's `sidelobes` would almost ever reach, since
/// a reflection can be louder but not earlier. `period` is the code's in
/// baseband samples, which is also how often it peaks.
fn peak(magnitude: &[f64], period: f64, sidelobes: &[f64]) -> Option<f64> {
    let bar = noise_bar(magnitude)?;
    let strongest = (1..magnitude.len().checked_sub(1)?)
        .max_by(|&a, &b| magnitude[a].total_cmp(&magnitude[b]))?;
    if magnitude[strongest] <= bar {
        return None;
    }
    // Every period has its own copy of the direct path and its reflections;
    // looking back no more than half of one keeps to the strongest's.
    let first = strongest.saturating_sub((period / 2.0) as usize).max(1);
    // A peak's own main lobe is a chip wide; beyond it, any later path
    // within a pulse's reach, and the strongest from anywhere, leave their
    // sidelobes here.
    let lobe = sidelobes.iter().position(|&lobe| lobe < 0.1).unwrap_or(1);
    let reach = sidelobes.len().min(2 * PULSE_REACH as usize * lobe);
    let beside = |index: usize| {
        let near = (index + lobe..=strongest.min(index + reach))
            .map(|later| sidelobes[later - index] * magnitude[later])
            .fold(0.0, f64::max);
        near.max(sidelobes[(strongest - index) % sidelobes.len()] * magnitude[strongest])
    };
    let peak = (first..=strongest).find(|&index| {
        let here = magnitude[index];
        (index == strongest || here > bar + beside(index))
            && here >= magnitude[index - 1]
            && here >= magnitude[index + 1]
    })?;
    // The peak lies between baseband samples. Its top is close to a
    // Gaussian, so a parabola through the logarithms of its neighbours
    // says where.
    let (before, at, after) = (
        magnitude[peak - 1].ln(),
        magnitude[peak].ln(),
        magnitude[peak + 1].ln(),
    );
    let curvature = before - 2.0 * at + after;
    let fraction = if curvature < 0.0 {
        0.5 * (before - after) / curvature
    } else {
        0.0
    };
    Some(peak as f64 + fraction)
}

/// The periodic autocorrelation of the code with `chips`, sampled
/// `per_chip` baseband samples to a chip, at each whole-sample step.
fn sidelobes(chips: &[f64], per_chip: f64) -> Vec<f64> {
    let length = (LENGTH as f64 * per_chip).round() as usize;
    let mut planner = FftPlanner::new();
    let mut spectrum: Vec<Complex<f64>> = (0..length)
        .map(|sample| Complex::from(waveform(chips, sample as f64 / per_chip)))
        .collect();
    planner.plan_fft_forward(length).process(&mut spectrum);
    let mut power: Vec<Complex<f64>> = spectrum
        .iter()
        .map(|x| Complex::from(x.norm_sqr()))
        .collect();
    planner.plan_fft_inverse(length).process(&mut power);
    let in_step = power[0].norm();
    power.iter().map(|x| x.norm() / in_step).collect()
}

/// The correlation that noise alone reaches anywhere in `magnitude` with
/// probability [`FALSE_ALARM`]. A lag's correlation with noise is complex
/// Gaussian, so its magnitude is Rayleigh distributed, with a mean square of
/// 2σ² and a tail of exp(-x² / 2σ²). Another code playing loudly is noise
/// too, but not Gaussian: its correlation out of step mostly takes one small
/// value, so only the mean square, not the median, counts it. Lags with
/// nothing recorded under them say nothing of the noise.
fn noise_bar(magnitude: &[f64]) -> Option<f64> {
    let heard: Vec<f64> = magnitude.iter().copied().filter(|&x| x > 0.0).collect();
    if heard.is_empty() {
        return None;
    }
    let sigma = (heard.iter().map(|x| x * x).sum::<f64>() / heard.len() as f64 / 2.0).sqrt();
    Some(sigma * (2.0 * (magnitude.len() as f64 / FALSE_ALARM).ln()).sqrt())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::voice::sounds::noise;

    /// Add code `index` as a kiosk loops it, starting `delay` seconds into
    /// `into` and stopping `seconds` later.
    pub(in crate::voice) fn add_code(
        index: usize,
        rate: u32,
        delay: f64,
        seconds: f64,
        into: &mut [f64],
        gain: f64,
    ) {
        let chips = chips(index);
        let rate = f64::from(rate);
        let first = (delay * rate).ceil().max(0.0) as usize;
        let last = (((delay + seconds) * rate).ceil().max(0.0) as usize).min(into.len());
        for (index, slot) in into.iter_mut().enumerate().take(last).skip(first) {
            let t = index as f64 / rate - delay;
            *slot += gain * waveform(&chips, t * CHIP_RATE) * (TAU * CARRIER_HZ * t).cos();
        }
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0_u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    crc >> 1 ^ 0xedb8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    #[test]
    fn the_codes_are_the_ones_kiosks_play() {
        for (index, first, ones, crc) in [
            (0, "10000000000010000010100100001010", 2048, 0x6b7b_099d),
            (1, "00000011111111010100111111100111", 2016, 0xcf05_5dd0),
            (2, "11000001111100101001101001111100", 2016, 0xc4eb_29fb),
            (63, "01111101010100011001001001000011", 2080, 0x7c7f_cd4e),
        ] {
            let bits: Vec<u8> = bits(index).collect();
            let start: String = bits[..32].iter().map(|bit| bit.to_string()).collect();
            assert_eq!(start, first, "code {index}");
            assert_eq!(
                bits.iter().filter(|&&bit| bit == 1).count(),
                ones,
                "code {index}"
            );
            assert_eq!(crc32(&bits), crc, "code {index}");
        }
    }

    #[test]
    fn no_two_codes_correlate_and_none_out_of_step() {
        let mut planner = FftPlanner::new();
        let forward = planner.plan_fft_forward(LENGTH);
        let inverse = planner.plan_fft_inverse(LENGTH);
        let spectra: Vec<Vec<Complex<f64>>> = (0..64)
            .map(|index| {
                let mut spectrum: Vec<Complex<f64>> = chips(index)
                    .iter()
                    .map(|&chip| Complex::new(chip, 0.0))
                    .collect();
                forward.process(&mut spectrum);
                spectrum
            })
            .collect();
        let mut worst = 0;
        for a in 0..64 {
            for b in a..64 {
                let mut product: Vec<Complex<f64>> = spectra[a]
                    .iter()
                    .zip(&spectra[b])
                    .map(|(a, b)| a * b.conj())
                    .collect();
                inverse.process(&mut product);
                let skip = usize::from(a == b);
                for value in &product[skip..] {
                    let value = (value.re / LENGTH as f64).round().abs() as i64;
                    worst = worst.max(value);
                }
            }
        }
        assert_eq!(worst, 65);
    }

    fn recording(rate: u32, seconds: f64, hiss: f64) -> Vec<f64> {
        let mut noise = noise(7);
        (0..(seconds * f64::from(rate)) as usize)
            .map(|_| hiss * noise())
            .collect()
    }

    fn samples(recording: &[f64]) -> Vec<i16> {
        recording.iter().map(|&s| s.round() as i16).collect()
    }

    fn rms(samples: &[f64]) -> f64 {
        (samples.iter().map(|s| s * s).sum::<f64>() / samples.len() as f64).sqrt()
    }

    /// How loud code `index` is as [`add_code`] adds it with a gain of one.
    fn level(index: usize) -> f64 {
        let mut code = vec![0.0; 48_000];
        add_code(index, 48_000, 0.0, 1.0, &mut code, 1.0);
        rms(&code)
    }

    #[test]
    fn a_code_is_timed_to_a_fraction_of_a_sample() {
        for rate in [44_100, 48_000] {
            let matcher = Matcher::new(rate, &[3]);
            for delay in [0.2, 0.31234, 0.4000071, 0.55555] {
                let mut recording = recording(rate, 2.0, 30.0);
                add_code(3, rate, delay, 2.0, &mut recording, 30.0);
                let found = matcher.find(&samples(&recording), &[(3, delay + 0.2)], 1);
                let error = (found[0].unwrap() - delay).abs() * f64::from(rate);
                assert!(error < 0.1, "{rate} Hz, {delay} s: {error} samples out");
            }
        }
    }

    #[test]
    fn the_start_nearest_the_expected_is_given() {
        let matcher = Matcher::new(48_000, &[5]);
        let mut recording = recording(48_000, 3.0, 30.0);
        add_code(5, 48_000, 0.3, 3.0, &mut recording, 30.0);
        for (expected, start) in [
            (0.0, 0.3),
            (0.6, 0.3),
            (0.7, 0.3 + PERIOD),
            (1.5, 0.3 + 2.0 * PERIOD),
        ] {
            let found = matcher.find(&samples(&recording), &[(5, expected)], 1);
            assert!(
                (found[0].unwrap() - start).abs() < 1e-5,
                "{expected}: {found:?}"
            );
        }
    }

    #[test]
    fn a_code_is_found_far_below_the_noise() {
        let matcher = Matcher::new(48_000, &[9]);
        let mut recording = recording(48_000, 2.0, 3_000.0);
        let noise = rms(&recording);
        // 20 dB under the noise.
        let gain = noise / level(9) / 10.0;
        add_code(9, 48_000, 0.25, 2.0, &mut recording, gain);
        let peaks = matcher.search(&samples(&recording), &[9], 1);
        let peak = peaks[0].unwrap();
        assert!((peak / 12_000.0 - 0.25).abs() * 48_000.0 < 1.0, "{peak:?}");
    }

    #[test]
    fn periods_taken_together_find_a_code_too_faint_for_one() {
        let matcher = Matcher::new(48_000, &[9]);
        let mut recording = recording(48_000, 3.0, 3_000.0);
        let noise = rms(&recording);
        // 30 dB under the noise: three periods lift it 5 dB more than one.
        let gain = noise / level(9) * 10f64.powf(-30.0 / 20.0);
        add_code(9, 48_000, 0.25, 3.0, &mut recording, gain);
        let audio = samples(&recording);
        assert_eq!(matcher.search(&audio, &[9], 1), [None]);
        let peak = matcher.search(&audio, &[9], 3)[0].unwrap();
        let error = (peak / 12_000.0 - 0.25).abs() * 48_000.0;
        assert!(error < 1.0, "{error} samples out");
    }

    #[test]
    fn a_louder_reflection_does_not_hide_the_direct_path() {
        let matcher = Matcher::new(48_000, &[4]);
        let mut recording = recording(48_000, 2.0, 30.0);
        add_code(4, 48_000, 0.3, 2.0, &mut recording, 20.0);
        add_code(4, 48_000, 0.303, 2.0, &mut recording, 30.0);
        let found = matcher.find(&samples(&recording), &[(4, 0.3)], 1);
        assert!(
            (found[0].unwrap() - 0.3).abs() * 48_000.0 < 1.0,
            "{found:?}"
        );
    }

    #[test]
    fn a_far_player_is_found_beside_a_near_one() {
        let rate = 48_000;
        let matcher = Matcher::new(rate, &[0, 1, 2]);
        let mut recording = recording(rate, 2.5, 30.0);
        let far = 30.0 / level(1);
        // 15 dB louder: a listener a metre from one player and between
        // five and six from the other.
        add_code(0, rate, 0.2, 2.5, &mut recording, 5.6 * far);
        add_code(1, rate, 0.31, 2.5, &mut recording, far);
        let found = matcher.find(&samples(&recording), &[(0, 0.2), (1, 0.3), (2, 0.3)], 1);
        assert!(
            (found[0].unwrap() - 0.2).abs() * 48_000.0 < 0.1,
            "{found:?}"
        );
        assert!(
            (found[1].unwrap() - 0.31).abs() * 48_000.0 < 0.5,
            "{found:?}"
        );
        assert_eq!(found[2], None);
    }

    #[test]
    fn noise_is_not_a_code() {
        let matcher = Matcher::new(48_000, &[0]);
        let peaks = matcher.search(&samples(&recording(48_000, 3.0, 3_000.0)), &[0], 1);
        assert!(peaks[0].is_none());
        assert_eq!(matcher.find(&vec![0; 96_000], &[(0, 0.0)], 1), [None]);
        assert_eq!(matcher.find(&[0; 100], &[(0, 0.0)], 1), [None]);
    }

    #[test]
    fn a_bang_is_not_a_code() {
        let matcher = Matcher::new(48_000, &[6]);
        let mut recording = recording(48_000, 2.0, 30.0);
        let mut bang = noise(9);
        for sample in &mut recording[20_000..21_000] {
            *sample += 20_000.0 * bang();
        }
        assert_eq!(matcher.find(&samples(&recording), &[(6, 0.0)], 1), [None]);
        // Nor does it hide one.
        add_code(6, 48_000, 0.7, 2.0, &mut recording, 30.0);
        let found = matcher.find(&samples(&recording), &[(6, 0.7)], 1);
        assert!(
            (found[0].unwrap() - 0.7).abs() * 48_000.0 < 1.0,
            "{found:?}"
        );
    }

    #[test]
    fn low_rates_cannot_carry_the_codes() {
        assert!(carried_at(48_000));
        assert!(carried_at(44_100));
        assert!(carried_at(32_000));
        assert!(!carried_at(16_000));
    }
}
