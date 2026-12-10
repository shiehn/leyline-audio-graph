//! Delay compensation, with connections inside or outside it.
//!
//! **Arrival times.** For each node `v`, in topological order:
//!
//! ```text
//! t(v)   = max over v's ALIGNED incoming edges e of arr(e)   (0 if none)
//! arr(e) = t(src) + latency(src)                             (0 from an application input)
//! ```
//!
//! **Taps.**
//!
//! ```text
//! tap(e) = t(v) - arr(e)    for an aligned edge into a node
//!        = L - arr(e)       for an aligned edge to an application output
//!        = 0                for any unaligned edge
//! ```
//!
//! **Event connections** are edges like audio ones: an aligned one carries
//! its source's arrival time, can raise `t(v)` of its destination, and gets
//! the tap `t(v) - arr(e)`.
//!
//! **Total latency.** Aligned edges to the application outputs line up with
//! the latest of them:
//!
//! ```text
//! L = max over ALIGNED output edges of arr(e)
//! ```
//!
//! With a fixed latency, `L` is padded to the fixed value, and needing more is
//! an error. With no unaligned edge, every value is the one version 0.2
//! computed.
//!
//! **Leads** (see [`leads`]). The lead seen through edge `e` from `u` to `w`
//! is `latency(u) + tap(e) + lead(w)`, with `lead(output) = 0`:
//! 1. a node that reaches an output through aligned edges only has lead
//!    `L - t(u)`, as in version 0.2;
//! 2. a node that reaches an output only through paths with an unaligned
//!    edge takes the largest path value;
//! 3. any other node has lead 0.
//!
//! All arithmetic is in `u64`. A million nodes of `u32::MAX` latency still
//! fit.

use super::topo::{self, Csr};
use crate::config::DelayOverflow;
use crate::time;

/// Mutant: the total handed to the leads is the unpadded one, as if no fixed
/// latency were set.
const MUTANT_LEAD_IGNORES_FIXED: bool = cfg!(leyline_mutant = "lead_ignores_fixed_latency");
/// Mutant: an unaligned audio edge into a node is delayed like an aligned one.
const MUTANT_UNALIGNED_INPUT_DELAYED: bool = cfg!(leyline_mutant = "unaligned_input_delayed");
/// Mutant: an unaligned event edge into a node is delayed like an aligned one.
const MUTANT_UNALIGNED_EVENT_DELAYED: bool = cfg!(leyline_mutant = "unaligned_event_input_delayed");
/// Mutant: an edge unaligned through its destination's `NodeOptions` still
/// raises the destination's arrival time.
const MUTANT_UNALIGNED_RAISES: bool = cfg!(leyline_mutant = "unaligned_raises_arrival");
/// Mutant: an edge unaligned by its own option still raises the destination's
/// arrival time.
const MUTANT_CONN_RAISES: bool = cfg!(leyline_mutant = "unaligned_conn_raises_arrival");
/// Mutant: an unaligned output edge counts toward the total latency.
const MUTANT_OUTPUT_COUNTS_TOTAL: bool = cfg!(leyline_mutant = "unaligned_output_counts_total");
/// Mutant: a node reaching an output only through unaligned edges takes
/// `L - t(u)` as its lead.
const MUTANT_LEAD_FROM_ARRIVAL: bool = cfg!(leyline_mutant = "unaligned_lead_from_arrival");
/// Mutant: such a node takes the smallest path value instead of the largest.
const MUTANT_AMBIGUOUS_MIN: bool = cfg!(leyline_mutant = "ambiguous_lead_min");

/// One connection, audio or event, as far as timing is concerned.
#[derive(Copy, Clone, Debug)]
pub(crate) struct LatEdge {
    /// The source node, or `None` for an application input.
    pub(crate) from: Option<u32>,
    /// The destination node, or `None` for an application output.
    pub(crate) to: Option<u32>,
    /// Whether it takes part in delay compensation, after
    /// `Align::Inherit` is resolved.
    pub(crate) aligned: bool,
    /// For an unaligned edge: unaligned because its destination's
    /// `NodeOptions::align_inputs` is false and the edge inherits, rather
    /// than by its own option. Only the mutants read it.
    pub(crate) by_node: bool,
    /// An event connection rather than an audio one.
    pub(crate) event: bool,
}

