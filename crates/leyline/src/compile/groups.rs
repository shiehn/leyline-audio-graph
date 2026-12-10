//! Groups and run orders: the description checks for groups, convexity, the
//! ghost cuts and absorption around groups, the contracted level order, and
//! the description order with ghost placement.
//!
//! # The description (step 1)
//!
//! [`check_groups`] runs in two passes over the groups in description order:
//! 1. caps, then for each group: a duplicate identity, an unknown gate, then
//!    each member: unknown, or already a member (of this group or an earlier
//!    one);
//! 2. for each group: a gate that is a member of any group.
//!
//! [`check_convex`] runs after the cycle check: no path of the description,
//! audio or event, leaves a group and re-enters it. The error names the
//! first outside node of such a path: members in the order given, their
//! successors in edge order.
//!
//! # The combined graph
//!
//! The combined graph has the description's nodes (indices `0 .. n_new`) and
//! the live ghosts after them in base order. The description alone is
//! acyclic, and each group is convex in it, so the contracted description is
//! acyclic too: a cycle between two groups would be a path leaving one of
//! them and re-entering it. Every problem in the combined graph therefore
//! involves a ghost edge.
//!
//! For each group `G`, let `S(G)` be the outside nodes that are reachable
//! from `G` and reach `G`. [`Combined::group_cuts`] returns, in this order:
//! 1. every ghost edge with both ends in `G ∪ S(G)` that touches a
//!    description node of `S(G)`. After these cuts, `S(G)` holds only
//!    ghosts: a description node of `S(G)` lies on a path whose stretch of
//!    description edges around it is bounded by a ghost edge at one end
//!    (both ends on description edges into `G` would break convexity), and
//!    that ghost edge touches a description node of `S(G)`;
//! 2. if there were none: with each group's `S(G)` *absorbed* into its unit
//!    (a ghost in two such sets goes to the first group), every ghost edge
//!    between two different units of one strongly connected component of
//!    the contracted graph. The contracted graph is then acyclic, because
//!    its other edges are description edges.
//!
//! The compiler applies the cuts, prunes ghosts that are no longer heard,
//! and asks again until nothing is cut. Each round cuts at least one edge,
//! so the loop ends. Then [`Combined::units`] gives each node its unit.
//!
//! # Run orders
//!
//! - [`Combined::level_order`] (`RunOrder::Levels` with groups): Kahn over
//!   the contracted graph, the unit with the smallest (lowest member level,
//!   lowest index) first; inside a unit, by (level, index).
//! - [`Combined::description_order`] (`RunOrder::Description`): the
//!   description's nodes in description order; each ghost just before its
//!   earliest live consumer; ghosts at one place in base order, and ghosts
//!   that feed only application outputs last. A ghost not absorbed whose
//!   consumer is a group member is placed before the group's first member;
//!   an absorbed ghost is placed by its consumers in its own unit. Ghost
//!   edges against the resulting order are returned to be cut.
//!
//! In both, [`Combined::segments`] finds each group's contiguous segment.

use std::collections::{HashMap, HashSet};

use super::topo::{self, Csr};
use crate::desc::{GroupEntry, GroupId};
use crate::error::CompileError;
use crate::ids::{Endpoint, NodeId};
use crate::plan::NONE;

/// Mutant: a gate may be a group member.
const MUTANT_GATE_MEMBER_ALLOWED: bool = cfg!(leyline_mutant = "group_gate_member_allowed");
/// Mutant: a node may be listed in two groups, or twice in one. The repeat is
/// ignored, so the plan stays valid.
const MUTANT_MEMBER_TWICE_ALLOWED: bool = cfg!(leyline_mutant = "group_member_twice_allowed");
/// Mutant: convexity is not checked.
const MUTANT_CONVEXITY_UNCHECKED: bool = cfg!(leyline_mutant = "group_convexity_unchecked");
/// Mutant: description order is not checked.
const MUTANT_ORDER_UNCHECKED: bool = cfg!(leyline_mutant = "description_order_unchecked");

