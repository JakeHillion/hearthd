//! Decides when a spoken command has ended.

use std::time::Duration;

use super::resample::SPEECH_RATE;

const FRAMES_PER_SECOND: usize = 10;
const FRAME: usize = SPEECH_RATE as usize / FRAMES_PER_SECOND;

/// A frame is silence when it is quieter than this fraction of the loudest
/// frame so far, which is normally the wake word. This and the floor are the
/// thresholds wyoming-onnx-asr judges trailing silence by.
const QUIET_RATIO: f32 = 0.12;

/// A frame this quiet is silence whatever came before it. In units of 16-bit
/// full scale.
const QUIET_FLOOR: f32 = 0.004 * 32_768.0;

/// Speech needed before silence can end the command, so that a pause after
/// the wake word does not.
const MIN_SPEECH_FRAMES: usize = 3;

/// A command is cut off here if it never goes quiet.
const MAX_COMMAND_FRAMES: usize = 300;

/// Judges 16 kHz audio by loudness in 100 ms frames.
pub(super) struct Endpoint {
    silence_frames: usize,
    partial: Vec<i16>,
    loudest: f32,
    command_frames: usize,
    speech_frames: usize,
    quiet_run: usize,
}

impl Endpoint {
    pub(super) fn new(silence: Duration) -> Self {
        Self {
            silence_frames: (silence.as_secs_f64() * FRAMES_PER_SECOND as f64).ceil() as usize,
            partial: Vec::with_capacity(FRAME),
            loudest: 0.0,
            command_frames: 0,
            speech_frames: 0,
            quiet_run: 0,
        }
    }

    /// Audio from before the command. It only sets the level that the
    /// command's loudness is judged against.
    pub(super) fn prime(&mut self, samples: &[i16]) {
        for &sample in samples {
            if let Some(level) = self.level(sample) {
                self.loudest = self.loudest.max(level);
            }
        }
    }

    /// Audio of the command. Once the command has ended, how many of
    /// `samples` are part of it.
    pub(super) fn push(&mut self, samples: &[i16]) -> Option<usize> {
        for (index, &sample) in samples.iter().enumerate() {
            let Some(level) = self.level(sample) else {
                continue;
            };
            self.loudest = self.loudest.max(level);
            self.command_frames += 1;
            if level > QUIET_FLOOR.max(QUIET_RATIO * self.loudest) {
                self.speech_frames += 1;
                self.quiet_run = 0;
            } else {
                self.quiet_run += 1;
            }
            let spoken = self.speech_frames >= MIN_SPEECH_FRAMES;
            if (spoken && self.quiet_run >= self.silence_frames)
                || self.command_frames >= MAX_COMMAND_FRAMES
            {
                return Some(index + 1);
            }
        }
        None
    }

    /// The RMS level of the frame that `sample` completes, if it completes
    /// one.
    fn level(&mut self, sample: i16) -> Option<f32> {
        self.partial.push(sample);
        if self.partial.len() < FRAME {
            return None;
        }
        let energy: f32 = self.partial.iter().map(|&s| f32::from(s).powi(2)).sum();
        self.partial.clear();
        Some((energy / FRAME as f32).sqrt())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(level: i16, frames: usize) -> Vec<i16> {
        (0..frames * FRAME)
            .map(|n| if n % 2 == 0 { level } else { -level })
            .collect()
    }

    fn endpoint() -> Endpoint {
        let mut endpoint = Endpoint::new(Duration::from_millis(700));
        endpoint.prime(&noise(8_000, 10));
        endpoint
    }

    #[test]
    fn silence_after_speech_ends_the_command() {
        let mut endpoint = endpoint();
        assert_eq!(endpoint.push(&noise(5_000, 12)), None);
        assert_eq!(endpoint.push(&noise(100, 6)), None);
        assert_eq!(endpoint.push(&noise(100, 1)), Some(FRAME));
    }

    #[test]
    fn a_pause_before_speaking_does_not_end_the_command() {
        let mut endpoint = endpoint();
        assert_eq!(endpoint.push(&noise(100, 30)), None);
        assert_eq!(endpoint.push(&noise(5_000, 10)), None);
        assert_eq!(endpoint.push(&noise(100, 7)), Some(7 * FRAME));
    }

    #[test]
    fn a_pause_shorter_than_the_silence_is_part_of_the_command() {
        let mut endpoint = endpoint();
        assert_eq!(endpoint.push(&noise(5_000, 5)), None);
        assert_eq!(endpoint.push(&noise(100, 6)), None);
        assert_eq!(endpoint.push(&noise(5_000, 5)), None);
        assert_eq!(endpoint.push(&noise(100, 6)), None);
    }

    #[test]
    fn quiet_is_relative_to_the_wake_word() {
        let mut endpoint = endpoint();
        assert_eq!(endpoint.push(&noise(5_000, 5)), None);
        // Louder than the absolute floor, but background next to the speech.
        assert_eq!(endpoint.push(&noise(600, 7)), Some(7 * FRAME));
    }

    #[test]
    fn a_command_that_never_goes_quiet_is_cut_off() {
        let mut endpoint = endpoint();
        assert_eq!(endpoint.push(&noise(5_000, MAX_COMMAND_FRAMES - 1)), None);
        assert_eq!(endpoint.push(&noise(5_000, 1)), Some(FRAME));
    }

    #[test]
    fn frames_span_uploads() {
        let mut endpoint = endpoint();
        let speech = noise(5_000, 5);
        let quiet = noise(100, 7);
        let ended: Vec<Option<usize>> = speech
            .chunks(700)
            .chain(quiet.chunks(700))
            .map(|piece| endpoint.push(piece))
            .collect();
        assert_eq!(ended.iter().flatten().count(), 1);
        assert_eq!(ended.last(), Some(&Some(700)));
    }

    #[test]
    fn the_command_ends_where_the_silence_does_within_an_upload() {
        let mut endpoint = endpoint();
        let upload = [noise(5_000, 5), noise(100, 7), noise(5_000, 1)].concat();
        assert_eq!(endpoint.push(&upload), Some(12 * FRAME));
    }
}
