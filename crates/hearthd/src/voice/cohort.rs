//! Kiosks that woke to the same words, and which of them answers.
//!
//! Every kiosk in earshot wakes, each counting samples from a different
//! moment. hearthd has some of them loop their codes while the others
//! listen, since a kiosk cannot hear others over its own code, turn by turn
//! as [`Schedule`] chooses. Each kiosk timing its own code and the others'
//! puts the recordings that can hear each other on one clock. On that clock, the
//! kiosk the wake word reached first is the closest to whoever spoke, and it
//! answers. Kiosks that cannot hear each other are in different parts of the
//! house and each answer for their own.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use super::arrival;
use super::code;
use super::exchange::Exchange;
use super::exchange::Standing;
use super::resample::SPEECH_RATE;
use super::schedule::Schedule;
use super::timeline;
use super::timeline::Placed;
use super::timeline::Play;

/// Kiosks whose wake words fire this long after the first heard the same
/// words. Wake-word detectors and their uploads have been seen to differ by
/// three quarters of a second. A kiosk that wakes alone cannot answer until
/// this has passed, which a command spoken after the wake word outlasts.
const JOIN_WINDOW: Duration = Duration::from_millis(1_500);

/// A kiosk learns that it should play its code from the answer to its next
/// upload, and says so once it has started.
const CUE_TIMEOUT: Duration = Duration::from_secs(2);

/// From a kiosk saying it has started its code to that code being in every
/// recording: Android's playback delay and the upload being recorded then.
/// Codes are searched for after this and each period that follows.
const SLACK: Duration = Duration::from_millis(500);

/// A turn's codes are searched for after each period, over every period so
/// far, for at most this many; a listener that has not heard a player by
/// then cannot.
const PERIODS: u32 = 4;

/// How long after a kiosk says it has started its code that code most likely
/// starts in a recording: the playback delay and half an upload. A code is
/// timed by when one of its periods starts, and this only picks which, so
/// it need be no closer than half a period.
const EXPECTED: f64 = 0.25;

/// How long after a kiosk is told to stop its code that code may still be
/// in its recording, for the same reasons.
const STOPPING: f64 = 0.25;

/// The stretch of a recording compared is everything heard from this long
/// before the audio from before the command ends, which holds the wake word.
/// A kiosk uploads about two seconds from before it woke, and the recording
/// compared against is the one that woke last, so every other reaches back
/// at least this far before it.
const WAKE_WORD_BEFORE: usize = SPEECH_RATE as usize * 3 / 2;

pub(super) struct Cohort {
    opened: Instant,
    /// In the order they woke.
    members: Mutex<Vec<Arc<Exchange>>>,
    joined: Notify,
}

impl Cohort {
    pub(super) fn open(first: Arc<Exchange>) -> Self {
        Self {
            opened: Instant::now(),
            members: Mutex::new(vec![first]),
            joined: Notify::new(),
        }
    }

    /// Add a kiosk that has just woken, unless it woke too late for this
    /// cohort.
    pub(super) fn join(&self, exchange: &Arc<Exchange>) -> bool {
        let mut members = self.members.lock().unwrap();
        if !self.joining() {
            return false;
        }
        members.push(exchange.clone());
        self.joined.notify_one();
        true
    }

    fn joining(&self) -> bool {
        self.opened.elapsed() < JOIN_WINDOW
    }

    fn members(&self) -> Vec<Arc<Exchange>> {
        self.members.lock().unwrap().clone()
    }

    /// Decide which of the cohort answers, starting as soon as there are two
    /// to tell apart: kiosks that wake later join the next round of codes.
    /// Every cohort hands out the same codes, so only the holder of
    /// `playing` asks for any.
    pub(super) async fn settle(&self, playing: &tokio::sync::Mutex<()>) {
        let closes = self.opened + JOIN_WINDOW;
        while self.members().len() < 2 {
            tokio::select! {
                () = self.joined.notified() => {}
                () = tokio::time::sleep_until(closes) => break,
            }
        }
        if let [only] = self.members().as_slice() {
            only.decide(Standing::Won);
            return;
        }
        let (members, by_codes) = {
            let _playing = playing.lock().await;
            let (members, plays) = listen(self).await;
            let groups = timeline::place(members.len(), &plays, arrival::MAX_DELAY);
            (members, groups)
        };
        let groups = match on_ntp(&members) {
            Some(group) => {
                compare_clocks(&members, &by_codes, &group);
                vec![group]
            }
            None => by_codes,
        };
        for group in groups {
            let winner = closest(&members, &group).await;
            for placed in group {
                members[placed.member].decide(if Some(placed.member) == winner {
                    Standing::Won
                } else {
                    Standing::Lost
                });
            }
        }
    }
}