/// One group of the description, by description index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DescGroup {
    pub(crate) id: GroupId,
    /// The gate's description index.
    pub(crate) gate: u32,
    /// The members' description indices, in the order given.
    pub(crate) members: Vec<u32>,
}

/// The groups of a description.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Groups {
    /// The groups, in description order.
    pub(crate) list: Vec<DescGroup>,
    /// For each description node, the index of its group in `list`, or
    /// `NONE`.
    pub(crate) member_of: Vec<u32>,
}

impl Groups {
    /// Whether the description has no group.
    pub(crate) fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The lowest description index of each group's members, or `NONE` for
    /// an empty group.
    pub(crate) fn first_members(&self) -> Vec<u32> {
        self.list
            .iter()
            .map(|g| g.members.iter().copied().min().unwrap_or(NONE))
            .collect()
    }
}

/// Checks the groups of a description of `n` nodes whose identities map to
/// indices through `index`. See the module docs for the order of checks.
pub(crate) fn check_groups(
    entries: &[GroupEntry],
    index: &HashMap<NodeId, u32>,
    n: usize,
    max_groups: u32,
    max_members: u32,
) -> Result<Groups, CompileError> {
    if entries.len() > max_groups as usize {
        return Err(CompileError::TooManyGroups {
            count: entries.len(),
            cap: max_groups,
        });
    }
    let memberships: usize = entries.iter().map(|g| g.members.len()).sum();
    if memberships > max_members as usize {
        return Err(CompileError::TooManyGroupMembers {
            count: memberships,
            cap: max_members,
        });
    }
    let mut member_of = vec![NONE; n];
    let mut ids: HashSet<GroupId> = HashSet::with_capacity(entries.len());
    let mut list: Vec<DescGroup> = Vec::with_capacity(entries.len());
    for (gi, g) in entries.iter().enumerate() {
        if !ids.insert(g.id) {
            return Err(CompileError::DuplicateGroup(g.id));
        }
        let gate = *index
            .get(&g.gate)
            .ok_or(CompileError::UnknownNode(g.gate))?;
        let mut members = Vec::with_capacity(g.members.len());
        for &m in &g.members {
            let v = *index.get(&m).ok_or(CompileError::UnknownNode(m))?;
            let owner = member_of[v as usize];
            if owner != NONE {
                if MUTANT_MEMBER_TWICE_ALLOWED {
                    continue;
                }
                return Err(CompileError::NodeInTwoGroups {
                    node: m,
                    first: entries[owner as usize].id,
                    second: g.id,
                });
            }
            member_of[v as usize] = gi as u32;
            members.push(v);
        }
        list.push(DescGroup {
            id: g.id,
            gate,
            members,
        });
    }
    if !MUTANT_GATE_MEMBER_ALLOWED {
        for (g, entry) in list.iter().zip(entries) {
            if member_of[g.gate as usize] != NONE {
                return Err(CompileError::GateInGroup {
                    group: g.id,
                    gate: entry.gate,
                });
            }
        }
    }
    Ok(Groups { list, member_of })
}

/// Checks that every group is convex in the description graph `graph`
/// (audio and event connections between nodes), whose node `i` has identity
/// `ids[i]`. `graph` must be acyclic.
pub(crate) fn check_convex(
    graph: &Csr,
    groups: &Groups,
    ids: &[NodeId],
) -> Result<(), CompileError> {
    if MUTANT_CONVEXITY_UNCHECKED || groups.is_empty() {
        return Ok(());
    }
    let rev = graph.reversed();
    // `mark[x] == gi + 1`: outside node `x` reaches group `gi` through
    // outside nodes.
    let mut mark = vec![0_u32; graph.len()];
    let mut stack: Vec<u32> = Vec::new();
    for (gi, g) in groups.list.iter().enumerate() {
        let stamp = gi as u32 + 1;
        let inside = |x: u32| groups.member_of[x as usize] == gi as u32;
        for &m in &g.members {
            for &p in rev.succ(m as usize) {
                if !inside(p) && mark[p as usize] != stamp {
                    mark[p as usize] = stamp;
                    stack.push(p);
                }
            }
        }
        while let Some(v) = stack.pop() {
            for &p in rev.succ(v as usize) {
                if !inside(p) && mark[p as usize] != stamp {
                    mark[p as usize] = stamp;
                    stack.push(p);
                }
            }
        }
        for &m in &g.members {
            for &s in graph.succ(m as usize) {
                if !inside(s) && mark[s as usize] == stamp {
                    return Err(CompileError::GroupNotConvex {
                        group: g.id,
                        via: ids[s as usize],
                    });
                }
            }
        }
    }
    Ok(())
}

