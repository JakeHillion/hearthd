//! Puts recordings that heard each other's codes on one clock.

/// A recording's place on the clock its group shares: an instant on that
/// clock is `offset` seconds later in this recording's own time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Placed {
    pub(super) member: usize,
    pub(super) offset: f64,
}

/// A kiosk's own microphone hears its code this much sooner, at most, than
/// one right beside it would.
const BESIDE: f64 = 0.001;

/// One time a kiosk played its code: `heard[k]` is when recording `k`
/// heard a period of it start, in seconds of `k`'s own time, the player's
/// own recording among them.
pub(super) struct Play {
    pub(super) player: usize,
    pub(super) heard: Vec<Option<f64>>,
}

impl Play {
    fn heard(&self, recording: usize) -> Option<f64> {
        self.heard.get(recording).copied().flatten()
    }
}

/// Sort `count` recordings into groups that share a clock, from when each
/// heard each of `plays`. `furthest` is the longest sound can take between
/// two kiosks that hear each other.
///
/// Two recordings are tied together once each has heard both its own code
/// and the other's, the two of a code from one time it was played: a kiosk
/// starts its code afresh each time. Recordings tied through a chain of
/// others still share a group; one tied to nothing is a group of its own.
pub(super) fn place(count: usize, plays: &[Play], furthest: f64) -> Vec<Vec<Placed>> {
    let mut links = vec![vec![None; count]; count];
    let of = |player| {
        plays
            .iter()
            .filter(move |play: &&Play| play.player == player)
    };
    for (a, b) in (0..count).flat_map(|a| (a + 1..count).map(move |b| (a, b))) {
        let lead = of(a)
            .flat_map(|by_a| of(b).map(move |by_b| (by_a, by_b)))
            .find_map(|(by_a, by_b)| lead(by_a, by_b, a, b, furthest));
        if let Some(lead) = lead {
            links[a][b] = Some(lead);
            links[b][a] = Some(-lead);
        }
    }

    let mut groups = Vec::new();
    let mut grouped = vec![false; count];
    for first in 0..count {
        if grouped[first] {
            continue;
        }
        let mut group = vec![first];
        let mut next = 0;
        while next < group.len() {
            let from = group[next];
            next += 1;
            for (to, link) in links[from].iter().enumerate() {
                if link.is_some() && !group.contains(&to) {
                    group.push(to);
                }
            }
        }
        for &member in &group {
            grouped[member] = true;
        }
        let offsets = fit(&group, &links);
        let placed = group.into_iter().zip(offsets);
        groups.push(
            placed
                .map(|(member, offset)| Placed { member, offset })
                .collect(),
        );
    }
    groups
}

/// How far recording `b`'s time runs ahead of `a`'s. This is the clock
/// offset of RFC 5905 section 8 with the two codes as the two packets: each
/// code reaches the other kiosk late by the time sound takes to cross the
/// room, in opposite directions, so the average of the two differences
/// leaves only the clocks. Timing a kiosk's own code by its own microphone,
/// not by when it asked the speaker to play, is BeepBeep's (Peng et al.,
/// SenSys 2007, doi:10.1145/1322263.1322265).
///
/// Half the difference of the two is the time sound took, whatever the
/// clocks. A code timed by the start of a different period in one recording
/// than in the other gives one that no room allows, and no link.
fn lead(by_a: &Play, by_b: &Play, a: usize, b: usize, furthest: f64) -> Option<f64> {
    let at_a_code = by_a.heard(b)? - by_a.heard(a)?;
    let at_b_code = by_b.heard(b)? - by_b.heard(a)?;
    let flight = (at_a_code - at_b_code) / 2.0;
    (-BESIDE..=furthest)
        .contains(&flight)
        .then_some((at_a_code + at_b_code) / 2.0)
}

