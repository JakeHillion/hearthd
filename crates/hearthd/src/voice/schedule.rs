//! Which kiosks play their codes and which listen, turn by turn.
//!
//! A kiosk cannot hear others over its own code, so each turn some kiosks
//! play while the rest listen. Two kiosks share a clock once each has heard
//! the other, and kiosks joined through others share one too, so a turn is
//! only worth having for the directions that could join kiosks not yet on
//! one clock. Each turn is chosen to cover as many of those as it can.

use std::collections::HashMap;

/// How many times a direction is tried before it is taken not to carry.
/// Speech and the codes of other players can hide a code one turn that the
/// next turn hears.
const TRIES: u32 = 2;

/// Some kiosks playing while the others listen.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Turn {
    pub(super) players: Vec<usize>,
    pub(super) listeners: Vec<usize>,
}

#[derive(Clone, Copy, Default)]
struct Direction {
    tries: u32,
    heard: bool,
}

/// What has been heard so far among kiosks named by number.
#[derive(Default)]
pub(super) struct Schedule {
    kiosks: Vec<usize>,
    /// By player, then listener.
    directions: HashMap<(usize, usize), Direction>,
}

impl Schedule {
    /// Take `kiosk` into the turns from now on.
    pub(super) fn add(&mut self, kiosk: usize) {
        if !self.kiosks.contains(&kiosk) {
            self.kiosks.push(kiosk);
        }
    }

    /// Note whether `listener` heard `player`'s code in a turn.
    pub(super) fn heard(&mut self, player: usize, listener: usize, heard: bool) {
        let direction = self.directions.entry((player, listener)).or_default();
        direction.tries += 1;
        direction.heard |= heard;
    }

    /// The turn that covers the most of what is still worth trying, or
    /// nothing once no turn could join any more kiosks onto one clock.
    pub(super) fn next(&self) -> Option<Turn> {
        let groups = self.groups();
        split(&self.kiosks, |player, listener| {
            self.worth(&groups, player, listener)
        })
    }

    /// How much trying `listener` on `player`'s code is worth: nothing once
    /// they share a clock or the direction has been heard or tried enough,
    /// more the fewer times it has been tried, and twice that when the other
    /// direction has been heard, since it would then join the pair.
    fn worth(&self, groups: &HashMap<usize, usize>, player: usize, listener: usize) -> u32 {
        let direction = self.direction(player, listener);
        if groups[&player] == groups[&listener] || direction.heard || direction.tries >= TRIES {
            return 0;
        }
        let completes = u32::from(self.direction(listener, player).heard);
        (TRIES - direction.tries) * (1 + completes)
    }

    fn direction(&self, player: usize, listener: usize) -> Direction {
        self.directions
            .get(&(player, listener))
            .copied()
            .unwrap_or_default()
    }

    /// Each kiosk's group, named by a member: kiosks that heard each other
    /// both ways, directly or through others.
    fn groups(&self) -> HashMap<usize, usize> {
        let mut group: HashMap<usize, usize> = self.kiosks.iter().map(|&k| (k, k)).collect();
        let linked = |a: usize, b: usize| self.direction(a, b).heard && self.direction(b, a).heard;
        let mut merged = true;
        while merged {
            merged = false;
            for &a in &self.kiosks {
                for &b in &self.kiosks {
                    if linked(a, b) && group[&a] != group[&b] {
                        let (from, to) = (group[&a].max(group[&b]), group[&a].min(group[&b]));
                        for named in group.values_mut() {
                            if *named == from {
                                *named = to;
                            }
                        }
                        merged = true;
                    }
                }
            }
        }
        group
    }
}