/// Under `RunOrder::Description`: every connection must run from an earlier
/// node to a later one. `conns` lists `(from, to, from endpoint, to
/// endpoint)` for the node-to-node connections, audio first and then event,
/// each in description order. The first offending one is reported.
pub(crate) fn check_order(conns: &[(u32, u32, Endpoint, Endpoint)]) -> Result<(), CompileError> {
    if MUTANT_ORDER_UNCHECKED {
        return Ok(());
    }
    match conns.iter().find(|c| c.0 >= c.1) {
        Some(&(_, _, from, to)) => Err(CompileError::OutOfOrder { from, to }),
        None => Ok(()),
    }
}

/// Under `RunOrder::Description`: each group's members must be contiguous in
/// description order. The first offending group is reported.
pub(crate) fn check_contiguous(groups: &Groups) -> Result<(), CompileError> {
    for g in &groups.list {
        let (Some(&lo), Some(&hi)) = (g.members.iter().min(), g.members.iter().max()) else {
            continue;
        };
        if (hi - lo) as usize + 1 != g.members.len() {
            return Err(CompileError::GroupNotContiguous(g.id));
        }
    }
    Ok(())
}

/// One live edge between two nodes of the combined graph.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct GEdge {
    pub(crate) from: u32,
    pub(crate) to: u32,
    /// A ghost audio edge (fading out, or touching a ghost). Only these may
    /// be cut. Event connections are never ghostish.
    pub(crate) ghostish: bool,
}

/// The unit each node of the combined graph belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Units {
    /// Group `gi` is unit `gi`; any other live node `x` is unit
    /// `groups + x`. `NONE` for a node that is not alive.
    pub(crate) unit_of: Vec<u32>,
    /// The ghosts absorbed into each group, by combined index, increasing.
    pub(crate) absorbed: Vec<Vec<u32>>,
}

impl Units {
    fn groups(&self) -> usize {
        self.absorbed.len()
    }

    /// The group of node `x` (a member or an absorbed ghost), or `NONE`.
    pub(crate) fn group_of(&self, x: usize) -> u32 {
        let u = self.unit_of[x];
        if (u as usize) < self.groups() {
            u
        } else {
            NONE
        }
    }
}

/// The combined graph, as far as groups and run orders are concerned.
pub(crate) struct Combined<'a> {
    /// The description's nodes are `0 .. n_new`; ghosts follow, in base
    /// order.
    pub(crate) n_new: usize,
    /// Which nodes are alive. Its length is the combined graph's size.
    pub(crate) alive: &'a [bool],
    pub(crate) groups: &'a Groups,
    /// The live node-to-node edges, audio and event.
    pub(crate) edges: &'a [GEdge],
}

