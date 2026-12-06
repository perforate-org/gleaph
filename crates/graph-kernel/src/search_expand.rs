//! `SEARCH … EXPAND TO` (ADR 0156): the walk a graph shard runs from a search's hits.
//!
//! The Router sends a shard the hits it owns, best first, with their fused scores. The shard
//! seeds a personalized page rank with the first [`EXPAND_SEEDS`] of them, walks the graph around
//! them within the asked number of hops under an edge budget, and returns the vertices of the
//! target label the walk reached, each with its page rank mass and whether it neighbours a seed.
//! The Router scores those features; nothing here knows the weights.
//!
//! The walk follows the offline measurement in glev `experiments/graph_rag/stark-bounded.md`:
//! page rank restricted to the seeds' neighbourhood with [`ITERATIONS`] iterations matched the
//! whole-graph walk, but two hops reached most of the graph through hubs, so the reads are
//! bounded by a per-vertex cap ([`NEIGHBOR_CAP`]) and a budget for the whole walk
//! ([`EDGE_BUDGET`]) rather than by the hop count alone.

use std::collections::HashMap;

use candid::CandidType;
use serde::{Deserialize, Serialize};

/// How many of the best hits seed the walk; the rest are scored but do not seed.
pub const EXPAND_SEEDS: usize = 20;
/// The most hits one request carries.
pub const MAX_HITS: usize = 4_096;
/// The most neighbours read of one vertex. A hub's edges past it are not read.
pub const NEIGHBOR_CAP: u32 = 256;
/// The most edges read for one walk, over every vertex expanded.
pub const EDGE_BUDGET: u32 = 32_768;
/// page rank iterations over the walked neighbourhood.
pub const ITERATIONS: u32 = 5;
/// The share of mass that returns to the seeds at each iteration.
pub const RESTART: f64 = 0.15;
/// The most reached vertices one shard returns.
pub const MAX_CANDIDATES: usize = 1_000;

/// One weight of the `EXPAND` score: a finite, non-negative number.
#[derive(Clone, Copy, Debug, CandidType, Serialize, Deserialize)]
pub struct ExpandWeight(f64);

impl ExpandWeight {
    /// `value` when it is finite and not negative.
    #[must_use]
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && value >= 0.0).then_some(Self(value))
    }

    /// The weight.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl PartialEq for ExpandWeight {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for ExpandWeight {}

/// The weights of `EXPAND`'s score `minmax(hit score) + pagerank·minmax(page rank) +
/// adjacent·[neighbours a seed]`. A vector index carries them; `WEIGHTS` overrides them per query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct ExpandWeights {
    /// How much the walk's page rank mass counts.
    pub pagerank: ExpandWeight,
    /// How much neighbouring a seed counts.
    pub adjacent: ExpandWeight,
}

impl Default for ExpandWeights {
    /// The middle of what the `STaRK` benchmark measured: the best page rank weight was 0.2 on the biomedical
    /// graph and 5 on the citation graph, and the adjacency weight 0.3 and 0.5.
    fn default() -> Self {
        Self {
            pagerank: ExpandWeight(1.0),
            adjacent: ExpandWeight(0.3),
        }
    }
}

/// How far the walk goes from its seeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum ExpandHops {
    /// The seeds' neighbours.
    One,
    /// The seeds' neighbours and theirs.
    Two,
}

/// One hit of the search on this shard.
#[derive(Clone, Copy, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct ExpandHit {
    /// The shard-local vertex id.
    pub local_vertex_id: u32,
    /// The hit's fused score, larger is better, in `[0, 1]` over the whole search's hits.
    pub score: f64,
}

/// Router → graph: walk from `hits` and return the reached vertices of `target_label_id`.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct SearchExpandArgs {
    /// This shard's hits, best first.
    pub hits: Vec<ExpandHit>,
    /// The label every returned vertex carries.
    pub target_label_id: u16,
    /// How far the walk goes.
    pub hops: ExpandHops,
}

