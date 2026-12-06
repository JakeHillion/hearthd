use serde::Serialize;
use uuid::Uuid;

use super::MAX_MEMBERS;
use super::Member;

/// Offsets use 48 kHz capture samples. Subtract the local offset to obtain a
/// sample index on the named timeline. Different timelines have unrelated origins.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub(super) enum Alignment {
    Complete {
        timeline_id: Uuid,
        offset_samples: f64,
    },
    Failed,
}

impl Alignment {
    pub(super) fn singleton() -> Self {
        Self::Complete {
            timeline_id: Uuid::new_v4(),
            offset_samples: 0.0,
        }
    }
}

// Use the four-timestamp NTP clock-offset formula from RFC 5905 §8.
// For A's chirp T1 and T2 are the samples at A and B. For B's chirp T3 and
// T4 are the samples at B and A. Equal propagation time in both directions
// cancels in ((T2 - T1) + (T3 - T4)) / 2. Self-recording each emission at
// the microphone follows Peng et al., “BeepBeep” (SenSys 2007,
// doi:10.1145/1322263.1322265). Compute the integer differences and their sum
// in 128 bits to preserve precision and avoid overflow before averaging.
fn pair_offset(a: &Member, b: &Member, i: usize, j: usize) -> Option<f64> {
    let at_a_emission = i128::from(b.heard[i]?) - i128::from(a.heard[i]?);
    let at_b_emission = i128::from(b.heard[j]?) - i128::from(a.heard[j]?);
    Some((at_a_emission + at_b_emission) as f64 * 0.5)
}

pub(super) fn align(members: &[Member]) -> Vec<Alignment> {
    let n = members.len();
    let mut edges = vec![[None; MAX_MEMBERS]; n];
    for (i, a) in members.iter().enumerate() {
        for (j, b) in members.iter().enumerate().skip(i + 1) {
            if let Some(offset) = pair_offset(a, b, i, j) {
                edges[i][j] = Some(offset);
                edges[j][i] = Some(-offset);
            }
        }
    }
    let mut results = vec![Alignment::Failed; n];
    let mut visited = vec![false; n];
    for start in 0..n {
        if visited[start] || members[start].heard[start].is_none() {
            continue;
        }
        let mut component = vec![start];
        visited[start] = true;
        let mut cursor = 0;
        while cursor < component.len() {
            let row = &edges[component[cursor]];
            cursor += 1;
            for (j, seen) in visited.iter_mut().enumerate() {
                if !*seen && row[j].is_some() {
                    *seen = true;
                    component.push(j);
                }
            }
        }
        let timeline_id = Uuid::new_v4();
        let offsets = fit(&component, &edges);
        for (index, offset_samples) in component.into_iter().zip(offsets) {
            results[index] = Alignment::Complete {
                timeline_id,
                offset_samples,
            };
        }
    }
    results
}

// Equal-weight least squares for all measured differences x[j] - x[i].
// Choose the first member's coordinate as the shared origin (x[0] = 0).
// Removing that row and column gives a positive-definite graph Laplacian
// for a connected component, so Gaussian elimination needs no pivot search.
fn fit(component: &[usize], edges: &[[Option<f64>; MAX_MEMBERS]]) -> Vec<f64> {
    let n = component.len() - 1;
    let mut rows = vec![vec![0.0; n + 1]; n];
    for (row, &i) in component[1..].iter().enumerate() {
        for (col, &j) in component.iter().enumerate() {
            if let Some(delta) = edges[i][j] {
                rows[row][row] += 1.0;
                if col > 0 {
                    rows[row][col - 1] -= 1.0;
                }
                rows[row][n] -= delta;
            }
        }
    }
    for k in 0..n {
        let (leading, remaining) = rows.split_at_mut(k + 1);
        let pivot = &leading[k];
        for row in remaining {
            let factor = row[k] / pivot[k];
            for (entry, &coefficient) in row[k + 1..].iter_mut().zip(&pivot[k + 1..]) {
                *entry -= factor * coefficient;
            }
        }
    }
    let mut offsets = vec![0.0; component.len()];
    for (k, row) in rows.iter().enumerate().rev() {
        let known: f64 = row[k + 1..n]
            .iter()
            .zip(&offsets[k + 2..])
            .map(|(c, x)| c * x)
            .sum();
        offsets[k + 1] = (row[n] - known) / row[k];
    }
    offsets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(n: usize) -> Vec<Member> {
        (0..n)
            .map(|i| {
                let mut heard = [None; MAX_MEMBERS];
                heard[i] = Some((i as u64 + 1) * 10_000);
                Member {
                    id: Uuid::new_v4(),
                    turn: Uuid::new_v4(),
                    heard,
                }
            })
            .collect()
    }

    fn pair(members: &mut [Member], i: usize, j: usize, offset: i64) {
        const TRANSIT: i64 = 25;
        members[j].heard[i] = members[i].heard[i]
            .unwrap()
            .checked_add_signed(offset + TRANSIT);
        members[i].heard[j] = members[j].heard[j]
            .unwrap()
            .checked_add_signed(TRANSIT - offset);
    }

    fn complete(result: Alignment) -> (Uuid, f64) {
        let Alignment::Complete {
            timeline_id,
            offset_samples,
        } = result
        else {
            panic!("expected completed timeline")
        };
        (timeline_id, offset_samples)
    }

    #[test]
    fn inconsistent_cycle_fits_every_reciprocal_measurement() {
        let mut m = scene(3);
        pair(&mut m, 0, 1, 100);
        pair(&mut m, 1, 2, 40);
        pair(&mut m, 0, 2, 143);
        let aligned = align(&m);
        let id = complete(aligned[0]).0;
        for (value, expected) in aligned.into_iter().zip([0., 101., 142.]) {
            let (timeline, offset) = complete(value);
            assert_eq!(timeline, id);
            assert!((offset - expected).abs() < 1e-8);
        }
    }

    #[test]
    fn chains_connect_and_one_way_observations_leave_components_separate() {
        let mut m = scene(6);
        pair(&mut m, 0, 1, 91);
        pair(&mut m, 1, 3, -97);
        pair(&mut m, 2, 4, -12);
        m[2].heard[1] = Some(19998); // no reciprocal measurement
        m[5].heard[5] = None;
        let aligned = align(&m);
        let a = complete(aligned[0]).0;
        let b = complete(aligned[2]).0;
        assert_ne!(a, b);
        assert_eq!(complete(aligned[0]), (a, 0.));
        assert_eq!(complete(aligned[1]), (a, 91.));
        assert_eq!(complete(aligned[3]), (a, -6.));
        assert_eq!(complete(aligned[2]), (b, 0.));
        assert_eq!(complete(aligned[4]), (b, -12.));
        assert_eq!(aligned[5], Alignment::Failed);
    }

    #[test]
    fn capture_differences_preserve_half_samples_and_large_counters() {
        let mut m = scene(2);
        m[0].heard[0] = Some(u64::MAX - 1001);
        m[1].heard[0] = Some(u64::MAX - 910);
        m[0].heard[1] = Some(u64::MAX - 610);
        m[1].heard[1] = Some(u64::MAX - 600);
        assert_eq!(complete(align(&m)[1]).1, 50.5);
        let shift = 1_u64 << 63;
        m[0].heard[0] = Some(0);
        m[1].heard[0] = Some(shift + 10);
        m[0].heard[1] = Some(500);
        m[1].heard[1] = Some(shift + 490);
        assert_eq!(complete(align(&m)[1]).1, shift as f64);
    }
}