impl Combined<'_> {
    fn total(&self) -> usize {
        self.alive.len()
    }

    /// The group of description member `x`, or `NONE` (ghosts are never
    /// members).
    fn member(&self, x: usize) -> u32 {
        if x < self.n_new {
            self.groups.member_of[x]
        } else {
            NONE
        }
    }

    fn graph(&self) -> (Csr, Csr) {
        let pairs: Vec<(u32, u32)> = self.edges.iter().map(|e| (e.from, e.to)).collect();
        let fwd = Csr::from_edges(self.total(), &pairs);
        let rev = fwd.reversed();
        (fwd, rev)
    }

    /// `S(G)` for group `gi`: the outside nodes reachable from the group and
    /// reaching it.
    fn between(&self, gi: usize, fwd: &Csr, rev: &Csr) -> Vec<bool> {
        let g = gi as u32;
        let members = &self.groups.list[gi].members;
        let reach = |csr: &Csr| -> Vec<bool> {
            let mut seen = vec![false; self.total()];
            let mut stack: Vec<usize> = Vec::new();
            for &m in members {
                stack.push(m as usize);
            }
            while let Some(v) = stack.pop() {
                for &s in csr.succ(v) {
                    let s = s as usize;
                    if self.member(s) != g && !seen[s] {
                        seen[s] = true;
                        stack.push(s);
                    }
                }
            }
            seen
        };
        let down = reach(fwd);
        let up = reach(rev);
        down.iter().zip(&up).map(|(&a, &b)| a && b).collect()
    }

    fn units_in(&self, fwd: &Csr, rev: &Csr) -> Units {
        let total = self.total();
        let ng = self.groups.list.len();
        let mut unit_of = vec![NONE; total];
        for (x, u) in unit_of.iter_mut().enumerate() {
            if self.alive[x] {
                let m = self.member(x);
                *u = if m != NONE { m } else { (ng + x) as u32 };
            }
        }
        let mut absorbed = vec![Vec::new(); ng];
        for (gi, list) in absorbed.iter_mut().enumerate() {
            let s = self.between(gi, fwd, rev);
            for x in self.n_new..total {
                if self.alive[x] && s[x] && unit_of[x] as usize >= ng {
                    unit_of[x] = gi as u32;
                    list.push(x as u32);
                }
            }
        }
        Units { unit_of, absorbed }
    }

    /// The ghost edges to cut for the groups, as indices into `edges`. See
    /// the module docs. Empty when nothing needs cutting.
    pub(crate) fn group_cuts(&self) -> Vec<usize> {
        if self.groups.is_empty() {
            return Vec::new();
        }
        let (fwd, rev) = self.graph();
        let mut cut = vec![false; self.edges.len()];
        for gi in 0..self.groups.list.len() {
            let s = self.between(gi, &fwd, &rev);
            let zone = |x: usize| self.member(x) == gi as u32 || s[x];
            let desc_in_s = |x: usize| x < self.n_new && s[x];
            for (k, e) in self.edges.iter().enumerate() {
                let (f, t) = (e.from as usize, e.to as usize);
                if e.ghostish && zone(f) && zone(t) && (desc_in_s(f) || desc_in_s(t)) {
                    cut[k] = true;
                }
            }
        }
        if !cut.iter().any(|&c| c) {
            let units = self.units_in(&fwd, &rev);
            let nu = units.groups() + self.total();
            let pairs: Vec<(u32, u32)> = self
                .edges
                .iter()
                .map(|e| (units.unit_of[e.from as usize], units.unit_of[e.to as usize]))
                .filter(|&(a, b)| a != b)
                .collect();
            let comp = topo::scc(&Csr::from_edges(nu, &pairs));
            for (k, e) in self.edges.iter().enumerate() {
                let a = units.unit_of[e.from as usize];
                let b = units.unit_of[e.to as usize];
                if e.ghostish && a != b && comp[a as usize] == comp[b as usize] {
                    cut[k] = true;
                }
            }
        }
        (0..cut.len()).filter(|&k| cut[k]).collect()
    }

    /// Each node's unit, with the ghosts each group absorbs. Call it once
    /// [`group_cuts`](Self::group_cuts) returns nothing.
    pub(crate) fn units(&self) -> Units {
        let (fwd, rev) = self.graph();
        self.units_in(&fwd, &rev)
    }

    /// The run order under `RunOrder::Levels` with groups: Kahn over the
    /// contracted graph, smallest (lowest level, lowest index) first, and
    /// inside each unit by (level, index). `levels` holds each node's
    /// longest-path level over the combined graph.
    ///
    /// # Panics
    ///
    /// If the contracted graph has a cycle: an internal error, since the
    /// compiler applies every [`group_cuts`](Self::group_cuts) first.
    pub(crate) fn level_order(&self, levels: &[u32], units: &Units) -> Vec<u32> {
        let total = self.total();
        let nu = units.groups() + total;
        let mut key = vec![(u32::MAX, u32::MAX); nu];
        let mut live: Vec<u32> = (0..total as u32)
            .filter(|&x| self.alive[x as usize])
            .collect();
        for &x in &live {
            let u = units.unit_of[x as usize] as usize;
            key[u] = key[u].min((levels[x as usize], x));
        }
        live.sort_by_key(|&x| (levels[x as usize], x));
        let by_unit: Vec<(u32, u32)> = live
            .iter()
            .map(|&x| (units.unit_of[x as usize], x))
            .collect();
        let inside = Csr::from_edges(nu, &by_unit);
        let pairs: Vec<(u32, u32)> = self
            .edges
            .iter()
            .map(|e| (units.unit_of[e.from as usize], units.unit_of[e.to as usize]))
            .filter(|&(a, b)| a != b)
            .collect();
        let contracted = Csr::from_edges(nu, &pairs);
        let uorder = topo::kahn_by(&contracted, |u| key[u as usize])
            .expect("leyline: internal error: the contracted graph has a cycle after the cuts");
        let mut order = Vec::with_capacity(live.len());
        for u in uorder {
            order.extend_from_slice(inside.succ(u as usize));
        }
        order
    }

    /// The run order under `RunOrder::Description`, and the ghost edges
    /// against it, as indices into `edges`, to be cut. See the module docs.
    ///
    /// # Panics
    ///
    /// If the combined graph has a cycle: an internal error, since the
    /// compiler cuts cycles first.
    pub(crate) fn description_order(&self, units: &Units) -> (Vec<u32>, Vec<usize>) {
        const INF: u32 = u32::MAX;
        let total = self.total();
        let first = self.groups.first_members();
        let (fwd, _) = self.graph();
        let topo_order = topo::kahn(&fwd)
            .expect("leyline: internal error: the combined graph has a cycle after the cuts");
        let mut anchor = vec![INF; total];
        for &g in topo_order.iter().rev() {
            let g = g as usize;
            if g < self.n_new || !self.alive[g] {
                continue;
            }
            let own = units.group_of(g);
            let place = |s: usize| if s < self.n_new { s as u32 } else { anchor[s] };
            let succ = fwd.succ(g);
            let mut a = if own != NONE {
                succ.iter()
                    .map(|&s| s as usize)
                    .filter(|&s| units.group_of(s) == own)
                    .map(place)
                    .min()
                    .unwrap_or(INF)
            } else {
                INF
            };
            if a == INF {
                a = succ.iter().map(|&s| place(s as usize)).min().unwrap_or(INF);
            }
            if own == NONE && a != INF {
                let m = self.member(a as usize);
                if m != NONE {
                    a = first[m as usize];
                }
            }
            anchor[g] = a;
        }
        let mut order: Vec<u32> = (0..total as u32)
            .filter(|&x| self.alive[x as usize])
            .collect();
        order.sort_by_key(|&x| {
            let x = x as usize;
            if x < self.n_new {
                (x as u32, 2_u8, x as u32)
            } else {
                let class = u8::from(units.group_of(x) != NONE);
                (anchor[x], class, x as u32)
            }
        });
        let pos = super::buffers::positions(&order, total);
        let cuts = self
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.ghostish && pos[e.from as usize] > pos[e.to as usize])
            .map(|(k, _)| k)
            .collect();
        (order, cuts)
    }

    /// Each group's segment in `order`, as (first position, length); an empty
    /// group gets `(0, 0)`.
    ///
    /// # Panics
    ///
    /// If a group's ops are not contiguous: an internal error.
    pub(crate) fn segments(&self, order: &[u32], units: &Units) -> Vec<(u32, u32)> {
        let ng = units.groups();
        let mut seg = vec![(0_u32, 0_u32); ng];
        for (k, &x) in order.iter().enumerate() {
            let g = units.group_of(x as usize);
            if g == NONE {
                continue;
            }
            let s = &mut seg[g as usize];
            if s.1 == 0 {
                s.0 = k as u32;
            }
            assert!(
                s.0 + s.1 == k as u32,
                "leyline: internal error: a group's ops are not contiguous"
            );
            s.1 += 1;
        }
        seg
    }
}

