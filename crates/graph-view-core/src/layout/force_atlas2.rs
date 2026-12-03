//! `ForceAtlas2` layout (§15.1).
//!
//! The primary dynamic graph layout. The public API wraps the implementation
//! behind [`ForceAtlas2`] rather than exposing raw settings, keeping the layout
//! implementation replaceable.
//!
//! This is a self-contained implementation of the `ForceAtlas2` force model
//! (repulsion, attraction, gravity) with FA2 local speed adaptation plus two
//! settling extensions the reference lacks because Gephi runs a fixed
//! iteration count while this engine must report `Settled`:
//!
//! - a displacement dead-band (nodes below [`DISPLACEMENT_EPSILON`] rest for
//!   the iteration), and
//! - a global cooling schedule ([`COOLING_FACTOR`] decay per iteration,
//!   reset on rebuild), which guarantees termination even around stiff
//!   equilibria where local adaptation alone cannot damp coherent jitter.
//!
//! Pairwise forces saturate at [`MIN_DISTANCE`]: magnitudes use the floored
//! distance while directions stay true, so overlapped nodes push apart at
//! bounded strength instead of exploding (`1/d²`) or going weightless.
//!
//! Repulsion runs on one of two paths, selected by node count: an exact
//! radius-cutoff spatial grid (nodes beyond the radius do not interact; the
//! default), or a Barnes-Hut quadtree approximating all-pairs long-range
//! repulsion in O(N·log N) — opt-in via [`ForceAtlas2::with_barnes_hut_threshold`]
//! because it only wins on densely clustered topologies (§37). Both paths
//! apply FA2 degree mass (degree + 1).
//!
//! Execution model: whether repulsion runs Barnes-Hut or the exact cutoff
//! grid is decided adaptively from measured work ([`AUTO_BH_ENGAGE`]); a
//! fixed activation point can be forced through
//! [`ForceAtlas2::with_barnes_hut_threshold`]. Barnes-Hut descents, the
//! movement pass, and attraction are data-parallel per node (rayon) at or
//! above [`PAR_MIN_NODES`]; below it, serial drivers run the same physics
//! with cheaper scheduling. The cutoff path always takes the serial pair
//! walk: it shares one distance evaluation between both endpoints and beats
//! per-node single-sided scans at every measured density (§37). Wasm-family
//! builds (browser, WASI) link no rayon at all and always take the serial
//! drivers. Parallel workers never share accumulators — Barnes-Hut resolves
//! one root descent per node with thread-local stacks — and attraction
//! gathers each node's incident pulls through a CSR adjacency refreshed
//! whenever the projection's topology revision changes. A qualifying pair's
//! arithmetic may be evaluated twice under rayon (once per endpoint); that
//! buys race-free parallel writes without per-thread force buffers or
//! atomics.
//!
//! Numerical note: the force model computes through [`f32::algebraic_*`]
//! arithmetic (see the component-wise helpers below), which permits
//! reassociation, FMA contraction, and reciprocal-multiply. Results are not
//! bit-reproducible across runs (parallel workers also reduce forces in
//! nondeterministic order), compiler versions, or platforms; that is
//! acceptable here because this is an animated simulation whose tests assert
//! convergence, never exact coordinates. The algebraic helpers must stay out
//! of hit-testing, paint geometry, and viewport math, where epsilon
//! comparisons rely on stable operation-by-operation precision.

use glam::Vec2;
#[cfg(not(target_family = "wasm"))]
use rayon::prelude::*;

use super::graph::{Adjacency, LayoutGraph, LayoutIndex, LayoutState};
use super::{LayoutBudget, LayoutDelta, LayoutEngine, LayoutProgress, LayoutSync};

/// Maximum per-iteration displacement (world units) a node may move. The FA2
/// reference has no such cap and relies purely on its speed formula; ours
/// bounds the damage while mass-weighted repulsion is still violent early on
/// (a degree-256 hub carries mass 257 and slams crowded neighbors hard).
/// Sized so early spread/collapse phases progress in visible strides without
/// letting saturated nodes teleport through each other every iteration.
const MAX_STEP: f32 = 4.0;
/// Per-iteration decay of the global cooling factor. FA2's local speed
/// adaptation cannot damp coherent high-force oscillation (its convergence
/// factor saturates whenever forces are large), so layouts around stiff,
/// densely packed equilibria would jitter above the rest threshold forever.
/// A global cooling schedule — the standard settling companion elsewhere
/// (d3's alpha decay, `OpenOrd` annealing) — multiplies every movement and
/// guarantees termination within ~`COOLING_FACTOR` decades of iterations.
/// [`LayoutEngine::rebuild`] resets it, so topology changes get fresh energy.
const COOLING_FACTOR: f32 = 0.995;
/// Distance floor for pairwise forces: below one world unit, pairs interact
/// as if exactly one unit apart. Repulsion magnitude `s·mi·mj/d²` otherwise
/// diverges at touching distance, slamming dense clusters into a capped-
/// speed chaos of clamp-floor impulses that never settles. The floor
/// saturates the MAGNITUDE only (`s·mi·mj / MIN_DISTANCE²` applied along
/// the true separation direction): flooring the distance inside the
/// delta-scaled impulse would make overlapped pairs weightless instead.
const MIN_DISTANCE: f32 = 1.0;
/// Desired displacement below which a node rests for the iteration. FA2 has
/// no intrinsic decay, so residual force noise around an equilibrium keeps
/// every node micro-jittering forever; Gephi sidesteps this by running a
/// fixed iteration count, we must report `Settled`. Sized at a tenth of a
/// world unit — imperceptible at any reasonable viewport scale — and safely
/// above the measured equilibrium jitter band (~0.011–0.017), which would
/// otherwise straddle a smaller threshold and flicker on/off forever.
const DISPLACEMENT_EPSILON: f32 = 0.1;
/// Node count at or above which force phases run on rayon workers instead of
/// identical serial drivers over the same per-node kernels. Measured crossover
/// (`layout_bench`): at ≤2500 nodes the per-pass thread wake/join cost dominates
/// the iteration work itself — hub/256 went 167 µs → 1.60 ms and grid/20x20
/// 210 µs → 1.57 ms when unconditionally parallel — while ≥4096 nodes win on
/// favorable topologies (hub/4096 38.8 ms → 11.9 ms, `grid_bh/100x100` 32.8 ms
/// → 11.3 ms). Like `bh_threshold`, this is a node-count proxy whose outcome
/// topology modulates (sparse uniform grids gain least); a finer activation
/// policy stays deferred (§37). Scheduling differs only — physics does not.
/// Irrelevant on wasm targets, where rayon is not linked and every size is
/// serial.
const PAR_MIN_NODES: usize = 4096;

/// Whether rayon workers exist on this target: every wasm-family target
/// lacks OS worker threads and the dependency is not even linked there.
/// (`target_family = "wasm"` also covers a future wasm64, which an arch
/// check would miss.)
const RAYON_AVAILABLE: bool = cfg!(not(target_family = "wasm"));

/// Measured work ratio at which the exact cutoff grid hands repulsion to
/// Barnes-Hut. The ratio is `candidate_pairs / (n * log2(n))`, counted while
/// the pair walk enumerates cell-adjacent candidates — the enumeration the
/// cutoff path actually pays for. Calibration (`layout_bench`, same run):
/// grid/100x100 ~0.6, hub/256 ~3.4, random/5000 ~3.3 and hub/1024 ~11 all
/// keep cutoff and measure faster with it; hub/4096 ~36 flips to Barnes-Hut
/// and drops from ~14 ms to ~10.4 ms per step. The threshold sits between
/// the last cutoff-favoring and first BH-favoring measurement, rounded to a
/// round decade.
const AUTO_BH_ENGAGE: f32 = 20.0;

/// Pair-load ratio above which the parallel per-node scan pays for its
/// doubled candidate evaluations; below it the serial pair walk wins because
/// shared distance evaluations dominate when neighborhoods are thin.
/// Calibration: random/5000 (~3.3) keeps its measured parallel win;
/// grid/100x100 (~0.6) returns to its serial baseline instead of regressing
/// ~1.4x (§37).
const AUTO_BH_PARALLEL_FLOOR: f32 = 2.0;

/// Component-wise [`f32::algebraic_add`].
#[inline]
fn algebraic_add(a: Vec2, b: Vec2) -> Vec2 {
    Vec2::new(a.x.algebraic_add(b.x), a.y.algebraic_add(b.y))
}

/// Component-wise [`f32::algebraic_sub`].
#[inline]
fn algebraic_sub(a: Vec2, b: Vec2) -> Vec2 {
    Vec2::new(a.x.algebraic_sub(b.x), a.y.algebraic_sub(b.y))
}

/// Scalar [`f32::algebraic_mul`] applied to both components.
#[inline]
fn algebraic_mul_scalar(v: Vec2, s: f32) -> Vec2 {
    Vec2::new(v.x.algebraic_mul(s), v.y.algebraic_mul(s))
}

/// Packs a cell coordinate into one sortable key. Negative components wrap to
/// a fixed order via `as u32`; only injectivity matters, not numeric order.
fn cell_key(cx: i32, cy: i32) -> u64 {
    (u64::from(cx as u32) << 32) | u64::from(cy as u32)
}

/// Neighbor offsets that visit each adjacent cell pair exactly once: together
/// with their negations they cover all eight Moore directions.
const FORWARD_STENCIL: [(i32, i32); 4] = [(1, 0), (1, 1), (0, 1), (1, -1)];

/// A uniform spatial hash over node positions, rebuilt every iteration into
/// reused flat buffers. Nodes are grouped by grid cell into one contiguous
/// `entries` array (`offsets` is its per-cell index), so pair enumeration
/// walks memory sequentially instead of chasing per-cell heap vectors and
/// hashing every candidate lookup.
///
/// With `cell_size == repulsion_radius`, only cells that are adjacent or equal
/// can hold a pair within the radius. Each such pair is visited exactly once:
/// intra-cell pairs directly, cross-cell pairs through [`FORWARD_STENCIL`].
#[derive(Debug, Clone, Default)]
struct RepulsionGrid {
    /// Grid pitch; equals the repulsion radius.
    cell_size: f32,
    /// Unique packed cell coordinates, sorted ascending.
    cells: Vec<u64>,
    /// Per-cell start offset into `entries`, plus one end sentinel.
    offsets: Vec<u32>,
    /// Node indices grouped by cell.
    entries: Vec<u32>,
    /// Scratch reused across rebuilds; empty between calls.
    scratch: Vec<(u64, u32)>,
}