/// A reached vertex of the target label and what the walk found about it.
#[derive(Clone, Copy, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct ExpandCandidate {
    /// The shard-local vertex id.
    pub local_vertex_id: u32,
    /// Its own hit score when it was one of the hits; `0` otherwise.
    pub hit_score: f64,
    /// Its personalized page rank mass from the seeds.
    pub pagerank: f64,
    /// It shares an edge with a seed.
    pub adjacent: bool,
}

/// Graph → Router: the reached vertices, by descending page rank, and whether a bound cut the walk.
#[derive(Clone, Debug, Default, PartialEq, CandidType, Serialize, Deserialize)]
pub struct SearchExpandResult {
    /// At most [`MAX_CANDIDATES`] reached vertices plus the hits of the target label.
    pub candidates: Vec<ExpandCandidate>,
    /// The edge budget or the candidate cap left part of the neighbourhood unread or unreturned.
    pub truncated: bool,
}

/// What the walk reads of the graph. Vertex ids are shard-local.
pub trait Neighborhood {
    /// Why a read failed.
    type Error;

    /// Appends at most `cap` of `vertex`'s neighbours over every edge (outgoing, incoming and
    /// undirected, every label) to `out` and returns its whole degree; `None` when the vertex is
    /// gone or hidden.
    fn neighbors(
        &mut self,
        vertex: u32,
        cap: u32,
        out: &mut Vec<u32>,
    ) -> Result<Option<u32>, Self::Error>;

    /// `vertex`'s whole degree; `None` when it is gone or hidden.
    fn degree(&mut self, vertex: u32) -> Result<Option<u32>, Self::Error>;

    /// Whether `vertex` carries the target label.
    fn has_target_label(&mut self, vertex: u32) -> bool;
}

/// One vertex of the walked neighbourhood.
struct Node {
    vertex: u32,
    /// Its whole degree; `0` for a vertex that is gone, which then neither sends nor keeps mass.
    degree: u32,
    /// Its neighbours were read, so its edges are in the edge list from its side.
    expanded: bool,
}

/// The neighbourhood read so far: vertices, and the edges read from expanded vertices as
/// `(from, to)` node indexes.
#[derive(Default)]
struct Walked {
    nodes: Vec<Node>,
    index: HashMap<u32, usize>,
    edges: Vec<(usize, usize)>,
}

impl Walked {
    fn node(&mut self, vertex: u32) -> usize {
        let next = self.nodes.len();
        *self.index.entry(vertex).or_insert_with(|| {
            self.nodes.push(Node {
                vertex,
                degree: 0,
                expanded: false,
            });
            next
        })
    }

    /// Reads `at`'s neighbours under `cap` and returns the indexes of the vertices first seen.
    fn expand<N: Neighborhood>(
        &mut self,
        graph: &mut N,
        at: usize,
        cap: u32,
        scratch: &mut Vec<u32>,
    ) -> Result<(u32, Vec<usize>), N::Error> {
        scratch.clear();
        let vertex = self.nodes[at].vertex;
        let Some(degree) = graph.neighbors(vertex, cap, scratch)? else {
            self.nodes[at].expanded = true;
            return Ok((0, Vec::new()));
        };
        self.nodes[at].degree = degree;
        self.nodes[at].expanded = true;
        let mut first_seen = Vec::new();
        for &neighbor in scratch.iter() {
            let before = self.nodes.len();
            let to = self.node(neighbor);
            if to == before {
                first_seen.push(to);
            }
            self.edges.push((at, to));
        }
        Ok((u32::try_from(scratch.len()).unwrap_or(u32::MAX), first_seen))
    }

    /// Expands the first hop's vertices by the mass the seeds send them, until `budget` edges
    /// are read; answers whether the budget left some unexpanded.
    fn expand_second_hop<N: Neighborhood>(
        &mut self,
        graph: &mut N,
        level_one: &mut [usize],
        restart: &[f64],
        mut budget: u32,
        scratch: &mut Vec<u32>,
    ) -> Result<bool, N::Error> {
        let mut mass = vec![0.0; self.nodes.len()];
        for &(from, to) in &self.edges {
            let degree = self.nodes[from].degree;
            if degree > 0 {
                mass[to] += restart[from] / f64::from(degree);
            }
        }
        level_one.sort_by(|&a, &b| {
            mass[b]
                .total_cmp(&mass[a])
                .then(self.nodes[a].vertex.cmp(&self.nodes[b].vertex))
        });
        for &at in level_one.iter() {
            if budget == 0 {
                return Ok(true);
            }
            let cap = NEIGHBOR_CAP.min(budget);
            let (read, _) = self.expand(graph, at, cap, scratch)?;
            budget = budget.saturating_sub(read);
        }
        Ok(false)
    }
}

