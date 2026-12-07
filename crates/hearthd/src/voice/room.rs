//! Kiosks in simulated rooms: what each microphone would record of a voice
//! and of every kiosk's code, uploaded as real kiosks upload it.

use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use serde_json::Value;
use serde_json::json;
use tokio::time::Instant;

use super::code::tests::add_code;
use super::sounds::add_sound;
use super::sounds::noise;
use super::tests::request;
use super::tests::service;

const RATE: u32 = 48_000;
const SPEED_OF_SOUND: f64 = 343.0;
/// How long after being asked a kiosk's speaker starts to sound.
const PLAYBACK_DELAY: f64 = 0.08;
/// How loud a kiosk's code is a metre away, as a fraction of the room's
/// hiss. Kiosks are to play their codes quietly.
const CODE_LEVEL: f64 = 0.5;
const HISS: f64 = 20.0;
const UPLOAD_EVERY: f64 = 0.24;
const PRE_ROLL: f64 = 2.0;

type Position = (f64, f64);

struct Kiosk {
    position: Position,
    /// How long after the wake word reaches it its detector fires.
    reaction: f64,
    speaker_works: bool,
    /// Whether it stamps its uploads with when they were captured, on a
    /// clock disciplined to the room's.
    disciplined: bool,
}

enum Sound {
    Voice(Vec<f64>),
    /// Kiosk `from` looping code `index` until it is told to stop.
    Code {
        from: usize,
        index: usize,
        until: f64,
    },
}

/// A sound, and when and where in the room it was made.
struct Emitted {
    at: f64,
    position: Position,
    sound: Sound,
}

struct Room {
    kiosks: Vec<Kiosk>,
    /// Pairs of kiosks with a wall between them: they hear the voice, but
    /// not each other's codes.
    walls: Vec<(usize, usize)>,
    sounds: Vec<Emitted>,
}

fn distance(a: Position, b: Position) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1).max(0.1)
}

/// Something like a second of speech a metre away: noise with next to
/// nothing above a few kilohertz, swelling and fading in syllables.
fn speech(seed: u64) -> Vec<f64> {
    let mut noise = noise(seed);
    let mut stages = [0.0; 4];
    let voice: Vec<f64> = (0..RATE)
        .map(|index| {
            let mut sample = noise();
            for stage in &mut stages {
                *stage = 0.7 * *stage + 0.3 * sample;
                sample = *stage;
            }
            let t = f64::from(index) / f64::from(RATE);
            let swell = (std::f64::consts::PI * t).sin();
            let syllables = (std::f64::consts::TAU * 2.5 * t).sin().abs();
            sample * swell * syllables
        })
        .collect();
    let loudest = voice
        .iter()
        .fold(0.0, |loudest: f64, s| loudest.max(s.abs()));
    voice.iter().map(|s| 12_000.0 * s / loudest).collect()
}

impl Room {
    /// What kiosk `listener` records over `seconds` from `from`, both by the
    /// room's clock.
    fn record(&self, listener: usize, from: f64, seconds: f64) -> Vec<i16> {
        let mut hiss = noise(from.to_bits() ^ listener as u64);
        let length = (seconds * f64::from(RATE)).round() as usize;
        let mut recording: Vec<f64> = (0..length).map(|_| HISS * hiss()).collect();
        for emitted in &self.sounds {
            let apart = distance(emitted.position, self.kiosks[listener].position);
            let delay = emitted.at + apart / SPEED_OF_SOUND - from;
            match &emitted.sound {
                Sound::Voice(voice) => {
                    if delay < seconds && delay > -2.0 {
                        add_sound(voice, RATE, delay, &mut recording, 1.0 / apart);
                    }
                }
                Sound::Code { from, index, until } => {
                    let walled = |pair: &(usize, usize)| {
                        *pair == (*from, listener) || *pair == (listener, *from)
                    };
                    if !self.walls.iter().any(walled) {
                        let gain = CODE_LEVEL * HISS * code_gain() / apart;
                        let lasting = until - emitted.at;
                        add_code(*index, RATE, delay, lasting, &mut recording, gain);
                    }
                }
            }
        }
        recording
            .iter()
            .map(|&s| s.round().clamp(-32_768.0, 32_767.0) as i16)
            .collect()
    }