/// The offset of each of `group`, with its first at zero, that best fits
/// every link between them by least squares. Around a loop the links never
/// agree exactly; this spreads the disagreement over all of them.
fn fit(group: &[usize], links: &[Vec<Option<f64>>]) -> Vec<f64> {
    // The normal equations for the unknown offsets, which are all but the
    // first. For a connected group they are positive definite, so
    // elimination needs no pivoting.
    let unknowns = group.len() - 1;
    let mut matrix = vec![vec![0.0; unknowns]; unknowns];
    let mut constants = vec![0.0; unknowns];
    for (row, &from) in group.iter().enumerate().skip(1) {
        for (column, &to) in group.iter().enumerate() {
            let Some(lead) = links[to][from] else {
                continue;
            };
            matrix[row - 1][row - 1] += 1.0;
            constants[row - 1] += lead;
            if column > 0 {
                matrix[row - 1][column - 1] -= 1.0;
            }
        }
    }
    for pivot in 0..unknowns {
        let (above, below) = matrix.split_at_mut(pivot + 1);
        let above = &above[pivot];
        for (row, below) in below.iter_mut().enumerate() {
            let factor = below[pivot] / above[pivot];
            for (value, &over) in below.iter_mut().zip(above).skip(pivot) {
                *value -= factor * over;
            }
            constants[pivot + 1 + row] -= factor * constants[pivot];
        }
    }
    let mut offsets = vec![0.0; group.len()];
    for row in (0..unknowns).rev() {
        let known: f64 = (row + 1..unknowns)
            .map(|column| matrix[row][column] * offsets[column + 1])
            .sum();
        offsets[row + 1] = (constants[row] - known) / matrix[row][row];
    }
    offsets
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACROSS_THE_ROOM: f64 = 0.01;

    /// Recordings that have each heard only their own code.
    fn alone(count: usize) -> Vec<Vec<Option<f64>>> {
        (0..count)
            .map(|k| {
                let mut times = vec![None; count];
                times[k] = Some(1.0 + k as f64);
                times
            })
            .collect()
    }

    /// Let `a` and `b` hear each other across a room, with `b`'s time
    /// running `lead` seconds ahead.
    fn link(times: &mut [Vec<Option<f64>>], a: usize, b: usize, lead: f64) {
        times[b][a] = Some(times[a][a].unwrap() + lead + ACROSS_THE_ROOM);
        times[a][b] = Some(times[b][b].unwrap() - lead + ACROSS_THE_ROOM);
    }

    /// One play of each kiosk's code, from `times[k][i]`, when recording
    /// `k` heard kiosk `i`'s.
    fn plays(times: &[Vec<Option<f64>>]) -> Vec<Play> {
        (0..times.len())
            .map(|player| Play {
                player,
                heard: times.iter().map(|heard| heard[player]).collect(),
            })
            .collect()
    }

    /// Each recording's group, named by its first member, and offset.
    fn placed(times: &[Vec<Option<f64>>]) -> Vec<(usize, f64)> {
        let mut placed = vec![(0, 0.0); times.len()];
        for group in place(times.len(), &plays(times), 0.06) {
            for member in &group {
                placed[member.member] = (group[0].member, member.offset);
            }
        }
        placed
    }

    fn assert_placed(placed: (usize, f64), group: usize, offset: f64) {
        assert_eq!(placed.0, group);
        assert!((placed.1 - offset).abs() < 1e-9, "{placed:?}");
    }

    #[test]
    fn the_time_sound_takes_cancels() {
        let mut times = alone(2);
        link(&mut times, 0, 1, 0.25);
        let placed = placed(&times);
        assert_placed(placed[0], 0, 0.0);
        assert_placed(placed[1], 0, 0.25);
    }

    #[test]
    fn a_loop_that_disagrees_is_fitted_to_every_link() {
        let mut times = alone(3);
        link(&mut times, 0, 1, 0.100);
        link(&mut times, 1, 2, 0.040);
        link(&mut times, 0, 2, 0.143);
        let placed = placed(&times);
        assert_placed(placed[0], 0, 0.0);
        assert_placed(placed[1], 0, 0.101);
        assert_placed(placed[2], 0, 0.142);
    }

    #[test]
    fn chains_share_a_group_and_one_way_hearing_does_not() {
        let mut times = alone(6);
        link(&mut times, 0, 1, 0.091);
        link(&mut times, 1, 3, -0.097);
        link(&mut times, 2, 4, -0.012);
        // 2 heard 1, but 1 never heard 2.
        times[2][1] = Some(2.5);
        // 5 and 4 heard each other's codes, but 5 did not hear its own.
        link(&mut times, 4, 5, 0.5);
        times[5][5] = None;
        let placed = placed(&times);
        assert_placed(placed[0], 0, 0.0);
        assert_placed(placed[1], 0, 0.091);
        assert_placed(placed[3], 0, -0.006);
        assert_placed(placed[2], 2, 0.0);
        assert_placed(placed[4], 2, -0.012);
        assert_placed(placed[5], 5, 0.0);
    }

    #[test]
    fn a_code_timed_a_period_out_ties_nothing() {
        let mut times = alone(2);
        link(&mut times, 0, 1, 0.25);
        // 1 timed 0's code by the start of the period after the one 0 did.
        times[1][0] = Some(times[1][0].unwrap() + 0.6825);
        let placed = placed(&times);
        assert_placed(placed[0], 0, 0.0);
        assert_placed(placed[1], 1, 0.0);
    }

    #[test]
    fn a_code_ties_only_what_one_play_of_it_was_heard_by() {
        let mut times = alone(2);
        link(&mut times, 0, 1, 0.25);
        let mut plays = plays(&times);
        // 0 played twice: it timed itself the first time, and 1 heard only
        // the second, which started afresh.
        let heard = plays[0].heard[1].take();
        plays.push(Play {
            player: 0,
            heard: vec![None, heard],
        });
        let groups = place(2, &plays, 0.06);
        assert_eq!(groups.len(), 2, "{groups:?}");
    }
}
