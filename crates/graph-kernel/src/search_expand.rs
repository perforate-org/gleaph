//! `SEARCH … EXPAND TO` (ADR 0156): the walk a graph shard runs from a search's hits.
//!
//! The Router sends a shard the hits it owns, best first, with their fused scores. The shard
//! seeds a personalized page rank with the first [`EXPAND_SEEDS`] of them, approximates it by
//! forward push (Andersen, Chung and Lang 2006) under an edge budget, and returns the vertices of
//! the target label the push reached, each with its page rank estimate and whether it neighbours
//! a seed. The Router scores those features; nothing here knows the weights.
//!
//! A vertex pushes while its residual mass exceeds [`PUSH_EPSILON`] times its degree, so the
//! edges one walk reads are bounded by about `1 / (PUSH_EPSILON · RESTART)` whatever the graph's
//! size. The offline measurement in glev `experiments/graph_rag/stark-bounded.md` found push with
//! `1e-5` as good as whole-graph page rank on a biomedical and a citation graph, reading about
//! 25,000 edges per query on both; `1e-4` read a tenth and lost up to 2.8 MRR on the citation
//! graph.
use std::collections::HashMap;

use candid::CandidType;
use serde::{Deserialize, Serialize};

/// How many of the best hits seed the walk; the rest are scored but do not seed.
pub const EXPAND_SEEDS: usize = 20;
/// The most hits one request carries.
pub const MAX_HITS: usize = 4_096;
/// The most neighbours read of one vertex. A hub's edges past it are not read.
pub const NEIGHBOR_CAP: u32 = 256;
/// The most edges read for one walk, over every vertex pushed from.
pub const EDGE_BUDGET: u32 = 65_536;
/// A vertex pushes while its residual exceeds this times its degree.
pub const PUSH_EPSILON: f64 = 1e-5;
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
    /// How far from a seed a vertex may push; `None` leaves the reach to the push threshold and
    /// the edge budget.
    pub hops: Option<ExpandHops>,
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

impl ExpandHops {
    /// The number of hops.
    #[must_use]
    pub const fn count(self) -> u8 {
        match self {
            Self::One => 1,
            Self::Two => 2,
        }
    }
}

/// One vertex the push touched.
struct Node {
    vertex: u32,
    /// Its whole degree; `0` for a vertex that is gone, which then neither sends nor keeps mass.
    degree: u32,
    /// The fewest hops from a seed.
    hop: u8,
    /// Its neighbours as node indexes once read.
    neighbors: Option<Vec<usize>>,
    /// The page rank mass settled on it by its pushes.
    pagerank: f64,
    /// The mass it holds that it has not pushed on.
    residual: f64,
    queued: bool,
}

/// The push's state: the vertices touched and the edges left to read.
struct Push<'g, N> {
    graph: &'g mut N,
    nodes: Vec<Node>,
    index: HashMap<u32, usize>,
    budget: u32,
    truncated: bool,
    scratch: Vec<u32>,
}

impl<N: Neighborhood> Push<'_, N> {
    /// The node of `vertex`, reading its degree when first touched.
    fn node(&mut self, vertex: u32, hop: u8) -> Result<usize, N::Error> {
        if let Some(&at) = self.index.get(&vertex) {
            let node = &mut self.nodes[at];
            node.hop = node.hop.min(hop);
            return Ok(at);
        }
        let degree = self.graph.degree(vertex)?.unwrap_or(0);
        let at = self.nodes.len();
        self.nodes.push(Node {
            vertex,
            degree,
            hop,
            neighbors: None,
            pagerank: 0.0,
            residual: 0.0,
            queued: false,
        });
        self.index.insert(vertex, at);
        Ok(at)
    }

    /// Reads `at`'s neighbours once, at most [`NEIGHBOR_CAP`] and within the budget; `false` when
    /// the budget is spent.
    fn read_neighbors(&mut self, at: usize) -> Result<bool, N::Error> {
        if self.nodes[at].neighbors.is_some() {
            return Ok(true);
        }
        if self.budget == 0 {
            self.truncated = true;
            return Ok(false);
        }
        let cap = NEIGHBOR_CAP.min(self.budget);
        self.scratch.clear();
        let vertex = self.nodes[at].vertex;
        let degree = self.graph.neighbors(vertex, cap, &mut self.scratch)?;
        let read = u32::try_from(self.scratch.len()).unwrap_or(u32::MAX);
        self.truncated |= read == cap && cap < NEIGHBOR_CAP && degree.is_some_and(|d| d > cap);
        self.budget = self.budget.saturating_sub(read);
        let hop = self.nodes[at].hop.saturating_add(1);
        let scratch = std::mem::take(&mut self.scratch);
        let mut neighbors = Vec::with_capacity(scratch.len());
        for &neighbor in &scratch {
            neighbors.push(self.node(neighbor, hop)?);
        }
        self.scratch = scratch;
        self.nodes[at].degree = degree.unwrap_or(0);
        self.nodes[at].neighbors = Some(neighbors);
        Ok(true)
    }

    fn wants_push(&self, at: usize) -> bool {
        let node = &self.nodes[at];
        node.degree > 0 && node.residual > PUSH_EPSILON * f64::from(node.degree)
    }
}