    /// Someone at `speaker` says a wake word and a command. Returns the
    /// last thing each kiosk was told.
    async fn hear_command(mut self, speaker: Position) -> Vec<Value> {
        let app = service(true);
        let began = Instant::now();
        let now = || began.elapsed().as_secs_f64();
        for (at, seed) in [(1.0, 11), (2.6, 12)] {
            self.sounds.push(Emitted {
                at,
                position: speaker,
                sound: Sound::Voice(speech(seed)),
            });
        }

        // Each kiosk's next upload, soonest first: (when, kiosk).
        let mut uploads: Vec<(f64, usize)> = self
            .kiosks
            .iter()
            .enumerate()
            .map(|(index, kiosk)| {
                let reaches = 2.0 + distance(speaker, kiosk.position) / SPEED_OF_SOUND;
                (reaches + kiosk.reaction, index)
            })
            .collect();
        let mut exchanges: Vec<Option<(String, f64, usize)>> = vec![None; self.kiosks.len()];
        // The code each kiosk is looping: its cue's id, and the sound.
        let mut playing: Vec<Option<(String, usize)>> = vec![None; self.kiosks.len()];
        let mut last = vec![Value::Null; self.kiosks.len()];

        while let Some(next) =
            (0..uploads.len()).min_by(|&a, &b| uploads[a].0.total_cmp(&uploads[b].0))
        {
            let (when, kiosk) = uploads[next];
            tokio::time::sleep_until(began + Duration::from_secs_f64(when)).await;

            let (exchange, recorded_from, sent) = match exchanges[kiosk].clone() {
                Some(exchange) => exchange,
                None => {
                    let body = Body::from(json!({ "sampleRate": RATE }).to_string());
                    let (_, opened) = request(&app, "POST", "/v1/voice", body).await;
                    let exchange = format!("/v1/voice/{}", opened["id"].as_str().unwrap());
                    (exchange, now() - PRE_ROLL, 0)
                }
            };
            let recorded = sent as f64 / f64::from(RATE);
            let samples = self.record(
                kiosk,
                recorded_from + recorded,
                now() - recorded_from - recorded,
            );
            let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            let uri = if self.kiosks[kiosk].disciplined {
                // Some instant well after the Unix epoch, as NTP gives.
                let nanos = 1.8e18 + (recorded_from + recorded) * 1e9;
                format!(
                    "{exchange}/audio/{sent}?capturedAt={}&clockError=0",
                    nanos as i64
                )
            } else {
                format!("{exchange}/audio/{sent}")
            };
            let (status, answer) = request(&app, "PUT", &uri, Body::from(bytes)).await;
            assert_eq!(status, StatusCode::OK);
            exchanges[kiosk] = Some((exchange.clone(), recorded_from, sent + samples.len()));

            let cue = answer["code"]["id"]
                .as_str()
                .filter(|_| answer["status"] == "listening");
            if playing[kiosk].as_ref().map(|(id, _)| id.as_str()) != cue {
                if let Some((_, sound)) = playing[kiosk].take() {
                    if let Sound::Code { until, .. } = &mut self.sounds[sound].sound {
                        *until = now();
                    }
                }
                if let Some(cue) = cue {
                    let index = answer["code"]["index"].as_u64().unwrap() as usize;
                    playing[kiosk] = Some((cue.to_owned(), self.sounds.len()));
                    let at = now() + PLAYBACK_DELAY;
                    self.sounds.push(Emitted {
                        at,
                        position: self.kiosks[kiosk].position,
                        sound: Sound::Code {
                            from: kiosk,
                            index,
                            until: if self.kiosks[kiosk].speaker_works {
                                f64::INFINITY
                            } else {
                                at
                            },
                        },
                    });
                    let uri = format!("{exchange}/codes/{cue}");
                    let (status, _) = request(&app, "POST", &uri, Body::empty()).await;
                    assert_eq!(status, StatusCode::NO_CONTENT);
                }
            }

            if answer["status"] == "listening" {
                assert!(now() < 30.0, "kiosk {kiosk} was never told to stop");
                uploads[next].0 = when + UPLOAD_EVERY;
                continue;
            }
            uploads.remove(next);
            last[kiosk] = if answer["status"] == "finishing" {
                request(&app, "GET", &exchange, Body::empty()).await.1
            } else {
                answer
            };
        }
        last
    }
}

/// The gain that makes a code as [`add_code`] adds it as loud as the hiss.
fn code_gain() -> f64 {
    static GAIN: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *GAIN.get_or_init(|| {
        let mut code = vec![0.0; RATE as usize];
        add_code(0, RATE, 0.0, 1.0, &mut code, 1.0);
        let rms = (code.iter().map(|s| s * s).sum::<f64>() / code.len() as f64).sqrt();
        // The hiss is uniform, so its RMS is its peak over root three.
        1.0 / 3.0_f64.sqrt() / rms
    })
}