#[cfg(all(test, not(loom), not(miri)))] // no unsafe code here, and too slow under Miri
mod tests {
    use super::*;

    fn id(n: u128) -> NodeId {
        NodeId(n)
    }

    fn entry(g: u128, gate: u128, members: &[u128]) -> GroupEntry {
        GroupEntry {
            id: GroupId(g),
            gate: id(gate),
            members: members.iter().map(|&m| id(m)).collect(),
        }
    }

    /// Nodes 0 .. n with identities 0 .. n.
    fn index(n: u32) -> HashMap<NodeId, u32> {
        (0..n).map(|i| (id(u128::from(i)), i)).collect()
    }

    fn check(entries: &[GroupEntry]) -> Result<Groups, CompileError> {
        check_groups(entries, &index(6), 6, 64, 64)
    }

    #[test]
    fn groups_are_recorded() {
        let g = check(&[entry(1, 0, &[2, 1]), entry(2, 3, &[]), entry(3, 3, &[4])]).expect("valid");
        assert_eq!(g.list[0].members, vec![2, 1]);
        assert_eq!(g.list[1].gate, 3);
        assert_eq!(g.member_of, vec![NONE, 0, 0, NONE, 2, NONE]);
        assert_eq!(g.first_members(), vec![1, NONE, 4]);
        assert!(check(&[]).expect("valid").is_empty());
    }

