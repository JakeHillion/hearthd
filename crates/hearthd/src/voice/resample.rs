//! Sample-rate conversion to the 16 kHz that speech-to-text takes.

/// The rate every stream is transcribed at.
pub(super) const SPEECH_RATE: u32 = 16_000;

/// Zero crossings of the sinc kept on each side of its centre. With the
/// Blackman window this puts everything a 48 kHz microphone hears above
/// 9.6 kHz more than 70 dB down.
const LOBES: f64 = 16.0;

/// A polyphase windowed-sinc resampler from any rate to [`SPEECH_RATE`].
pub(super) struct Resampler {
    /// Input samples consumed per `phases` output samples.
    step: usize,
    phases: usize,
    taps: usize,
    /// One low-pass filter per phase, `taps` coefficients each.
    filters: Vec<f32>,
    /// Input the next output still needs, oldest first.
    pending: Vec<f32>,
    phase: usize,
}

impl Resampler {
    pub(super) fn new(rate: u32) -> Self {
        let divisor = gcd(rate, SPEECH_RATE);
        let step = (rate / divisor) as usize;
        let phases = (SPEECH_RATE / divisor) as usize;
        // In cycles per input sample, just under the lower of the two
        // Nyquist rates.
        let cutoff = 0.45 * f64::min(1.0, f64::from(SPEECH_RATE) / f64::from(rate));
        let half = (LOBES / (2.0 * cutoff)).ceil();
        let taps = 2 * half as usize;
        let mut filters = Vec::with_capacity(phases * taps);
        for phase in 0..phases {
            let offset = phase as f64 / phases as f64;
            let filter: Vec<f64> = (0..taps)
                .map(|tap| {
                    let distance = tap as f64 - (half - 1.0) - offset;
                    sinc(2.0 * cutoff * distance) * blackman(distance / half)
                })
                .collect();
            let gain: f64 = filter.iter().sum();
            filters.extend(filter.iter().map(|coefficient| (coefficient / gain) as f32));
        }
        Self {
            step,
            phases,
            taps,
            filters,
            pending: Vec::new(),
            phase: 0,
        }
    }

    /// Append the 16 kHz audio that `input` completes to `output`.
    pub(super) fn process(&mut self, input: &[i16], output: &mut Vec<i16>) {
        self.pending.extend(input.iter().map(|&s| f32::from(s)));
        let mut start = 0;
        while start + self.taps <= self.pending.len() {
            let filter = &self.filters[self.phase * self.taps..][..self.taps];
            let window = &self.pending[start..start + self.taps];
            let sample: f32 = filter.iter().zip(window).map(|(c, x)| c * x).sum();
            output.push(sample.round().clamp(-32768.0, 32767.0) as i16);
            self.phase += self.step;
            start += self.phase / self.phases;
            self.phase %= self.phases;
        }
        self.pending.drain(..start);
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

pub(super) fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
    }
}

/// The Blackman window over `-1.0..=1.0`.
pub(super) fn blackman(x: f64) -> f64 {
    let angle = std::f64::consts::PI * x;
    0.42 + 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: f64, seconds: f64) -> Vec<i16> {
        (0..(f64::from(rate) * seconds) as usize)
            .map(|n| {
                let phase = 2.0 * std::f64::consts::PI * hz * n as f64 / f64::from(rate);
                (10_000.0 * phase.sin()) as i16
            })
            .collect()
    }

    fn rms(samples: &[i16]) -> f64 {
        let energy: f64 = samples.iter().map(|&s| f64::from(s).powi(2)).sum();
        (energy / samples.len() as f64).sqrt()
    }

    fn resample(rate: u32, input: &[i16]) -> Vec<i16> {
        let mut resampler = Resampler::new(rate);
        let mut output = Vec::new();
        // Uneven pieces, as uploads arrive.
        for piece in input.chunks(1237) {
            resampler.process(piece, &mut output);
        }
        output
    }

    #[test]
    fn speech_band_survives_at_every_rate() {
        for rate in [8_000, 16_000, 44_100, 48_000] {
            let output = resample(rate, &tone(rate, 1_000.0, 1.0));
            // A second in is a second out, less the filter's length.
            assert!(output.len().abs_diff(16_000) < 120, "{rate}");
            let settled = &output[output.len() / 4..];
            assert!((rms(settled) - 7_071.0).abs() < 100.0, "{rate}");
        }
    }

    #[test]
    fn a_tone_keeps_its_pitch() {
        let output = resample(44_100, &tone(44_100, 1_000.0, 1.0));
        let settled = &output[4_000..12_000];
        let crossings = settled
            .windows(2)
            .filter(|pair| pair[0] < 0 && pair[1] >= 0)
            .count();
        assert_eq!(crossings, 500);
    }

    #[test]
    fn nothing_above_the_speech_band_survives() {
        for hz in [9_600.0, 18_500.0, 21_000.0] {
            let output = resample(48_000, &tone(48_000, hz, 1.0));
            assert!(rms(&output) < 3.0, "{hz}: {}", rms(&output));
        }
    }
}
