# LARA: Localized Adjacency Relocation Array

> **Superseded (2026-12-02).** This document describes `ic-stable-lara`, which ADR 0136 replaced with
> `lara-graph` and which has been removed from the workspace. It is kept as a record; the shard's
> topology now lives behind `crates/graph/src/facade/topology`.

**Status:** Partially Implemented — allocator and bucket-segment ready publication implemented; W2 leaf/Graph first-write admission remains planned

**Crate:** `ic-stable-lara`  
**Reference:** [DGAP](https://github.com/DIR-LAB/DGAP) (`reference/DGAP/`)  
**Detail:** [lara-dgap-contract.md](./lara-dgap-contract.md) · [lara-and-facade.md](./lara-and-facade.md)

## Purpose

Define the **agreed LARA storage model** for Gleaph: what LARA is, how it relates to DGAP, and which parts are LARA design vs implementation substrate.

## Materialization reservation ownership

The existing values owner admits live normal vertex/current bucket membership, width0 slab source,
positive requested width, captured extent and checked value accounting. Tiny normalization stays
at its existing promoter. Both inline and stepped fills share this admission and one prepared
single-descriptor/vertex publication boundary; no recoverable error follows its first canonical write.
Inline failed fill uses retirement admitted before append; stepped errors retain the exclusively
owned unpublished cursor. Successful cancellation/publication consumes it once. A consumed cursor
rejects before values, descriptors, accounting or free spans can change.

The existing private maintenance queue persists/moves pending non-Clone cursors, not raw caller
resume fields. Current exact key: priority/tag/orientation/vid/full detail (15 bytes); priority does
not participate in logical dedup. Current materialize item: magic0x5A/tag7/version2, orientation plus
vid/slot/width/fill/current checked LabelBucket image/progress state; only Filling has offset/position.
The LabelBucket codec/width remains its own source of truth. Terminal cursors cannot be encoded.
No reservation catalog, epoch or MemoryId is added. Queue key/V2 item switch requires fresh state/
reinstall, never a V1/old-key fallback. [0400](../../plans/0400-materialization-owner-implementation.md)
tracks validation; this does not accept root/cover/pin or the selected record/shared-header codec.

## Non-goals

- Byte-level stable memory layouts (see crate module docs).
- Gleaph facade / federation (see [lara-and-facade.md](./lara-and-facade.md)).
- Labeled migration plan (see [ADR 0001](../adr/0001-labeled-segment-slide.md)).

---

## What LARA is

**LARA** is a mutable CSR adjacency store that keeps **scan paths direct** while allowing **local physical relocation** of dense adjacency regions.

Name breakdown:

| Term           | Meaning                                                                                                    |
| -------------- | ---------------------------------------------------------------------------------------------------------- |
| **Localized**  | Rebalance and relocate work on a PMA window (leaf or ancestor window), not the whole graph on every insert |
| **Adjacency**  | CSR-style out-edge lists on a shared edge slab                                                             |
| **Relocation** | Physical edge bytes move; vertex rows are rewritten                                                        |
| **Array**      | Contiguous edge slab + explicit metadata stores                                                            |

LARA is a **storage algorithm and contract**, not an Internet Computer feature. The `ic-stable-lara` crate implements LARA on IC stable memory because Gleaph runs on canisters — the same contracts could be implemented on other persistent backends.

---

## Relationship to DGAP

[DGAP](https://github.com/DIR-LAB/DGAP) (Dynamic Graph Adjacency structure on PM) is the primary external reference for:

- Per-vertex scan row (`base_slot_start`, `live_edges`, `slab_slots`, and tail metadata packing the tombstone bit and `spill_run + 1`)
- PMA segment tree and leaf density (`actual` = live edge records occupying
  edge-slab slots / `total` = assigned physical width)
- Weighted rebalance inside a fixed physical window (`rebalance_weighted`)
- Per-bucket spill runs when the slab window is full (ADR 0097 replaced the shared per-segment
  overflow log; a bucket owns a lazily allocated run instead)

**LARA adopts DGAP semantics for scan and in-window slide.** It **extends** DGAP with explicit structures for incremental physical relocation and reuse. Those extensions are **part of LARA**, not IC quirks.

```text
DGAP                          LARA (adds)
────────────────────────────────────────────────────────────
vertex_element                Vertex / CsrVertex row (same role)
edges_[] slab                 EdgeStore slab
PMA leaf [from, to)             segment_edges_actual / total + span_meta
rebalance_weighted (in-window)  rebalance_weighted_with_layout
resize_V1 (global grow)         elem_capacity growth + segment relocate
(implicit slack in segment)     FreeSpanStore (retired physical reuse)
                                segment_slide + adjacent-buffer coalesce
```

---

## Four contracts (consensus)

All LARA code — core and labeled — must respect these boundaries.

### 1. Scan contract

**Who:** iterators, planners, read-only graph APIs.

**May read:** vertex row fields needed for visibility (`base_slot_start`, live `degree`, `spill_run` / bucket descriptors).

**Must not read:** PMA counts, `SegmentSpanMetaStore`, `FreeSpanStore`, maintenance flags.

**Path:** `vertex_id → row → live slab prefix (+ its own spill run)`.

### 2. Vertex-local update contract

**Who:** insert, tombstone, per-vertex packed moves.

**Geometry:** CSR successor boundary inside a PMA leaf (next vertex `base_slot_start`, leaf `total`, slab `elem_capacity`).

**Overflow:** the bucket's own spill run when the in-window slab is full (ADR 0097; the shared
per-leaf log is gone, so nothing is provisioned before the first row that does not fit).

**Slack:** tombstones and initialized extent versus live degree. In labeled rows, logical
compaction owns ordinal changes and their movement notifications; physical rebalance alone
preserves prefix/run ordinals ([ADR 0097 §7](../adr/0097-per-bucket-spill-runs-replace-the-shared-overflow-log.md)).
Whole-span maintenance admits only slab buckets to logical move selection and slab finalization.
A slab trigger does not exclude tree/tiny siblings from the job: the shared step advances over
those modes unchanged. Tree extent includes native tombstones; moving a root region physically
must preserve its IDs, LTB metadata, logical ordinals and property identities.
Property-bearing tree deletion and demotion are **implemented** (2026-11-07): the stale
`inline_property_byte_width() == 0` assertion that blocked removal is gone, a demotion transcribes its
edges and values from one live selection, and the rows a demotion repacks are published as
`EdgeRemoval::moves` (GAP-2026-09-22-008/003 are resolved; the movement-event half is part of that).
Deleting a valued row writes no value - ADR 0099's rule - because the row is tombstoned in place and a
reader never asks a tombstoned slot for one. The bounded point-state read repair below still establishes
dead/missing admission only, and selected property hydration (006) is implemented separately at the read
owner below. Predicate matching removal on a tree bucket (004) now selects through the tree's visitor and deletes through the
point-removal owner; tree header metadata (002) is closed by removing the
advertisement (the header now carries only kind, the free-list link and the tombstone count), and the
obsolete combined-maintenance tag with discarded moves (005) was **deleted** rather than repaired.

Same role as DGAP `do_insertion` + `have_space_onseg`.

### Canonical point reads

`LabeledLaraGraph::read_edge_state` owns `Live`, `Tombstone` and `Missing` topology results.
Its private `read_edge_state_at_slot` resolves tiny inline positions, initialized slab prefixes
and used spill rows, or native tree root/leaf positions before classifying a row. Live edges
carry the requested logical slot and storage label. For valid rows, missing labels/out-of-range
positions are absent; storage corruption errors are not converted to absence.

Bypass rows use the existing `bypass_bucket_view`, whose prefix comes from
`EdgeStore::initialized_slab_slots`; the vertex remains the owner and retained run positions
do not become contiguous LEG slots. `edge_exists_at_slot` is the live-only projection of this
API, shared by all six forward/reverse removal/property-update admissions. Raw native tree
visitors remain tombstone-inclusive. Point topology does not hydrate property bytes or make
live mutation safe. [Bounded implementation and evidence](../evidence/adr0097-point-state-reads.md).

### Selected inline-property reads

`visit_edges_at_with_inline_property` owns the combined selected read, including its slot-window
and `Traversal` callers. It dispatches native tree hydration before slab live-rank/value helpers,
reusing canonical point state and `tree_read::read_property_value_at_slot`. No mapping, cache or
mutation owner is added. Slab/run independent-plane and borrowed replay paths are unchanged.
The [ADR0050 selected-read contract](../adr/0050-lara-traverse-read-api.md#7-selected-slot-reads-remain-a-first-class-capability)
defines ordering, liveness and borrowing; [bounded GAP006 evidence](../evidence/adr0097-selected-tree-properties.md)
records `036649e67` and its tested limits. Independent review approved the bounded read repair
through `f297706ab`, not deletion/demotion or landing.

### Planned native deletion and demotion ownership

The [Planned ADR0088 decision](../adr/0088-tree-csr-mode-for-high-degree-label-buckets.md#planned-position-preserving-demotion-and-deletion)
is the source of truth for GAP001/003's proposed replacement contract. It is not implemented:
the writer assertion and recorded 513→512 failure remain unchanged. Native selection belongs to
`tree_write`; physical placement, old/new ownership and pinned leaf cover belong to `compact` and
the existing allocators. Graph owns counterpart orchestration, sidecars/postings and its message
fence. The [revised source audit and plan](../evidence/adr0097-demotion-design.md) put allocator
preparation before whole-outer-operation peer/pin/rewrite publication, not merely per-vertex commits.

The reclaim policy is reopened: unchanged 512/1024 thresholds do not approve permanent `S>1024`
retention, and the spill-free target cap is not the prefix/run envelope. Existing movement surfaces
must be compared before assuming new persistent progress. Empty-retirement liveness/work remains
unproved. No move-capability API, persistent state, threshold or layout change is authorized.

### 3. Segment physical contract (rope)

**Who:** density cascade, weighted rebalance, segment relocate, segment slide.

**Unit:** PMA leaf physical block — up to `segment_size` vertices (default 32) sharing one assigned width on the edge slab.

**In-window:** `rebalance_weighted` redistributes live edges and slack **inside** the leaf's current `[physical_start, physical_start + total)` without retiring physical ranges.

**Out-of-window (labeled):** when the leaf must move or grow beyond its assignment, physical
relocation copies captured prefix/root regions, republishes their origins and span metadata,
and **then** retires the old physical range. Retained runs and logical ordinals do not move;
run folding is a separate notification-bearing compaction operation.

This is the **rope**: the leaf physical interval, not individual vertex rows.

**Mode footprint handoff: implemented and validated (0396).** `EdgeStore::prepare_vertex_span_counts`
selects one prepared projection for compact, ordinary mode conversion and tree conversion. Assigned
vertex-span changes retain the leaf's `total`; unassigned changes apply the exact old/new physical
contribution. The count store owns checked arithmetic and backing-before-read admission. A retained
zero-delta projection validates its source but emits no count write. Bypass→normal receives the
initialized resident prefix, excluding retained spill; the reached prefix5/run64 case now keeps
start256/total16/capacity272 and returns normal cover5. No metadata field or storage width changes.

`SegmentRewritePlan` publishes the final bypass row and descriptor retirement without an intermediate
empty row. Source/count admission precedes ordinary publication and tree target allocation. The tree
transcriber prepares its live-degree exclusion and binds the exact header after allocator-driven
capacity growth. Its standalone root allocation is not a pin resize. Both fallible publication
callbacks are removed: transient prepared/ready sum types retain the existing normal-row image or
bypass segment publisher until all storage admission finishes. One final transcriber witness check
then precedes infallible publication. Rejection tests mutate counts during descriptor reservation,
preserve a distinct source LTB block and check exact free target IDs/links, logical rows and allocator
integrity on the existing restored reopen. The rejection postconditions are defined by
[0396's Failure scope](../../plans/0396-mode-footprint-handoff.md#failure-scope).

One checked assigned-range interpretation feeds the labeled getter, physical source and core row
windows. Assigned nonpositive, overflowing or out-of-capacity ranges reject; no quota fallback, reader
clamp or count reset is permitted. Direct scans remain independent of PMA metadata. The layout audit
checks assigned intervals against allocation/free ownership and unassigned totals against independent
physical contributions, while retaining exact `actual` checks. Stores carrying old corrupt mode deltas
or covers require fresh state; there is no migration or decoder compatibility path.

[The diagnosis](../evidence/adr0097-pin-extent-source-diagnosis.md) retains the original RED and owning
sites. P4's native723 (all715 old plus8 new identities), strict lib/tests Clippy, format, three restored
mutation witnesses and locked Wasm build pass. P4's packet-only REQUEST CHANGES remains immutable;
P5 fixes both findings and its late-tree-admission mutant fails before byte-identical restoration/GREEN.
Four fresh AFTER controls pass: slab/tree scans each -306 instructions, bypass unchanged, tiny promotion
+207223 (+0.1086%), all page growth0. Independent packet-only re-review approves the implementation
and bounded safety-admission cost (45.80s, one completed turn/ZERO tools), without weakening fixture/
scan contracts or borrowing0395 approval. `mode-footprint-p5/{pre-closure,closure}.json` binds reviewed
code/runtime/cost and the pre-commit final plan/source/protection/index gates. The subsequently
user-authorized scoped commit is bound by `mode-footprint-user-commit-c1/commit-receipt.json`; old
no-stage/commit/push receipts retain their historical scope.0396 resolves this mode prerequisite;
0394 geometry remains unimplemented. Its fresh post0396 baseline and four BEFORE controls are now
bound by `geometry-copy-composition/restart-p2-post0396-baseline/{baseline,before-results}.json`
under the tiny-leaf evidence directory: native723, ordinary lib/tests Clippy, format and locked
full-worktree Wasm pass. That baseline-only phase adds no geometry code/test or AFTER; thirteen
planned identities imply736. The subsequent authorized0394 P3 shared-publisher probe passes three
new candidate functions but fails eight existing successes (native726:718/8). Normal tree promotion
can publish a standalone root without a matching vertex cover: an unpinned zero-count/zero-cover
source already has a one-slot root, and a separate natural property-tree source has root[1280,1290)
outside cover[256,273) and assigned pin[256,1280). The normal branch of
`promote.rs::transcribe_and_publish_tree` keeps new_alloc=old_alloc and publishes an existing
bucket-row image only. Its root/cover/pin source contract needs a separately reviewed prerequisite
or explicit geometry rescope; it is outside0394's20-path permission.

Two measurements on the current tree (2026-11-08) keep that description current and add the value side
beside it: a width-8 promotion at 1026 rows leaves the edge root at `[258, 260)` while the cover is
`[256, 257)`, and the same promotion creates a 12-byte value root while the vertex's
`inline_property_bytes_allocated_bytes` and the bucket's slab-slot claim both stay 0. The condition on
the edge side is the **retained prefix being shorter than the edge root** (width 0 with a five-slot
prefix is fine; width 8 keeps one slot because values push rows into the run earlier, and a
run-backed source has none at all).

**The invariant this document keeps asking for, stated once:** a vertex's accounts are *derived* from
what it occupies - `stored_slots` from the buckets' resident regions plus the edge root when that root
lives in leaf slots, and `inline_property_bytes_allocated_bytes` from the value spans plus the value
root - never maintained by the caller that happens to be moving the bytes. Today the first is a number
callers pass (92 write sites) and the second is derived from a predicate that does not know about the
value root, which is why both can drift while every individual step looks correct. See
[the owning-region record](../investigations/2026-11-08-owning-region-accounting.md) for the figures,
the measured numbers and the derivation both sides should share.

**What a vertex cover is (decision 2026-11-08, from that record's measurements):** the vertex's *allocated* leaf region. It
must contain every bucket's initialized rows, and a tree's edge root **when that root lives in leaf slots** - a run-backed
root lives in the edge run and needs no cover entry. It is checked at commit boundaries; the fold-before-relocate window and
reopened-from-pin covers are exempt because their cover is published by the relocation and by the pin respectively. The
existing contract test (`bucket::tests::last_bucket_successor_respects_descriptor_order_cover`) states the slab half of this;
it excludes tree buckets by name, which is the hole documented above and not a licence to keep excluding them. The candidate and temporary
suffixes are archived/restored, with native723, lib/tests Clippy and format passing. No retained
geometry implementation, AFTER or implementation approval is claimed. See
`geometry-copy-composition/restart-p3-geometry-implementation/{rejected-probe,source-restoration}.json`
and `tree-resident-source-diagnosis.md` under the same evidence root. Earlier0396 measurements and
0394 fresh BEFORE retain their original producers.
The [workspace lock prerequisite](../implementation-gaps.md#gap-workspace-lock-drift--locked-build-prerequisite-resolved)
and four fresh BEFORE controls remain P3 evidence, not AFTER results.

### 4. Free-span contract (core LARA)

**`FreeSpanStore` is a first-class LARA component**, not an IC-specific extension.

**Role:** index of **retired physical ranges** that update code may allocate from (best-fit, coalescing with neighbors). Each instance uses its owning store's units: edge slots, bucket slots, or inline-property bytes.

**Implemented by-start format:** `FreeSpanStore::by_start` uses the paged map's
[compact layout](../adr/0088-tree-csr-mode-for-high-degree-label-buckets.md#paged-map-compact-layout).
That map alone owns page encoding, address arithmetic and selected-page validation; FreeSpan
selection, records, bins and heap are unchanged. Only the current layout is supported, with no
version bump or old-layout detection. Use fresh owning store bundles when the layout changes:
there is no migration or isolated by-start rebuild beside retained records. This applies to the edge-slab,
bucket-descriptor and inline-property-byte FreeSpan stores, without allocating new MemoryIds.

**When spans enter the store:**

| Event                                         | Retire to free span?                                     |
| --------------------------------------------- | -------------------------------------------------------- |
| Segment relocate / slide completes            | **Yes** — old `[physical_start, physical_start + total)` |
| Weighted rebalance inside fixed leaf capacity | **No** — slack stays inside the leaf assignment          |
| Per-vertex degree growth within CSR window    | **No** — append, tombstone reuse, or in-place pack       |
| Global `elem_capacity` growth                 | Optional tail; may also coalesce from free list          |

**Why LARA has this and DGAP does not (as explicitly):** DGAP often recovers space through `resize_V1` and implicit segment totals on a PMEM heap. LARA targets **incremental** relocation — `segment_slide`, in-place expansion into adjacent free gaps (`try_expand_segment_in_place`), and reuse without rewriting the entire slab on every cascade. The free-span store is the retirement pool that makes localized relocation safe and reusable.

**Failure-atomic stable mutations.** Owners validate geometry and reserve backing capacity before publishing pending data. Batch admission additionally owns reversible bucket and allocator reservations:

1. `EdgeStore::grow_segment_tree_to` reserves `counts_store` and `span_meta` before it migrates counts, appends span-meta rows, and writes the edge header (ADR 0097 removed the per-segment log capacity this step used to reserve).
2. `LabeledLaraGraph::promote_bypass_to_bucket_mode` prepares descriptors through `LabelBucketStore::plan_promote_bypass_to_bucket_mode` and the shared `SegmentRewritePlan::reserve` / `SegmentRewritePreparation::ready` boundary. The ready publisher writes backed slab bytes, encoded vertex links and admitted descriptor-span retirement. Outer bypass-span retirement and PMA segment counts remain graph-owned; this descriptor guarantee does not certify their native failure atomicity.
3. `LabeledLaraGraph::reserve_one_orientation_batch` validates the plan and reserves edge-slab
   `elem_capacity` and inline-property-byte spans for admitted runs. Runs requiring spill overflow
   return `SpillRunDeferred` before bucket/storage reservation; the scalar fallback owns spill append,
   class growth and promotion (ADR0097 §7). The opaque `BatchReservation` owns reversible bucket and
   allocator reservations, not yet committed pending edge/value rows. Failed admission and explicit
   token rollback share restoration without shrinking physical pages; value-span ownership is
   specified below. Commit validates graph identity, bucket fingerprints and checked per-owner
   accounting before writing pending rows. After that, panic is an invariant violation and, in an
   ICP message, traps the whole message. Disconnected leaf-expansion/relocation machinery is not a
   current admission path. GraphStore observes admission classification and the rollback boundary;
   physical cursors and bucket heads remain LARA-owned.

The edge slab keeps `elem_capacity` exact while reserving one additional physical stable-memory page
when crossing a page boundary. This amortizes repeated `Memory::grow` calls during relocation-heavy
workloads without exposing the reserve as allocatable slots or changing free-span ownership. The
reserve is physical capacity only; failure-atomic tests must target logical allocation boundaries,
not an assumed exact page-growth event.

**Commit boundary requirement:** after the first commit write, no recoverable `Memory::grow` or
allocation error may remain. Physical capacity reserved during preflight is not canonical graph
state and may be retained after rejection. The paired allocator and bucket-segment boundaries
below implement this requirement. General native multi-store W2 admission remains planned.

**Allocator paired publication (implemented).** `FreeSpanPreparation::ready` and
`PreparedFreeSpans::publish` are the single record/bin/by-start publication path used by scalar
release, whole removal, prefix split, prefix restore, exact pair replacement and grouped segment
replacement, including adjacent coalescing. Its private prospective edit validates record IDs/bin
links, checked counters and range arithmetic, and the fully backed source-record extent. It
prepares the final heap maximum without changing cache contents, reserves backing and scratch,
preencodes every record/bin/header write, and obtains the existing paged map's complete
`PreparedEdits` before the first canonical write. Publication performs only fully backed encoded
writes and consuming index publication. The prepared map loan is consumed before cache
installation; installation uses prepared candidates without reading the guarded map. The owner
preparation retains its `RefMut` for the synchronous window and releases it when discarded.
Returned `Err` preserves original canonical bytes, spans, summaries and heap candidates/ready flag;
backing or scratch capacity may remain. There is no IC rollback assumption.
`OutOfMemory` and `IndexFull` are non-persistent allocator errors, not stored variants. The record
and index layout remains V1. `reserve_for_releases` reserves physical backing only, not directory
admission or scratch, and is not a ready publication receipt. Restore shares release's overlap
validation, so an adjacent remainder cannot hide an intervening free span. Contiguous record
encoding/decoding remains owned by the existing record type.
[Native rejection/reopen evidence and allocator cost disposition](../evidence/adr0097-allocator-publication-preflight.md).

**Bucket-segment publication (implemented; scoped validation and review complete).** `LabelBucketStore` now owns one
current-source `SegmentRewritePlan` for normal compact/clear/insert/remove and bypass conversion.
Grouped targets share one complete final segment image; repeated targets reject before reservation.
Source rows, owner identity and descriptors are revalidated at reserve and ready admission.
`label_bucket_descriptor_span` checks that every nonempty source live-plus-slack range ends within
logical `elem_capacity`; planning, retirement preparation and in-place insertion share this check.
Backing for live descriptors alone cannot admit slack that overlaps an appended destination.
`FreeSpanStore::prepare_replacement` tentatively selects the actual free prefix or append origin
and prepares every old descriptor-span retirement together. Discard consumes no canonical prefix
and publishes no append accounting, so it requires neither a prefix restoration nor a suffix free
entry. Selected prefixes are excluded from the final retirement image; old ranges retire only
after all live vertex links have moved.

The slab writer owns checked offsets/backing and the encoded header. `VertexStore::prepare_set`
owns checked existing-row addresses and encoding; unsupported accessors reject before publication.
`ReadySegmentRewrite::publish` consumes only backed slab bytes, prepared vertex writes and the
allocator receipt, in that order, and returns `()` with no growth, encoding or recoverable error.
The normal insertion slow path also prepares its return locator before publication. In-place
insertion retains its separate no-relocation guard. Layout, leaf geometry, queue and width rules
are unchanged. Scalar and grouped allocator writes share one ready/publish owner, reusing the
encoded prospective image and retaining exact prior-value/index/cache admission. Native
owner/allocator/crate tests pass, including independent grouped expectations and immediate peer
checks.0393 closes strict LARA lib/test Clippy, native708 and workspace formatting; independent
retained-test and diagnostic-cleanup review verdicts are APPROVE. Production behavior is unchanged
by that cleanup. [Current validation evidence](../evidence/adr0097-bucket-segment-publication-preflight.md#validation-closure-0393).
The residual scalar benchmark cost is explicitly user-accepted to retain necessary safety, not
proved instruction-by-instruction necessary. [Performance decision and remaining functional gates](../evidence/adr0097-bucket-segment-publication-preflight.md#performance-acceptance).

**W2 scope still planned:** grouped edge-leaf/tiny geometry publication, outer graph allocation-origin
reservation/abort proof, queue ownership, Graph first-write admission and live width declaration
are not established by these allocator/descriptor boundaries. [0394's geometry unit and stop proof](../evidence/adr0097-bucket-segment-publication-preflight.md#planned-tinyleaf-geometry-0394)
plan one same-leaf tiny group or first pin, including virtual mate extents and aggregated leaf
counts, before canonical writes. It is not implemented: native proofs reproduce capacity publication
before typed count rejection and successful earlier-label promotion that strands older residents
before the new first-non-tiny cover. [Plan0395](../../plans/0395-pinned-vertex-physical-layout-preparation.md)
uses the existing compact resident-copy/position/commit owner as the required physical-layout
prerequisite. Its revised, r5-approved draft boundary requires a non-publishable
desired logical-shape component and one physical-only ready vertex/selected-leaf unit that owns
all payload/header/row/count/pin/retirement admission before publication, including the existing
adjacent-prefix expansion choice through the same guarded span preparation. That choice needs
an owning guarded physical replacement entry at the current free-span owner, not a best-fit
substitution. Earlier r4 findings required original-free subtraction and successful exact owned
retirement; completed r5 approves that draft correction (`W/prerequisite-review-r5-completion.json`).
Allocated0395 implements `FreeSpanStore::prepare_physical_replacement` with that original-source
projection, one guard, shared prefix/coalescer image and ready source witnesses. Buffered
`EdgeSlabStore::prepare_physical_image` now checks every supplied range/backing before payload
writes, then installs one header; descriptor segment rewrites share it instead of a separate
single-range constructor. The physical graph checkpoint adds a nonpublishing desired-shape copy
component and one canonical `prepare_physical_layout` constructor. Ordinary rewrite, disjoint
relocation and overlapping leaf slide share `ReadyPhysicalLayout::publish`: all participants admit
payload/descriptor/vertex/pin/count/span images before the first write, then publish one header and
count image before allocator retirement. For an unpinned overlapping vertex rewrite, compact excludes
the entire final live destination cover, including reserved slack, from old candidate retirement;
the allocator then independently subtracts original canonical-free holes. Current-block/adjacent
leaf moves retain their block and do not retire it. Duplicate finalizers and per-vertex slide deltas
are deleted. Leaf preparation shares one global source snapshot; raw overlapping sources are buffered before
publication. Native715, strict Clippy and formatting pass with allocator34/bucket17 retained; all
seven contract identities exist, including late rejection, changed source, cache/drop and bounded
premature-write mutation assertions. Existing layout/index and strict retirement errors remain.
The frozen64 r4 controls measured the new whole-leaf unit at slab1,530,362/tree1,577,466 instructions.
I2's source-bound controls after the overlap-retirement and metadata-admission corrections are
slab1,531,031/tree1,578,135, growth0; both remain below BEFORE1,826,569/1,842,268. The default-edge
singleton also reserves fallibly; participant sorting allocates no scratch and explicitly preserves
canonical ordinal order for equal destination anchors. Source collection, placement and retirement
scratch reserve fallibly.
A shared scratch-admission inlining correction reduces the new prefix
control from1,054,418 to1,048,658, +20,730/+2.0167% versus BEFORE1,027,928. The user explicitly
accepts that known trade-off for the shared implementation/safety contract, without claiming every
residual instruction is indispensable. `physical-layout-user-cost-acceptance-u1.json` binds the
separate decision to unchanged I2 source/Wasm/controls; it is not inherited0386 tolerance or a
future-regression waiver. Native memory-boundary replay supplies read/write and retained-buffer
observables without instrumenting those Wasm closures. Completed I2 implementation review is
APPROVE IMPLEMENTATION ONLY; its original NEEDS USER DECISION cost verdict remains immutable.
Final structural/preservation closure is bound by `physical-layout-final-closure-u1.json`. The unpinned left/right
regression now proves exact retire coverage, count/pin/cache/run ownership, reopen and
reuse of only freed slots within the existing fixture family (23 graphs/368 memories/14 reopens).
See `physical-layout-implementation/physical-implementation-i2-fix-checklist.json` and the source-bound
I2 Wasm/control receipts and `physical-implementation-review-i2-{report.md,completion.json}` under its
evidence root; earlier publisher/r4 evidence remains immutable. Approval-status updates do not change
the reviewed source/execution contract.
0395's physical prerequisite is CLOSED.0394 received explicit implementation allocation after
completed post0395 Q1 review: APPROVE DRAFT BOUNDARY, exit0/101.35s, ZERO tools, no required P0/P1/P2
(`geometry-copy-composition/rescope-review-q1-{report.md,completion.json}`). Its historical restart P1
stopped on the mode-writer source defect, now resolved by0396. Fresh0394 source/native/performance
baseline admission remains required before geometry work. That draft reuses desired resident-copy admission under one
source-bound logical geometry/header/count/pin/allocator unit and one surviving compact publisher;
canonical physical-only factory restrictions and nonpublishable standalone copy components remain.
Earlier-label scalar/current-caller success must now be proven with retained bytes moved into the
unchanged descriptor-order cover rule, not converted into append-only rejection. Retained slab/
combined-root scratch is accounted separately from four-target tiny transcription. First-pin remains
CsrEdge-generic; live width and outer operations remain excluded. Historical baseline715/planned728
is not the post0396 inventory: current723 plus13 planned geometry identities implies736. The actual
degree4→5 control is retained for prerequisite measurements, not geometry implementation approval.
P1 retains that correction and BEFORE190,825,723 instructions (physical controls1,531,031/1,578,135;
export-name bytes19997). Its first-pin probe passes the new count-rejection test but regresses an
existing success: original pin entry already has start256/total80/capacity272, while compact's
checked source would infer end336. `restart-p1/{rejected-pin-probe,baseline-pin-problem}.json` under
`geometry-copy-composition` bind the candidate and exact original-path diagnostic. Subsequent R1
now proves the producer defect, `16−5+(5+64)=80`, with no edge allocation or pin growth; see the
[mode-transfer diagnosis](../evidence/adr0097-pin-extent-source-diagnosis.md) and
`pin-extent-source-r1/stage-cause.json`. Readers must share the checked assigned-range source after
writer repair. No bounds relaxation, counter reset, undeclared relocation/storage-layout fix or
existing-test weakening is accepted.
The geometry prototype and temporary RED/diagnostic suffix were restored; no0394 production geometry,
AFTER or implementation approval is claimed.0396 separately implements the diagnosed mode-transfer
prerequisite without changing persisted layout. Its tree-sibling cleanup/retirement is independently
covered, not inferred from the ordinary roundtrip; its additional paths do not widen Q1's permission.
[GAP-LARA-TINY-GEOMETRY](../implementation-gaps.md#gap-lara-tiny-geometry--tiny-promotion-publishes-before-complete-geometry-admission)
records exact failed receipts and restored diagnostic source. Tiny/logical geometry remains
unchanged;0395 does change the physical-only copy/admission/publication paths.
General relocation, complete insertion/materialization and paired orientation atomicity remain
separate boundaries; neither the stopped tiny unit nor the completed physical-only prerequisite
certifies those outer operations.

**Commit order invariant** (from `lara.rs`): relocate and rewrite all live pointers first; **only then** `release_span` old physical ranges. Queries never observe free-span slots as live adjacency.

**Value-span replacement (implemented in the spill worktree).**
`LabeledLaraGraph::publish_bucket_inline_property_bytes_span` owns descriptor publication followed by
retirement of a changed, nonempty source span through `EdgeInlinePropertyBytesStore`. Scalar admission,
value-slab compaction and batch replacement paths share this boundary. Current batch admission
reaches Slab/SlabHoles, not the disconnected ExpandedSlab/RelocatedSlab machinery: runs requiring
overflow return `SpillRunDeferred` before mutation. Batch commit accumulates checked value-byte
accounting and relative edge-span coverage per owner before writes; descriptor count is preserved.
Callers reserve physical retirement capacity before mutation; this alone is not a complete
allocator ready receipt. Batch preflight reserves at most one release
record per New/Reallocated run, for source retirement or consumed-free-prefix rollback. GrowInPlace
needs none. Rollback restores consumed free prefixes and rewinds the implicit tail; it must not also
register the rewound tail as free, which would give the same bytes two owners. Scalar admission checks
the final vertex allocation delta before allocating a destination. Once the replacement is backed,
publication and retirement are required to be infallible commit work;
a post-preflight failure is an invariant violation, not a recoverable error after publication.
General native directory/scratch admission before the descriptor write remains part of the planned
grouped W2 first-write gate; the implemented allocator boundary does not certify that outer gate.
A sufficient span is retained, and in-place growth never retires its live source. Slab compaction
consumes registered free spans; it does not discover orphaned prefixes. Fresh state is required for
experiments that previously leaked those bytes; no orphan recovery or layout change is introduced.
[Repeated-relocation, failure-boundary and fold-cost evidence](../evidence/adr0097-value-span-retirement.md).
[Batch replacement, reservation and rollback regressions](../evidence/adr0097-batch-value-span-regressions.md).

**Labeled note:** per-vertex `release_vertex_edge_span_footprint` on routine growth is **not** this contract; see [ADR 0001](../adr/0001-labeled-segment-slide.md).

**Reopen integrity (composite + paired regions):** a composite store (`EdgeStore`, `LabelBucketStore`, `EdgeInlinePropertyBytesStore`) and each graph that owns several of them (`LaraGraph`, `LabeledLaraGraph`) span stable-memory regions that must move together. On `init` the required regions are either **all empty** (create fresh) or **all populated** (reopen); a partially populated set is rejected (`*::InitError::PartialLayout`) instead of silently recreating and overwriting live regions or pairing an empty vertex column with live edge state. The check is applied at the graph-owned boundary too, so all subsystems go Fresh or Reopen together. The `FreeSpanStore` records header and its `free_span_by_start` index are a **paired** region: reopen rejects one-sided loss and re-runs `validate()` plus a `by_start.len() == active_count` check, so a stale or empty index cannot hide live spans and let the allocator hand out the same physical range twice. `FreeSpanStore::validate()` proves the bin↔index bijection by a **sorted merge**: it walks the size-class bins once collecting `(start_slot, id)` pairs, sorts them, then compares them against a single ascending sequential scan of `free_span_by_start` (via the paged map's forward `iter()`), advancing the index cursor at most `active + 1` times. This is `O(active)` reads plus an in-heap `O(active log active)` sort and avoids the per-record random index lookups the earlier check used; on the large reopen path (`bench_lara_free_span_store_reopen_*`) it roughly halves validation instructions at the cost of one transient `O(active)` pair buffer. **Declared reopen envelope (GAP-2026-07-11-005):** up to 262,144 non-coalescing active free spans per store must validate within 1.0B wasm instructions (~2.5% of the 40B update ceiling; the labeled graph's three stores bound its worst-case preflight share at 3.0B inside the 5B headroom) with ≤8 MiB transient heap (the exact-capacity 16 B/pair buffer peaks at 4 MiB). Measured scale probes (`reopen_16384/65536/262144`) confirm ~2,956 instructions/span — essentially linear with a small sort factor: 46.35M / 189.53M / 774.92M instructions respectively, so the declared gate passes with margin and the fail-closed contract is unchanged. Fragmentation beyond the declared level is outside the supported upgrade envelope rather than trapped.

**Layout/version skew at the upgrade boundary:** every store header carries `magic` + `LAYOUT_VERSION` + `stride` (= `V::BYTES`), and `init` rejects a mismatch with a typed `InitError` (`BadMagic`, `IncompatibleVersion`, `StrideMismatch`) rather than decoding old-width rows as the new layout. This makes the header — not an ad-hoc schema-version cell — the single source of truth for on-disk row compatibility. A layout-changing upgrade shipped without a stable-memory migration is therefore caught at reopen, not as a silent misread. The graph canister forces this check at the upgrade boundary: `post_upgrade` calls `ensure_graph_initialized()` so a skew traps immediately with an actionable message (`graph stable layout is incompatible with this canister build (...); a stable-memory migration is required`), instead of lazily on the first post-upgrade query.

**Backing-memory-size guard at reopen:** after the magic/version/stride checks pass, the segmented inline-property-bytes log store (`InlinePropertyBytesLogStore`) and `FreeSpanStore` additionally verify that the backing memory is at least as large as the layout the header declares (`memory.size() * WASM_PAGE_SIZE >= required_bytes(header)`), returning a typed `InitError` (`OutOfMemory` / `InvalidLayout`) when it is not. These stores address per-segment slots at computed offsets (`HEADER_SIZE + leaf * segment_block_size + ...`); a truncated backing region or a corrupt `segment_count` would otherwise pass the header checks and only fail later as an opaque out-of-bounds trap on the first segment read. The guard turns that into an actionable reopen error.

**`value_blobs` asymmetry:** the inline property bytes blob map is excluded from the required-region set because a populated inline property bytes store with no wide-inline-property-bytes blobs legiticounterpartly leaves it empty. `EdgeInlinePropertyBytesStore::init` still enforces the asymmetric rule: when the required regions are **Fresh**, `value_blobs` must also be empty (a surviving blob region alongside empty required regions is partial loss); when they are **Reopen**, `value_blobs` may be empty or populated.

**Best-fit completeness:** `take_best_fit` / `take_best_fit_whole` / `peek_best_fit` use a bounded per-bin scan to approxicounterpart best-fit cheaply, but must never report "no fit" while a fitting span exists in the start size-class bin. When the bounded scan finds nothing, the search continues over the remaining bin entries for the first fit, so allocation never forces an unnecessary slab/`elem_capacity` growth.

---

## LARA stores (edge slab side)

| Store                               | Contract                                | Scan?                     |
| ----------------------------------- | --------------------------------------- | ------------------------- |
| `EdgeStore`                         | Live edge bytes                         | Yes (via vertex row)      |
| `counts_store`                      | PMA `actual` / `total`; leaf rows canonical, internal rows derived (repaired on demand) | No                        |
| `log`                               | Per-leaf overflow entries               | Yes (via `log_head` only) |
| `span_meta`                         | Leaf `physical_start` when order breaks | No                        |
| `free_spans` / `free_span_by_start` | Retired physical ranges                 | No                        |

---

## Bidirectional counterpart contract (current implementation)

Bidirectional LARA stores only the forward and reverse canonical adjacency projections. It does
not allocate a counterpart index, locator, blob, free-span store, or adaptive publication state.
`CounterpartScan` derives the equal-neighbor `PairOrdinal` from live logical bucket order and
selects the corresponding occurrence in the other projection. `canonical_handle` validates the
returned owner, label, orientation, target, and live relation before exposing it to Graph.

The paired owner coordinates canonical writes and deferred PMA maintenance. Reverse slot movement
is internal to LARA; Graph sidecars are updated from exact logical locations and never from a
persistent counterpart mapping. COUNTERPART-named storage, promotion, invalidation, rebuild, publication,
and measurement fixtures were removed because no adaptive algorithm has been accepted by ADR 0048.

A future ADR may investigate an adaptive accelerator only after measuring byte footprint, lookup
runtime, rebuild cost, and failure-atomicity against this exact scan. Such work is not part of the
current LARA contract and must not add a second source of edge identity.

## What is IC-specific (substrate only)

These are **implementation choices for Gleaph on canisters**, not part of the LARA algorithm definition:

- `ic-stable-structures::Memory` and stable memory region wiring
- Canister upgrade / persistence lifecycle
- `canbench` / Wasm benchmark harness

Changing substrate (e.g. host-side persistent mmap) should preserve the four contracts above.

---

## Labeled LARA (current alignment)

| Layer                                      | Status                                                                                                                          |
| ------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| Scan (`LabelBucket`, `LabelEdgeSpan`)      | Aligned with DGAP vertex + per-label windows; degree ≤ 4 buckets scan descriptor-inline (tiny mode, ADR 0096 — zero slab slots, no log, byte-28 used width bounds the inline prefix) |
| Overflow                                  | Bucket-owned spill runs ([ADR 0097](../adr/0097-per-bucket-spill-runs-replace-the-shared-overflow-log.md)); physical relocation retains their ordinals |
| Segment physical (rope) for **edge bytes** | **Implemented** — PMA leaf block per [ADR 0001](../adr/0001-labeled-segment-slide.md); per-vertex sub-ranges inside pinned leaf |
| Free-span usage for labeled edge bytes     | **Implemented** — segment footprint on leaf relocate; per-vertex peel only for unpinned legacy spans                            |

Inline property bytes slab ([labeled-edge-inline-properties.md](./labeled-edge-inline-properties.md)) follows the same bucket-local logical edge association as edge bytes. `ORDER BY INSERTION` compaction preserves that live order; `Unordered` tombstone reuse and swap-compaction may change physical order but must move the corresponding inline property bytes with the edge. Physical alignment with leaf rope is part of the labeled migration.

Hybrid value-batch traversal owns dense admission, ordered slot/value pairing, callback termination
and phase-one scratch/replay lifecycle; the implemented reader contract is in
[ADR 0097 §7](../adr/0097-per-bucket-spill-runs-replace-the-shared-overflow-log.md).
Its nonzero-property and selected-topology witnesses are distinct from width-zero topology scans
and bounded inline edge-range visitors. [Evidence and remaining gates](../evidence/adr0097-current-survey-hybrid-batches.md).

**In-place descriptor insertion validates before publication.** `LabelBucketStore::insert_label_bucket_at`
validates the complete old descriptor row and prepares a valid updated normal vertex before writing
the changed suffix. At the `LabeledVertex`-owned count limit, `RowDegreeOverflow` leaves the vertex
and backed descriptor memory unchanged, even with a spare physical slot. This store-level boundary
does not establish general public-insertion atomicity.
[Rejection witness and validation](../evidence/adr0097-descriptor-rejection-crossover.md).

**Compaction completion preserves observer replay.** The movement contract and non-forcing
completion semantics are defined in [ADR 0097 §7](../adr/0097-per-bucket-spill-runs-replace-the-shared-overflow-log.md).
`Finished` cannot silently remap canonical ordinals while external sidecars/postings retain old
keys. The shared physical publisher used by completion, peer cascades and leaf relocation no
longer has a logical-packing mode. [Bounded owner/observer evidence](../evidence/adr0097-compaction-movement-publication.md)
is not general caller/failure-atomicity or performance acceptance.

**Homogeneous bypass insertion is tail-only (GAP-2026-07-11-004).** A default-label bypass row may extend its contiguous slab region only while it is the tail vertex; extending a non-tail region forces every later row's origin to be rescanned and rewritten, which measured linearly (~1.08M instructions per insert at 4,096 successors). The labeled insert dispatcher therefore promotes a non-tail bypass row to bucket mode — via the existing preflighted `promote_bypass_to_bucket_mode` transition — before its next same-label insert, so per-insert cost is bounded by the owning PMA leaf/segment rather than vertex count: 343K / 363K / 382K instructions for 16 inserts at 256 / 1,024 / 4,096 successors (`bench_labeled_non_tail_bypass_insert_*`). While the row remains the tail, same-label inserts keep the direct slab fast path unchanged.

**Bypass-origin geometry contract (Plan 0341, GAP-2026-09-07-001 bypass side).** A default-label
homogeneous bypass row stores total logical backing width in `stored_slots`: initialized slab
prefix plus used spill rows. Its initialized slab region is
`[base_slot_start, base_slot_start + stored_degree − run rows)`; the run is separate.
Live rows are selected by tombstone state, not by taking the first `degree` positions.
Removes tombstone in place and preserve stored width while decrementing live degree, so
`stored_slots − degree` counts tombstones across prefix and spill. The shared initialized-extent
projection and range validation are defined in [ADR 0097 §7](../adr/0097-per-bucket-spill-runs-replace-the-shared-overflow-log.md).
Capacity-window limits are not initialized extents. A retained run owns subsequent appends even
when a tail capacity window offers slab space: extending that prefix would shift all existing
spill ordinals. The common core insertion decision excludes slab append for active runs, and
preflights row growth before modifying published storage. Run-class exhaustion keeps the
existing typed promotion outcome; it does not force a fold or reinterpret capacity as content.
The tail, same-label four-byte caller now consumes that outcome through a prepared tree
transition including the pending append. Wide edges, arena exhaustion and other caller shapes
remain separate incomplete contracts (ADR 0097 §6); typed rejection alone is not automatic promotion. Bypass-to-bucket conversion transfers the initialized prefix and
run unchanged, including zero-live retained runs, then clears the old vertex reference.
The bucket-to-tree promoter admits using the original initialized prefix plus used spill rows,
not live degree. It preserves that high-water extent and surviving ordinals, writes native edge
leaf tombstone counts, and maps sidecars through their independent source prefix/run. Both target
streams are unpublished until transcription succeeds; preparation errors release target allocations
without folding or releasing source runs. For tail four-byte bypass class exhaustion, the same
owner prepares native storage plus the pending append, then prepares bucket capacity before
publishing the final tree directly. Allocation failure leaves the original bypass canonical;
there is no intermediate published conversion. Both streaming and buffered leaf relocation
snapshot and republish normal and bypass prefixes before retiring their former footprint, retaining
runs and ordinals. Placement uses the same physical widths as admission; logical resident counts
still govern the existing reservation policy and normal slab promotion threshold. Explicit
compaction remains separate. The late bucket-reservation failure witness checks prepared-resource
cleanup, byte-exact source prefixes, a cached peer and retry. See the
[follow-up evidence](../evidence/adr0097-normal-relocation-header-reads.md) for tested scopes and
remaining arena, other-caller and broader atomicity limitations.
Every later tail row's `base_slot_start` anchors
at or after this row's region end: `bump_successor_origins_after_bypass_end` (bypass.rs:39-55) only
ever RAISES a later row's origin to `region_end` when the region grows, never lowers it. Therefore:

The following span-shift/shrink rules concern slab-only rows. With a retained run, changing
prefix width changes run ordinals and requires the existing compaction/movement contract.

- **(a) In-row slot shift is safe.** Moving a live slot `j` to an earlier free slot `j′` within the
  SAME row changes no other row's origin — the row's `base_slot_start` and every later row's origin
  are untouched. This is the precondition that makes an in-row left-pack safe where a cross-row
  rewrite is not (a cross-row rewrite would have to update later origins via
  `bump_successor_origins_after_bypass_end` semantics, the O(V) cost GAP-2026-07-11-004 records).
- **(b) Shrinking `stored_slots` is safe.** Dropping trailing dead slots (setting
  `stored_slots = degree`) never moves a later origin: the region end only grows on insert, and the
  shrink keeps the freed gap as PMA slack.
- **(c) Extent changes must publish atomically.** Descending-scan consumers (ADR 0022's recorded
  fallback) map positions via `extent − 1 − slot` with the CURRENT extent, so any extent change must
  be a single atomic descriptor publish (`vertices.set`) — no intermediate state may mix the old
  extent with shifted slots. The left-pack writes the shifted slots and tombstone-fills the vacated
  tail BEFORE the single `vertices.set` that publishes `stored_slots = degree`.

This contract is what the `compact_default_bypass_row` step (compact.rs) must satisfy, and it is why
every existing edge-span compactor short-circuits on `is_default_edge_labeled()`: a cross-row
rewrite of a bypass row would violate (a) by moving another row's origin.

---

Plan 0158 evaluates a topology-aware policy: ScanOnly for low-degree/cold buckets, rank-indexed
only where measured byte and runtime gates pass, and compressed candidates only with proven
random-access invariants. Elias–Fano, restart-point delta coding, and shared-orientation maps are
measurement-only candidates; no caller activation follows from this plan.
The first candidate slice adds measurement-only restart-point signed delta sizing for arbitrary
rank sequences and monotone-only Elias–Fano sizing. Elias–Fano rejects non-monotone input rather
than reordering rank semantics; neither model is a production wire format.
On real fixtures, directed-high yielded 1,792 bytes for delta/restart and 1,800 bytes for the
conservative shared-orientation model, but only 3 of 128 sequences were monotone. Parallel-32
yielded 96 bytes for delta/restart, 84 bytes for shared orientation, and 32 bytes for Elias–Fano.
Elias–Fano therefore needs per-bucket fallback and cannot be a universal format; shared
orientation remains a measurement-only candidate.
The focused model probes measured 635.20K instructions for directed-high and 25.98K for
parallel-32, with zero heap and stable-memory page growth. These are candidate-evaluation costs,
not production lookup costs; runtime admission therefore remains a separate gate.
The restart candidate also has a measurement-only bounded reconstruction model: lookup starts at
the nearest restart and reconstructs at most `restart_interval - 1` deltas, with exact parity and
u32-boundary tests. It is not a serialized decoder or production format.
Focused restart reconstruction measured 8.59M instructions for directed-high and 690.02K for
parallel-32, with zero heap/stable-memory growth, versus decoded rank lookup at 1.56M and
323.90K. The restart candidate therefore fails the current runtime gate even where its logical
bytes are smaller.
The shared-orientation lookup model measured 672.22K instructions for directed-high and 175.43K
for parallel-32, with zero heap/stable-memory growth. It is below decoded rank lookup (1.56M and
323.90K) and its logical esticounterpart is smaller (1,800 versus 2,840 bytes; 84 versus 128 bytes), so
it is the only remaining compressed candidate passing the current measurement gates. It remains
measurement-only pending serialized locator, stale/malformed fallback, and production-layout
accounting.
The measurement candidate also round-trips through a strict temporary byte model with header,
ordering, width, truncation, trailing-byte, and rank-parity checks; it is not a stable wire format.
The decoded model matches canonical occurrence-rank counterparts for every identity in the
directed-high and parallel-32 fixtures and rejects out-of-range ranks.

Plan 0159 adds a measurement-only sampled paired-residual model. It stores block-local signed
`reverse_slot - forward_slot` values in 8/16-bit modes and falls back to raw counterpart slots. The
current logical esticounterparts are 2,696 bytes (21.06 B/edge) for directed-high and 60 bytes
(1.88 B/edge) for parallel-32 at block sizes 32/64. Higher-degree parallel fixtures show
checkpoint amortization (parallel-128: 276 -> 164 bytes; parallel-256: 532 -> 308 bytes for
B=8 -> 64), while directed-high is flat because its endpoint pairs are mostly single-rank groups.
Focused direct-offset lookup probes are 772.60K and 212.29K instructions respectively, with zero
heap/stable-memory growth. A bounded local-scan probe on parallel-32 measures 579.40K instructions
at B=8 and 1.26M at B=32/64, exposing the space/runtime trade-off. The temporary residual codec is
strict for residual and raw-fallback blocks; raw fallback carries an explicit reverse stream because
absolute counterpart slots cannot be derived by negating a residual. The model remains a candidate and is
not a production format.

Plan 0160 adds a measurement-only `SharedOrientation` policy candidate behind byte and runtime
gates. It is eligible only for dense, sufficiently requested buckets with exact/fail-closed
evidence; ScanOnly remains the fallback. This selector does not alter the production LARA layout
or persist a mode.

Plan 0160's initial common-fixture comparison reports shared-orientation at 1,800 bytes / 672.22K
instructions for directed-high and 84 bytes / 175.43K for parallel-32. Rank-indexed reports
2,840 / 1.56M and 128 / 323.90K; sampled residual reaches 60 bytes on parallel-32 but its
bounded local scan is 1.26M instructions. These are benchmark-only inputs to the threshold gate,
not production storage esticounterparts.

The undirected-high fixture reports 1,560 bytes for rank-indexed and treats shared-orientation as
unsupported because that model requires directed counterpart groups. Undirected adoption remains a
separate policy decision.

Plan 0161's initial orientation-free pair-rank accounting reports 1,544 logical bytes on
undirected-high versus 1,560 for rank-indexed. Pair-rank lookup measures 721.26K instructions,
versus 945.74K for rank-indexed and 16.83M for ScanOnly, with zero heap/stable-memory growth.
A synthetic 128-edge reordered exception pair measures 1,044 logical bytes and 118.07K lookup
instructions, also with zero heap/stable-memory growth; an explicit mismatch budget controls
whether such a pair is accepted. Persistent mutation maintenance and allocator costs remain
outside this measurement-only slice.

Plan 0162 measures a block-local permutation fallback for reordered undirected pairs. On a
synthetic 128-edge reversal, logical metadata is 212/180/164/156 bytes at block sizes 8/16/32/64,
while lookup is 188.72K instructions for each size with zero heap/stable-memory growth. This
remains a benchmark-only candidate and is not a stable LARA layout.

The topology synthesis is now explicit: low-degree/cold buckets, whether directed or undirected,
remain `ScanOnly`; dense directed buckets prefer the measured `SharedOrientation` candidate when its exact/fail-closed gates pass;
aligned undirected non-self buckets prefer pair-rank; reordered undirected pairs may use a bounded
block permutation exception; undirected self-loops require no counterpart metadata; and sparse-slot or
mixed-label buckets are evaluated independently. These are candidate precedences only. Shared,
pair-rank, and block-permutation formats still require mutation maintenance, stale/rebuild
handling, and stable-layout accounting before ordinary callers can activate them.

Plan 0181 adds an owner-facing physical-slot reader for slab and spill locations. The current
Published bridge uses it only for singleton counterpart buckets; mixed-neighbor validation keeps a
full scan because exact equal-neighbor count and rank cannot be derived from bucket degree alone.
This is a transitional, crate-private implementation path, not the target query contract of ADR
0048/0050. The bridge remains until `counterpart.rs` migrates singleton validation to the logical read
surface; it must not become a Graph, Router, or graph-index identity API.

Plan 0163 confirms the self-loop shape boundary with isolated fixtures: directed self-loops have
two orientation rows, whereas undirected self-loops have one row and zero counterpart metadata. Plan
0164 adds a real isolated two-label fixture and a feature-gated physical slab/spill location reader;
spill row indices are high-bit encoded only in measurement identities.

The measurement gate can encode directed self-loops through the directed rank adapter and confirms
that undirected self-loops carry no per-edge counterpart payload. The mixed-label fixture keeps both label
buckets independent, and sparse-slot uses real deletion-churn spill-run locations rather than
logical live ordinals.

Synthetic topology probes measure sparse directed slots at 192 B ranked versus 148 B shared; the
corresponding lookup probes are 302.38K ranked and 171.32K shared instructions (ranked encoding
alone is 81.12K). The real mixed-label fixture remains separate at 52 B shared versus 96 B ranked
per label, with 350.59K shared versus 594.29K ranked instructions for a matched 4-edge-per-label
probe; its persisted ScanOnly counterpart is 15.94M instructions for 1,024 requests. The 190.77K/315.96K
pair is synthetic alternating-lookup evidence. The real sparse fixture measures 128 B ranked
versus 84 B shared and 300.35K versus 175.43K lookup instructions for 32 live edges per
orientation; its persisted ScanOnly counterpart is 45.59M for the same request count. These numbers are
candidate evidence only and do not permit cross-label sharing in the production layout.

Plan 0165 connects these real rows to the measurement-only adoption gate. Sparse slots and each
mixed-label bucket are evaluated independently: `SharedOrientation` is tried after the request,
degree, byte, and exactness gates; `RankedPacked` is the bounded fallback when its own gates pass;
otherwise the bucket remains `ScanOnly`. No metadata is shared across labels, and this precedence
does not activate an ordinary caller.

The cardinality policy is now explicit for the planned persistent layout. It counts live logical
edges per `(orientation, leaf, owner, label)` bucket, excluding tombstones and physical slot
capacity. The initial hysteresis defaults are `PROMOTE_MIN_LIVE_EDGES = 32` and
`DEMOTE_MAX_LIVE_EDGES = 16`. Below the promote floor a bucket is definitively `ScanOnly`; at or
above it, promotion still requires the exactness, stale, byte, and request/update amortization
gates. A published bucket is demoted at or below the demote floor or whenever a gate fails.
ScanOnly buckets are omitted from the blob directory, and a leaf with no indexed buckets allocates
no blob; the five-byte leaf locator remains the only derived row. These constants are policy
defaults to be confirmed by the adoption benchmark, not serialized wire fields. Plan 0172 now
implements this boundary in the measurement-only adoption gate and sparse footprint accounting;
production admission and codec changes remain deferred.

Plan 0166 adds deterministic measurement traces for one insert, delete, and reorder on the real
identity sets. Rebuilding three trace states costs 95.16K instructions for SharedOrientation versus
235.15K for RankedPacked on sparse slots, and 23.08K versus 43.90K for one mixed-label bucket.
Stale detection costs 468.95K instructions for sparse and 217.17K for mixed labels. The values are
charged only through an explicit read/update amortization helper; malformed or
cardinality-mismatched traces fail closed. Canonical LARA state and production stable layout are
untouched.

Plan 0167 charges the real canonical mutation boundary as well: sparse insert/delete/extract/rebuild
measure 72.74K / 162.18K / 126.71K / 144.90K instructions, while the mixed-label trace measures
60.96K / 35.70K / 26.19K / 18.25K. The 4,171 stable pages reported by these fixture runs are
setup allocation for measurement memory, not logical candidate size or production allocator
evidence. No counterpart metadata is published by this probe.

Plan 0168 applies the amortization gate: the sparse integrated cost is 506.53K instructions versus
45.59M for ScanOnly, and mixed-label is 141.10K versus 15.94M. Both SharedOrientation candidates
break even at one read per canonical update, subject to byte, exactness, stale, and fallback gates.
This remains measurement-only; no candidate is persisted or activated for ordinary callers.

Plan 0170 implements the first persistence slice as an isolated envelope codec and fixture-backed
stable map only; it does not allocate production counterpart regions or connect callers. The production
design keeps magic/version once in the region header, while locator metadata owns lifecycle,
candidate, epoch, identity, cardinality, offset, and total length; per-entry magic/version framing
is intentionally omitted.
The isolated fixture uses a fixed 32-byte region header matching existing LARA byte-store headers,
a 22-byte fixed locator value, and a separate raw payload region; it is not a production layout.
This bucket-locator/raw-payload split is not the selected production layout and does not allocate or
register production `MemoryId`s. Plan 0171 confirms the existing `CounterpartStorage` owner as the
production baseline: one five-byte locator row addresses one orientation/leaf and its blob
directory contains all indexed buckets for that leaf. Reopen and publication use the existing
four-region composite boundary. Plan 0175 now uses the compact blob
format at that owner: the 5-byte leaf locator remains unchanged, and the blob
header (`bucket_count` and `total_length`) and targets approxicounterpartly 15-byte directory entries
(owner 4, label 2, packed flags 1, cardinality 4, mapping offset 4), deriving mapping length from
the next offset/blob end. Its logical overhead target is `13 + 15B` bytes per leaf versus the
current `29 + 20B`, a saving of `16 + 5B` bytes before allocator and MemoryManager overhead.
Persisted bytes use this compact format exclusively. Plan 0173's
compact fixture measured 701 bytes for three indexed buckets versus 732 bytes for the historical
baseline, and 6,847 versus 7,571 instructions for encode/decode. The full crate canbench
sweep could not persist because the unrelated deferred undirected insert benchmark traps with
`CollectAllocationOverflow`; the focused compact/baseline probes passed.
Plan 0169 consolidates the persistence design: canonical LARA owns truth, while derived counterpart state
is one versioned record per orientation/leaf/owner/label bucket. Region metadata carries candidate
kind, lifecycle, topology identity, canonical epoch, cardinality, blob offset, and total length.
Proposed bounds are 65,535 entries and 2 MiB payload per bucket; overflow or malformed
records fail closed to `ScanOnly`. Mutation makes the derived record unavailable before canonical
commit, and publication occurs only after a complete rebuild validates the epoch, topology, and
candidate shape.
Interrupted or stale rebuilds are discarded or retried from canonical rows. This is a design
contract, not an implemented stable layout; future format changes use a fresh version/reset
boundary under ADR 0039. Checked locator ranges, canonical epoch, cardinality, and candidate-shape
validation reject malformed, stale, truncated, or oversized records before a published value is
returned.

## Capacity bounds are blessed bounds (general rule)

A number that limits **how many of something can exist** is a capacity bound, and a capacity bound is
never a side effect of bit packing. Every such bound must be, in the same change that introduces it:

1. **Named** as a constant with a doc comment stating what it bounds.
2. **Stated here** with its rationale and its unit (ids, rows, slots, bytes).
3. **Enforced fail-closed** by the type that mints or decodes the value: a value above the bound is
   **rejected**, never masked into an aliased neighbour (`VertexRef` is the model; see below).
4. **Tested on both sides** of the boundary: the largest legal value round-trips, the first illegal
   value is rejected.
5. **Given a widen trigger**: what product requirement would justify widening it, and what that costs
   (a wider row, a new layout, an ADR).

A width that is merely what remains after other fields are laid out is **not** a bound. Leftover bits
must never be used to justify a limit, and they must not be left as padding either: within a fixed-width
row the field widths sum to the row's bits exactly, each field is the tightest width its blessed bound
needs, and any remaining bits are **reinvested** into raising the bound of the field that most limits the
system. The bucket word is the precedent (`36` slot index + `16` label + `8` log + `3` mode + `1` = `64`
bits exactly). When a byte-granular row leaves bits over, they are assigned to a field and the resulting
new bound is blessed in the same change.

**First offender, now resolved: the spill run id (ADR 0097).** The same arena was once described by three
different, unblessed numbers (`27` bits in the unlabeled `tail28` meta, `8` bits in the bucket word's
retired log field, and `u32` guarded by an `ARENA_ROWS_LIMIT = 1 << 29` constant in `spill_run_store`).
The bound is now derived from the type chain of what the store can reference, blessed in
[Spill arena bounds](#spill-arena-bounds-adr-0097), and enforced by the typed `SpillRunId::mint`; the
constant is deleted, and the rows were packed to that bound afterwards.

## Shard capacity bounds (edge-row payload)

The labeled CSR edge slab stores one adjacency row per 4 bytes. The whole row
is a `VertexRef` u32:

```text
31          30          0
+-----------+-----------+
| tombstone |  remote   |  payload (30 bits)
+-----------+-----------+
```

**Bound:** the payload domain is `2^30 - 1` ids (`MAX_PAYLOAD_VERTEX_ID` in
`crates/graph-kernel/src/entry/vertex_ref.rs`), i.e. at most ~1.07e9 local
vertex references per shard orientation, plus the same domain for shard-local
remote handles (`MAX_REMOTE_VERTEX_ID`). This is the narrowest id domain in the
bundle: `VertexId` itself is a full u32 and slab slot indices are 36-bit, so a
4x gap remains against the vertex column by design.

**Status: blessed as final for the current architecture** (decision recorded
2026-08-24). Sharding exists to keep shards far below this count; widening past
30 payload bits cannot stay inside a 4-byte edge row — it means 8-byte rows and
a new layout ADR under the pre-production fresh-state policy ([ADR
0007 §5](../adr/0007-stable-memory-layout.md)). Widening trigger: a product
requirement for more than 2^30 local vertex references in one shard orientation.

**Enforcement (fail-closed):** raw ids enter the payload domain only through the
minting constructors — `VertexRef::local` and `RemoteVertexId::from_raw`. Both
reject values above the bound with a panic instead of masking high bits into an
aliased neighbor; every edge-write path (directed/undirected DML, inline-property
variants, batch load, tombstone rewrite via `CsrEdge::with_neighbor_vid`,
reverse-adjacency derivation) constructs rows before the first canonical
mutation, so the trap leaves stored state untouched. Decode paths
(`VertexRef::from_le_bytes`/`from_raw`, `RemoteVertexId`'s `Storable` impl)
accept any stored bytes so persisted rows round-trip exactly; a corrupt
high-bit handle key traps at decode rather than silently aliasing.
`sextant-index` mirrors the same 30-bit vertex payload domain for its own
packed row payloads (`MAX_ROW_ID`): `RowPayload::new` refuses out-of-domain ids
and `RowPayload::from_raw` rejects a stored reserved bit with a typed error.

## Spill arena bounds (ADR 0097)

The spill tier's arena is a per-store region that mints **run ids** (the arena
row offset of a run's header row). An arena's row limit is **derived from the
row types that reference it** — the minimum of their id capacities — never a
constant chosen in the store: every id the arena mints must be storable by every
descriptor that references it. Enforced fail-closed by
`SpillRunId::mint(id, capacity)` (`labeled/spill_run_store.rs`): a value at or
above the capacity, or the `u32::MAX` sentinel, is rejected with
`SpillRunError::RunIdOutOfRange`, never masked into an aliased neighbour.
`ArenaRows::min_of(&[...])` is the derivation; `ArenaRows::EDGE` and
`ArenaRows::VALUES` are the two blessed capacities.

**Edge arena (shared).** Bound: `2^27 - 1 = 134,217,727` ids, i.e. legal run ids
`0 ..= 2^27 - 2` (134,217,726) = 512 MiB of 4-byte rows. Unit: run ids (= arena
rows). Rationale: this arena is shared by the unlabeled `Vertex`, `LabelBucket`
and the bypass `LabeledVertex` (one `SpillRunStore`, owned by `EdgeStore`), and
the binding row is the unlabeled locator's tail28, whose field stores `id + 1` in
27 bits — that row cannot store a wider id. Widen trigger: a product requirement
for more than 134.2M concurrently spilled edge rows in one orientation; the cost
is a wider vertex locator word, i.e. an ADR-level layout change.

**Values arena (separate instance, replacing the values log).** Bound:
`u32::MAX` ids, i.e. legal run ids `0 ..= 2^32 - 2` (the last run needs its
two header rows; `u32::MAX` stays the sentinel). Unit: run ids. Rationale: referenced
only by `LabelBucket`'s `u32` field. Widen trigger: a subnet memory limit above
`2^32 x row_bytes`; the cost is 64-bit ids and a wider descriptor row.

---

## Consensus checklist

Use this when reviewing LARA PRs:

- [ ] Scan paths do not touch `span_meta` or `FreeSpanStore`
- [ ] In-window rebalance does not `release_span`
- [ ] Segment relocate releases **one** retired leaf footprint after commit
- [ ] `FreeSpanStore` allocation is best-fit / coalesce, not scan-visible
- [ ] `FreeSpanStore` allocation never reports "no fit" while a fitting span exists (bounded scan has a first-fit fallback)
- [ ] `grow_segment_tree_to` and `promote_bypass_to_bucket_mode` reserve all fallible backing capacity before the first canonical write
- [ ] Composite/paired stable regions reopen all-or-nothing; partial layouts are rejected, not recreated
- [ ] Labeled changes do not deepen per-vertex tail-append + peel without ADR exception

---

## Related documents

- [lara-dgap-contract.md](./lara-dgap-contract.md) — DGAP mapping and labeled gap detail
- [adr/0001-labeled-segment-slide.md](../adr/0001-labeled-segment-slide.md) — labeled physical migration
- [adr/0045-unordered-batch-graph-mutations-and-lara-placement.md](../adr/0045-unordered-batch-graph-mutations-and-lara-placement.md) — **read-only planning implemented**; one-orientation batch commit implemented (`plan/reserve/commit/rollback` boundary, opaque graph-bound reservation token consumed on rollback, inline property bytes allocation with tail rollback and free-list slack, pre-write fingerprint/geometry validation, success and adversarial tests including allocator free-list shape); **GraphStore clean-slab orchestration implemented** (`try_insert_batch_edges_clean_slab` reserve-all-then-commit with explicit `Unsupported` fallback to the scalar path, cross-orientation reservation rollback on partial failure, directed/reverse/undirected/self-loop tests, scalar-vs-batch canbench); **per-leaf overflow-log batch append superseded** (ADR 0097 §7: `reserve_one_orientation_batch` now rejects a run whose rows would land in a bucket's spill run *before* any reservation and lets the scalar path append to the run, grow it by class and promote; the shared per-leaf edge log no longer exists, so no log capacity is reserved or checked, and the batch commits only clean-slab and expanded-slab runs); **Plans 0125/0128 pending-aware one-shot expansion implemented for existing-bucket runs** (one expansion per PMA leaf, adjacent free-span/tail growth, segment-count publication and rollback, preserved edge/values-run fold, fixed-width inline property bytes span reuse or occupied-tail growth, edge and inline property bytes read-back/rollback coverage); **Plan 0129 internal physical-location results implemented** (LARA returns exact slab/spill edge and inline property bytes locations keyed by ordinal and owner, GraphStore joins directed/reverse, undirected pair, and self-loop results without adjacency rediscovery); relocation, new buckets, persistent counterpart index, and public wire integration remain planned
- [adr/0048-lara-counterpart-resolution.md](../adr/0048-lara-counterpart-resolution.md) — accepted physical-pairing design; Plans 0132, 0142, and 0143 add one-pass live-slot traversal, exact scalar location consumption, canonical read-only leaf enumeration, and mutation invalidation/rebuild scheduling for supported named buckets. The Published Sampled/Packed lookup work described by the older plans is historical benchmark evidence only: it is superseded by ADR 0048's metadata-free `CounterpartScan` and is not an activation dependency or authoritative runtime contract. Alias removal is primarily a persistent-bytes optimization: the raw alias payload is 18 bytes per entry (excluding B-tree/allocator overhead), while MemoryManager page deltas are not per-edge measurements and ScanOnly instruction cost is only a guardrail. Plans 0147–0177 provide isolated AliasOnly/ScanOnly/rank-indexed fixtures, topology-specific selector logic, compact-only storage, and aggregate adoption status; these remain historical evidence and do not authorize ordinary-caller activation or alias removal
- The older ADR 0049 summary below predates the active public ordered endpoint and is retained only as historical context; the current status is recorded in ADR 0049 itself.
- [adr/0050-lara-traverse-read-api.md](../adr/0050-lara-traverse-read-api.md) — planned canonical logical-slot traversal and explicit inline-property read contract; activation is gated on the ADR 0048 counterpart replacement and full forward/reverse caller migration
- Plan 0180 reduces integrated Published request cost by reusing decoded blobs, validating packed ordering once, binary-searching packed mappings, and avoiding per-request bucket mapping clones. The full persisted sweep still measures the candidate slower than canonical scan for directed-high, parallel, and undirected-high, with zero heap/stable-memory deltas; all topologies remain Hold/ScanOnly and this is not an activation decision.
- [adr/0049-input-order-preserving-batch-graph-mutations.md](../adr/0049-input-order-preserving-batch-graph-mutations.md) — **partially implemented**; retains the ordered placement/reservation/commit substrate for labels whose Graph Type policy is `ORDER BY INSERTION`. The per-label default-unordered policy, tombstone-first batch placement, and policy-specific swap-compaction are defined by [ADR 0052](../adr/0052-per-label-adjacency-order-and-tombstone-reuse.md). LARA does not own the Graph Type policy or the cross-canister mutation contract.
- [adr/0052-per-label-adjacency-order-and-tombstone-reuse.md](../adr/0052-per-label-adjacency-order-and-tombstone-reuse.md) — planned per-label ordering policy, unordered tombstone reuse, hole-first batch placement, and unordered swap-compaction.
- [adr/0088-tree-csr-mode-for-high-degree-label-buckets.md](../adr/0088-tree-csr-mode-for-high-degree-label-buckets.md) — **accepted (2026-08-29)** tree-CSR mode for high-degree label buckets (LTB block store, root array in the CSR span, derived depth/geometry, bounded per-bucket leaf footprint); supersedes ADR 0022 Stage 2. Implementation is gated on its measurement plan; nothing in the current layout changes until implementation lands.
- [adr/0094-ltb-block-tombstone-count-level1-offset.md](../adr/0094-ltb-block-tombstone-count-level1-offset.md) — **accepted (2026-09-07)** per-block u16 tombstone count in the LTB block header (offset 13-14; stride/version unchanged, no migration under the not-deployed fresh-state policy); single-funnel maintenance with fail-closed scan self-verification; production tree window walk to be restructured as window-restricted block resolution + in-window dead-block skip. Slab/bypass regimes stay status quo; Level 2 directory and tree tombstone reuse are deferred.
- [lara-labeled-migration-tests.md](./lara-labeled-migration-tests.md) — phase test gates (A–E)
- `crates/ic-stable-lara/README.md` — crate entry point
- `reference/DGAP/dgap/src/graph.h` — reference implementation