    #[test]
    fn caps_come_first() {
        let e = [entry(1, 0, &[1, 2])];
        assert_eq!(
            check_groups(&e, &index(6), 6, 0, 64),
            Err(CompileError::TooManyGroups { count: 1, cap: 0 })
        );
        assert_eq!(
            check_groups(&e, &index(6), 6, 64, 1),
            Err(CompileError::TooManyGroupMembers { count: 2, cap: 1 })
        );
    }

    #[test]
    fn identities_and_nodes_are_checked() {
        assert_eq!(
            check(&[entry(1, 0, &[1]), entry(1, 0, &[2])]),
            Err(CompileError::DuplicateGroup(GroupId(1)))
        );
        assert_eq!(
            check(&[entry(1, 9, &[1])]),
            Err(CompileError::UnknownNode(id(9)))
        );
        assert_eq!(
            check(&[entry(1, 0, &[1, 8])]),
            Err(CompileError::UnknownNode(id(8)))
        );
    }

    #[test]
    fn a_node_in_two_groups_is_refused() {
        assert_eq!(
            check(&[entry(1, 0, &[1, 1])]),
            Err(CompileError::NodeInTwoGroups {
                node: id(1),
                first: GroupId(1),
                second: GroupId(1)
            })
        );
        assert_eq!(
            check(&[entry(1, 0, &[1]), entry(2, 0, &[2, 1])]),
            Err(CompileError::NodeInTwoGroups {
                node: id(1),
                first: GroupId(1),
                second: GroupId(2)
            })
        );
    }

    #[test]
    fn a_gate_in_any_group_is_refused() {
        assert_eq!(
            check(&[entry(1, 0, &[0, 1])]),
            Err(CompileError::GateInGroup {
                group: GroupId(1),
                gate: id(0)
            })
        );
        // The gate of the first group is a member of the second.
        assert_eq!(
            check(&[entry(1, 0, &[1]), entry(2, 2, &[0])]),
            Err(CompileError::GateInGroup {
                group: GroupId(1),
                gate: id(0)
            })
        );
    }

    fn ids(n: u128) -> Vec<NodeId> {
        (0..n).map(id).collect()
    }

    #[test]
    fn a_path_that_leaves_and_reenters_is_refused() {
        // Gate 0; group {1, 3}; 1 -> 2 -> 3.
        let groups = check(&[entry(1, 0, &[1, 3])]).expect("valid");
        let graph = Csr::from_edges(6, &[(1, 2), (2, 3)]);
        assert_eq!(
            check_convex(&graph, &groups, &ids(6)),
            Err(CompileError::GroupNotConvex {
                group: GroupId(1),
                via: id(2)
            })
        );
        let groups = check(&[entry(1, 0, &[1, 2, 3])]).expect("valid");
        assert_eq!(check_convex(&graph, &groups, &ids(6)), Ok(()));
    }