/// Time the kiosks' codes, in the turns [`Schedule`] picks from what has
/// been heard so far, until it has none left and no more kiosks can join.
/// Returns the cohort as it was then, and every time a kiosk played.
async fn listen(cohort: &Cohort) -> (Vec<Arc<Exchange>>, Vec<Play>) {
    let mut schedule = Schedule::default();
    let mut plays = Vec::new();
    loop {
        let joining = cohort.joining();
        let members = cohort.members();
        for (kiosk, member) in members.iter().enumerate() {
            if kiosk < code::CODES && !member.failed() && code::carried_at(member.rate()) {
                schedule.add(kiosk);
            }
        }
        let Some(next) = schedule.next() else {
            if !joining {
                return (members, plays);
            }
            tokio::time::sleep_until(cohort.opened + JOIN_WINDOW).await;
            continue;
        };
        let played = turn(&members, &next.players, &next.listeners).await;
        for &player in &next.players {
            let play = played.iter().find(|play| play.player == player);
            for &listener in &next.listeners {
                // A code its own kiosk did not time ties nothing.
                let heard = play.is_some_and(|play| {
                    play.heard[player].is_some() && play.heard[listener].is_some()
                });
                schedule.heard(player, listener, heard);
            }
        }
        plays.extend(played);
    }
}

/// Have `players` loop their codes while `listeners` listen: when each
/// player heard its own code and each listener every player's, of the same
/// period in every recording, for each player that played.
async fn turn(members: &[Arc<Exchange>], players: &[usize], listeners: &[usize]) -> Vec<Play> {
    let mut times = vec![vec![None; members.len()]; members.len()];
    // The codes cannot be in audio that arrived before they were asked for.
    let cued: Vec<usize> = members.iter().map(|member| member.received()).collect();
    // TODO: remove me.
    for &kiosk in players.iter().chain(listeners) {
        tracing::info!(exchange = %members[kiosk].id(), received = cued[kiosk], "voice debug: codes cued");
    }
    let cues = players.iter().map(|&player| async move {
        let kiosk = &members[player];
        if !kiosk.play(player, CUE_TIMEOUT).await {
            tracing::warn!(
                exchange = %kiosk.id(),
                "a kiosk was asked to play its code and did not say that it had"
            );
            return None;
        }
        let marks: Vec<usize> = members.iter().map(|member| member.received()).collect();
        // TODO: remove me.
        for (member, mark) in members.iter().zip(&marks) {
            tracing::info!(player = %kiosk.id(), exchange = %member.id(), received = mark, "voice debug: code started");
        }
        Some((player, marks))
    });
    let playing: Vec<(usize, Vec<usize>)> = futures::future::join_all(cues)
        .await
        .into_iter()
        .flatten()
        .collect();
    let started = Instant::now();

    if !playing.is_empty() {
        // A player seeks only its own code; a listener every player's.
        let seekers: Vec<(usize, Vec<usize>)> = playing
            .iter()
            .map(|&(player, _)| (player, vec![player]))
            .chain(listeners.iter().map(|&listener| {
                let sought = playing.iter().map(|&(player, _)| player).collect();
                (listener, sought)
            }))
            .collect();
        let matchers: Vec<Arc<code::Matcher>> = seekers
            .iter()
            .map(|(seeker, sought)| Arc::new(code::Matcher::new(members[*seeker].rate(), sought)))
            .collect();
        for pass in 1..=PERIODS {
            let heard = started + SLACK + Duration::from_secs_f64(code::PERIOD) * pass;
            tokio::time::sleep_until(heard).await;
            let searches = seekers
                .iter()
                .zip(&matchers)
                .map(|((seeker, sought), matcher)| {
                    let member = &members[*seeker];
                    let rate = f64::from(member.rate());
                    // A listener that played in the turn before is listened
                    // to only once it has heard that it should stop, and its
                    // speaker has.
                    let from = if sought == &[*seeker] {
                        Some(cued[*seeker])
                    } else {
                        member.quiet_from().map(|quiet| {
                            let confirmed = playing.iter().map(|(_, marks)| marks[*seeker]).max();
                            confirmed.unwrap().max(quiet + (STOPPING * rate) as usize)
                        })
                    };
                    let from = from.unwrap_or(usize::MAX);
                    let audio = member.recorded_since(from);
                    let sought: Vec<(usize, f64)> = sought
                        .iter()
                        .map(|&player| {
                            let (_, marks) = playing.iter().find(|(p, _)| *p == player).unwrap();
                            let since = marks[*seeker] as f64 - from as f64;
                            (player, since / rate + EXPECTED)
                        })
                        .collect();
                    // Up to one period for every pass so far, leaving a
                    // period of the audio over for the code to peak in.
                    let held = (audio.len() as f64 / rate / code::PERIOD) as usize;
                    let periods = (pass as usize).min(held.saturating_sub(1)).max(1);
                    let matcher = matcher.clone();
                    let search = move || {
                        let found = matcher.find(&audio, &sought, periods);
                        sought
                            .iter()
                            .map(|&(player, _)| player)
                            .zip(found)
                            .collect::<Vec<_>>()
                    };
                    async move {
                        let found = tokio::task::spawn_blocking(search).await.unwrap();
                        let found: Vec<(usize, Option<f64>)> = found
                            .into_iter()
                            .map(|(player, at)| (player, at.map(|at| from as f64 / rate + at)))
                            .collect();
                        (*seeker, found)
                    }
                });
            for (seeker, found) in futures::future::join_all(searches).await {
                for (player, at) in found {
                    if times[seeker][player].is_none() && at.is_some() {
                        times[seeker][player] = at;
                        // TODO: remove me.
                        tracing::info!(
                            player = %members[player].id(),
                            exchange = %members[seeker].id(),
                            pass,
                            found = ?at,
                            "voice debug: code found"
                        );
                    }
                }
            }
            let heard_all = seekers.iter().all(|(seeker, sought)| {
                sought
                    .iter()
                    .all(|&player| times[*seeker][player].is_some())
            });
            if heard_all {
                break;
            }
        }
    }
    for &(player, _) in &playing {
        members[player].silence();
        if times[player][player].is_none() {
            tracing::warn!(
                exchange = %members[player].id(),
                "a kiosk's own microphone did not hear the code it played"
            );
        }
    }
    playing
        .iter()
        .map(|&(player, _)| Play {
            player,
            heard: times.iter().map(|heard| heard[player]).collect(),
        })
        .collect()
}