impl LatEdge {
    /// An aligned audio edge.
    pub(crate) const fn aligned(from: Option<u32>, to: Option<u32>) -> LatEdge {
        LatEdge {
            from,
            to,
            aligned: true,
            by_node: false,
            event: false,
        }
    }

    /// Whether the edge raises its destination's arrival time.
    fn raises(&self) -> bool {
        self.aligned
            || (MUTANT_UNALIGNED_RAISES && self.by_node)
            || (MUTANT_CONN_RAISES && !self.by_node)
    }

    /// Whether an unaligned edge is (wrongly) delayed, under a mutant.
    fn mutant_delayed(&self) -> bool {
        !self.aligned
            && if self.event {
                MUTANT_UNALIGNED_EVENT_DELAYED
            } else {
                MUTANT_UNALIGNED_INPUT_DELAYED
            }
    }

    /// Whether an output edge counts toward the total latency.
    fn counts_total(&self) -> bool {
        self.aligned || MUTANT_OUTPUT_COUNTS_TOTAL
    }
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
    /// Aligned edges whose tap was clamped.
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
///   reported. Unaligned edges have tap 0 and are never too long.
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
        .filter(|(_, e)| e.raises())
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
    for e in edges.iter().filter(|e| e.to.is_none() && e.counts_total()) {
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
        let need = if e.aligned {
            match e.to {
                Some(v) => t[v as usize] - a,
                None => total - a,
            }
        } else if e.mutant_delayed() {
            e.to.map_or(0, |v| t[v as usize].saturating_sub(a))
        } else {
            0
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

/// Every node's lead, by the three-case rule of the module docs.
///
/// - **Case 1.** The reach is computed over aligned edges only, audio and
///   event, seeded by aligned audio edges to the application outputs. A node
///   in it gets `time::lead(total, t(u), true)`, which is `L - t(u)`.
/// - **Case 2.** A node outside it that reaches an output through any edges
///   gets the largest `latency(u) + tap(e) + lead(w)` over its out-edges `e`
///   whose end reaches an output, in one reverse-topological pass. The taps
///   are the clamped ones.
/// - **Case 3.** Any other node gets `time::lead(total, t(u), false)`, which
///   is 0.
///
/// With no unaligned edge, every node is in case 1 or 3, and the result is
/// the one version 0.2 computed. `order` must be a topological order of the
/// nodes over every edge in `edges`.
pub(crate) fn leads(
    latency: &[u32],
    order: &[u32],
    edges: &[LatEdge],
    timing: &Timing,
) -> Vec<u64> {
    let n = latency.len();
    let mut aligned_pairs: Vec<(u32, u32)> = Vec::new();
    let mut any_pairs: Vec<(u32, u32)> = Vec::new();
    let mut aligned_seeds = vec![false; n];
    let mut any_seeds = vec![false; n];
    let mut out_pairs: Vec<(u32, u32)> = Vec::new();
    for (i, e) in edges.iter().enumerate() {
        match (e.from, e.to) {
            (Some(u), Some(v)) => {
                any_pairs.push((u, v));
                if e.aligned {
                    aligned_pairs.push((u, v));
                }
            }
            (Some(u), None) if !e.event => {
                any_seeds[u as usize] = true;
                if e.aligned {
                    aligned_seeds[u as usize] = true;
                }
            }
            _ => {}
        }
        if let Some(u) = e.from {
            out_pairs.push((u, i as u32));
        }
    }
    let aligned_reach = topo::reaching(&Csr::from_edges(n, &aligned_pairs), &aligned_seeds);
    let any_reach = topo::reaching(&Csr::from_edges(n, &any_pairs), &any_seeds);
    let out = Csr::from_edges(n, &out_pairs);
    let mut lead = vec![0_u64; n];
    for &u in order.iter().rev() {
        let u = u as usize;
        let t = timing.arrival[u];
        lead[u] = if aligned_reach[u] {
            time::lead(timing.total, t, true)
        } else if any_reach[u] {
            if MUTANT_LEAD_FROM_ARRIVAL {
                time::lead(timing.total, t, true)
            } else {
                let mut best: Option<u64> = None;
                for &ei in out.succ(u) {
                    let e = &edges[ei as usize];
                    let beyond = match e.to {
                        None if e.event => continue,
                        None => 0,
                        Some(w) if !any_reach[w as usize] => continue,
                        Some(w) => lead[w as usize],
                    };
                    let via = u64::from(latency[u]) + u64::from(timing.taps[ei as usize]) + beyond;
                    best = Some(match best {
                        None => via,
                        Some(b) if MUTANT_AMBIGUOUS_MIN => b.min(via),
                        Some(b) => b.max(via),
                    });
                }
                best.unwrap_or(0)
            }
        } else {
            time::lead(timing.total, t, false)
        };
    }
    lead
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

    /// An aligned audio edge.
    fn e(from: Option<u32>, to: Option<u32>) -> LatEdge {
        LatEdge::aligned(from, to)
    }

    /// An audio edge unaligned by its own option.
    fn u(from: Option<u32>, to: Option<u32>) -> LatEdge {
        LatEdge {
            aligned: false,
            ..e(from, to)
        }
    }

    /// An audio edge unaligned through its destination's options.
    fn nu(from: Option<u32>, to: Option<u32>) -> LatEdge {
        LatEdge {
            by_node: true,
            ..u(from, to)
        }
    }

    /// An unaligned event edge.
    fn uev(from: u32, to: u32) -> LatEdge {
        LatEdge {
            event: true,
            ..u(Some(from), Some(to))
        }
    }

    fn order(n: u32) -> Vec<u32> {
        (0..n).collect()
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

    /// A1 and 6.1: an unaligned connection is not delayed, and does not
    /// raise the destination's arrival time.
    #[test]
    fn an_unaligned_connection_is_not_delayed() {
        // a (10) -aligned-> c ; b (0) -unaligned-> c ; c -> out.
        let lat = [10, 0, 0];
        let edges = [e(Some(0), Some(2)), u(Some(1), Some(2)), e(Some(2), None)];
        let t = compute(&lat, &order(3), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.taps, vec![0, 0, 0], "aligned, b's edge would wait 10");
        assert_eq!(t.arrival, vec![0, 0, 10]);

        // b (50) -unaligned-> c: c still arrives at 10.
        let lat = [10, 50, 0];
        let t = compute(&lat, &order(3), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.arrival[2], 10);
        assert_eq!(t.taps, vec![0, 0, 0]);
        assert_eq!(t.latency, 10);
    }

    /// The shorthand: unaligned through the destination's options.
    #[test]
    fn an_inherited_unaligned_input_does_not_raise_arrival() {
        let lat = [10, 50, 0];
        let edges = [e(Some(0), Some(2)), nu(Some(1), Some(2)), e(Some(2), None)];
        let t = compute(&lat, &order(3), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.arrival[2], 10);
        assert_eq!(t.taps, vec![0, 0, 0]);
    }

    /// A2: a node whose inputs are all unaligned arrives at 0, so its outputs
    /// arrive at its own latency.
    #[test]
    fn all_unaligned_inputs_arrive_at_zero() {
        let lat = [10, 5];
        let edges = [nu(Some(0), Some(1)), e(Some(1), None)];
        let t = compute(&lat, &order(2), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.arrival, vec![0, 0]);
        assert_eq!(t.latency, 5);
        assert_eq!(t.taps, vec![0, 0]);
        let l = leads(&lat, &order(2), &edges, &t);
        assert_eq!(
            l,
            vec![10 + 5, 5],
            "node 0 reaches only through an unaligned edge"
        );
    }

    #[test]
    fn an_unaligned_event_connection_is_not_delayed() {
        // a (10) -audio-> c ; seq -unaligned event-> c.
        let lat = [10, 0, 0];
        let edges = [e(Some(0), Some(2)), uev(1, 2), e(Some(2), None)];
        let t = compute(&lat, &order(3), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.taps, vec![0, 0, 0]);
        let l = leads(&lat, &order(3), &edges, &t);
        assert_eq!(l, vec![10, 0, 0], "the sequencer's only path is unaligned");
    }

    /// An unaligned output connection: tap 0, not in `L`, lead `latency(u)`.
    #[test]
    fn an_unaligned_output_is_outside_the_total() {
        let lat = [7, 30];
        let edges = [e(Some(0), None), u(Some(1), None)];
        let t = compute(&lat, &order(2), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.latency, 7);
        assert_eq!(t.taps, vec![0, 0]);
        let l = leads(&lat, &order(2), &edges, &t);
        assert_eq!(l, vec![7, 30]);

        // A fixed latency pads the aligned output only.
        let t = compute(&lat, &order(2), &edges, limits(1_000, Some(20))).expect("fits");
        assert_eq!(t.taps, vec![13, 0]);
    }

    /// Ruling 4: a lead reached only through unaligned edges is the largest
    /// path value.
    #[test]
    fn an_ambiguous_lead_takes_the_largest_path() {
        // u (2) -unaligned-> w and -unaligned-> z ; x (20) -> w ;
        // w -> out ; z -> out.
        let lat = [2, 20, 0, 0];
        let edges = [
            e(Some(1), Some(2)),
            e(Some(2), None),
            e(Some(3), None),
            u(Some(0), Some(2)),
            u(Some(0), Some(3)),
        ];
        let t = compute(&lat, &order(4), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(t.arrival, vec![0, 0, 20, 0]);
        assert_eq!(t.latency, 20);
        assert_eq!(t.taps, vec![0, 0, 20, 0, 0]);
        let l = leads(&lat, &order(4), &edges, &t);
        // u via w: 2 + 0 + 0; via z: 2 + 0 + 20. L - t(u) would be 20.
        assert_eq!(l, vec![22, 20, 0, 20]);
    }

    /// Without unaligned edges the leads are version 0.2's, even under
    /// `Clamp`, where `L - t(u)` and the path sum differ.
    #[test]
    fn aligned_leads_keep_the_old_formula() {
        let lat = [100, 0, 0, 0];
        let edges = [e(Some(0), Some(2)), e(Some(1), Some(2)), e(Some(2), None)];
        let clamp = Limits {
            max_delay: 50,
            overflow: DelayOverflow::Clamp,
            fixed: None,
        };
        let t = compute(&lat, &order(4), &edges, clamp).expect("clamped");
        assert_eq!(t.taps, vec![0, 50, 0]);
        let l = leads(&lat, &order(4), &edges, &t);
        assert_eq!(l, vec![100, 100, 0, 0], "node 3 reaches no output");
        for (i, &x) in l.iter().enumerate() {
            let reaches = i < 3;
            assert_eq!(x, time::lead(t.total, t.arrival[i], reaches));
        }
    }

    #[test]
    fn leads_follow_aligned_event_connections() {
        // seq -event-> synth (0) -> fx (64) -> out.
        let lat = [0, 0, 64];
        let ev = LatEdge {
            event: true,
            ..e(Some(0), Some(1))
        };
        let edges = [e(Some(1), Some(2)), e(Some(2), None), ev];
        let t = compute(&lat, &order(3), &edges, limits(1_000, None)).expect("fits");
        assert_eq!(leads(&lat, &order(3), &edges, &t), vec![64, 64, 64]);
    }
}