impl RepulsionGrid {
    fn new(cell_size: f32) -> Self {
        Self {
            cell_size,
            cells: Vec::new(),
            offsets: Vec::new(),
            entries: Vec::new(),
            scratch: Vec::new(),
        }
    }

    /// Regroup `positions` by grid cell, reusing all buffers. The pitch tracks
    /// `radius` so the neighborhood scan stays 3×3 regardless of settings.
    fn rebuild(&mut self, positions: &[Vec2], radius: f32) {
        self.cell_size = radius;
        let cs = self.cell_size;
        self.scratch.clear();
        self.cells.clear();
        self.offsets.clear();
        self.entries.clear();
        for (i, p) in positions.iter().enumerate() {
            let key = cell_key((p.x / cs).floor() as i32, (p.y / cs).floor() as i32);
            self.scratch.push((key, i as u32));
        }
        self.scratch.sort_unstable();
        for si in 0..self.scratch.len() {
            let (key, i) = self.scratch[si];
            if self.cells.last() != Some(&key) {
                self.cells.push(key);
                self.offsets.push(self.entries.len() as u32);
            }
            self.entries.push(i);
        }
        self.offsets.push(self.entries.len() as u32);
    }

    /// Entry range of the cell at `(cx, cy)`; empty if unoccupied.
    fn cell_entries(&self, cx: i32, cy: i32) -> core::ops::Range<usize> {
        let key = cell_key(cx, cy);
        let lo = self.cells.partition_point(|&k| k < key);
        let hi = self.cells.partition_point(|&k| k <= key);
        self.offsets[lo] as usize..self.offsets[hi] as usize
    }

    /// Visit every unordered pair of nodes whose cells are adjacent or equal,
    /// applying `visit` once per pair. The serial repulsion driver: pairs share
    /// one distance evaluation between both endpoints and cells are walked
    /// sequentially, which measures ~3x faster than per-node neighborhood
    /// scans below [`PAR_MIN_NODES`]. The parallel driver uses
    /// [`Self::accumulate_node`] instead because shared accumulators cannot be
    /// written from many threads.
    fn for_each_pair(&self, visit: &mut impl FnMut(usize, usize)) {
        for ci in 0..self.cells.len() {
            let cx = (self.cells[ci] >> 32) as u32 as i32;
            let cy = self.cells[ci] as u32 as i32;
            let range = self.offsets[ci] as usize..self.offsets[ci + 1] as usize;

            for ai in range.clone() {
                for bi in ai + 1..range.end {
                    visit(self.entries[ai] as usize, self.entries[bi] as usize);
                }
            }

            for (dx, dy) in FORWARD_STENCIL {
                let neighbor = self.cell_entries(cx + dx, cy + dy);
                for ai in range.clone() {
                    for bi in neighbor.clone() {
                        visit(self.entries[ai] as usize, self.entries[bi] as usize);
                    }
                }
            }
        }
    }

    /// Accumulate the repulsion received by node `i` alone, scanning only the
    /// cells adjacent to — and including — `i`'s own cell. Single-sided mirror
    /// of [`Self::for_each_pair`]: exactly the same neighbor pairs contribute
    /// with the same saturated-magnitude impulse, but each worker touches only
    /// its own accumulator, so the parallel pass needs no races at the cost of
    /// evaluating each qualifying pair twice (once per endpoint). Selected
    /// only when neighborhoods carry enough work to amortize the doubled
    /// evaluations ([`AUTO_BH_PARALLEL_FLOOR`]); otherwise the pair walk
    /// drives. Native-only: wasm embeds always take the pair walk.
    #[cfg(not(target_family = "wasm"))]
    fn accumulate_node(
        &self,
        i: usize,
        positions: &[Vec2],
        masses: &[f32],
        scaling: f32,
        radius: f32,
    ) -> Vec2 {
        let p = positions[i];
        let cx = (p.x / self.cell_size).floor() as i32;
        let cy = (p.y / self.cell_size).floor() as i32;
        let mut acc = Vec2::ZERO;
        for dy in -1..=1i32 {
            for dx in -1..=1i32 {
                let range = self.cell_entries(cx + dx, cy + dy);
                for entry in &self.entries[range] {
                    let j = *entry as usize;
                    if j == i {
                        continue;
                    }
                    // Force on `i` points away from `j`, matching the pair
                    // walk's `i`-side accumulation.
                    let delta = algebraic_sub(positions[i], positions[j]);
                    let dist = delta.length();
                    if dist == 0.0 || dist > radius {
                        continue;
                    }
                    let eff = dist.max(MIN_DISTANCE);
                    let strength = scaling
                        .algebraic_mul(masses[i])
                        .algebraic_mul(masses[j])
                        .algebraic_div(eff.algebraic_mul(eff));
                    acc = algebraic_add(acc, algebraic_mul_scalar(delta, strength / dist));
                }
            }
        }
        acc
    }

    /// Candidate pairs [`Self::for_each_pair`] would visit: within-cell
    /// combinations plus forward-stencil cross-cell products. Exact
    /// enumeration-cost sensor computable from the grid alone, without
    /// touching node coordinates — this is what feeds the adaptive policy.
    fn candidate_pairs(&self) -> u64 {
        let mut total = 0u64;
        for ci in 0..self.cells.len() {
            let occ = u64::from(self.offsets[ci + 1] - self.offsets[ci]);
            total += occ * (occ.saturating_sub(1)) / 2;
            let cx = (self.cells[ci] >> 32) as u32 as i32;
            let cy = self.cells[ci] as u32 as i32;
            for (dx, dy) in FORWARD_STENCIL {
                let neighbor = self.cell_entries(cx + dx, cy + dy);
                total += occ * (neighbor.end - neighbor.start) as u64;
            }
        }
        total
    }
}

/// Sentinel for absent quadrant children and empty point chains.
const NO_INDEX: u32 = u32::MAX;

/// One cell of the Barnes-Hut quadtree.
#[derive(Debug, Clone)]
struct BhCell {
    /// Cell center and half side length.
    x: f32,
    y: f32,
    half: f32,
    /// Quadrant child cells (`NO_INDEX` = no child there yet). A cell is a
    /// leaf exactly while all four are absent.
    children: [u32; 4],
    /// Head of this leaf's node chain (`NO_INDEX` = empty leaf).
    head: u32,
    /// Aggregated subtree center of mass; valid after [`BhTree::aggregate`].
    com: Vec2,
    /// Aggregated subtree mass; valid after aggregate.
    mass: f32,
}

impl BhCell {
    fn new(x: f32, y: f32, half: f32) -> Self {
        Self {
            x,
            y,
            half,
            children: [NO_INDEX; 4],
            head: NO_INDEX,
            com: Vec2::ZERO,
            mass: 0.0,
        }
    }
}

/// Flat quadtree for Barnes-Hut repulsion over node positions. Rebuilt every
/// iteration while reusing its buffers. Nodes that coincide (or pile up past
/// the depth floor) stay as an exact chain inside one deepest cell, so those
/// interactions are enumerated precisely instead of being merged away.
///
/// Children always carry higher arena indices than their parent because cells
/// are only ever appended during insertion; aggregation therefore works as a
/// single reverse index pass without an explicit post-order traversal.
#[derive(Debug, Clone, Default)]
struct BhTree {
    cells: Vec<BhCell>,
    /// Chain links indexed by node id (`next_same[node]` = next node sharing
    /// that node's bucket cell).
    next_same: Vec<u32>,
}

/// Quadrant of `p` relative to a cell center: bit 0 selects the +x half,
/// bit 1 the +y half.
fn quadrant(p: Vec2, cx: f32, cy: f32) -> usize {
    usize::from(p.x >= cx) | (usize::from(p.y >= cy) << 1)
}

impl BhTree {
    /// Rebuild the tree over `positions`, then aggregate subtree mass and
    /// center of mass bottom-up.
    fn build(&mut self, positions: &[Vec2], masses: &[f32]) {
        self.cells.clear();
        self.next_same.clear();
        self.next_same.resize(positions.len(), NO_INDEX);
        let Some(&first) = positions.first() else {
            return;
        };
        let mut min = first;
        let mut max = first;
        for p in &positions[1..] {
            min = min.min(*p);
            max = max.max(*p);
        }
        let center = algebraic_mul_scalar(algebraic_add(min, max), 0.5);
        let extent = algebraic_sub(max, min);
        let mut half = extent.x.max(extent.y) * 0.5;
        if half <= 0.0 || !half.is_finite() {
            half = 0.5;
        }
        // A sliver of growth keeps boundary points strictly inside their
        // quadrant tests even under float rounding at the outer edges.
        half *= 1.0001;
        self.cells.push(BhCell::new(center.x, center.y, half));

        for pi in 0..positions.len() {
            self.insert(pi, positions);
        }
        self.aggregate(positions, masses);
    }

    fn insert(&mut self, pi: usize, positions: &[Vec2]) {
        // Depth floor: below this cell size, distinct positions cannot be
        // separated reliably in f32 anyway, so pile them into one exact chain.
        const MIN_HALF: f32 = 1e-5;
        let p = positions[pi];
        let mut c = 0usize;
        let (mut cx, mut cy, mut half) = {
            let root = &self.cells[0];
            (root.x, root.y, root.half)
        };
        loop {
            if self.cells[c].head != NO_INDEX {
                if half <= MIN_HALF {
                    let head = self.cells[c].head;
                    self.next_same[pi] = head;
                    self.cells[c].head = pi as u32;
                    return;
                }
                // Occupied leaf: move its chain one level down so the held
                // nodes and the incoming point can separate by quadrant.
                let held = self.cells[c].head;
                self.cells[c].head = NO_INDEX;
                let hq = quadrant(positions[held as usize], cx, cy);
                let hc = self.child_leaf(c, hq, cx, cy, half);
                self.cells[hc].head = held;
            } else if self.cells[c].children == [NO_INDEX; 4] {
                // Empty leaf: place the incoming point here.
                self.cells[c].head = pi as u32;
                return;
            }
            let q = quadrant(p, cx, cy);
            c = self.child_leaf(c, q, cx, cy, half);
            half *= 0.5;
            cx += if q & 1 == 1 { half } else { -half };
            cy += if q & 2 == 2 { half } else { -half };
        }
    }

