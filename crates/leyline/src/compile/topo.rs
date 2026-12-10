//! Graph algorithms for the compiler:
//! - Kahn's topological sort [Kahn 1962], plain and with priorities;
//! - extraction of one cycle;
//! - Tarjan's strongly connected components [Tarjan 1972];
//! - longest-path levels [Sugiyama et al. 1981];
//! - reverse reachability.
//!
//! All of them are iterative, so a deep graph cannot overflow the stack.
//! All of them are deterministic: ties go to the lower index (or the lower
//! key), and successors are visited in the order their edges were given.

use core::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};

/// A directed graph, or any grouping of items by key, in compressed sparse
/// row form.
///
/// `succ(v)` lists the targets of `v`'s edges in the order the edges were
/// given.
pub(crate) struct Csr {
    offsets: Vec<u32>,
    targets: Vec<u32>,
}

impl Csr {
    /// Builds a graph of `n` nodes from `(source, target)` pairs.
    pub(crate) fn from_edges(n: usize, edges: &[(u32, u32)]) -> Csr {
        let mut offsets = vec![0_u32; n + 1];
        for &(u, _) in edges {
            offsets[u as usize] += 1;
        }
        let mut sum = 0_u32;
        for o in offsets.iter_mut() {
            let count = *o;
            *o = sum;
            sum += count;
        }
        let mut cursor = offsets.clone();
        let mut targets = vec![0_u32; edges.len()];
        for &(u, v) in edges {
            let c = &mut cursor[u as usize];
            targets[*c as usize] = v;
            *c += 1;
        }
        Csr { offsets, targets }
    }

    /// The number of nodes.
    pub(crate) fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    /// The targets of `v`'s edges.
    pub(crate) fn succ(&self, v: usize) -> &[u32] {
        &self.targets[self.offsets[v] as usize..self.offsets[v + 1] as usize]
    }

    /// The same graph with every edge reversed. The predecessors of each node
    /// are listed in increasing order.
    pub(crate) fn reversed(&self) -> Csr {
        let mut pairs = Vec::with_capacity(self.targets.len());
        for u in 0..self.len() {
            for &v in self.succ(u) {
                pairs.push((v, u as u32));
            }
        }
        Csr::from_edges(self.len(), &pairs)
    }
}

/// Kahn's algorithm.
///
/// Returns the nodes in an order that respects every edge, with ties broken
/// first by index and then by discovery. If the graph has a cycle, returns a
/// mask of the nodes that could not be ordered: every node on a cycle, and
/// every node reachable from one.
pub(crate) fn kahn(g: &Csr) -> Result<Vec<u32>, Vec<bool>> {
    let n = g.len();
    let mut indeg = vec![0_u32; n];
    for &t in &g.targets {
        indeg[t as usize] += 1;
    }
    let mut queue: VecDeque<u32> = (0..n as u32).filter(|&v| indeg[v as usize] == 0).collect();
    let mut order = Vec::with_capacity(n);
    while let Some(v) = queue.pop_front() {
        order.push(v);
        for &s in g.succ(v as usize) {
            let d = &mut indeg[s as usize];
            *d -= 1;
            if *d == 0 {
                queue.push_back(s);
            }
        }
    }
    if order.len() == n {
        Ok(order)
    } else {
        Err(indeg.iter().map(|&d| d > 0).collect())
    }
}

/// Kahn's algorithm with priorities: among the nodes ready to run, the one
/// with the smallest `(key(v), v)` runs first.
///
/// The compiler uses it over the graph with each group contracted to one
/// unit, keyed by (lowest member level, lowest index). The error is as for
/// [`kahn`].
pub(crate) fn kahn_by<K: Ord + Copy>(
    g: &Csr,
    key: impl Fn(u32) -> K,
) -> Result<Vec<u32>, Vec<bool>> {
    let n = g.len();
    let mut indeg = vec![0_u32; n];
    for &t in &g.targets {
        indeg[t as usize] += 1;
    }
    let mut ready: BinaryHeap<Reverse<(K, u32)>> = (0..n as u32)
        .filter(|&v| indeg[v as usize] == 0)
        .map(|v| Reverse((key(v), v)))
        .collect();
    let mut order = Vec::with_capacity(n);
    while let Some(Reverse((_, v))) = ready.pop() {
        order.push(v);
        for &s in g.succ(v as usize) {
            let d = &mut indeg[s as usize];
            *d -= 1;
            if *d == 0 {
                ready.push(Reverse((key(s), s)));
            }
        }
    }
    if order.len() == n {
        Ok(order)
    } else {
        Err(indeg.iter().map(|&d| d > 0).collect())
    }
}

