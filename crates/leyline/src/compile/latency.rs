//! Delay compensation.
//!
//! **Arrival times.** For each node `v`, in topological order:
//!
//! ```text
//! t(v)   = max over v's incoming edges e of arr(e)     (0 with no inputs)
//! arr(e) = t(src) + latency(src)                       (0 from an application input)
//! ```
//!
//! **Taps.** Each edge into `v` is delayed by `t(v) - arr(e)`, so every input
//! of `v` lines up with the latest one.
//!
//! **Event connections** are edges like audio ones: each carries its
//! source's arrival time, can raise `t(v)` of its destination, and gets the
//! tap `t(v) - arr(e)`.
//!
//! **Total latency.** Edges to the application outputs line up with the
//! latest of them:
//!
//! ```text
//! L = max over output edges of arr(e)
//! ```
//!
//! With a fixed latency, `L` is padded to the fixed value, and needing more is
//! an error.
//!
//! All arithmetic is in `u64`. A million nodes of `u32::MAX` latency still
//! fit.

use super::topo::Csr;
use crate::config::DelayOverflow;

/// Mutant: the total handed to the leads is the unpadded one, as if no fixed
/// latency were set.
const MUTANT_LEAD_IGNORES_FIXED: bool = cfg!(leyline_mutant = "lead_ignores_fixed_latency");

/// One connection, audio or event, as far as timing is concerned.
#[derive(Copy, Clone, Debug)]
pub(crate) struct LatEdge {
    /// The source node, or `None` for an application input.
    pub(crate) from: Option<u32>,
    /// The destination node, or `None` for an application output.
    pub(crate) to: Option<u32>,
}

/// The configured limits.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Limits {
    pub(crate) max_delay: u32,
    pub(crate) overflow: DelayOverflow,
    pub(crate) fixed: Option<u32>,
}

/// Why timing failed.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum LatError {
    /// Edge `edge` needs `needed` frames, over the maximum, and the policy is
    /// to refuse.
    TooLong { edge: usize, needed: u64 },
    /// The graph needs `needed` frames, over the fixed latency.
    Fixed { needed: u64 },
}

/// The result: one tap per edge, the total latency, the number of clamped
/// taps, and each node's arrival time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Timing {
    pub(crate) taps: Vec<u32>,
    pub(crate) latency: u32,
    pub(crate) clamped: u32,
    /// `t(v)` for every node.
    pub(crate) arrival: Vec<u64>,
    /// The total latency `L`, unclamped.
    pub(crate) total: u64,
}

/// Computes every tap.
///
/// `latency[v]` is node `v`'s latency, and `order` is a topological order of
/// the nodes.
///
/// **Errors**
/// - The fixed latency is checked first.
/// - After that, the first edge in `edges` order whose tap is too long is
///   reported.
pub(crate) fn compute(
    latency: &[u32],
    order: &[u32],
    edges: &[LatEdge],
    limits: Limits,
) -> Result<Timing, LatError> {
    let n = latency.len();
    let arrival = |t: &[u64], e: &LatEdge| {
        e.from
            .map_or(0, |u| t[u as usize] + u64::from(latency[u as usize]))
    };
    let pairs: Vec<(u32, u32)> = edges
        .iter()
        .enumerate()
        .filter_map(|(i, e)| e.to.map(|v| (v, i as u32)))
        .collect();
    let incoming = Csr::from_edges(n, &pairs);
    let mut t = vec![0_u64; n];
    for &v in order {
        let mut best = 0_u64;
        for &ei in incoming.succ(v as usize) {
            best = best.max(arrival(&t, &edges[ei as usize]));
        }
        t[v as usize] = best;
    }

    let mut total = 0_u64;
    for e in edges.iter().filter(|e| e.to.is_none()) {
        total = total.max(arrival(&t, e));
    }
    let unpadded = total;
    if let Some(fixed) = limits.fixed {
        if total > u64::from(fixed) {
            return Err(LatError::Fixed { needed: total });
        }
        total = u64::from(fixed);
    }

    let mut taps = Vec::with_capacity(edges.len());
    let mut clamped = 0_u32;
    for (i, e) in edges.iter().enumerate() {
        let a = arrival(&t, e);
        let need = match e.to {
            Some(v) => t[v as usize] - a,
            None => total - a,
        };
        let tap = if need > u64::from(limits.max_delay) {
            match limits.overflow {
                DelayOverflow::Refuse => {
                    return Err(LatError::TooLong {
                        edge: i,
                        needed: need,
                    });
                }
                DelayOverflow::Clamp => {
                    clamped += 1;
                    limits.max_delay
                }
            }
        } else {
            need as u32
        };
        taps.push(tap);
    }
    Ok(Timing {
        taps,
        latency: u32::try_from(total).unwrap_or(u32::MAX),
        clamped,
        arrival: t,
        total: if MUTANT_LEAD_IGNORES_FIXED {
            unpadded
        } else {
            total
        },
    })
}