/// Walks from `hits` and returns the reached vertices of the target label.
///
/// # Errors
///
/// The first error `graph` returns.
pub fn expand<N: Neighborhood>(
    hits: &[ExpandHit],
    hops: ExpandHops,
    graph: &mut N,
) -> Result<SearchExpandResult, N::Error> {
    let mut walked = Walked::default();
    let mut truncated = false;
    let mut scratch = Vec::new();

    // Seeds: the best hits with a positive score, weighted by it.
    let seeds: Vec<(usize, f64)> = hits
        .iter()
        .filter(|hit| hit.score.is_finite() && hit.score > 0.0)
        .take(EXPAND_SEEDS)
        .map(|hit| (walked.node(hit.local_vertex_id), hit.score))
        .collect();
    let total: f64 = seeds.iter().map(|&(_, weight)| weight).sum();
    let mut restart = vec![0.0; walked.nodes.len()];
    for &(at, weight) in &seeds {
        restart[at] += weight / total;
    }

    let mut budget = EDGE_BUDGET;
    let mut level_one = Vec::new();
    for &(at, _) in &seeds {
        if walked.nodes[at].expanded {
            continue;
        }
        let cap = NEIGHBOR_CAP.min(budget);
        let (read, first_seen) = walked.expand(graph, at, cap, &mut scratch)?;
        truncated |= read == cap && cap < NEIGHBOR_CAP;
        budget = budget.saturating_sub(read);
        level_one.extend(first_seen);
    }
    let adjacent: Vec<usize> = walked.edges.iter().map(|&(_, to)| to).collect();

    if hops == ExpandHops::Two {
        truncated |=
            walked.expand_second_hop(graph, &mut level_one, &restart, budget, &mut scratch)?;
    }

    // Every vertex not expanded still needs its whole degree to pass mass on.
    for at in 0..walked.nodes.len() {
        if !walked.nodes[at].expanded {
            walked.nodes[at].degree = graph.degree(walked.nodes[at].vertex)?.unwrap_or(0);
        }
    }

    let pagerank = personalized_pagerank(&walked, &restart);

    let mut is_adjacent = vec![false; walked.nodes.len()];
    for at in adjacent {
        is_adjacent[at] = true;
    }
    let hit_scores: HashMap<u32, f64> = hits
        .iter()
        .map(|hit| (hit.local_vertex_id, hit.score))
        .collect();

    let mut order: Vec<usize> = (0..walked.nodes.len()).collect();
    order.sort_by(|&a, &b| {
        pagerank[b]
            .total_cmp(&pagerank[a])
            .then(walked.nodes[a].vertex.cmp(&walked.nodes[b].vertex))
    });
    let mut candidates = Vec::new();
    let mut returned = std::collections::HashSet::new();
    for at in order {
        let node = &walked.nodes[at];
        if node.degree == 0 && !hit_scores.contains_key(&node.vertex) {
            continue;
        }
        if candidates.len() == MAX_CANDIDATES {
            truncated = true;
            break;
        }
        if !graph.has_target_label(node.vertex) {
            continue;
        }
        returned.insert(node.vertex);
        candidates.push(ExpandCandidate {
            local_vertex_id: node.vertex,
            hit_score: hit_scores.get(&node.vertex).copied().unwrap_or(0.0),
            pagerank: pagerank[at],
            adjacent: is_adjacent[at],
        });
    }
    // Hits the walk did not reach still compete on their own score.
    for hit in hits {
        if !returned.contains(&hit.local_vertex_id) && graph.has_target_label(hit.local_vertex_id) {
            returned.insert(hit.local_vertex_id);
            candidates.push(ExpandCandidate {
                local_vertex_id: hit.local_vertex_id,
                hit_score: hit.score,
                pagerank: 0.0,
                adjacent: false,
            });
        }
    }
    Ok(SearchExpandResult {
        candidates,
        truncated,
    })
}