/// Finds one cycle among the `remaining` nodes that [`kahn`] left over.
///
/// **Why the walk always closes.** Every remaining node has a remaining
/// predecessor: its in-degree never reached zero. Walking backwards from the
/// lowest remaining node therefore always returns to a node already visited.
///
/// The cycle is returned in edge direction, starting at its lowest node. An
/// empty result means `remaining` was empty.
pub(crate) fn find_cycle(g: &Csr, remaining: &[bool]) -> Vec<u32> {
    let rev = g.reversed();
    let Some(start) = remaining.iter().position(|&r| r) else {
        return Vec::new();
    };
    let mut pos = vec![u32::MAX; g.len()];
    let mut path: Vec<u32> = Vec::new();
    let mut v = start;
    loop {
        if pos[v] != u32::MAX {
            let mut cycle = path.split_off(pos[v] as usize);
            cycle.reverse();
            if let Some((i, _)) = cycle.iter().enumerate().min_by_key(|&(_, &x)| x) {
                cycle.rotate_left(i);
            }
            return cycle;
        }
        pos[v] = path.len() as u32;
        path.push(v as u32);
        match rev.succ(v).iter().find(|&&p| remaining[p as usize]) {
            Some(&p) => v = p as usize,
            None => {
                // Unreachable for a true Kahn remainder. Report the path.
                path.reverse();
                return path;
            }
        }
    }
}