#[cfg(all(test, not(loom), not(miri)))] // no unsafe code here, and too slow under Miri
mod tests {
    use super::*;

    fn limits(max_delay: u32, fixed: Option<u32>) -> Limits {
        Limits {
            max_delay,
            overflow: DelayOverflow::Refuse,
            fixed,
        }
    }

    fn e(from: Option<u32>, to: Option<u32>) -> LatEdge {
        LatEdge { from, to }
    }

    #[test]
    fn a_chain_adds_up() {
        let lat = [5, 3];
        let edges = [e(Some(0), Some(1)), e(Some(1), None)];
        let t = compute(&lat, &[0, 1], &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.taps, vec![0, 0]);
        assert_eq!(t.latency, 8);
        assert_eq!(t.arrival, vec![0, 5]);
        assert_eq!(t.total, 8);
    }

    #[test]
    fn a_diamond_is_aligned() {
        // a(0) -> b(10) -> d ; a -> d ; d -> out ; in -> a
        let lat = [0, 10, 0];
        let edges = [
            e(None, Some(0)),
            e(Some(0), Some(1)),
            e(Some(1), Some(2)),
            e(Some(0), Some(2)),
            e(Some(2), None),
        ];
        let t = compute(&lat, &[0, 1, 2], &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.taps, vec![0, 0, 0, 10, 0]);
        assert_eq!(t.latency, 10);
    }

    #[test]
    fn outputs_are_aligned_and_fixed_latency_pads() {
        let lat = [7, 0];
        let edges = [e(Some(0), None), e(Some(1), None)];
        let t = compute(&lat, &[0, 1], &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.taps, vec![0, 7]);
        let t = compute(&lat, &[0, 1], &edges, limits(1_000, Some(20))).expect("fits");
        assert_eq!(t.taps, vec![13, 20]);
        assert_eq!(t.latency, 20);
        assert_eq!(t.total, 20);
        assert_eq!(
            compute(&lat, &[0, 1], &edges, limits(1_000, Some(5))),
            Err(LatError::Fixed { needed: 7 })
        );
    }

    #[test]
    fn too_long_is_refused_or_clamped() {
        let lat = [100, 0, 0];
        let edges = [e(Some(0), Some(2)), e(Some(1), Some(2))];
        assert_eq!(
            compute(&lat, &[0, 1, 2], &edges, limits(50, None)),
            Err(LatError::TooLong {
                edge: 1,
                needed: 100
            })
        );
        let clamp = Limits {
            max_delay: 50,
            overflow: DelayOverflow::Clamp,
            fixed: None,
        };
        let t = compute(&lat, &[0, 1, 2], &edges, clamp).expect("clamped");
        assert_eq!(t.taps, vec![0, 50]);
        assert_eq!(t.clamped, 1);
    }

    #[test]
    fn an_event_edge_carries_its_sources_arrival() {
        // seq (20) -event-> synth ; src (0) -audio-> synth ; synth -> out.
        // The audio edges come first and the event edge last.
        let lat = [20, 0, 0];
        let edges = [e(Some(1), Some(2)), e(Some(2), None), e(Some(0), Some(2))];
        let t = compute(&lat, &[0, 1, 2], &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.taps, vec![20, 0, 0], "the audio waits for the events");
        assert_eq!(t.arrival, vec![0, 0, 20]);
        assert_eq!(t.total, 20);

        // src (10) -audio-> c ; seq (0) -event-> c: the event edge is delayed.
        let lat = [10, 0, 0];
        let edges = [e(Some(0), Some(2)), e(Some(1), Some(2))];
        let t = compute(&lat, &[0, 1, 2], &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.taps, vec![0, 10]);
    }
}