    #[test]
    fn a_path_through_the_gate_is_not_convex() {
        let groups = check(&[entry(1, 0, &[1, 3])]).expect("valid");
        let graph = Csr::from_edges(6, &[(1, 0), (0, 3), (4, 1), (3, 5)]);
        assert_eq!(
            check_convex(&graph, &groups, &ids(6)),
            Err(CompileError::GroupNotConvex {
                group: GroupId(1),
                via: id(0)
            })
        );
        // Paths in and out alone are fine.
        let graph = Csr::from_edges(6, &[(4, 1), (4, 3), (1, 5), (3, 5)]);
        assert_eq!(check_convex(&graph, &groups, &ids(6)), Ok(()));
    }

    #[test]
    fn description_order_and_contiguity() {
        let a = Endpoint::NodeOutput(id(2).port(0));
        let b = Endpoint::NodeInput(id(1).port(0));
        assert_eq!(check_order(&[(0, 1, a, b), (1, 2, a, b)]), Ok(()));
        assert_eq!(
            check_order(&[(0, 1, b, a), (2, 1, a, b)]),
            Err(CompileError::OutOfOrder { from: a, to: b })
        );
        let groups = check(&[entry(1, 0, &[3, 1, 2])]).expect("valid");
        assert_eq!(check_contiguous(&groups), Ok(()));
        let groups = check(&[entry(1, 0, &[1, 3])]).expect("valid");
        assert_eq!(
            check_contiguous(&groups),
            Err(CompileError::GroupNotContiguous(GroupId(1)))
        );
    }

    fn ge(from: u32, to: u32, ghostish: bool) -> GEdge {
        GEdge { from, to, ghostish }
    }

    /// Groups over a description of `n` nodes, by index.
    fn groups_over(n: usize, list: &[(u32, &[u32])]) -> Groups {
        let mut member_of = vec![NONE; n];
        let list = list
            .iter()
            .enumerate()
            .map(|(gi, &(gate, members))| {
                for &m in members {
                    member_of[m as usize] = gi as u32;
                }
                DescGroup {
                    id: GroupId(gi as u128),
                    gate,
                    members: members.to_vec(),
                }
            })
            .collect();
        Groups { list, member_of }
    }

    #[test]
    fn a_description_node_on_a_ghost_path_is_cut_off() {
        // Members 0 and 2, outside node 1, ghost 3: 0 -> 1 (description),
        // 1 -> 3 and 3 -> 2 (ghost edges).
        let groups = groups_over(3, &[(1, &[0, 2])]);
        let alive = [true; 4];
        let edges = [ge(0, 1, false), ge(1, 3, true), ge(3, 2, true)];
        let c = Combined {
            n_new: 3,
            alive: &alive,
            groups: &groups,
            edges: &edges,
        };
        assert_eq!(c.group_cuts(), vec![1]);
        let edges = [ge(0, 1, false), ge(3, 2, true)];
        let c = Combined { edges: &edges, ..c };
        assert!(c.group_cuts().is_empty());
        assert!(
            c.units().absorbed[0].is_empty(),
            "3 is not reached from the group"
        );
    }

    #[test]
    fn a_ghost_between_members_is_absorbed() {
        let groups = groups_over(3, &[(1, &[0, 2])]);
        let alive = [true; 4];
        let edges = [ge(0, 3, true), ge(3, 2, true)];
        let c = Combined {
            n_new: 3,
            alive: &alive,
            groups: &groups,
            edges: &edges,
        };
        assert!(c.group_cuts().is_empty());
        let units = c.units();
        assert_eq!(units.absorbed, vec![vec![3]]);
        assert_eq!(units.unit_of, vec![0, 2, 0, 0]);
        assert_eq!(units.group_of(3), 0);
        assert_eq!(units.group_of(1), NONE);
        let order = c.level_order(&[0, 0, 2, 1], &units);
        assert_eq!(order, vec![0, 3, 2, 1]);
        assert_eq!(c.segments(&order, &units), vec![(0, 3)]);
    }