/// Pushes from `hits` and returns the reached vertices of the target label.
///
/// # Errors
///
/// The first error `graph` returns.
pub fn expand<N: Neighborhood>(
    hits: &[ExpandHit],
    hops: Option<ExpandHops>,
    graph: &mut N,
) -> Result<SearchExpandResult, N::Error> {
    let mut push = Push {
        graph,
        nodes: Vec::new(),
        index: HashMap::new(),
        budget: EDGE_BUDGET,
        truncated: false,
        scratch: Vec::new(),
    };

    // Seeds: the best hits with a positive score, weighted by it.
    let seeds: Vec<&ExpandHit> = hits
        .iter()
        .filter(|hit| hit.score.is_finite() && hit.score > 0.0)
        .take(EXPAND_SEEDS)
        .collect();
    let total: f64 = seeds.iter().map(|hit| hit.score).sum();
    let mut seed_nodes = Vec::with_capacity(seeds.len());
    for hit in &seeds {
        let at = push.node(hit.local_vertex_id, 0)?;
        push.nodes[at].residual += hit.score / total;
        seed_nodes.push(at);
    }
    // Every seed's neighbours are read, so adjacency is known whatever the push does.
    let mut adjacent: Vec<bool> = Vec::new();
    for &at in &seed_nodes {
        if push.read_neighbors(at)? {
            for &to in push.nodes[at].neighbors.as_deref().unwrap_or_default() {
                if adjacent.len() <= to {
                    adjacent.resize(to + 1, false);
                }
                adjacent[to] = true;
            }
        }
    }

    let max_hop = hops.map(ExpandHops::count);
    let mut queue: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    for &at in &seed_nodes {
        if push.wants_push(at) && !push.nodes[at].queued {
            push.nodes[at].queued = true;
            queue.push_back(at);
        }
    }
    while let Some(at) = queue.pop_front() {
        push.nodes[at].queued = false;
        if max_hop.is_some_and(|max| push.nodes[at].hop >= max) || !push.wants_push(at) {
            continue;
        }
        if !push.read_neighbors(at)? {
            break;
        }
        let node = &mut push.nodes[at];
        let residual = std::mem::take(&mut node.residual);
        node.pagerank += RESTART * residual;
        let share = (1.0 - RESTART) * residual / f64::from(node.degree);
        let neighbors = node.neighbors.take().unwrap_or_default();
        for &to in &neighbors {
            push.nodes[to].residual += share;
            if !push.nodes[to].queued && push.wants_push(to) {
                push.nodes[to].queued = true;
                queue.push_back(to);
            }
        }
        push.nodes[at].neighbors = Some(neighbors);
    }

    let truncated = push.truncated;
    Ok(collect_candidates(
        hits,
        &push.nodes,
        &adjacent,
        push.graph,
        truncated,
    ))
}