fn kiosk(position: Position, reaction: f64) -> Kiosk {
    Kiosk {
        position,
        reaction,
        speaker_works: true,
        disciplined: false,
    }
}

fn statuses(told: &[Value]) -> Vec<&str> {
    told.iter()
        .map(|answer| answer["status"].as_str().unwrap())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn the_closer_kiosk_answers_even_when_it_wakes_second() {
    let room = Room {
        kiosks: vec![kiosk((0.0, 0.0), 0.30), kiosk((5.0, 0.0), 0.10)],
        walls: vec![],
        sounds: vec![],
    };
    let told = room.hear_command((1.0, 0.5)).await;
    assert_eq!(statuses(&told), ["final", "lost"]);
    assert_eq!(told[1]["text"], "");
    assert_ne!(told[0]["text"], "");

    let room = Room {
        kiosks: vec![kiosk((0.0, 0.0), 0.10), kiosk((5.0, 0.0), 0.30)],
        walls: vec![],
        sounds: vec![],
    };
    assert_eq!(
        statuses(&room.hear_command((4.0, 0.5)).await),
        ["lost", "final"]
    );
}

#[tokio::test(start_paused = true)]
async fn half_a_metre_closer_is_enough() {
    for (speaker, expected) in [(1.25, ["final", "lost"]), (1.75, ["lost", "final"])] {
        let room = Room {
            kiosks: vec![kiosk((0.0, 0.0), 0.12), kiosk((3.0, 0.0), 0.31)],
            walls: vec![],
            sounds: vec![],
        };
        assert_eq!(statuses(&room.hear_command((speaker, 0.0)).await), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn kiosks_joined_only_through_another_still_share_one_answer() {
    let room = Room {
        kiosks: vec![
            kiosk((0.0, 0.0), 0.15),
            kiosk((4.0, 0.0), 0.25),
            kiosk((8.0, 0.0), 0.20),
        ],
        walls: vec![(0, 2)],
        sounds: vec![],
    };
    let told = room.hear_command((7.0, 1.0)).await;
    assert_eq!(statuses(&told), ["lost", "lost", "final"]);
}

#[tokio::test(start_paused = true)]
async fn kiosks_that_cannot_hear_each_other_both_answer() {
    let room = Room {
        kiosks: vec![kiosk((0.0, 0.0), 0.2), kiosk((9.0, 0.0), 0.1)],
        walls: vec![(0, 1)],
        sounds: vec![],
    };
    let told = room.hear_command((2.0, 0.0)).await;
    assert_eq!(statuses(&told), ["final", "final"]);
}

#[tokio::test(start_paused = true)]
async fn a_kiosk_with_a_dead_speaker_is_on_its_own() {
    let mut room = Room {
        kiosks: vec![kiosk((0.0, 0.0), 0.2), kiosk((3.0, 0.0), 0.1)],
        walls: vec![],
        sounds: vec![],
    };
    room.kiosks[1].speaker_works = false;
    let told = room.hear_command((1.0, 0.0)).await;
    assert_eq!(statuses(&told), ["final", "final"]);
}

#[tokio::test(start_paused = true)]
async fn kiosks_across_a_large_room_hear_each_other_far_under_the_hiss() {
    // Each hears the other's code 24 dB under the hiss.
    let room = Room {
        kiosks: vec![kiosk((0.0, 0.0), 0.3), kiosk((8.0, 0.0), 0.1)],
        walls: vec![],
        sounds: vec![],
    };
    let told = room.hear_command((3.5, 1.0)).await;
    assert_eq!(statuses(&told), ["final", "lost"]);
}

#[tokio::test(start_paused = true)]
async fn a_kiosk_that_wakes_late_still_joins() {
    // The closer kiosk wakes most of a second after the other, as Portals
    // have been seen to.
    let room = Room {
        kiosks: vec![kiosk((0.0, 0.0), 0.2), kiosk((3.0, 0.0), 1.0)],
        walls: vec![],
        sounds: vec![],
    };
    let told = room.hear_command((2.5, 0.0)).await;
    assert_eq!(statuses(&told), ["lost", "final"]);
}

#[tokio::test(start_paused = true)]
async fn kiosks_on_one_clock_are_told_apart_without_hearing_each_other() {
    let mut room = Room {
        kiosks: vec![kiosk((0.0, 0.0), 0.1), kiosk((6.0, 0.0), 0.3)],
        walls: vec![(0, 1)],
        sounds: vec![],
    };
    for kiosk in &mut room.kiosks {
        kiosk.disciplined = true;
    }
    let told = room.hear_command((5.0, 0.5)).await;
    assert_eq!(statuses(&told), ["lost", "final"]);
}
