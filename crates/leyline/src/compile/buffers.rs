//! Buffer assignment by liveness [Poletto & Sarkar 1999], and the layout of
//! a plan's event arena.
//!
//! **Intervals.** Each mono buffer value lives over a closed interval of
//! *ticks*:
//! - it starts at the tick whose node, or feed, writes it;
//! - it ends at the last tick that reads it.
//!
//! **Ticks.** The application input feeds are tick 0. After that there are
//! two clocks:
//! - **levels**, for a plan whose ops run level by level (no groups, under
//!   `RunOrder::Levels`): a node of level `l` is at tick `l + 1`;
//! - **run positions** (version 0.3), for any other plan: op `k` of the run
//!   order is at tick `k + 1` (see [`positions`]).
//!
//! The algorithm and its argument are the same for both: only the clock
//! differs. A plan without groups under `RunOrder::Levels` keeps level
//! liveness, so its buffer count is version 0.2's.
//!
//! **The rule.** A buffer freed after tick `L` may be reused only by a value
//! defined at a tick strictly greater than `L`. Two consequences follow:
//! - two values defined at one tick never share a buffer;
//! - a node's outputs never alias anything it reads.
//!
//! Which of the free buffers a value takes is not part of the rule: the
//! free list is a stack, so the buffer freed last is reused first.
//!
//! **Optimality.** The intervals form an interval graph. Greedy assignment in
//! order of start uses exactly as many buffers as the largest number of
//! intervals alive at one tick, which is the minimum [Golumbic 1980].
//!
//! **The event arena** is not shared by liveness: each event output and each
//! event input gets a region of its own, back to back, so no two regions of
//! a plan ever overlap.

use core::cmp::Reverse;
use std::collections::BinaryHeap;

use crate::plan::{NONE, Span};

/// A closed interval of ticks, `def ..= end`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct Interval {
    /// The tick that writes the value.
    pub(crate) def: u32,
    /// The last tick that reads it. It is never below `def`.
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

/// The run-position tick of every node of a graph of `total` nodes: op `k`
/// of `order` is at tick `k + 1`, leaving tick 0 to the feeds. A node not in
/// `order` gets `NONE`.
pub(crate) fn positions(order: &[u32], total: usize) -> Vec<u32> {
    let mut pos = vec![NONE; total];
    for (k, &x) in order.iter().enumerate() {
        pos[x as usize] = k as u32 + 1;
    }
    pos
}

/// The room, in items, of an event input's region:
/// - `per_output` for each undelayed node feed, whose pushes it may copy;
/// - `per_input`, if it has a waiting source (a feed through a ring, or
///   control's feed);
/// - `1 + seeks` for resets: one edit or suspension reset and one per queued
///   seek.
pub(crate) fn event_input_room(
    node_feeds: usize,
    waiting: bool,
    per_output: u32,
    per_input: u32,
    seeks: u16,
) -> u64 {
    let feeds = node_feeds as u64 * u64::from(per_output);
    let wait = if waiting { u64::from(per_input) } else { 0 };
    feeds + wait + 1 + u64::from(seeks)
}

/// Hands out back-to-back regions of a plan's event arena.
#[derive(Debug, Default)]
pub(crate) struct EventArena {
    next: u64,
}

impl EventArena {
    /// The next region, `len` items long.
    pub(crate) fn take(&mut self, len: u64) -> Span {
        let start = self.next;
        self.next += len;
        Span::new(start as usize, len as usize)
    }

    /// The items handed out so far: the arena's length.
    ///
    /// # Panics
    ///
    /// If the arena exceeds `u32::MAX` items, which needs caps far beyond
    /// any memory.
    pub(crate) fn total(&self) -> usize {
        let items = u32::try_from(self.next)
            .expect("leyline: the event arena exceeds 2^32 items; lower the event caps");
        items as usize
    }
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

    #[test]
    fn positions_count_from_one_in_run_order() {
        assert_eq!(positions(&[2, 0, 1], 4), vec![2, 3, 1, NONE]);
        assert!(positions(&[], 2).iter().all(|&p| p == NONE));
    }

    /// Two chains `a -> b` and `c -> d`, all four nodes on levels 0 and 1, run
    /// as `a, b, c, d` (b and its group run before c). Over positions, the
    /// outputs of `a` and `b` both die at `b`'s tick and `c`'s output reuses
    /// one of them, which level liveness cannot do; the assignment stays
    /// sound.
    #[test]
    fn run_positions_reuse_across_one_level() {
        let pos = positions(&[0, 1, 2, 3], 4);
        assert_eq!(pos, vec![1, 2, 3, 4]);
        let ivs = [
            iv(pos[0], pos[1]),
            iv(pos[1], pos[1]),
            iv(pos[2], pos[3]),
            iv(pos[3], pos[3]),
        ];
        let (bufs, count) = assign(&ivs, 1);
        assert_eq!(count, 3);
        // a takes 1 and b takes 2. At c's tick 3 both died at tick 2: the
        // heap frees (2, 1) then (2, 2), so the stack hands c buffer 2, and
        // d, at tick 4 with c alive, buffer 1.
        assert_eq!(bufs, vec![1, 2, 2, 1]);
        assert!(
            bufs[2] == bufs[0] || bufs[2] == bufs[1],
            "c reuses a buffer freed at tick 2"
        );
        let by_level = [iv(1, 2), iv(2, 2), iv(1, 2), iv(2, 2)];
        assert_eq!(assign(&by_level, 1).1, 5);
    }

    #[test]
    fn event_input_room_counts_each_part() {
        assert_eq!(event_input_room(0, false, 256, 1_024, 8), 9, "resets only");
        assert_eq!(event_input_room(1, false, 256, 1_024, 8), 256 + 9);
        assert_eq!(event_input_room(0, true, 256, 1_024, 8), 1_024 + 9);
        assert_eq!(event_input_room(2, true, 256, 1_024, 8), 512 + 1_024 + 9);
    }

    #[test]
    fn event_regions_are_back_to_back() {
        let mut a = EventArena::default();
        let r1 = a.take(4);
        let r2 = a.take(9);
        let r3 = a.take(1);
        assert_eq!((r1.range(), r2.range(), r3.range()), (0..4, 4..13, 13..14));
        assert_eq!(a.total(), 14);
        assert_eq!(EventArena::default().total(), 0);
    }
}