/// The players and listeners among `kiosks` that cover the most `worth`
/// between them, or nothing if no split covers any. It starts from the
/// kiosk most worth playing and moves one kiosk at a time to the other side
/// while that gains, which for the few kiosks a cohort has is all but always
/// the best split.
fn split(kiosks: &[usize], worth: impl Fn(usize, usize) -> u32) -> Option<Turn> {
    let covered = |playing: &[bool]| -> u32 {
        let sides = || kiosks.iter().zip(playing);
        sides()
            .filter(|&(_, &playing)| playing)
            .flat_map(|(&player, _)| {
                sides()
                    .filter(|&(_, &playing)| !playing)
                    .map(move |(&listener, _)| (player, listener))
            })
            .map(|(player, listener)| worth(player, listener))
            .sum()
    };
    let flipped = |playing: &[bool], slot: usize| {
        let mut flipped = playing.to_vec();
        flipped[slot] = !flipped[slot];
        flipped
    };
    let nobody = vec![false; kiosks.len()];
    let first = (0..kiosks.len())
        .max_by_key(|&slot| (covered(&flipped(&nobody, slot)), std::cmp::Reverse(slot)))?;
    let mut playing = flipped(&nobody, first);
    let mut best = covered(&playing);
    while let Some((gain, better)) = (0..kiosks.len())
        .map(|slot| {
            let moved = flipped(&playing, slot);
            (covered(&moved), moved)
        })
        .filter(|(gain, _)| *gain > best)
        .max_by_key(|(gain, _)| *gain)
    {
        best = gain;
        playing = better;
    }
    if best == 0 {
        return None;
    }
    let side = |play: bool| {
        kiosks
            .iter()
            .zip(&playing)
            .filter(move |&(_, &playing)| playing == play)
            .map(|(&kiosk, _)| kiosk)
            .collect()
    };
    Some(Turn {
        players: side(true),
        listeners: side(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(kiosks: usize) -> Schedule {
        let mut schedule = Schedule::default();
        for kiosk in 0..kiosks {
            schedule.add(kiosk);
        }
        schedule
    }

    /// Run turns until the schedule has none left, with `carries` saying
    /// which directions are heard. Returns the turns.
    fn run(schedule: &mut Schedule, carries: impl Fn(usize, usize) -> bool) -> Vec<Turn> {
        let mut turns = Vec::new();
        while let Some(turn) = schedule.next() {
            for &player in &turn.players {
                for &listener in &turn.listeners {
                    schedule.heard(player, listener, carries(player, listener));
                }
            }
            turns.push(turn);
            assert!(turns.len() < 20, "{turns:?}");
        }
        turns
    }

    #[test]
    fn two_kiosks_take_a_turn_each() {
        let turns = run(&mut schedule(2), |_, _| true);
        assert_eq!(
            turns,
            [
                Turn {
                    players: vec![0],
                    listeners: vec![1]
                },
                Turn {
                    players: vec![1],
                    listeners: vec![0]
                },
            ]
        );
    }

    #[test]
    fn kiosks_that_all_hear_each_other_need_only_two_turns() {
        assert_eq!(run(&mut schedule(4), |_, _| true).len(), 2);
    }

    #[test]
    fn a_chain_is_found_without_trying_its_ends_twice() {
        // 0 and 2 cannot hear each other; 1 hears both.
        let carries = |a: usize, b: usize| a.abs_diff(b) == 1;
        let mut schedule = schedule(3);
        let turns = run(&mut schedule, carries);
        let groups = schedule.groups();
        assert!(
            groups.values().all(|&group| group == groups[&0]),
            "{turns:?}"
        );
        let tried = |a, b| schedule.direction(a, b).tries;
        assert!(tried(0, 2) + tried(2, 0) <= 2, "{turns:?}");
    }

    #[test]
    fn a_direction_that_never_carries_is_given_up() {
        // 1 hears 0, but 0 never hears 1.
        let mut schedule = schedule(2);
        let turns = run(&mut schedule, |player, _| player == 0);
        assert_eq!(schedule.direction(1, 0).tries, TRIES, "{turns:?}");
        assert_eq!(schedule.direction(0, 1).tries, 1, "{turns:?}");
    }

    #[test]
    fn a_kiosk_added_later_is_given_turns() {
        let mut schedule = schedule(2);
        run(&mut schedule, |_, _| true);
        schedule.add(2);
        run(&mut schedule, |_, _| true);
        let groups = schedule.groups();
        assert_eq!(groups[&2], groups[&0]);
    }

    #[test]
    fn kiosks_that_hear_nothing_end_the_turns() {
        assert_eq!(run(&mut schedule(3), |_, _| false).len(), 6);
        assert_eq!(schedule(1).next(), None);
        assert_eq!(Schedule::default().next(), None);
    }
}