    /// Existing quadrant child or a freshly created empty leaf there.
    fn child_leaf(&mut self, parent: usize, q: usize, px: f32, py: f32, phalf: f32) -> usize {
        let existing = self.cells[parent].children[q];
        if existing != NO_INDEX {
            return existing as usize;
        }
        let chalf = phalf * 0.5;
        let x = px + if q & 1 == 1 { chalf } else { -chalf };
        let y = py + if q & 2 == 2 { chalf } else { -chalf };
        let id = self.cells.len() as u32;
        self.cells.push(BhCell::new(x, y, chalf));
        self.cells[parent].children[q] = id;
        id as usize
    }

    /// Bottom-up mass and center-of-mass aggregation. Reverse index order is
    /// sufficient because children always out-index their parent.
    fn aggregate(&mut self, positions: &[Vec2], masses: &[f32]) {
        for i in (0..self.cells.len()).rev() {
            let mut m = 0.0f32;
            let mut s = Vec2::ZERO;
            let mut p = self.cells[i].head;
            while p != NO_INDEX {
                let pm = masses[p as usize];
                m += pm;
                s = algebraic_add(s, algebraic_mul_scalar(positions[p as usize], pm));
                p = self.next_same[p as usize];
            }
            for &child in &self.cells[i].children {
                if child != NO_INDEX {
                    let cc = &self.cells[child as usize];
                    m += cc.mass;
                    s = algebraic_add(s, algebraic_mul_scalar(cc.com, cc.mass));
                }
            }
            let cell = &mut self.cells[i];
            cell.mass = m;
            cell.com = if m > 0.0 {
                algebraic_mul_scalar(s, 1.0f32.algebraic_div(m))
            } else {
                Vec2::ZERO
            };
        }
    }

    /// Approximate repulsion received by node `i`: walk the quadtree from the
    /// root with the θ opening criterion, merging a cell into its center of
    /// mass when `side / distance < theta`, otherwise opening its quadrants.
    /// Cells containing the query point always fail the criterion for theta ≤ 1
    /// and are resolved down to exact chains, so self-interaction never occurs.
    /// `stack` is caller-provided scratch so parallel workers never share
    /// traversal state.
    fn node_repulsion(
        &self,
        i: usize,
        positions: &[Vec2],
        masses: &[f32],
        theta: f32,
        scaling: f32,
        stack: &mut Vec<usize>,
    ) -> Vec2 {
        let mut acc = Vec2::ZERO;
        if self.cells.is_empty() {
            return acc;
        }
        stack.clear();
        stack.push(0);
        while let Some(c) = stack.pop() {
            let cell = &self.cells[c];
            if cell.mass <= 0.0 {
                continue;
            }
            // Leaves resolve exactly through their point chains.
            if cell.head != NO_INDEX {
                let mut p = cell.head;
                while p != NO_INDEX {
                    acc = algebraic_add(
                        acc,
                        self.pair_repulsion(i, p as usize, positions, masses, scaling),
                    );
                    p = self.next_same[p as usize];
                }
                continue;
            }
            let delta = algebraic_sub(cell.com, positions[i]);
            // No floor here: the opening criterion must see the true
            // distance so a cell containing the query node always fails
            // the theta test (its com lies within the cell).
            let dist = delta.length();
            let side = cell.half * 2.0;
            if side < theta * dist {
                // Far enough: merge the whole subtree into its center of
                // mass. The floor saturates the magnitude only; direction
                // and criterion keep the true distance, so overlapping
                // clusters still push apart instead of going weightless.
                let eff = dist.max(MIN_DISTANCE);
                let strength =
                    scaling.algebraic_mul(masses[i]).algebraic_mul(cell.mass) / (eff * eff);
                acc = algebraic_add(acc, algebraic_mul_scalar(delta, strength / dist));
            } else {
                for &child in &cell.children {
                    if child != NO_INDEX {
                        stack.push(child as usize);
                    }
                }
            }
        }
        acc
    }

    /// Serial wrapper over [`Self::node_repulsion`] for the brute-force test
    /// oracle; the engine drives it through rayon instead.
    #[cfg(test)]
    fn accumulate(
        &self,
        positions: &[Vec2],
        masses: &[f32],
        theta: f32,
        scaling: f32,
        forces: &mut [Vec2],
    ) {
        if self.cells.is_empty() {
            return;
        }
        let mut stack: Vec<usize> = Vec::new();
        for (i, force) in forces.iter_mut().enumerate() {
            *force = algebraic_add(
                *force,
                self.node_repulsion(i, positions, masses, theta, scaling, &mut stack),
            );
        }
    }

    /// Exact repulsion impulse received by node `i` from node `j`.
    fn pair_repulsion(
        &self,
        i: usize,
        j: usize,
        positions: &[Vec2],
        masses: &[f32],
        scaling: f32,
    ) -> Vec2 {
        if j == i {
            return Vec2::ZERO;
        }
        let delta = algebraic_sub(positions[j], positions[i]);
        let dist = delta.length();
        if dist == 0.0 {
            // Exact coincidence has no separation direction; the reference
            // implementation skips such pairs too.
            return Vec2::ZERO;
        }
        // The floor saturates the `1/d²` magnitude only; direction stays the
        // true separation, so overlapped pairs keep pushing apart instead of
        // going weightless below one world unit.
        let eff = dist.max(MIN_DISTANCE);
        let strength = scaling.algebraic_mul(masses[i]).algebraic_mul(masses[j]) / (eff * eff);
        algebraic_mul_scalar(delta, strength / dist)
    }
}

/// `ForceAtlas2` layout engine.
#[derive(Debug, Clone)]
pub struct ForceAtlas2 {
    /// Repulsion scaling factor. Calibrated against world-sized nodes
    /// (§26.2): linear attraction grows with distance while inverse-square
    /// repulsion fades, so the raw balance rests an isolated connected pair
    /// (mass = degree + 1 = 2 on both ends) at
    /// `d* = (scaling * mass²)^(1/3)`. With the default below, `d*` equals
    /// the rendered node diameter (`2 * node_radius` = 6 world units at the
    /// canonical style), keeping typical sparse-graph equilibria outside
    /// marker overlap instead of collapsing into it. Extremely dense
    /// topologies exceed feasible packing density regardless of this factor —
    /// leaves around a massive hub remain partially overlapped by
    /// construction.
    scaling: f32,
    /// Gravity strength pulling nodes toward the origin.
    gravity: f32,
    /// Use `log(1 + dist)` attraction instead of linear attraction.
    lin_log: bool,
    /// Uniform playback scale over the undilated FA2 trajectory (exposed as
    /// `with_time_scale`). Above 1 plays proportionally slower, below 1
    /// faster; rest detection and cooling dilate with it (§11.8).
    slow_down: f32,
    /// Distance beyond which two nodes no longer repel each other. Repulsion
    /// falls off as `1/dist^2`, so beyond this radius it is negligible; the
    /// spatial grid only tests nodes within this radius, making repulsion
    /// O(N·k) instead of O(N²).
    repulsion_radius: f32,
    /// Total displacement below which the layout is considered settled.
    settled_threshold: f32,
    /// Per-node FA2 convergence factor in `(0, 1]`, algorithm-specific state
    /// (§11.4): carries local speed adaptation across iterations.
    convergence: Vec<f32>,
    /// Previous iteration's force vector per node, used for the swinging /
    /// traction balance (§11.4).
    prev_forces: Vec<Vec2>,
    /// Reused per-iteration force buffer, so `iterate` does not allocate.
    forces: Vec<Vec2>,
    /// Spatial hash for the repulsion pass on small graphs, rebuilt each
    /// iteration while reusing its buffers across iterations. Pairs beyond
    /// `repulsion_radius` do not interact on this path.
    grid: RepulsionGrid,
    /// Barnes-Hut quadtree for the repulsion pass on large graphs, rebuilt
    /// each iteration. Approximates all-pairs (long-range) repulsion in
    /// O(N·log N) via center-of-mass cells (§37).
    tree: BhTree,
    /// Fixed Barnes-Hut activation point. `None` (default) runs the adaptive
    /// policy: repulsion starts on the exact cutoff grid, and once the pair
    /// walk's measured candidate load reaches [`AUTO_BH_ENGAGE`] the engine
    /// switches to Barnes-Hut for the rest of the run (a topology rebuild
    /// resets it). `Some(n)` pins the old behavior — Barnes-Hut exactly at or
    /// above `n` nodes, cutoff below — with no adaptivity; benches and
    /// tolerance tests use this to measure a chosen path in isolation.
    bh_threshold: Option<usize>,
    /// Adaptive-policy state: whether Barnes-Hut is currently engaged. Only
    /// meaningful while `bh_threshold` is `None`; reset by [`Self::rebuild`].
    bh_active: bool,
    /// Most recent measured pair-load ratio (`candidate_pairs / (n·log2 n)`)
    /// from the last cutoff iteration. Fresh only on iterations the cutoff
    /// path actually ran; while Barnes-Hut is engaged the value is stale
    /// because no enumeration happens (documented stickiness, §37).
    pair_load: f32,
    /// Barnes-Hut opening ratio: a cell merges into its center of mass when
    /// `side / distance < theta`. Values up to ~1.4 guarantee that a cell
    /// containing the query node is always subdivided (exact self-exclusion);
    /// larger values trade that guarantee for speed.
    theta: f32,
    /// Node mass = degree + 1 (FA2 weighting): scales repulsion and gravity.
    masses: Vec<f32>,
    /// Global cooling multiplier in `(0, 1]` applied to every movement;
    /// decays each iteration and resets on rebuild (§37).
    cooling: f32,
}