/// Every member on one clock, by when each says its recording began on the
/// NTP time they discipline their clocks to, if they all say.
fn on_ntp(members: &[Arc<Exchange>]) -> Option<Vec<Placed>> {
    let began: Vec<f64> = members
        .iter()
        .map(|member| member.began().map(|(nanos, _)| nanos))
        .collect::<Option<_>>()?;
    let placed = began.iter().enumerate().map(|(member, &nanos)| Placed {
        member,
        offset: (began[0] - nanos) / 1e9,
    });
    Some(placed.collect())
}

// TODO: remove me. How far the clocks NTP gives differ from those the codes
// give, for every pair the codes tied.
fn compare_clocks(members: &[Arc<Exchange>], by_codes: &[Vec<Placed>], by_ntp: &[Placed]) {
    for group in by_codes {
        for (a, b) in group.iter().flat_map(|a| group.iter().map(move |b| (a, b))) {
            if a.member >= b.member {
                continue;
            }
            let codes = b.offset - a.offset;
            let ntp = by_ntp[b.member].offset - by_ntp[a.member].offset;
            let error = |member: usize| members[member].began().map_or(0, |(_, error)| error);
            tracing::info!(
                a = %members[a.member].id(),
                b = %members[b.member].id(),
                codes,
                ntp,
                difference_ms = (ntp - codes) * 1e3,
                a_error_ms = error(a.member) as f64 / 1e6,
                b_error_ms = error(b.member) as f64 / 1e6,
                "voice debug: clocks compared"
            );
        }
    }
}

/// The member of `group`, which shares a clock, that the command reached
/// first.
async fn closest(members: &[Arc<Exchange>], group: &[Placed]) -> Option<usize> {
    let mut contenders: Vec<&Placed> = group
        .iter()
        .filter(|placed| !members[placed.member].failed())
        .collect();
    // Every other recording reaches back further than the last to wake's.
    contenders.sort_by_key(|placed| std::cmp::Reverse(placed.member));
    let (first, others) = contenders.split_first()?;
    if others.is_empty() {
        return Some(first.member);
    }
    let reference = members[first.member].wake_word();
    let others: Vec<_> = others
        .iter()
        .map(|other| {
            let lead = other.offset - first.offset;
            (
                other.member,
                members[other.member].wake_word(),
                lead,
                members[other.member].id(),
            )
        })
        .collect();
    let first_id = members[first.member].id();
    let first = first.member;
    let compare = move || {
        let heard = reference.end.saturating_sub(WAKE_WORD_BEFORE)..reference.speech.len();
        let mut soonest = (first, 0.0);
        for (member, other, lead, other_id) in others {
            let delay = arrival::delay(&reference.speech, heard.clone(), &other.speech, lead);
            // TODO: remove me.
            let likeness = arrival::likeness(&reference.speech, heard.clone(), &other.speech, lead);
            // TODO: remove me.
            tracing::info!(reference = %first_id, exchange = %other_id, lead, delay, likeness, "voice debug: command compared");
            if delay < soonest.1 {
                soonest = (member, delay);
            }
        }
        soonest.0
    };
    Some(tokio::task::spawn_blocking(compare).await.unwrap())
}
