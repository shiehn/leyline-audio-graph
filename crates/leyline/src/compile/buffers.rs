//! Buffer assignment by liveness [Poletto & Sarkar 1999].
//!
//! **Intervals.** Each mono buffer value lives over a closed interval of
//! levels:
//! - it starts at the level whose node, or feed, writes it;
//! - it ends at the last level that reads it.
//!
//! **The rule.** A buffer freed after level `L` may be reused only by a value
//! defined at a level strictly greater than `L`. Two consequences follow:
//! - two values defined at one level never share a buffer;
//! - a node's outputs never alias anything it reads.
//!
//! **Optimality.** The intervals form an interval graph. Greedy assignment in
//! order of start uses exactly as many buffers as the largest number of
//! intervals alive at one level, which is the minimum [Golumbic 1980].

use core::cmp::Reverse;
use std::collections::BinaryHeap;

/// A closed interval of levels, `def ..= end`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Interval {
    /// The level that writes the value.
    pub(crate) def: u32,
    /// The last level that reads it. It is never below `def`.
    pub(crate) end: u32,
}

/// Assigns a buffer to every interval, numbering buffers from `first`.
///
/// Returns the buffer of each interval and the total buffer count, which
/// counts the indices below `first` too. The result is deterministic.
pub(crate) fn assign(intervals: &[Interval], first: u32) -> (Vec<u32>, u32) {
    let mut by_start: Vec<u32> = (0..intervals.len() as u32).collect();
    by_start.sort_by_key(|&i| (intervals[i as usize].def, i));
    let mut active: BinaryHeap<Reverse<(u32, u32)>> = BinaryHeap::new();
    let mut free: Vec<u32> = Vec::new();
    let mut next = first;
    let mut out = vec![0_u32; intervals.len()];
    for &i in &by_start {
        let iv = intervals[i as usize];
        debug_assert!(iv.def <= iv.end, "interval ends before it starts");
        while let Some(&Reverse((end, buf))) = active.peek() {
            if end < iv.def {
                active.pop();
                free.push(buf);
            } else {
                break;
            }
        }
        let buf = match free.pop() {
            Some(b) => b,
            None => {
                let b = next;
                next += 1;
                b
            }
        };
        out[i as usize] = buf;
        active.push(Reverse((iv.end, buf)));
    }
    (out, next)
}

#[cfg(all(test, not(loom), not(miri)))] // no unsafe code here, and too slow under Miri
mod tests {
    use super::*;

    fn iv(def: u32, end: u32) -> Interval {
        Interval { def, end }
    }

    #[test]
    fn a_chain_ping_pongs() {
        let ivs = [iv(1, 2), iv(2, 3), iv(3, 4), iv(4, 4)];
        let (bufs, count) = assign(&ivs, 1);
        assert_eq!(count, 3, "two buffers plus the silent one");
        assert_ne!(bufs[0], bufs[1]);
        assert_eq!(bufs[0], bufs[2]);
        assert_eq!(bufs[1], bufs[3]);
    }

    #[test]
    fn one_level_never_shares() {
        let ivs = [iv(1, 1), iv(1, 1), iv(1, 1)];
        let (bufs, count) = assign(&ivs, 1);
        assert_eq!(count, 4);
        assert_ne!(bufs[0], bufs[1]);
        assert_ne!(bufs[1], bufs[2]);
        assert_ne!(bufs[0], bufs[2]);
    }

    #[test]
    fn reuse_waits_for_a_strictly_later_level() {
        let ivs = [iv(1, 3), iv(3, 3), iv(4, 4)];
        let (bufs, _) = assign(&ivs, 1);
        assert_ne!(bufs[0], bufs[1], "a value read at 3 cannot be reused at 3");
        assert!(bufs[2] == bufs[0] || bufs[2] == bufs[1]);
    }

    /// Random intervals: no two that share a buffer overlap, and the count is
    /// the largest number alive at once.
    #[test]
    fn random_intervals_are_sound_and_minimal() {
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut rand = |m: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % u64::from(m)) as u32
        };
        for _ in 0..50 {
            let n = 1 + rand(60) as usize;
            let ivs: Vec<Interval> = (0..n)
                .map(|_| {
                    let d = rand(20);
                    iv(d, d + rand(6))
                })
                .collect();
            let (bufs, count) = assign(&ivs, 1);
            for a in 0..n {
                for b in a + 1..n {
                    if bufs[a] == bufs[b] {
                        let (x, y) = (ivs[a], ivs[b]);
                        assert!(x.end < y.def || y.end < x.def, "{x:?} and {y:?} share");
                    }
                }
            }
            let clique = (0..30)
                .map(|l| ivs.iter().filter(|v| v.def <= l && l <= v.end).count())
                .max()
                .unwrap_or(0);
            assert_eq!(count as usize - 1, clique);
        }
    }
}