impl Default for ForceAtlas2 {
    fn default() -> Self {
        Self {
            // d* = (54 * 2²)^(1/3) = 6 world units: one rendered node diameter
            // at the canonical `node_radius` of 3.
            scaling: 54.0,
            gravity: 0.1,
            lin_log: false,
            slow_down: 1.0,
            repulsion_radius: 100.0,
            settled_threshold: 0.001,
            convergence: Vec::new(),
            prev_forces: Vec::new(),
            forces: Vec::new(),
            grid: RepulsionGrid::new(100.0),
            tree: BhTree::default(),
            bh_threshold: None,
            bh_active: false,
            pair_load: 0.0,
            theta: 1.0,
            masses: Vec::new(),
            cooling: 1.0,
        }
    }
}

impl ForceAtlas2 {
    /// Set the repulsion scaling factor.
    #[must_use]
    pub fn with_scaling(mut self, scaling: f32) -> Self {
        self.scaling = scaling;
        self
    }

    /// Set the gravity strength.
    #[must_use]
    pub fn with_gravity(mut self, gravity: f32) -> Self {
        self.gravity = gravity;
        self
    }

    /// Enable `log(1 + dist)` attraction.
    #[must_use]
    pub fn with_lin_log(mut self, lin_log: bool) -> Self {
        self.lin_log = lin_log;
        self
    }

    /// Scale the simulation's playback speed relative to the neutral
    /// physics default.
    ///
    /// `time_scale` is uniform time dilation: `1.0` is the undilated FA2
    /// trajectory (the default, and what tests and benchmarks measure),
    /// values greater than `1.0` play it slower over proportionally more
    /// iterations, values below `1.0` faster. Per-iteration movement, the
    /// [`MAX_STEP`] clamp, rest detection, and the cooling schedule all
    /// scale together, so every value traces the same trajectory to the
    /// same equilibrium — large scales stretch the animation without
    /// freezing it or stopping early.
    #[must_use]
    pub fn with_time_scale(mut self, time_scale: f32) -> Self {
        debug_assert!(
            time_scale.is_finite() && time_scale > 0.0,
            "time_scale must be a finite value greater than zero"
        );
        self.slow_down = time_scale.max(f32::MIN_POSITIVE);
        self
    }

    /// Set the repulsion radius: the distance beyond which two nodes no longer
    /// repel each other. A smaller radius makes repulsion cheaper (fewer nearby
    /// nodes per grid cell) at the cost of allowing nodes to pack more tightly.
    #[must_use]
    pub fn with_repulsion_radius(mut self, radius: f32) -> Self {
        self.repulsion_radius = radius;
        self
    }

    /// Set the total-displacement threshold below which the layout settles.
    #[must_use]
    pub fn with_settled_threshold(mut self, threshold: f32) -> Self {
        self.settled_threshold = threshold;
        self
    }

    /// Pin the Barnes-Hut activation at a fixed node count, disabling the
    /// adaptive policy: repulsion uses the quadtree exactly when the graph
    /// has at least `threshold` nodes. The quadtree approximates all-pairs
    /// long-range repulsion in O(N·log N), so it pays off on densely
    /// clustered topologies and loses to the cutoff grid on sparse uniform
    /// layouts; the default adaptive policy measures that trade-off per run
    /// instead of guessing from `n` alone.
    #[must_use]
    pub fn with_barnes_hut_threshold(mut self, threshold: usize) -> Self {
        self.bh_threshold = Some(threshold);
        self
    }

    /// Set the Barnes-Hut opening ratio `theta` (accuracy/speed trade-off).
    /// Lower is more accurate; values above ~1.4 may let a cell containing
    /// the query node merge into its own center of mass.
    #[must_use]
    pub fn with_theta(mut self, theta: f32) -> Self {
        self.theta = theta;
        self
    }

    /// Reset simulation energy and the adaptive repulsion decision for a
    /// fresh run, sensing the initial placement so iteration 1 already takes
    /// the right repulsion path — otherwise the densest graphs would pay one
    /// full cutoff enumeration (their most expensive kind of iteration) just
    /// to produce the signal. Shared by [`LayoutEngine::rebuild`] and the
    /// cold-start branch of [`LayoutEngine::apply_delta`].
    fn cold_start(&mut self, graph: &LayoutGraph, state: &LayoutState) {
        let n = graph.node_count();
        self.cooling = 1.0;
        self.pair_load = 0.0;
        self.bh_active = false;
        if self.bh_threshold.is_none() && n > 0 {
            let mut grid = std::mem::take(&mut self.grid);
            grid.rebuild(&state.positions, self.repulsion_radius);
            self.pair_load =
                grid.candidate_pairs() as f32 / (n as f32 * (n as f32).log2().max(1.0));
            self.bh_active = self.pair_load >= AUTO_BH_ENGAGE;
            self.grid = grid;
        }
    }
}

impl LayoutEngine for ForceAtlas2 {
    fn rebuild(&mut self, graph: &LayoutGraph, state: &mut LayoutState) {
        // Rebuild algorithm-specific state. Positions are owned by the scene
        // and preserved across rebuilds (§11.6). Tunable parameters (scaling,
        // gravity, time_scale, ...) are preserved across rebuilds.
        let n = graph.node_count();
        self.forces.resize(n, Vec2::ZERO);
        self.prev_forces.resize(n, Vec2::ZERO);
        self.convergence.resize(n, 1.0);
        self.cold_start(graph, state);
        // FA2 mass = degree + 1: every incident edge counts, directed or not.
        self.masses.clear();
        self.masses.resize(n, 1.0);
        for edge in &graph.edges {
            self.masses[edge.source.0 as usize] += 1.0;
            self.masses[edge.target.0 as usize] += 1.0;
        }
        self.tree.next_same.clear();
        self.tree.next_same.resize(n, NO_INDEX);
        let _ = state;
    }

    fn apply_delta(
        &mut self,
        graph: &LayoutGraph,
        delta: &LayoutDelta,
        state: &mut LayoutState,
    ) -> LayoutSync {
        let n = graph.node_count();
        if delta.remap.len() != n {
            // Malformed delta: fail closed to the full rebuild contract
            // rather than corrupting per-index state.
            return LayoutSync::RebuildRequired;
        }

        // Cold start (engine never initialized): identical physics to a
        // full rebuild, so a first merge takes the same path whether it
        // arrives as rebuild or as an incremental sync.
        if self.convergence.is_empty() {
            self.forces.resize(n, Vec2::ZERO);
            self.prev_forces.resize(n, Vec2::ZERO);
            self.convergence.resize(n, 1.0);
            self.cold_start(graph, state);
            self.masses.clear();
            self.masses.resize(n, 1.0);
            for edge in &graph.edges {
                self.masses[edge.source.0 as usize] += 1.0;
                self.masses[edge.target.0 as usize] += 1.0;
            }
            self.tree.next_same.clear();
            self.tree.next_same.resize(n, NO_INDEX);
            return LayoutSync::Applied;
        }

        // Warm incremental update: carry adapted per-node factors through
        // the index permutation; fresh nodes start fully adaptive. This is
        // what localizes the response to a dynamic update — established
        // nodes keep their small adapted factors while new nodes fly at
        // full speed.
        let old_convergence = std::mem::take(&mut self.convergence);
        self.convergence = delta
            .remap
            .iter()
            .map(|prev| {
                prev.and_then(|old| old_convergence.get(old as usize).copied())
                    .unwrap_or(1.0)
            })
            .collect();

        // Forces are per-iteration scratch. Masses derive from the current
        // edge list (degree + 1) in one pass over edges the projection walk
        // already had to touch: removed edges' endpoints are not recoverable
        // after the mutation, so no cheaper incremental form stays correct.
        self.forces.clear();
        self.forces.resize(n, Vec2::ZERO);
        self.prev_forces.clear();
        self.prev_forces.resize(n, Vec2::ZERO);
        self.masses.clear();
        self.masses.resize(n, 1.0);
        for edge in &graph.edges {
            self.masses[edge.source.0 as usize] += 1.0;
            self.masses[edge.target.0 as usize] += 1.0;
        }
        self.tree.next_same.clear();
        self.tree.next_same.resize(n, NO_INDEX);

        // Topology changes get fresh layout energy — the same contract as a
        // rebuild. Localization comes from preserved adaptation, not from
        // cooling: endpoints of new edges re-saturate their own convergence
        // factor automatically as forces rise.
        self.cooling = 1.0;

        // Adaptive repulsion decision is kept warm. When the cutoff path is
        // active, `pair_load` is re-sampled every iteration anyway, so the
        // carried signal is at most one iteration stale; when Barnes-Hut is
        // active, stickiness extends across incremental merges until the
        // next full rebuild (documented limitation). No grid pre-warm sort:
        // the next cutoff iteration rebuilds the grid from current positions
        // regardless.
        LayoutSync::Applied
    }

    fn step(
        &mut self,
        graph: &LayoutGraph,
        state: &mut LayoutState,
        budget: LayoutBudget,
    ) -> LayoutProgress {
        let n = graph.node_count();
        if n == 0 {
            return LayoutProgress::Settled;
        }
        if self.convergence.len() != n {
            self.convergence.resize(n, 1.0);
            self.prev_forces.resize(n, Vec2::ZERO);
            self.forces.resize(n, Vec2::ZERO);
        }
        if self.masses.len() != n {
            // Topology changed without a rebuild: fall back to unit mass
            // rather than indexing stale masses.
            self.masses.clear();
            self.masses.resize(n, 1.0);
        }
        let started = web_time::Instant::now();
        let mut last_displacement = 0.0f32;
        for _ in 0..budget.max_iterations {
            last_displacement = self.iterate(graph, state);
            // Wall-clock frame budgets (§11.8) stop the loop between
            // iterations; at least one iteration always completes so a step
            // makes progress regardless of how small the cap is.
            if budget
                .max_duration
                .is_some_and(|cap| started.elapsed() >= cap)
            {
                break;
            }
        }

        // `iterate` returns the total displacement across all nodes; compare the
        // average per-node displacement so the threshold is independent of graph
        // size. A small graph with a few jittering nodes must still settle.
        // `slow_down` dilates time — the same trajectory point shows 1/slow_down
        // the per-iteration motion — so the comparison scales the average back
        // to unscaled motion. Comparing dilated movement against the absolute
        // threshold would report Settled almost immediately for large
        // `slow_down` values and freeze the animation.
        let avg_displacement = last_displacement / n as f32;
        let unscaled_avg = avg_displacement * self.slow_down;
        if unscaled_avg < self.settled_threshold {
            LayoutProgress::Settled
        } else {
            let stability = (1.0 - (unscaled_avg / 10.0).min(1.0)).max(0.0);
            LayoutProgress::Running {
                stability: Some(stability),
            }
        }
    }
}