/// `r ← (1 − RESTART)·A·D⁻¹·r + RESTART·s` over the walked neighbourhood, [`ITERATIONS`] times.
/// An edge read from an expanded vertex carries mass both ways unless its far end was expanded
/// too, whose own read carries the way back; mass sent outside the neighbourhood is lost.
fn personalized_pagerank(walked: &Walked, restart: &[f64]) -> Vec<f64> {
    let n = walked.nodes.len();
    let mut rank: Vec<f64> = (0..n)
        .map(|at| restart.get(at).copied().unwrap_or(0.0))
        .collect();
    let mut next = vec![0.0; n];
    let share = |rank: &[f64], at: usize| {
        let degree = walked.nodes[at].degree;
        if degree == 0 {
            0.0
        } else {
            rank[at] / f64::from(degree)
        }
    };
    for _ in 0..ITERATIONS {
        for (at, value) in next.iter_mut().enumerate() {
            *value = RESTART * restart.get(at).copied().unwrap_or(0.0);
        }
        for &(from, to) in &walked.edges {
            next[to] += (1.0 - RESTART) * share(&rank, from);
            if !walked.nodes[to].expanded {
                next[from] += (1.0 - RESTART) * share(&rank, to);
            }
        }
        std::mem::swap(&mut rank, &mut next);
    }
    rank
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    /// An undirected test graph; label `1` is the target.
    struct Graph {
        adjacency: BTreeMap<u32, Vec<u32>>,
        target: BTreeSet<u32>,
        reads: u32,
    }

    impl Graph {
        fn new(edges: &[(u32, u32)], target: &[u32]) -> Self {
            let mut adjacency: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            for &(a, b) in edges {
                adjacency.entry(a).or_default().push(b);
                adjacency.entry(b).or_default().push(a);
            }
            Self {
                adjacency,
                target: target.iter().copied().collect(),
                reads: 0,
            }
        }
    }

    impl Neighborhood for Graph {
        type Error = ();

        fn neighbors(
            &mut self,
            vertex: u32,
            cap: u32,
            out: &mut Vec<u32>,
        ) -> Result<Option<u32>, ()> {
            let Some(list) = self.adjacency.get(&vertex) else {
                return Ok(None);
            };
            let take = list.len().min(cap as usize);
            self.reads += take as u32;
            out.extend_from_slice(&list[..take]);
            Ok(Some(list.len() as u32))
        }

        fn degree(&mut self, vertex: u32) -> Result<Option<u32>, ()> {
            Ok(self.adjacency.get(&vertex).map(|list| list.len() as u32))
        }

        fn has_target_label(&mut self, vertex: u32) -> bool {
            self.target.contains(&vertex)
        }
    }

    fn hit(local_vertex_id: u32, score: f64) -> ExpandHit {
        ExpandHit {
            local_vertex_id,
            score,
        }
    }

    /// Exact PPR on the whole graph by dense iteration, for comparison.
    fn dense_ppr(graph: &Graph, seeds: &[(u32, f64)], iterations: u32) -> BTreeMap<u32, f64> {
        let total: f64 = seeds.iter().map(|s| s.1).sum();
        let restart: BTreeMap<u32, f64> = seeds.iter().map(|&(v, w)| (v, w / total)).collect();
        let mut rank = restart.clone();
        for _ in 0..iterations {
            let mut next: BTreeMap<u32, f64> =
                restart.iter().map(|(&v, &w)| (v, RESTART * w)).collect();
            for (&v, list) in &graph.adjacency {
                let r = rank.get(&v).copied().unwrap_or(0.0);
                for &u in list {
                    *next.entry(u).or_default() +=
                        (1.0 - RESTART) * r / f64::from(u32::try_from(list.len()).unwrap());
                }
            }
            rank = next;
        }
        rank
    }

    #[test]
    fn a_vertex_two_hops_away_through_two_seeds_outranks_one_reached_once() {
        // Seeds 1 and 2 are authors; papers 10 and 11. 10 is written by both, 11 by one.
        let mut graph = Graph::new(&[(1, 10), (2, 10), (2, 11), (3, 11)], &[10, 11]);
        let result = expand(&[hit(1, 1.0), hit(2, 1.0)], ExpandHops::One, &mut graph).unwrap();
        let ranks: BTreeMap<u32, f64> = result
            .candidates
            .iter()
            .map(|c| (c.local_vertex_id, c.pagerank))
            .collect();
        assert!(ranks[&10] > ranks[&11]);
        assert!(result.candidates.iter().all(|c| c.adjacent));
        assert!(!result.truncated);
    }

    #[test]
    fn the_walk_matches_whole_graph_pagerank_when_the_neighbourhood_is_the_graph() {
        // A path 1-2-3: two hops from 1 cover it, so the bounded walk is the exact one.
        let edges = [(1, 2), (2, 3), (1, 4)];
        let mut graph = Graph::new(&edges, &[1, 2, 3, 4]);
        let result = expand(&[hit(1, 1.0)], ExpandHops::Two, &mut graph).unwrap();
        let exact = dense_ppr(&graph, &[(1, 1.0)], ITERATIONS);
        for candidate in &result.candidates {
            let want = exact
                .get(&candidate.local_vertex_id)
                .copied()
                .unwrap_or(0.0);
            assert!(
                (candidate.pagerank - want).abs() < 1e-12,
                "vertex {}: {} vs {want}",
                candidate.local_vertex_id,
                candidate.pagerank
            );
        }
    }

    #[test]
    fn only_vertices_of_the_target_label_come_back_with_unreached_hits() {
        let mut graph = Graph::new(&[(1, 10), (1, 20)], &[10, 30]);
        // 30 is a hit of the target label the walk never reaches.
        let result = expand(&[hit(1, 1.0), hit(30, 0.5)], ExpandHops::One, &mut graph).unwrap();
        let ids: BTreeSet<u32> = result
            .candidates
            .iter()
            .map(|c| c.local_vertex_id)
            .collect();
        assert_eq!(ids, BTreeSet::from([10, 30]));
        let thirty = result
            .candidates
            .iter()
            .find(|c| c.local_vertex_id == 30)
            .unwrap();
        assert_eq!(thirty.hit_score, 0.5);
    }

    #[test]
    fn a_hub_is_read_only_up_to_the_cap_and_the_walk_within_the_budget() {
        // Seed 1 neighbours a hub 2 with many leaves.
        let mut edges = vec![(1, 2)];
        let leaves = EDGE_BUDGET + 1_000;
        for leaf in 0..leaves {
            edges.push((2, 1_000 + leaf));
        }
        let mut graph = Graph::new(&edges, &[]);
        let result = expand(&[hit(1, 1.0)], ExpandHops::Two, &mut graph).unwrap();
        assert!(graph.reads <= 1 + NEIGHBOR_CAP);
        assert!(result.candidates.is_empty());
        assert!(!result.truncated, "the cap alone does not truncate");
    }

    #[test]
    fn the_budget_stops_the_second_hop_and_says_so() {
        // Seed 1 neighbours many vertices that each have many neighbours.
        let mut edges = Vec::new();
        for middle in 0..200u32 {
            edges.push((1, 10_000 + middle));
            for leaf in 0..250u32 {
                edges.push((10_000 + middle, 1_000_000 + middle * 1_000 + leaf));
            }
        }
        let mut graph = Graph::new(&edges, &[]);
        let result = expand(&[hit(1, 1.0)], ExpandHops::Two, &mut graph).unwrap();
        assert!(graph.reads <= EDGE_BUDGET);
        assert!(result.truncated);
    }

    #[test]
    fn hits_without_a_positive_score_do_not_seed() {
        let mut graph = Graph::new(&[(1, 10), (2, 11)], &[10, 11]);
        let result = expand(&[hit(1, 1.0), hit(2, 0.0)], ExpandHops::One, &mut graph).unwrap();
        let eleven = result.candidates.iter().find(|c| c.local_vertex_id == 11);
        assert!(
            eleven.is_none(),
            "vertex 2 did not seed, so 11 was not reached"
        );
    }
}