/// The touched vertices of the target label by descending page rank, then the hits the push did
/// not reach, at most [`MAX_CANDIDATES`] in all.
fn collect_candidates<N: Neighborhood>(
    hits: &[ExpandHit],
    nodes: &[Node],
    adjacent: &[bool],
    graph: &mut N,
    mut truncated: bool,
) -> SearchExpandResult {
    let hit_scores: HashMap<u32, f64> = hits
        .iter()
        .map(|hit| (hit.local_vertex_id, hit.score))
        .collect();
    let is_adjacent = |at: usize| adjacent.get(at).copied().unwrap_or(false);
    // The settled mass plus what one more push would settle: still a lower bound on the vertex's
    // page rank, and it gives the vertices at the hop limit, which never push, their share.
    let estimate: Vec<f64> = nodes
        .iter()
        .map(|node| node.pagerank + RESTART * node.residual)
        .collect();
    let mut order: Vec<usize> = (0..nodes.len())
        .filter(|&at| {
            estimate[at] > 0.0 || is_adjacent(at) || hit_scores.contains_key(&nodes[at].vertex)
        })
        .collect();
    order.sort_by(|&a, &b| {
        estimate[b]
            .total_cmp(&estimate[a])
            .then(nodes[a].vertex.cmp(&nodes[b].vertex))
    });
    let mut candidates = Vec::new();
    let mut returned = std::collections::HashSet::new();
    for at in order {
        let node = &nodes[at];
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
            pagerank: estimate[at],
            adjacent: is_adjacent(at),
        });
    }
    // Hits the push did not reach still compete on their own score.
    for hit in hits {
        if candidates.len() == MAX_CANDIDATES {
            truncated = true;
            break;
        }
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
    SearchExpandResult {
        candidates,
        truncated,
    }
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
        let result = expand(
            &[hit(1, 1.0), hit(2, 1.0)],
            Some(ExpandHops::One),
            &mut graph,
        )
        .unwrap();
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
    fn the_push_approximates_whole_graph_pagerank_within_its_threshold() {
        // A small graph with a cycle and a tail; the push leaves at most epsilon times the degree
        // unpushed at each vertex, so its estimate is within a small multiple of that.
        let edges = [(1, 2), (2, 3), (3, 1), (3, 4), (4, 5), (1, 6)];
        let mut graph = Graph::new(&edges, &[1, 2, 3, 4, 5, 6]);
        let result = expand(&[hit(1, 2.0), hit(4, 1.0)], None, &mut graph).unwrap();
        let exact = dense_ppr(&graph, &[(1, 2.0), (4, 1.0)], 200);
        assert_eq!(result.candidates.len(), 6);
        for candidate in &result.candidates {
            let want = exact
                .get(&candidate.local_vertex_id)
                .copied()
                .unwrap_or(0.0);
            assert!(
                candidate.pagerank <= want + 1e-12 && want - candidate.pagerank < 1e-3,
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
        let result = expand(
            &[hit(1, 1.0), hit(30, 0.5)],
            Some(ExpandHops::One),
            &mut graph,
        )
        .unwrap();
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
        let result = expand(&[hit(1, 1.0)], None, &mut graph).unwrap();
        // The seed's edge, the hub's first NEIGHBOR_CAP leaves, and each leaf's edge back.
        assert!(graph.reads <= 1 + 2 * NEIGHBOR_CAP);
        assert!(result.candidates.is_empty());
        assert!(!result.truncated, "the cap alone does not truncate");
    }

    #[test]
    fn the_budget_stops_the_push_and_says_so() {
        // Seed 1 neighbours many vertices that each have many neighbours.
        let mut edges = Vec::new();
        for middle in 0..200u32 {
            edges.push((1, 10_000 + middle));
            for leaf in 0..250u32 {
                edges.push((10_000 + middle, 1_000_000 + middle * 1_000 + leaf));
            }
        }
        let mut graph = Graph::new(&edges, &[]);
        let result = expand(&[hit(1, 1.0)], None, &mut graph).unwrap();
        assert!(graph.reads <= EDGE_BUDGET);
        assert!(result.truncated);
    }

    #[test]
    fn hits_without_a_positive_score_do_not_seed() {
        let mut graph = Graph::new(&[(1, 10), (2, 11)], &[10, 11]);
        let result = expand(
            &[hit(1, 1.0), hit(2, 0.0)],
            Some(ExpandHops::One),
            &mut graph,
        )
        .unwrap();
        let eleven = result.candidates.iter().find(|c| c.local_vertex_id == 11);
        assert!(
            eleven.is_none(),
            "vertex 2 did not seed, so 11 was not reached"
        );
    }

    #[test]
    fn hops_stop_the_push_at_that_distance() {
        // A path 1-2-3-4: with one hop only the seed pushes, so 3 gets no mass.
        let pagerank = |hops| {
            let mut graph = Graph::new(&[(1, 2), (2, 3), (3, 4)], &[2, 3, 4]);
            expand(&[hit(1, 1.0)], hops, &mut graph)
                .unwrap()
                .candidates
                .iter()
                .map(|c| (c.local_vertex_id, c.pagerank))
                .collect::<BTreeMap<u32, f64>>()
        };
        let one = pagerank(Some(ExpandHops::One));
        assert!(one[&2] > 0.0);
        assert!(!one.contains_key(&3));
        let two = pagerank(Some(ExpandHops::Two));
        assert!(two[&3] > 0.0);
        assert!(!two.contains_key(&4));
        assert!(pagerank(None)[&4] > 0.0);
    }

    #[test]
    fn the_push_reads_a_bounded_number_of_edges_on_a_large_graph() {
        // A ring lattice of 200,000 vertices, degree 8: the push stops long before the budget.
        let n = 200_000u32;
        let mut edges = Vec::new();
        for v in 0..n {
            for k in 1..=4u32 {
                edges.push((v, (v + k * 97) % n));
            }
        }
        let mut graph = Graph::new(&edges, &[]);
        let result = expand(&[hit(0, 1.0)], None, &mut graph).unwrap();
        assert!(!result.truncated);
        assert!(graph.reads < EDGE_BUDGET, "read {}", graph.reads);
    }
}