impl ForceAtlas2 {
    /// Run a single force-model iteration, returning total displacement.
    ///
    /// Attraction gathers over the projection's own undirected incidence
    /// adjacency ([`LayoutGraph::adjacency`]), which `GraphScene` rebuilds
    /// wholesale on every topology change — no engine-side cache or revision
    /// guard remains.
    fn iterate(&mut self, graph: &LayoutGraph, state: &mut LayoutState) -> f32 {
        let forces = &mut self.forces;
        forces.fill(Vec2::ZERO);

        // Repulsion: Barnes-Hut approximates all-pairs long-range repulsion
        // in O(N·log N) when engaged — by fixed override or, adaptively,
        // once measured cutoff work crossed [`AUTO_BH_ENGAGE`] — and the
        // exact grid otherwise repels within `repulsion_radius` (O(N·k)).
        // Both apply FA2 degree mass.
        let n = state.positions.len();
        let parallel = n >= PAR_MIN_NODES && RAYON_AVAILABLE;
        let use_bh = match self.bh_threshold {
            Some(threshold) => n >= threshold,
            None => self.bh_active,
        };
        if use_bh {
            let mut tree = std::mem::take(&mut self.tree);
            tree.build(&state.positions, &self.masses);
            let (positions, masses, theta, scaling) =
                (&state.positions, &self.masses, self.theta, self.scaling);
            if parallel {
                #[cfg(not(target_family = "wasm"))]
                forces
                    .par_iter_mut()
                    .enumerate()
                    .for_each_init(Vec::new, |stack, (i, force)| {
                        *force = tree.node_repulsion(i, positions, masses, theta, scaling, stack);
                    });
            } else {
                let mut stack: Vec<usize> = Vec::new();
                for (i, force) in forces.iter_mut().enumerate() {
                    *force = tree.node_repulsion(i, positions, masses, theta, scaling, &mut stack);
                }
            }
            self.tree = tree;
        } else {
            let mut grid = std::mem::take(&mut self.grid);
            grid.rebuild(&state.positions, self.repulsion_radius);
            let (positions, masses, scaling, radius) = (
                &state.positions,
                &self.masses,
                self.scaling,
                self.repulsion_radius,
            );
            // Driver choice follows measured neighborhood work: thin
            // neighborhoods keep the pair walk (shared distance evaluations,
            // sequential traversal), thick ones pay for per-node scans that
            // parallelize race-free. The decision uses the previous
            // iteration's load; positions move by at most [`MAX_STEP`] per
            // iteration, so one step of lag is safe.
            if parallel && self.pair_load >= AUTO_BH_PARALLEL_FLOOR {
                #[cfg(not(target_family = "wasm"))]
                forces.par_iter_mut().enumerate().for_each(|(i, force)| {
                    *force = grid.accumulate_node(i, positions, masses, scaling, radius);
                });
            } else {
                grid.for_each_pair(&mut |i, j| {
                    let delta = algebraic_sub(positions[i], positions[j]);
                    let dist = delta.length();
                    if dist == 0.0 || dist > radius {
                        return;
                    }
                    let eff = dist.max(MIN_DISTANCE);
                    let strength = scaling
                        .algebraic_mul(masses[i])
                        .algebraic_mul(masses[j])
                        .algebraic_div(eff.algebraic_mul(eff));
                    let impulse = algebraic_mul_scalar(delta, strength / dist);
                    forces[i] = algebraic_add(forces[i], impulse);
                    forces[j] = algebraic_sub(forces[j], impulse);
                });
            }
            // Fresh enumeration-cost sample regardless of which driver ran,
            // so the adaptive policy never flies on stale data while the
            // cutoff path is active.
            self.pair_load =
                grid.candidate_pairs() as f32 / (n as f32 * (n as f32).log2().max(1.0));
            if self.bh_threshold.is_none() && self.pair_load >= AUTO_BH_ENGAGE {
                // Engage for the rest of the run; a rebuild resets it. While
                // Barnes-Hut runs no cutoff enumeration happens, so the load
                // cannot be re-sampled (documented stickiness).
                self.bh_active = true;
            }
            self.grid = grid;
        }

        // Attraction: every edge pulls its endpoints together, gathered per
        // node over the graph's undirected incidence adjacency so workers
        // write disjoint accumulators. One entry per incident endpoint keeps
        // duplicate-edge pull exact; a self-loop contributes a zero-length
        // pull, exactly as the edge walk it replaces.
        let lin_log = self.lin_log;
        let adjacency = graph.adjacency();
        let positions = &state.positions;
        let gather_attraction = |force: &mut Vec2, i: usize| {
            *force = algebraic_add(*force, attraction_pull(lin_log, adjacency, positions, i));
        };
        if parallel {
            #[cfg(not(target_family = "wasm"))]
            forces
                .par_iter_mut()
                .enumerate()
                .for_each(|(i, force)| gather_attraction(force, i));
        } else {
            for (i, force) in forces.iter_mut().enumerate() {
                gather_attraction(force, i);
            }
        }

        // Gravity: pull every node toward the origin, weighted by its mass,
        // with CONSTANT magnitude along the unit direction like the FA2
        // reference. A spring-law pull growing with distance saturates every
        // node onto the step cap and stretches the initial collapse into
        // thousands of extra iterations.
        for (force, (pos, mass)) in forces
            .iter_mut()
            .zip(state.positions.iter().zip(&self.masses))
        {
            let dist = pos.length();
            if dist > 0.0 {
                let factor = self.gravity.algebraic_mul(*mass).algebraic_div(dist);
                *force = algebraic_sub(*force, algebraic_mul_scalar(*pos, factor));
            }
        }

        // Apply forces with FA2 local speed adaptation. There is no global
        // velocity: each node moves along its current force vector by an
        // amount adapted from how much its force changed between iterations
        // (`swinging`, mass-weighted) versus its steady pull (`traction`).
        // The per-node `convergence` factor carries the adaptation across
        // iterations, so oscillating regions slow themselves down and the
        // layout converges instead of jittering around an equilibrium.
        //
        // Both drivers iterate zipped disjoint slices so each node's adaptive
        // state has exactly one owner; skipped nodes contribute zero to the
        // displacement total. Pinned nodes return before touching their
        // adaptive state, keeping it frozen until unpinned.
        let cooling = self.cooling;
        let slow_down = self.slow_down;
        let (forces_ref, masses_ref) = (&self.forces, &self.masses);
        let pinned = &state.pinned;
        let convergence = &mut self.convergence;
        let prev_forces = &mut self.prev_forces;
        #[cfg(not(target_family = "wasm"))]
        let total: f32 = if parallel {
            state
                .positions
                .par_iter_mut()
                .zip(convergence.par_iter_mut())
                .zip(prev_forces.par_iter_mut())
                .enumerate()
                .map(|(i, ((position, convergence_i), prev_force))| {
                    apply_node_motion(
                        NodeForces {
                            force: forces_ref[i],
                            mass: masses_ref[i],
                            pinned: pinned[i],
                            cooling,
                            slow_down,
                        },
                        &mut NodeMotionState {
                            position,
                            convergence: convergence_i,
                            prev_force,
                        },
                    )
                })
                .sum()
        } else {
            let mut total = 0.0f32;
            for (i, ((position, convergence_i), prev_force)) in state
                .positions
                .iter_mut()
                .zip(convergence.iter_mut())
                .zip(prev_forces.iter_mut())
                .enumerate()
            {
                total += apply_node_motion(
                    NodeForces {
                        force: forces_ref[i],
                        mass: masses_ref[i],
                        pinned: pinned[i],
                        cooling,
                        slow_down,
                    },
                    &mut NodeMotionState {
                        position,
                        convergence: convergence_i,
                        prev_force,
                    },
                );
            }
            total
        };
        #[cfg(target_family = "wasm")]
        let total: f32 = {
            let mut total = 0.0f32;
            for (i, ((position, convergence_i), prev_force)) in state
                .positions
                .iter_mut()
                .zip(convergence.iter_mut())
                .zip(prev_forces.iter_mut())
                .enumerate()
            {
                total += apply_node_motion(
                    NodeForces {
                        force: forces_ref[i],
                        mass: masses_ref[i],
                        pinned: pinned[i],
                        cooling,
                        slow_down,
                    },
                    &mut NodeMotionState {
                        position,
                        convergence: convergence_i,
                        prev_force,
                    },
                );
            }
            total
        };
        // Global cooling decays once per iteration, after applying movements.
        // The schedule follows *unscaled* simulation time: `slow_down`
        // dilates motion and the decay together, so a dilated run traces the
        // same trajectory to the same equilibrium instead of freezing
        // mid-flight when decayed cooling outruns its shrunken steps.
        let decay = COOLING_FACTOR.powf(1.0 / self.slow_down);
        self.cooling = (self.cooling * decay).max(0.0);
        total
    }
}