/// Tarjan's strongly connected components, without recursion.
///
/// Returns a component number for each node. Two nodes lie on a common cycle
/// exactly when their numbers are equal.
pub(crate) fn scc(g: &Csr) -> Vec<u32> {
    const UNSEEN: u32 = u32::MAX;
    let n = g.len();
    let mut index = vec![UNSEEN; n];
    let mut low = vec![0_u32; n];
    let mut on_stack = vec![false; n];
    let mut comp = vec![UNSEEN; n];
    let mut stack: Vec<u32> = Vec::new();
    let mut call: Vec<(u32, u32)> = Vec::new();
    let mut next_index = 0_u32;
    let mut next_comp = 0_u32;
    for root in 0..n as u32 {
        if index[root as usize] != UNSEEN {
            continue;
        }
        index[root as usize] = next_index;
        low[root as usize] = next_index;
        next_index += 1;
        stack.push(root);
        on_stack[root as usize] = true;
        call.push((root, 0));
        while let Some(top) = call.last_mut() {
            let v = top.0 as usize;
            let succ = g.succ(v);
            if (top.1 as usize) < succ.len() {
                let w = succ[top.1 as usize] as usize;
                top.1 += 1;
                if index[w] == UNSEEN {
                    index[w] = next_index;
                    low[w] = next_index;
                    next_index += 1;
                    stack.push(w as u32);
                    on_stack[w] = true;
                    call.push((w as u32, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                call.pop();
                if low[v] == index[v] {
                    while let Some(w) = stack.pop() {
                        let w = w as usize;
                        on_stack[w] = false;
                        comp[w] = next_comp;
                        if w == v {
                            break;
                        }
                    }
                    next_comp += 1;
                }
                if let Some(parent) = call.last() {
                    let p = parent.0 as usize;
                    low[p] = low[p].min(low[v]);
                }
            }
        }
    }
    comp
}

/// Longest-path levels. A node with no predecessor is at level 0. Every other
/// node is one above its highest predecessor.
///
/// `order` must be a topological order of `g`.
pub(crate) fn levels(g: &Csr, order: &[u32]) -> Vec<u32> {
    let mut level = vec![0_u32; g.len()];
    for &v in order {
        let lv = level[v as usize];
        for &s in g.succ(v as usize) {
            let l = &mut level[s as usize];
            *l = (*l).max(lv + 1);
        }
    }
    level
}

/// The nodes from which some seed can be reached along `g`'s edges, the
/// seeds included: one reverse search.
pub(crate) fn reaching(g: &Csr, seeds: &[bool]) -> Vec<bool> {
    let rev = g.reversed();
    let mut seen = seeds.to_vec();
    let mut stack: Vec<u32> = (0..seen.len() as u32)
        .filter(|&v| seen[v as usize])
        .collect();
    while let Some(v) = stack.pop() {
        for &u in rev.succ(v as usize) {
            if !seen[u as usize] {
                seen[u as usize] = true;
                stack.push(u);
            }
        }
    }
    seen
}

#[cfg(all(test, not(loom), not(miri)))] // no unsafe code here, and too slow under Miri
mod tests {
    use super::*;

    #[test]
    fn csr_groups_in_order() {
        let g = Csr::from_edges(3, &[(0, 2), (2, 1), (0, 1)]);
        assert_eq!(g.len(), 3);
        assert_eq!(g.succ(0), &[2, 1]);
        assert_eq!(g.succ(1), &[] as &[u32]);
        assert_eq!(g.succ(2), &[1]);
        let r = g.reversed();
        assert_eq!(r.succ(1), &[0, 2]);
    }

    #[test]
    fn kahn_orders_and_breaks_ties_by_index() {
        let g = Csr::from_edges(4, &[(2, 0), (3, 1)]);
        assert_eq!(kahn(&g), Ok(vec![2, 3, 0, 1]));
    }

    #[test]
    fn kahn_by_runs_the_smallest_key_first() {
        // 0 -> 1, 2 alone, 3 alone. Keys: 0 -> 5, 1 -> 0, 2 -> 1, 3 -> 1.
        let g = Csr::from_edges(4, &[(0, 1)]);
        let keys = [5_u32, 0, 1, 1];
        assert_eq!(kahn_by(&g, |v| keys[v as usize]), Ok(vec![2, 3, 0, 1]));
        // With equal keys, the lower index wins.
        assert_eq!(kahn_by(&g, |_| 0_u32), Ok(vec![0, 1, 2, 3]));
        let cyclic = Csr::from_edges(2, &[(0, 1), (1, 0)]);
        assert_eq!(kahn_by(&cyclic, |v| v), Err(vec![true, true]));
    }

    #[test]
    fn a_cycle_is_found_and_listed_in_order() {
        let g = Csr::from_edges(4, &[(0, 1), (1, 2), (2, 1), (2, 3)]);
        let rem = kahn(&g).expect_err("has a cycle");
        assert_eq!(rem, vec![false, true, true, true]);
        assert_eq!(find_cycle(&g, &rem), vec![1, 2]);
    }

    #[test]
    fn scc_finds_components() {
        let g = Csr::from_edges(5, &[(0, 1), (1, 0), (1, 2), (2, 3), (3, 2), (3, 4)]);
        let c = scc(&g);
        assert_eq!(c[0], c[1]);
        assert_eq!(c[2], c[3]);
        assert_ne!(c[0], c[2]);
        assert_ne!(c[4], c[2]);
        assert_ne!(c[4], c[0]);
    }

    #[test]
    fn scc_is_safe_on_a_long_chain() {
        let n = 100_000_u32;
        let pairs: Vec<(u32, u32)> = (0..n - 1).map(|i| (i, i + 1)).collect();
        let g = Csr::from_edges(n as usize, &pairs);
        let c = scc(&g);
        let mut sorted = c.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), n as usize, "every node is its own component");
    }

    #[test]
    fn longest_path_levels() {
        // 0 -> 1 -> 3, 0 -> 3, 2 -> 3
        let g = Csr::from_edges(4, &[(0, 1), (1, 3), (0, 3), (2, 3)]);
        let order = kahn(&g).expect("acyclic");
        assert_eq!(levels(&g, &order), vec![0, 1, 0, 2]);
    }

    #[test]
    fn reaching_walks_backwards_from_the_seeds() {
        // 0 -> 1 -> 2, 3 -> 1, 4 alone, 2 -> 5. Seed: 2.
        let g = Csr::from_edges(6, &[(0, 1), (1, 2), (3, 1), (2, 5)]);
        let seeds = [false, false, true, false, false, false];
        let r = reaching(&g, &seeds);
        assert_eq!(r, vec![true, true, true, true, false, false]);
    }
}
