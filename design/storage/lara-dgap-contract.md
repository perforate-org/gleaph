# LARA storage contract (DGAP alignment)

> **Superseded (2026-12-02).** This document describes `ic-stable-lara`, which ADR 0136 replaced with
> `lara-graph` and which has been removed from the workspace. It is kept as a record; the shard's
> topology now lives behind `crates/graph/src/facade/topology`.

**Status:** Partially Implemented (core contract: [lara.md](./lara.md) accepted)  
**Last updated:** 2026-11-09\
**Anchor timestamp:** 2026-11-09 18:48:00 UTC +0900\
**Reference:** [DGAP](https://github.com/DIR-LAB/DGAP) (`reference/DGAP/dgap/src/graph.h`), [arXiv:2403.02665](https://arxiv.org/abs/2403.02665)  
**Source of truth:** `crates/ic-stable-lara/` (`lara.rs`, `lara/edge.rs`, `labeled.rs`)

## Purpose

State how **LARA** maps the DGAP dynamic CSR model to Internet Computer stable memory, and where **labeled** extensions diverge today.

## Non-goals

- PMA density proofs or full byte layouts (see `crates/ic-stable-lara/README.md`).
- DGAP crash-consistency / PMDK details (Gleaph uses `ic-stable-structures`, not PMEMobj).

---

## DGAP in one page

DGAP keeps a **mutable CSR** on persistent memory:

| Object | Role |
|--------|------|
| `vertex_element` | Per-vertex **scan metadata**: `index` (slab start), `degree`, `offset` (DGAP's per-segment chain pointer; LARA stores a per-bucket spill run id there instead) |
| `edges_[]` | Global edge slab |
| PMA leaf segment | `segment_size` vertices; `segment_edges_actual` (live edge records occupying slab slots) vs `segment_edges_total` (assigned physical width) |
| Per-segment log | Overflow when `index + degree` hits the next vertex boundary |
| `rebalance_weighted` | **Rope-style slide** inside a vertex window `[start_vertex, end_vertex)` — proportional gaps by `degree + 1`, rewrite `index`, fold logs |
| `resize_V1` | Grow `elem_capacity` when no PMA window can absorb density; re-place all vertices |

**Important:** DGAP does **not** maintain a separate free-span index. Slack lives **inside** each segment's assigned physical interval `[vertices[s·S].index, vertices[(s+1)·S].index)`. Rebalance **slides** data within that interval; growth extends `elem_capacity`.

---

## LARA layering (target contract)

LARA ports DGAP's split and adds **LARA structures** (not IC-specific; see [lara.md](./lara.md)):

```text
┌─────────────────────────────────────────────────────────────────┐
│ Scan contract (DGAP vertex row)                                   │
│   Vertex / LabeledVertex: base_slot_start, degree, stored_*     │
│   Walk live slab prefix + optional spill run                      │
│   MUST NOT read: PMA counts, span_meta, free_span               │
└─────────────────────────────────────────────────────────────────┘
                              │
                              ▼
┌─────────────────────────────────────────────────────────────────┐
│ Update contract — vertex-local (DGAP)                             │
│   Insert in CSR window (successor base_slot_start / leaf total)   │
│   Overflow → row/bucket-owned spill run                           │
│   Tombstones, degree/stored_degree, in-place packed moves       │
└─────────────────────────────────────────────────────────────────┘
                              │
                              ▼
┌─────────────────────────────────────────────────────────────────┐
│ Update contract — segment physical (Rope / PMA)                   │
│   PMA leaf: segment_size vertices (default 32)                    │
│   segment_edges_actual / segment_edges_total → density            │
│   rebalance_weighted: slide + redistribute slack inside window    │
│   segment_slide / relocate: move leaf physical block, rewrite     │
│     all affected vertex base_slot_start values                    │
│   span_meta.physical_start: leaf slab pin when CSR order breaks   │
└─────────────────────────────────────────────────────────────────┘
                              │
                              ▼
┌─────────────────────────────────────────────────────────────────┐
│ Free-span store (core LARA — see lara.md § Free-span contract)    │
│   Retired **physical** slot ranges after segment relocate/slide     │
│   NOT for in-window rebalance or per-vertex routine growth        │
│   Best-fit reuse; adjacent coalesce for segment_slide             │
└─────────────────────────────────────────────────────────────────┘
```

### Boundary matrix

| Storage behavior | DGAP | Core LARA | Labeled (target) | Labeled (today) |
|------------------|------|-----------|------------------|-----------------|
| Scan adjacency | `index`, `degree`, `offset` | `base_slot_start`, `degree`, `spill_run` | + `LabelBucket` rows | Implemented |
| Insert slack in window | CSR successor boundary | Same (`row_layout`) | Per-label slack inside vertex span | Implemented |
| Overflow | Per-leaf log | Per-row spill run | Per-bucket spill run | Runs implemented; ADR 0097 §6 promotion coverage remains partial |
| Density trigger | PMA `actual/total` | Same (`counts_store`) | Leaf cascade (partial) | Partial |
| Physical slide | `rebalance_weighted` in `[from,to)` | `rebalance_weighted_with_layout` | Leaf weighted slide in pinned block | Implemented |
| Physical growth | `resize_V1` | `elem_capacity` + segment relocate | Leaf resize / relocate | Leaf slide / relocate (no steady-state tail append) |
| Retire old physical | (implicit in resize; no free list) | `FreeSpanStore` after relocate | Segment footprint only | One `release_span` per leaf relocate |
| Multi-label bytes | N/A | N/A | DGAP vertex rows + buckets; **one leaf physical block** | Sub-ranges inside pinned leaf block |

Slab inline properties are a separate physical domain: bucket-local live order associates values with edges, while inline property bytes slab slots, the bucket's values spill run (ADR 0097 §5 replaced the per-leaf inline property bytes log with it), capacity, and maintenance timing remain independent from the edge leaf block. Native tree values instead retain the original logical positions; see the [selected-read owner](./lara.md#selected-inline-property-reads).

---

## Core LARA (implemented, DGAP-aligned)

**Crate modules:** `lara.rs`, `lara/edge/*`, `lara/vertex/*`

- **Vertex row** matches DGAP `vertex_element`: locator packs `base_slot_start`; `degree` / `stored_degree` play the live vs reserved roles; `spill_run` plays the role DGAP gives `offset` (ADR 0097 replaced the shared log with a per-bucket run, so the field addresses the run, not a chain head).
- **PMA segment tree:** `segment_count`, `segment_size`, `segment_edges_actual`, `segment_edges_total` in `counts_store` — the same *density semantics* as DGAP (`reference/DGAP/dgap/src/graph.h`, `recount_segment_*`: the decision reads the leaf row). One maintenance deviation: Gleaph keeps the **leaf rows canonical** and treats the internal rows as derived — mutations apply their delta to the leaf only and `EdgeStore::rebuild_counts_internal_nodes` recomputes the internal path on demand (segment growth, audits, future aggregate readers), because no runtime consumer reads an internal row (GAP-2026-09-20-004). DGAP maintains the tree eagerly. The labeled layer keeps the same definition from the row side: `actual` counts live edge records that occupy edge-slab slots, so the modes whose rows are not slab-resident (tiny inline prefix, tree LTB blocks) contribute zero and adjust only at their mode transition (ADR 0096 §5; LARA `segment_actual` likewise excludes tree rows).
- **Weighted rebalance:** `rebalance_weighted_with_layout` redistributes edges and slack across a vertex index range inside the segment's physical capacity — DGAP `spread_weighted` / `rebalance_weighted`.
- **Segment relocation:** `segment_slide`, hot-segment relocate tests — physical block moves; vertex bases rewritten; then old physical range → **`FreeSpanStore`** (core LARA; DGAP often folds equivalent space recovery into `resize_V1` instead of an explicit retirement pool).
- **Scan isolation:** Documented in `lib.rs` and `lara/edge.rs`; iterators must not touch `span_meta` or `free_spans`.

---

## Labeled extension

### Scan / DGAP vertex semantics (implemented)

Normal labeled vertices:

- `LabeledVertex.degree` — live `LabelBucket` count (not edge count).
- `LabelBucket` — per-label `edge_start`, `degree`, `stored_slots`, `edge_spill_run`, `values_spill_run` (the row is the final 34 bytes of ADR 0097 §3; the two run ids share bytes 27..34 with the tiny/tree modes' own payload, which cannot own a run).
  Degree ≤ 4 buckets with 4-byte edges are born tiny (ADR 0096): targets live
  in the descriptor (T0..T3; `edge_start` is an empty-span anchor, byte 28 holds
  the used prefix width 0..=4, byte 27 carrying the T2 payload top byte), holding zero slab slots until
  promotion. `degree` counts live slots inside the prefix, so a tiny bucket has
  no stored slot width to read — the mode-aware `stored_slots()` accessor and
  the layout audit serve it instead.
- `LabelEdgeSpan` scan uses bucket + successor boundary (same CSR-window idea as DGAP, scoped to one label).

Default-label bypass uses core `Vertex` row semantics directly.

### Physical edge bytes (partial — known drift)

**Target (DGAP + LARA):**

- One **PMA leaf physical reservation** holds edge bytes for up to `segment_size` vertices.
- Each vertex's labels occupy **sub-ranges** inside that leaf block (proportional slack by label degree), analogous to DGAP vertices sharing one segment `[from, to)`.
- When the leaf is dense, **`rebalance_weighted` / segment_slide** on the leaf window moves the whole block while retaining prefix/run ordinals; old physical span → free list. Explicit run folding is separate and follows the movement-publication contract in [ADR 0097 §7](../adr/0097-per-bucket-spill-runs-replace-the-shared-overflow-log.md).
- **No per-vertex `release_span` on routine growth.**

**Implemented — `labeled/graph/compact.rs`:**

- Labeled edge bytes are pinned to PMA leaf blocks (`span_meta.physical_start`).
- Growth uses in-leaf weighted slide and leaf-block relocate; one `release_span` per relocate.
- `LabeledVertex.stored_slots` tracks the per-vertex sub-range width inside the leaf block; routine insert does not tail-append at `elem_capacity`.
- `rebalance_vertex_edge_span` and `rewrite_vertex_edge_span` resolve bases via leaf relocate when pinned; tail append is limited to unpinned rows and relocate-internal escape hatches.
- Physical publication has no logical-packing mode. Completion and peer cascades share the run-retaining publisher with leaf relocation; `Finished` cannot normalize missing movement notifications. A non-forcing pass may complete with retained holes/runs when folding cannot fit. [Owner/observer evidence](../evidence/adr0097-compaction-movement-publication.md).
- Whole-span logical compaction has one slab-mode admission boundary before ordered/swap selection and metadata finalization. Tree/tiny siblings advance unchanged even in a slab-triggered job; root-region relocation is physical copying, not tree ordinal compaction. [Caller and native-tree evidence](../evidence/adr0097-tree-compaction-admission.md).
- The [canonical point-state read owner](./lara.md#canonical-point-reads) serves tiny, slab/run, retained bypass and native tree positions; all six public removal/property-update admissions share its live-only decision. [Bounded read/no-op evidence](../evidence/adr0097-point-state-reads.md), `70b080ca0`, does not enable live property-tree deletion.
- Selected tree-property hydration uses the [existing selected read owner](./lara.md#selected-inline-property-reads), not slab live ranks; the separate bounded GAP006 implementation `036649e67` preserves slab/run and replay contracts. [Read-only evidence](../evidence/adr0097-selected-tree-properties.md); not native-tree pricing or mutation approval.
- Property-bearing tree mutation is **implemented** (2026-11-07, GAP-2026-09-22-008/003 resolved): the stale `inline_property_byte_width() == 0` admission assertion is removed, and demotion transcribes edges and values from **one** live selection (it previously filtered tombstones for edges and kept every slot for values) and publishes the rows it repacks through `EdgeRemoval::moves`. The [Planned ADR0088 replacement](../adr/0088-tree-csr-mode-for-high-degree-label-buckets.md#planned-position-preserving-demotion-and-deletion) still owns the reclaim policy: neither permanent nonempty retention nor empty-retirement liveness is proven, and reclaim is reached through the existing owner's whole-unit publication. Predicate matching removal on a tree bucket (004) selects through the tree's visitor and deletes through the point-removal owner; tree header metadata (002) is closed by removing the advertisement - the header carries only `kind`, the free-list link (present exactly for `Free`) and the tombstone count - and the obsolete combined-maintenance tag whose discarded moves were (005) is **deleted**. The [earlier assertion-only investigation](../evidence/adr0097-tree-deletion-prerequisites.md) is preserved as the record of the blocked state.

**Edge-row payload ceiling (blessed shard capacity bound).** Each labeled CSR
adjacency row is a 4-byte `VertexRef` whose payload is 30 bits: at most ~1.07e9
local vertex references per orientation (plus shard-local remote handles in the
same domain). The bound is blessed as final for the current architecture and is
enforced fail-closed at the minting constructors (`VertexRef::local`,
`RemoteVertexId::from_raw`) — ids above it trap instead of masking into aliased
neighbors. Widening requires 8-byte rows and a new layout ADR. Bound value,
rationale, and widen trigger:
[lara.md § Shard capacity bounds](./lara.md#shard-capacity-bounds-edge-row-payload).

---

## Free span: when to use

| Operation | Use free span? |
|-----------|----------------|
| Segment relocate / slide completes | **Yes** — release old `[physical_start, physical_start + total)` |
| DGAP-style rebalance inside fixed segment capacity | **No** — slack stays inside segment assignment |
| Per-vertex degree growth within window | **No** — append or tombstone reuse |
| Labeled leaf-block relocate (pinned) | **Yes** — one `release_span` per leaf relocate |

---

## Rope analogy

| Rope | LARA / DGAP |
|------|-------------|
| Chunk of bytes | PMA leaf physical slab block (`segment_edges_total`) |
| Rebalance / split | `rebalance_weighted` sliding edges within `[from, to)` |
| Grow document | `resize_V1` / `elem_capacity` growth + full re-place |
| Free chunk list | LARA `FreeSpanStore` (core LARA; after segment relocate, not per in-window rebalance) |
| Per-character metadata | Per-vertex `base_slot_start` / `index` (DGAP vertex row) |

**Vertex-level metadata is not the rope.** The rope is the **segment physical interval** on the edge slab.

---

## Migration direction (labeled → contract)

Ordered steps; each should keep `mixed_label_hub_*` regressions green:

1. **Pin labeled edge bytes to PMA leaf `span_meta.physical_start`** — vertices in a leaf share one contiguous physical block (like DGAP `recount_segment_total`).
2. **Drive density / cascade from leaf `segment_edges_actual/total`**, not isolated `VertexEdgeSpan` rewrite.
3. **On leaf rebalance:** compact a bucket's spill run into its prefix, run weighted slide on the leaf vertex range, update bucket `edge_start` values — mirror `rebalance_data_V1`.
4. **Retire old leaf physical block via single `release_span`** (segment footprint), not per-vertex peel.
5. **Remove per-vertex `stored_slots` append-at-tail** for normal labeled rows once leaf slide covers growth (bypass mode may keep core vertex path).

**Failure-atomic growth and promotion.** Core LARA `grow_segment_tree_to` and labeled `promote_bypass_to_bucket_mode` use a preflight/commit split: all fallible backing-memory growth (`counts_store`, `span_meta`, `log`, bucket slab, free-span records, free-span by-start index) completes before the first canonical metadata write. After that point no recoverable `Memory::grow` error remains. Physical preallocation is non-canonical and safe to retain after a rejected mutation.

**Status:** Phase A–E implemented (pinned leaf, PMA density, in-window slide, single leaf `release_span` on relocate, rewrite-path growth via leaf relocate). Failure-atomic preflight is implemented for `grow_segment_tree_to` and `promote_bypass_to_bucket_mode`. New buckets use zero-length edge placement and then their own edge spill run. Inline properties persist their own slab-slot count and maintain an independent slab/values-run lifecycle.

---

## Related documents

- [lara.md](./lara.md) — **agreed LARA model** (four contracts, DGAP vs LARA)
- [0001-labeled-segment-slide.md](../adr/0001-labeled-segment-slide.md) — decision record
- [0016-overflow-log-tombstones-and-src-fields.md](../adr/0016-overflow-log-tombstones-and-src-fields.md) — historical edge-log tombstone and inline property bytes cell/blob layout decisions; ADR 0001 now owns independent edge/inline-property-bytes maintenance
- [lara-and-facade.md](./lara-and-facade.md) — Gleaph layering
- [labeled-edge-inline-properties.md](./labeled-edge-inline-properties.md) — inline property bytes slab (parallel contract)
- `crates/ic-stable-lara/README.md` — crate-level overview
- `reference/DGAP/dgap/src/graph.h` — reference implementation (~1500 LOC)