/// Attraction pull received by node `i`, gathered over the undirected
/// incidence adjacency: one pull per incident edge endpoint, so duplicate
/// edges pull twice and a self-loop contributes a zero-length pull.
fn attraction_pull(lin_log: bool, adjacency: &Adjacency, positions: &[Vec2], i: usize) -> Vec2 {
    let mut acc = Vec2::ZERO;
    for entry in adjacency.neighbors(LayoutIndex(i as u32)) {
        let delta = algebraic_sub(positions[*entry as usize], positions[i]);
        let dist = delta.length().max(MIN_DISTANCE);
        let fa = if lin_log {
            (1.0f32.algebraic_add(dist)).ln()
        } else {
            dist
        };
        // `dir * fa == delta * (fa / dist)`: one division instead of two.
        acc = algebraic_add(acc, algebraic_mul_scalar(delta, fa.algebraic_div(dist)));
    }
    acc
}

/// FA2 local speed adaptation applied to one node: updates its carried
/// convergence factor and previous force, moves its position along the force
/// vector, and returns its clamped displacement contribution. Shared kernel
/// behind the serial and parallel drivers; mutable node state arrives as
/// disjoint references so neither driver duplicates the physics.
/// The per-iteration forces acting on one node.
///
/// These five are the same for every node in an iteration except `force` and `mass`, and as positional arguments `mass`, `cooling` and
/// `slow_down` are all `f32` - a call site could pass the cooling factor where the dilation belongs.
#[derive(Clone, Copy)]
struct NodeForces {
    force: Vec2,
    mass: f32,
    pinned: bool,
    cooling: f32,
    slow_down: f32,
}

/// The mutable state one node's motion updates.
///
/// Three disjoint references, so the serial and parallel drivers can hand out one node each without duplicating the physics.
struct NodeMotionState<'a> {
    position: &'a mut Vec2,
    convergence: &'a mut f32,
    prev_force: &'a mut Vec2,
}