    #[test]
    fn a_ghost_shared_by_two_groups_has_its_crossing_edges_cut() {
        // Groups {0, 1} and {2, 3}; ghost 4 sits between both.
        let groups = groups_over(6, &[(4, &[0, 1]), (5, &[2, 3])]);
        let alive = [true, true, true, true, false, false, true];
        let edges = [
            ge(0, 6, true),
            ge(6, 1, true),
            ge(2, 6, true),
            ge(6, 3, true),
        ];
        let c = Combined {
            n_new: 6,
            alive: &alive,
            groups: &groups,
            edges: &edges,
        };
        assert_eq!(c.group_cuts(), vec![2, 3]);
    }

    #[test]
    fn the_level_order_keeps_each_group_contiguous() {
        // 0 source (level 0); group {1, 2} with 1 -> 2 (levels 0, 1);
        // 3 alone (level 0). By level alone: 0, 1, 3, 2.
        let groups = groups_over(4, &[(0, &[1, 2])]);
        let alive = [true; 4];
        let edges = [ge(1, 2, false)];
        let c = Combined {
            n_new: 4,
            alive: &alive,
            groups: &groups,
            edges: &edges,
        };
        let units = c.units();
        let order = c.level_order(&[0, 0, 1, 0], &units);
        assert_eq!(order, vec![0, 1, 2, 3]);
        assert_eq!(c.segments(&order, &units), vec![(1, 2)]);
    }

    #[test]
    fn an_empty_group_has_an_empty_segment() {
        let groups = groups_over(2, &[(0, &[])]);
        let alive = [true; 2];
        let c = Combined {
            n_new: 2,
            alive: &alive,
            groups: &groups,
            edges: &[],
        };
        let units = c.units();
        let order = c.level_order(&[0, 0], &units);
        assert_eq!(order, vec![0, 1]);
        assert_eq!(c.segments(&order, &units), vec![(0, 0)]);
    }

    #[test]
    fn ghosts_run_before_their_first_consumer() {
        // Description 0, 1, 2. Ghost 3 feeds 1 and is fed by 2: placed
        // before 1, so 2 -> 3 runs against the order and is cut. Ghost 4
        // feeds only the application: last.
        let groups = Groups {
            list: Vec::new(),
            member_of: vec![NONE; 3],
        };
        let alive = [true; 5];
        let edges = [ge(0, 1, false), ge(3, 1, true), ge(2, 3, true)];
        let c = Combined {
            n_new: 3,
            alive: &alive,
            groups: &groups,
            edges: &edges,
        };
        let units = c.units();
        let (order, cuts) = c.description_order(&units);
        assert_eq!(order, vec![0, 3, 1, 2, 4]);
        assert_eq!(cuts, vec![2]);
    }

    #[test]
    fn a_ghost_feeding_a_member_runs_before_the_group() {
        // Gate 0, group {1, 2}; ghost 3 feeds 2 from outside.
        let groups = groups_over(3, &[(0, &[1, 2])]);
        let alive = [true; 4];
        let edges = [ge(1, 2, false), ge(0, 3, true), ge(3, 2, true)];
        let c = Combined {
            n_new: 3,
            alive: &alive,
            groups: &groups,
            edges: &edges,
        };
        assert!(c.group_cuts().is_empty());
        let units = c.units();
        let (order, cuts) = c.description_order(&units);
        assert_eq!(order, vec![0, 3, 1, 2]);
        assert!(cuts.is_empty());
        assert_eq!(c.segments(&order, &units), vec![(2, 2)]);

        // An absorbed ghost runs inside the segment.
        let edges = [ge(1, 3, true), ge(3, 2, true)];
        let c = Combined { edges: &edges, ..c };
        assert!(c.group_cuts().is_empty());
        let units = c.units();
        let (order, cuts) = c.description_order(&units);
        assert_eq!(order, vec![0, 1, 3, 2]);
        assert!(cuts.is_empty());
        assert_eq!(c.segments(&order, &units), vec![(1, 3)]);
    }
}
