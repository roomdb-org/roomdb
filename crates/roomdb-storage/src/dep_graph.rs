//! The serialization graph of a history: committed transactions as nodes, the dependencies
//! between them as labelled edges. Test-only: the isolation checker builds one per history.

use std::collections::{BTreeMap, BTreeSet};

/// Why one transaction must serialize before another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    /// Write-write: the later committed writer of a key follows the earlier one.
    Ww,
    /// Write-read: the reader saw the value the writer committed.
    Wr,
    /// Read-write: the reader saw a version that the next committed writer replaced.
    Rw,
}

/// Directed edges `from -> to`, each labelled with its [`Kind`].
#[derive(Debug, Default)]
pub(crate) struct DepGraph {
    edges: BTreeSet<(usize, usize, Kind)>,
}

impl DepGraph {
    /// Adds an edge. A self-edge is a transaction depending on itself, so it is dropped.
    pub(crate) fn add(&mut self, from: usize, to: usize, kind: Kind) {
        if from != to {
            self.edges.insert((from, to, kind));
        }
    }

    /// The edges whose two ends both lie in `nodes`.
    pub(crate) fn restricted(&self, nodes: &BTreeSet<usize>) -> DepGraph {
        DepGraph {
            edges: self
                .edges
                .iter()
                .filter(|(a, b, _)| nodes.contains(a) && nodes.contains(b))
                .copied()
                .collect(),
        }
    }

    /// A cycle that uses only edges of the given kinds, as its transactions in order, if one
    /// exists.
    pub(crate) fn cycle(&self, kinds: &[Kind]) -> Option<Vec<usize>> {
        let adj = self.adjacency(kinds);
        let mut state: BTreeMap<usize, u8> = BTreeMap::new();
        for &start in adj.keys() {
            if state.contains_key(&start) {
                continue;
            }
            let mut path = Vec::new();
            if let Some(cycle) = dfs(start, &adj, &mut state, &mut path) {
                return Some(cycle);
            }
        }
        None
    }

    /// A read-write edge `from -> to` that closes a cycle made of that one edge and write-write
    /// or write-read edges only: `to` reaches `from` without any read-write edge. Snapshot
    /// isolation forbids such a cycle, but allows cycles with two or more read-write edges.
    pub(crate) fn single_rw_cycle(&self) -> Option<(usize, usize)> {
        let base = [Kind::Ww, Kind::Wr];
        self.edges
            .iter()
            .filter(|(_, _, k)| *k == Kind::Rw)
            .find(|(from, to, _)| self.reaches(*to, *from, &base))
            .map(|&(from, to, _)| (from, to))
    }

    fn adjacency(&self, kinds: &[Kind]) -> BTreeMap<usize, Vec<usize>> {
        let mut adj: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(from, to, kind) in &self.edges {
            if kinds.contains(&kind) {
                adj.entry(from).or_default().push(to);
            }
        }
        adj
    }

    /// Whether `to` is reachable from `from` over edges of the given kinds.
    fn reaches(&self, from: usize, to: usize, kinds: &[Kind]) -> bool {
        let adj = self.adjacency(kinds);
        let mut seen = BTreeSet::from([from]);
        let mut frontier = vec![from];
        while let Some(n) = frontier.pop() {
            for &m in adj.get(&n).into_iter().flatten() {
                if m == to {
                    return true;
                }
                if seen.insert(m) {
                    frontier.push(m);
                }
            }
        }
        false
    }
}

/// Depth-first search for a back edge. `state` is 1 while a node is on the path and 2 once it
/// is finished.
fn dfs(
    node: usize,
    adj: &BTreeMap<usize, Vec<usize>>,
    state: &mut BTreeMap<usize, u8>,
    path: &mut Vec<usize>,
) -> Option<Vec<usize>> {
    state.insert(node, 1);
    path.push(node);
    for &next in adj.get(&node).into_iter().flatten() {
        match state.get(&next) {
            Some(1) => {
                let at = path.iter().position(|&n| n == next).expect("on the path");
                return Some(path[at..].to_vec());
            }
            Some(_) => {}
            None => {
                if let Some(cycle) = dfs(next, adj, state, path) {
                    return Some(cycle);
                }
            }
        }
    }
    path.pop();
    state.insert(node, 2);
    None
}

#[cfg(test)]
#[path = "dep_graph_tests.rs"]
mod tests;