fn apply_node_motion(forces: NodeForces, state: &mut NodeMotionState<'_>) -> f32 {
    let NodeForces {
        force,
        mass,
        pinned,
        cooling,
        slow_down,
    } = forces;
    let position = &mut *state.position;
    let convergence_i = &mut *state.convergence;
    let prev_force = &mut *state.prev_force;
    if pinned {
        return 0.0;
    }
    let prev = *prev_force;
    let swing_root = algebraic_sub(prev, force)
        .length()
        .algebraic_mul(mass)
        .sqrt();
    let swing_denom = swing_root.algebraic_add(1.0);
    let traction = algebraic_add(prev, force).length() * 0.5;
    let nodespeed = (*convergence_i)
        .algebraic_mul((1.0 + traction).ln())
        .algebraic_div(swing_denom);
    // Update convergence from this iteration's balance before moving;
    // clamped to 1 so adaptation never amplifies beyond raw forces.
    *convergence_i = nodespeed
        .algebraic_mul(force.length_squared())
        .algebraic_div(swing_denom)
        .sqrt()
        .min(1.0);
    *prev_force = force;
    // Dead-band: below the epsilon the node is effectively at rest. Freeze it
    // so equilibrium noise cannot jitter it forever and the layout can report
    // settled. State above stays fresh, so a real force (drag, topology
    // change) moves it again immediately. The comparison uses the *unscaled*
    // motion: `slow_down` dilates time, and comparing the dilated movement
    // against an absolute floor would freeze large-`slow_down` runs the
    // moment movements shrink under the threshold.
    let unscaled = force.length().algebraic_mul(nodespeed * cooling);
    let desired = unscaled.algebraic_div(slow_down);
    if unscaled < DISPLACEMENT_EPSILON {
        return 0.0;
    }
    // [`MAX_STEP`] applies only when one iteration would otherwise fling the
    // node across the graph. The cap itself divides by `slow_down`, so the
    // clamped opening regime dilates by the same factor as the free tail —
    // without this, fresh layouts burst at full speed and then crawl, two
    // visibly different phases from one parameter.
    let max_step = MAX_STEP.algebraic_div(slow_down);
    let shrink = (max_step / desired).min(1.0);
    *position = algebraic_add(
        *position,
        algebraic_mul_scalar(force, nodespeed * shrink * cooling / slow_down),
    );
    desired.algebraic_mul(shrink)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{EdgeDirection, Graph};
    use crate::layout::graph::{LayoutIndex, LayoutNode};

    fn project(graph: &Graph<(), ()>) -> (LayoutGraph, LayoutState) {
        let node_ids: Vec<_> = graph.nodes().map(|(id, _)| id).collect();
        let mut state = LayoutState::new();
        state.resize(node_ids.len());
        let edges = graph
            .edges()
            .map(|(_, e)| {
                let source = node_ids.iter().position(|&x| x == e.source).unwrap() as u32;
                let target = node_ids.iter().position(|&x| x == e.target).unwrap() as u32;
                crate::layout::graph::LayoutEdge {
                    source: LayoutIndex(source),
                    target: LayoutIndex(target),
                    direction: e.direction,
                }
            })
            .collect();
        let lg = LayoutGraph::new(vec![LayoutNode {}; node_ids.len()], edges, node_ids, 0);
        (lg, state)
    }

    #[test]
    fn step_respects_wall_clock_budget() {
        // hub/1025: each cutoff iteration costs around a millisecond, so an
        // unbounded 20k-iteration run would take tens of seconds. The cap
        // must return Running promptly while still making progress.
        let mut g = Graph::new();
        let hub = g.add_node(());
        let leaves: Vec<_> = (0..1024).map(|_| g.add_node(())).collect();
        for leaf in &leaves {
            g.add_edge(hub, *leaf, EdgeDirection::Undirected, ());
        }
        let (lg, mut state) = project(&g);
        state.positions[0] = Vec2::ZERO;
        // project() preserves insertion order: hub at 0, leaves after.
        for i in 0..leaves.len() {
            let angle = i as f32 / leaves.len() as f32 * std::f32::consts::TAU;
            state.positions[i + 1] = Vec2::new(100.0 * angle.cos(), 100.0 * angle.sin());
        }

        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        let first = state.positions[1];
        let budget = LayoutBudget {
            max_iterations: 20_000,
            max_duration: Some(core::time::Duration::from_millis(5)),
        };
        let started = web_time::Instant::now();
        let progress = fa.step(&lg, &mut state, budget);
        let elapsed = started.elapsed();

        assert!(
            matches!(progress, LayoutProgress::Running { .. }),
            "capped step must report Running, got {progress:?}"
        );
        assert_ne!(state.positions[1], first, "at least one iteration ran");
        assert!(
            elapsed < core::time::Duration::from_millis(1000),
            "wall-clock cap must bound the step, took {elapsed:?}"
        );
    }

    #[test]
    fn slow_down_stretches_time_without_freezing() {
        // Regression: the dead-band and settle threshold compared dilated
        // movement against absolute floors, so a large slow_down reported
        // Settled on iteration 1 and the animation never started.
        let build = |slow_down: f32| {
            let mut g = Graph::new();
            let a = g.add_node(());
            let b = g.add_node(());
            let c = g.add_node(());
            g.add_edge(a, b, EdgeDirection::Undirected, ());
            g.add_edge(b, c, EdgeDirection::Undirected, ());
            let (lg, mut state) = project(&g);
            state.positions[0] = Vec2::new(-60.0, 0.0);
            state.positions[1] = Vec2::new(0.0, 0.0);
            state.positions[2] = Vec2::new(70.0, 0.0);
            let mut fa = ForceAtlas2::default().with_time_scale(slow_down);
            fa.rebuild(&lg, &mut state);
            (lg, state, fa)
        };

        let (lg, mut state, mut fast) = build(1.0);
        let mut fast_iters = 0u32;
        while fast_iters < 2000
            && fast.step(&lg, &mut state, LayoutBudget::default()) != LayoutProgress::Settled
        {
            fast_iters += 1;
        }
        assert!(fast_iters < 2000, "baseline must settle");
        let fast_spread = state.positions[0].distance(state.positions[2]);

        let (lg, mut state, mut slow) = build(300.0);
        // The bug: Settled reported immediately. Movement must keep flowing.
        let first = slow.step(&lg, &mut state, LayoutBudget::default());
        assert!(
            matches!(first, LayoutProgress::Running { .. }),
            "slow_down=300 must not report Settled on iteration 1"
        );
        // The opening phase is MAX_STEP-clamped; the clamp itself must dilate
        // so the burst does not play at full speed before the tail crawls.
        let after_burst = state.positions[0].distance(Vec2::new(-60.0, 0.0));
        assert!(
            after_burst < 1.0,
            "clamped opening must move at 1/slow_down speed, moved {after_burst}"
        );

        let mut slow_iters = 0u32;
        while slow_iters < 100_000
            && slow.step(&lg, &mut state, LayoutBudget::default()) != LayoutProgress::Settled
        {
            slow_iters += 1;
        }
        assert!(
            slow_iters < 100_000,
            "dilated run must still reach equilibrium"
        );
        assert!(
            slow_iters > fast_iters * 10,
            "dilation must take visibly longer: {slow_iters} vs {fast_iters}"
        );
        let slow_spread = state.positions[0].distance(state.positions[2]);
        assert!(
            (slow_spread - fast_spread).abs() < 5.0,
            "same equilibrium expected: {slow_spread} vs {fast_spread}"
        );
    }

    #[test]
    fn slow_down_scales_per_iteration_motion() {
        let build = || {
            let mut g = Graph::new();
            let a = g.add_node(());
            let b = g.add_node(());
            g.add_edge(a, b, EdgeDirection::Undirected, ());
            let (lg, mut state) = project(&g);
            // Close placement keeps speeds below the MAX_STEP clamp, where
            // slow_down actually scales the movement.
            state.positions[0] = Vec2::new(-5.0, 0.0);
            state.positions[1] = Vec2::new(5.0, 0.0);
            let mut fa = ForceAtlas2::default();
            fa.rebuild(&lg, &mut state);
            (lg, state, fa)
        };

        let (lg, mut state, mut fast) = build();
        let before = state.positions[0];
        fast.step(&lg, &mut state, LayoutBudget::default());
        let fast_travel = (state.positions[0] - before).length();

        let (lg, mut state, mut slow) = build();
        slow.slow_down = 3.0;
        let before = state.positions[0];
        slow.step(&lg, &mut state, LayoutBudget::default());
        let slow_travel = (state.positions[0] - before).length();

        assert!(
            slow_travel < fast_travel / 2.0,
            "slow_down=3 must move far less per iteration: {slow_travel} vs {fast_travel}"
        );
    }

    #[test]
    fn apply_delta_cold_start_matches_rebuild() {
        let mut g = Graph::new();
        let a = g.add_node(());
        let b = g.add_node(());
        let c = g.add_node(());
        g.add_edge(a, b, EdgeDirection::Undirected, ());
        g.add_edge(b, c, EdgeDirection::Undirected, ());
        let (lg, mut state_a) = project(&g);
        let mut state_b = state_a.clone();

        // Same placement, different entry path.
        let mut via_rebuild = ForceAtlas2::default();
        via_rebuild.rebuild(&lg, &mut state_a);
        let mut via_sync = ForceAtlas2::default();
        let delta = crate::layout::LayoutDelta {
            remap: vec![None, None, None],
        };
        assert_eq!(
            via_sync.apply_delta(&lg, &delta, &mut state_b),
            crate::layout::LayoutSync::Applied
        );

        assert_eq!(via_rebuild.cooling, via_sync.cooling);
        assert_eq!(via_rebuild.pair_load, via_sync.pair_load);
        assert_eq!(via_rebuild.bh_active, via_sync.bh_active);
        assert_eq!(via_rebuild.masses, via_sync.masses);
        assert_eq!(via_rebuild.convergence, via_sync.convergence);
        assert_eq!(via_rebuild.forces, via_sync.forces);
    }

    #[test]
    fn apply_delta_carries_adaptation_through_removal_permutation() {
        let mut g = Graph::new();
        let a = g.add_node(());
        let b = g.add_node(());
        let c = g.add_node(());
        // Asymmetric chain so the three nodes adapt to distinct factors.
        g.add_edge(a, b, EdgeDirection::Undirected, ());
        g.add_edge(b, c, EdgeDirection::Undirected, ());
        let (lg, mut state) = project(&g);
        state.positions[0] = Vec2::new(-100.0, 0.0);
        state.positions[1] = Vec2::new(0.0, 0.0);
        state.positions[2] = Vec2::new(120.0, 0.0);

        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        for _ in 0..50 {
            fa.step(
                &lg,
                &mut state,
                LayoutBudget {
                    max_iterations: 1,
                    max_duration: None,
                },
            );
        }
        assert!(
            (fa.convergence[0] - fa.convergence[1]).abs() > f32::EPSILON,
            "expected distinct adapted factors"
        );
        let carried = fa.convergence[1];

        // Remove node 0; node 1 compacts into its slot and a fresh node
        // appears at the end.
        let delta = crate::layout::LayoutDelta {
            remap: vec![Some(1), Some(2), None],
        };
        let mut next = Graph::new();
        let b2 = next.add_node(());
        let c2 = next.add_node(());
        let _d2 = next.add_node(());
        next.add_edge(b2, c2, EdgeDirection::Undirected, ());
        let (lg2, mut state2) = project(&next);
        state2.positions[0] = state.positions[1];
        state2.positions[1] = state.positions[2];
        state2.positions[2] = Vec2::new(500.0, 500.0);
        assert_eq!(
            fa.apply_delta(&lg2, &delta, &mut state2),
            crate::layout::LayoutSync::Applied
        );
        assert_eq!(fa.convergence[0], carried, "carried factor follows remap");
        assert_eq!(fa.convergence[2], 1.0, "fresh node starts fully adaptive");
        assert_eq!(fa.convergence.len(), 3);
        assert_eq!(fa.masses[0], 2.0, "compacted node keeps its edge mass");
        assert_eq!(fa.masses[1], 2.0);
        assert_eq!(fa.masses[2], 1.0);
    }

    #[test]
    fn apply_delta_masses_match_full_rebuild_after_edge_addition() {
        let mut g = Graph::new();
        let ids: Vec<_> = (0..4).map(|_| g.add_node(())).collect();
        g.add_edge(ids[0], ids[1], EdgeDirection::Undirected, ());
        let (lg, mut state) = project(&g);
        for p in &mut state.positions {
            *p = Vec2::new(p.x + 10.0, 10.0);
        }
        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        for _ in 0..5 {
            fa.step(
                &lg,
                &mut state,
                LayoutBudget {
                    max_iterations: 1,
                    max_duration: None,
                },
            );
        }

        // Incremental: add two edges on top of the running engine.
        let mut grown = Graph::new();
        let grown_ids: Vec<_> = (0..4).map(|_| grown.add_node(())).collect();
        grown.add_edge(grown_ids[0], grown_ids[1], EdgeDirection::Undirected, ());
        grown.add_edge(grown_ids[1], grown_ids[2], EdgeDirection::Undirected, ());
        grown.add_edge(grown_ids[2], grown_ids[3], EdgeDirection::Undirected, ());
        let (lg_grown, mut state_grown) = project(&grown);
        state_grown.positions.copy_from_slice(&state.positions);

        let delta = crate::layout::LayoutDelta {
            remap: vec![Some(0), Some(1), Some(2), Some(3)],
        };
        assert_eq!(
            fa.apply_delta(&lg_grown, &delta, &mut state_grown),
            crate::layout::LayoutSync::Applied
        );

        // Full rebuild over the same projection must derive identical masses.
        let mut reference = ForceAtlas2::default();
        reference.rebuild(&lg_grown, &mut state_grown);
        assert_eq!(fa.masses, reference.masses);
        assert_eq!(fa.masses[1], 3.0, "degree 2 endpoints carry mass 3");
    }

    #[test]
    fn apply_delta_malformed_remap_fails_closed_to_rebuild() {
        let mut g = Graph::new();
        let _a = g.add_node(());
        let _b = g.add_node(());
        let (lg, mut state) = project(&g);
        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        let delta = crate::layout::LayoutDelta { remap: vec![None] };
        assert_eq!(
            fa.apply_delta(&lg, &delta, &mut state),
            crate::layout::LayoutSync::RebuildRequired
        );
    }

    #[test]
    fn force_atlas2_moves_nodes_toward_edges() {
        let mut g = Graph::new();
        let a = g.add_node(());
        let b = g.add_node(());
        g.add_edge(a, b, EdgeDirection::Undirected, ());

        let (lg, mut state) = project(&g);
        // Start far apart.
        state.positions[0] = Vec2::new(-100.0, 0.0);
        state.positions[1] = Vec2::new(100.0, 0.0);

        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        let mut progress = LayoutProgress::Running { stability: None };
        for _ in 0..200 {
            progress = fa.step(
                &lg,
                &mut state,
                LayoutBudget {
                    max_iterations: 1,
                    max_duration: None,
                },
            );
        }

        // Nodes should have moved closer together and settled: a two-node
        // graph equilibrates quickly under adaptive speed plus cooling.
        let dist = (state.positions[0] - state.positions[1]).length();
        assert!(dist < 200.0, "distance should shrink, got {dist}");
        assert_eq!(progress, LayoutProgress::Settled);
    }

    #[test]
    fn pinned_nodes_do_not_move() {
        let mut g = Graph::new();
        let a = g.add_node(());
        let b = g.add_node(());
        g.add_edge(a, b, EdgeDirection::Undirected, ());

        let (lg, mut state) = project(&g);
        state.positions[0] = Vec2::new(-100.0, 0.0);
        state.positions[1] = Vec2::new(100.0, 0.0);
        state.pinned.set(0, true);

        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        for _ in 0..50 {
            fa.step(
                &lg,
                &mut state,
                LayoutBudget {
                    max_iterations: 1,
                    max_duration: None,
                },
            );
        }

        assert_eq!(state.positions[0], Vec2::new(-100.0, 0.0));
    }

    #[test]
    fn empty_graph_settles() {
        let lg = LayoutGraph::new(vec![], vec![], vec![], 0);
        let mut state = LayoutState::new();
        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        assert_eq!(
            fa.step(&lg, &mut state, LayoutBudget::default()),
            LayoutProgress::Settled
        );
    }

    #[test]
    fn repulsion_grid_pairs_match_brute_force() {
        // Scattered points across many cells, including coincident positions.
        let mut pts: Vec<Vec2> = (0..48)
            .map(|i| {
                let t = i as f32;
                Vec2::new(t * 61.7 % 800.0 - 400.0, t * 113.3 % 600.0 - 300.0)
            })
            .collect();
        pts.push(pts[3]);
        pts.push(pts[17]);
        pts.push(Vec2::ZERO);

        let cs = 100.0;
        let cell = |p: Vec2| ((p.x / cs).floor() as i32, (p.y / cs).floor() as i32);
        let mut expected = std::collections::BTreeSet::new();
        for i in 0..pts.len() {
            for j in i + 1..pts.len() {
                let (a, b) = (cell(pts[i]), cell(pts[j]));
                if (a.0 - b.0).abs() <= 1 && (a.1 - b.1).abs() <= 1 {
                    expected.insert((i, j));
                }
            }
        }

        let mut grid = RepulsionGrid::new(cs);
        grid.rebuild(&pts, cs);
        let mut got = std::collections::BTreeSet::new();
        grid.for_each_pair(&mut |i, j| {
            assert!(i != j);
            got.insert((i.min(j), i.max(j)));
        });

        assert_eq!(
            got, expected,
            "grid must visit exactly the adjacent-cell pairs"
        );
    }

    #[test]
    fn repulsion_node_scan_matches_pair_accumulation() {
        // The single-sided per-node scan must reproduce exactly what the
        // double-sided pair walk accumulates: same qualifying pairs, same
        // saturated-magnitude impulses, summed in a different order.
        let mut pts: Vec<Vec2> = (0..48)
            .map(|i| {
                let t = i as f32;
                Vec2::new(t * 61.7 % 800.0 - 400.0, t * 113.3 % 600.0 - 300.0)
            })
            .collect();
        pts.push(pts[3]);
        pts.push(Vec2::ZERO);
        let masses: Vec<f32> = (0..pts.len()).map(|i| (i % 3 + 1) as f32).collect();
        let scaling = 12.0;
        let radius = 150.0;

        let mut grid = RepulsionGrid::new(radius);
        grid.rebuild(&pts, radius);

        let mut want = vec![Vec2::ZERO; pts.len()];
        grid.for_each_pair(&mut |i, j| {
            let delta = pts[i] - pts[j];
            let dist = delta.length();
            if dist == 0.0 || dist > radius {
                return;
            }
            let eff = dist.max(MIN_DISTANCE);
            let strength = scaling * masses[i] * masses[j] / (eff * eff);
            let impulse = delta * (strength / dist);
            want[i] += impulse;
            want[j] -= impulse;
        });

        for (i, got) in (0..pts.len())
            .map(|i| grid.accumulate_node(i, &pts, &masses, scaling, radius))
            .enumerate()
        {
            let err = (got - want[i]).length();
            let scale = want[i].length().max(1.0);
            assert!(
                err < 1e-4 * scale,
                "node {i}: scan {got:?} vs pair {want:?} (err {err})"
            );
        }
    }

    #[test]
    fn barnes_hut_matches_brute_force_within_tolerance() {
        // Scattered points with a dense cluster and exact duplicates, so the
        // tree must subdivide deeply and use bucket chains. A tight theta
        // keeps the approximation error well under the asserted bound.
        let mut pts: Vec<Vec2> = (0..64)
            .map(|i| {
                let t = i as f32;
                Vec2::new(t * 61.7 % 800.0 - 400.0, t * 113.3 % 600.0 - 300.0)
            })
            .collect();
        pts.push(pts[3]);
        pts.push(Vec2::ZERO);
        pts.push(Vec2::new(1.0, 1.0));
        pts.push(Vec2::new(1.5, 0.5));
        let masses: Vec<f32> = (0..pts.len()).map(|i| (i % 4 + 1) as f32).collect();

        let scaling = 30.0;

        let mut want = vec![Vec2::ZERO; pts.len()];
        for i in 0..pts.len() {
            for j in 0..pts.len() {
                if i == j {
                    continue;
                }
                let d = pts[j] - pts[i];
                let dist = d.length();
                if dist == 0.0 {
                    continue;
                }
                let eff = dist.max(MIN_DISTANCE);
                want[i] += d * (scaling * masses[i] * masses[j] / (eff * eff) / dist);
            }
        }

        let mut got = vec![Vec2::ZERO; pts.len()];
        let mut tree = BhTree::default();
        tree.build(&pts, &masses);
        tree.accumulate(&pts, &masses, 0.5, scaling, &mut got);

        for k in 0..pts.len() {
            let err = (got[k] - want[k]).length();
            let scale = want[k].length().max(1.0);
            assert!(
                err < 0.05 * scale,
                "node {k}: bh {:?} vs brute {:?} (err {err})",
                got[k],
                want[k]
            );
        }
    }

    /// Step with default settings until [`LayoutProgress::Settled`], capped
    /// at 4000 iterations. Returns the iteration count.
    fn run_until_settled((lg, mut state): (LayoutGraph, LayoutState)) -> u32 {
        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        let budget = LayoutBudget {
            max_iterations: 1,
            max_duration: None,
        };
        for iters in 1..=4000 {
            if fa.step(&lg, &mut state, budget) == LayoutProgress::Settled {
                return iters;
            }
        }
        4000
    }

    #[test]
    fn adaptive_policy_engages_barnes_hut_on_dense_crowding() {
        // Coincident nodes saturate the cutoff grid: every pair is a
        // candidate, so one cutoff iteration must measure far above
        // AUTO_BH_ENGAGE and flip the engine onto Barnes-Hut.
        let (lg, mut state) = project(&{
            let mut g = Graph::new();
            let ids: Vec<_> = (0..512).map(|_| g.add_node(())).collect();
            for w in ids.windows(2) {
                g.add_edge(w[0], w[1], EdgeDirection::Undirected, ());
            }
            g
        });
        for p in &mut state.positions {
            *p = Vec2::new(7.0, -3.0);
        }
        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        // The decision pre-warms from the initial placement, so iteration 1
        // already takes the Barnes-Hut path instead of paying one full
        // cutoff enumeration just to produce the signal.
        assert!(
            fa.bh_active,
            "load {:.1} should exceed engage",
            fa.pair_load
        );
    }

    #[test]
    fn adaptive_policy_keeps_sparse_graphs_on_cutoff() {
        let (lg, mut state) = build_grid(20, 40.0);
        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        for _ in 0..8 {
            fa.step(
                &lg,
                &mut state,
                LayoutBudget {
                    max_iterations: 1,
                    max_duration: None,
                },
            );
        }
        assert!(!fa.bh_active);
        assert!(
            fa.pair_load < AUTO_BH_ENGAGE,
            "sparse grid load {:.1}",
            fa.pair_load
        );
    }

    #[test]
    fn rebuild_resets_adaptive_repulsion_state() {
        let (lg, mut state) = project(&{
            let mut g = Graph::new();
            let ids: Vec<_> = (0..512).map(|_| g.add_node(())).collect();
            for w in ids.windows(2) {
                g.add_edge(w[0], w[1], EdgeDirection::Undirected, ());
            }
            g
        });
        state.positions.fill(Vec2::ZERO);
        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        assert!(fa.bh_active);

        // Spreading the same graph out and rebuilding must re-decide from
        // scratch: fresh placement, fresh policy.
        let spread = (state.positions.len() as f32).sqrt().ceil() as i32;
        for (i, p) in state.positions.iter_mut().enumerate() {
            *p = Vec2::new(
                (i as i32 % spread) as f32 * 60.0,
                (i as i32 / spread) as f32 * 60.0,
            );
        }
        fa.rebuild(&lg, &mut state);
        assert!(!fa.bh_active, "load {:.1}", fa.pair_load);
    }

    #[test]
    fn fixed_barnes_hut_threshold_bypasses_adaptive_state() {
        let (lg, mut state) = build_grid(20, 40.0);
        let mut fa = ForceAtlas2::default().with_barnes_hut_threshold(0);
        fa.rebuild(&lg, &mut state);
        fa.step(
            &lg,
            &mut state,
            LayoutBudget {
                max_iterations: 1,
                max_duration: None,
            },
        );
        // The override runs Barnes-Hut directly; adaptive state stays put.
        assert!(!fa.bh_active);
    }

    #[test]
    fn settles_within_iteration_budget() {
        // Termination contract: default settings must settle both shape
        // families well below the probe budget. Counts are printed so
        // convergence behavior stays observable when tuning the force model.
        let hub_iters = run_until_settled(build_ring_hub(256));
        println!("hub/256 settled in {hub_iters} iterations");
        assert!(
            hub_iters < 1500,
            "hub should settle well below the budget, took {hub_iters}"
        );

        let grid_iters = run_until_settled(build_grid(20, 40.0));
        println!("grid/20x20 settled in {grid_iters} iterations");
        assert!(
            grid_iters < 1500,
            "grid should settle well below the budget, took {grid_iters}"
        );
    }

    /// Build a hub graph whose leaves sit on a ring of radius 100.
    fn build_ring_hub(leaves_count: usize) -> (LayoutGraph, LayoutState) {
        let mut g = Graph::new();
        let center = g.add_node(());
        let leaves: Vec<_> = (0..leaves_count).map(|_| g.add_node(())).collect();
        for &leaf in &leaves {
            g.add_edge(center, leaf, EdgeDirection::Undirected, ());
        }
        let (lg, mut state) = project(&g);
        for (i, leaf) in leaves.iter().enumerate() {
            let idx = lg.node_ids.iter().position(|&id| id == *leaf).unwrap();
            let a = (i as f32 / leaves_count as f32) * std::f32::consts::TAU;
            state.positions[idx] = Vec2::new(a.cos() * 100.0, a.sin() * 100.0);
        }
        let center_idx = lg.node_ids.iter().position(|&id| id == center).unwrap();
        state.positions[center_idx] = Vec2::ZERO;
        (lg, state)
    }

    /// Build a `side x side` lattice graph with unit edges spaced `spacing`
    /// world units apart.
    fn build_grid(side: usize, spacing: f32) -> (LayoutGraph, LayoutState) {
        let mut g = Graph::new();
        let mut ids: Vec<Vec<_>> = (0..side).map(|_| Vec::new()).collect();
        for row in &mut ids {
            for _ in 0..side {
                row.push(g.add_node(()));
            }
        }
        for y in 0..side {
            for x in 0..side {
                if x + 1 < side {
                    g.add_edge(ids[y][x], ids[y][x + 1], EdgeDirection::Undirected, ());
                }
                if y + 1 < side {
                    g.add_edge(ids[y][x], ids[y + 1][x], EdgeDirection::Undirected, ());
                }
            }
        }
        let (lg, mut state) = project(&g);
        for y in 0..side {
            for x in 0..side {
                state.positions[y * side + x] = Vec2::new(x as f32 * spacing, y as f32 * spacing);
            }
        }
        (lg, state)
    }

    #[test]
    fn layout_converges_instead_of_oscillating() {
        // A small graph with a hub and several neighbors. With FA2 local speed
        // adaptation, the layout must eventually settle rather than oscillate
        // forever around an equilibrium (which would leave nodes jittering).
        let mut g = Graph::new();
        let ids: Vec<_> = (0..6).map(|_| g.add_node(())).collect();
        for i in 1..ids.len() {
            g.add_edge(ids[0], ids[i], EdgeDirection::Undirected, ());
        }
        let (lg, mut state) = project(&g);
        // Start nodes spread out so the forces are strong.
        for (i, pos) in state.positions.iter_mut().enumerate() {
            *pos = Vec2::new((i as f32 - 2.5) * 40.0, 0.0);
        }

        let mut fa = ForceAtlas2::default();
        fa.rebuild(&lg, &mut state);
        let mut progress = LayoutProgress::Running { stability: None };
        for _ in 0..2000 {
            progress = fa.step(
                &lg,
                &mut state,
                LayoutBudget {
                    max_iterations: 1,
                    max_duration: None,
                },
            );
            if progress == LayoutProgress::Settled {
                break;
            }
        }
        assert_eq!(
            progress,
            LayoutProgress::Settled,
            "layout should converge with FA2 adaptive speed"
        );
    }
}
