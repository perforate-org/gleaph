# Discovered Implementation Gaps

This ledger records implementation defects, missing product capabilities, and contract mismatches
found while working on something else, when they cannot be resolved safely in that work. It is not a
roadmap or a design source of truth: each entry names the owning module, and an accepted ADR stays
authoritative for the decision it records.

## Disposition rule

Every nontrivial gap discovered during implementation, review, validation, or demo integration gets one
disposition before the current work is committed:

1. **Fix now** when it is a correctness or security defect, blocks the current contract, has a clear
   owner, and can be repaired without obscuring the current work.
2. **Prerequisite** when it blocks the current work but needs independent implementation, review,
   validation, or commit history.
3. **Record here** when it is real but non-blocking, its design is unresolved, or fixing it would
   expand the current work substantially.
4. **Reject as not a gap** only with evidence that the observed behavior matches an existing contract.

Do not leave a gap only in terminal scrollback, a temporary report, or a final chat summary.

## Entry requirements

Each entry states the observed behavior (a reproducible fact, not a proposed solution), the expected or
needed behavior, the owner, the evidence, the impact, and the next decision. An entry that is resolved
is deleted in the commit that resolves it; git keeps its history.

## Open gaps

### GAP-2026-11-15-001 — A bound vector-search anchor was unusable after `SEARCH`; an indexed variable beside a label scan failed on the shard

- **Observed behavior:** on the local movie demo, `MATCH (anchor:Film {title_ja: $t}) MATCH (f:Film)
  SEARCH f IN (VECTOR INDEX ... FOR anchor.embedding ...) MATCH (anchor)<-[:DIRECTED]-(ad:Person) ...`
  failed with `missing binding for 'ad'` / `'anchor'`, and `MATCH (anchor:Film {title_ja: $t})
  MATCH (f:Film) RETURN ...` (no `SEARCH`) failed with `unsupported plan query operator:
  IndexScan(no index client)`.
- **Cause:** two layers. (1) The Router's bound-anchor rewrite dropped the anchor prefix from the
  search dispatch and only special-cased direct `anchor.property` columns in `RETURN`; ADR 0121 said
  other shapes were "rejected explicitly", but the check missed most operators, so they reached the
  Graph without the binding. (2) Keeping the prefix exposed the seed rule underneath: a prefix with an
  index-anchored variable and a label-only variable fell back to Graph-local execution, and the Graph
  has no index client (ADR 0046).
- **Owner:** `crates/router/src/gql_search.rs::rewrite_bound_anchor_plan` (what the search dispatch
  keeps), `crates/router/src/seed.rs::SeedAnchorSet::from_plans` (which prefix variables are seeded),
  `crates/graph/src/plan/query/executor.rs::skip_leading_index_anchor_ops` (which ops a seed stands
  for).
- **Fix:** the search dispatch keeps the whole plan (only the vector source and the virtual
  `embedding` projection are rewritten); on a single live shard the Router seeds the leading
  index-anchored variable when the rest of the prefix is label-only; the Graph drops exactly the
  anchor ops whose variables the seed rows bind, at the plan head or at the head of a leading
  `CartesianProduct`'s left arm. Contracts: ADR 0121 and ADR 0046 amendments of 2026-11-14.
- **Evidence:** router `seed::tests::leading_index_then_label_prefix_*`,
  `label_then_index_prefix_stays_unseeded`, `gql_search::tests::rewrite_bound_anchor_plan_*`; graph
  `scan::tests::seeded_anchor_in_a_leading_cartesian_arm_*`,
  `cartesian_arm_anchor_not_bound_by_the_seed_is_not_skipped`,
  `seeded_skip_stops_at_a_leading_scan_of_an_unseeded_variable`; PocketIC
  `adr0121_bound_anchor_binding`. Local movie demo (2026-11-15, anonymous caller): the reworded demo
  question "千と千尋の神隠しに似ていて、2000年以降で、宮崎駿以外の作品" routes to
  `films-similar-other-directors` (`anchor`, `year_from=2000`) and returns 8 rows led by 千年女優,
  ゲド戦記, かぐや姫の物語, アーヤと魔女; `films-similar-to-ja` is unchanged; Router calibration over
  `eval/routing.jsonl` (33 items): coverage 1.000, selective accuracy 1.000, OOS abstain 1.000.
- **Remainder:** graphs with more than one live shard still refuse a bound-anchor search and the
  mixed prefix (the seeded vertex lives on one shard). A prefix with two index-anchored variables,
  e.g. `MATCH (a:Film {title_ja: $t}) MATCH (f:Film) WHERE f.year = 2001`, still fails with
  `IndexScan(no index client)`; it failed the same way before this change and is not addressed. The
  routing model (glev `oos.rs`, pinned rev `afe31874`) refuses any question containing "監督", so
  the demo question has to say "宮崎駿以外" instead of "宮崎駿監督以外".

### GAP-2026-11-14-001 — Whole-vertex projection returns properties the caller has no READ grant for

- **Cause (found 2026-11-14):** two defects combined. (1) `gql_grants::lower_privileges` stores the
  label-level `READ` row for every `GRANT READ`, with or without a property list, and the walker
  accepted that row as sufficient for a retained full property map. (2) The walker demanded the
  full-map row only at `NodeScan`/`IndexScan`; a vertex bound as an expansion destination, an
  edge-bound endpoint, a conditional or text scan demanded nothing when returned whole. Extraction
  through the real planner showed `MATCH (p:Person)-[:DIRECTED]->(f:Film) RETURN f` demanding no row
  on `Film` at all.
- **Fix:** `crates/router/src/authz.rs` — a whole-value use of a vertex, decided in one place
  (`collect_expr_reads`) for every expression and resolved by `resolve_whole_value`, demands one
  `READ_PROPERTY` row per property the graph type declares for the label; unenumerable cases are
  tenancy-only. `note_bound_variables` is the single exhaustive registry of what each operator
  binds. Owning tests: `whole_vertex_*`, `identity_uses_of_a_vertex_add_no_property_demand`,
  `property_exists_demands_the_property_row` (authz.rs) and
  `whole_vertex_shapes_are_not_covered_by_label_level_rows` (gql_grants.rs).
- **Observed behavior:** On the local movie demo (2026-11-14), `Film.staff_note` has no `PUBLIC`
  grant. An anonymous caller is refused (`Forbidden`) for every plan that names the property:
  `RETURN f.staff_note`, `WHERE f.staff_note IS NOT NULL`, `WHERE f.staff_note CONTAINS ...`,
  `ORDER BY f.staff_note`, `count(f.staff_note)`. The same caller running
  `MATCH (f:Film) WHERE f.year = 2001 AND f.title_ja CONTAINS '千と千尋' RETURN f` receives the
  vertex record with all seven stored properties, including the `staff_note` text.
- **Expected or needed behavior:** [rbac-and-prepared.md](security/rbac-and-prepared.md) states that
  every projected property in a built plan must be covered by the caller's effective privileges. A
  whole-element projection projects every stored property, so it must either require READ on each of
  them or return only the properties the caller may read.
- **Owner:** Router plan-time requirement extraction (`crates/router/src/authz.rs`), which owns the
  requirement set for a plan; the Graph result encoder is the other candidate if the decision is to
  filter instead of refuse.
- **Evidence:** the anonymous `gql_query` calls above against the Router deployed by
  `demo/movies/scripts/quickstart.sh`; owner-identity `RETURN f.title_ja, f.staff_note` returns the
  five seeded notes, so the property is present and readable only by grant.
  After the fix, the same anonymous caller on a rebuilt local demo is refused for `RETURN f`,
  `RETURN f AS x`, `collect(f)`, `LET x = f RETURN x` and `(p:Person)-[:DIRECTED]->(f:Film) RETURN f`,
  while `RETURN p` on `Person` and `RETURN g` on `Genre` (every declared property granted) and the
  demo's routing, similarity and browser gates still pass. `cargo test -p gleaph-router --lib`:
  1176 passed. PocketIC: `adr0074_publication`, `adr0078_vector_authz`,
  `adr0075_conditional_policies` passed; `adr0074_auth_ingress_walk` failed once at its
  anonymous-`prepare` `Forbidden` assertion and, on two later runs, in fixture setup
  (`admin_attach_index_shard`: canister contains no Wasm module). Checked later the same day: with
  the two router files reverted to HEAD the target fails at the same assertion, so neither failure
  comes from this change.
- **Impact (before the fix):** a property-level READ grant did not keep a property private from any
  caller who could reach the vertex. Still not checked at runtime: path and quantified-group values
  (the walker now treats them as tenancy-only), and a published prepared query that returns a whole
  vertex (its stored requirement set comes from the same extraction).
- **Seen in passing, not addressed:** `PlanOp::KeepBindings` drops the pending property reads of the
  bindings it drops, although those reads may already have filtered rows.

### GAP-2026-08-25-002 — Catalog steady-state schema resolve rebuilds the full property schema on every call (heap-cache candidate)

- **Status:** Open — P3 optimization candidate recorded 2026-08-25 from the canbench
  re-baseline attribution review; catalog owner decision pending (not a defect: current
  behavior is correct, only redundant work)
- **Owner:** `crates/graph-catalog` (`GraphCatalog::try_property_schema_for_graph_id`,
  `lib.rs` ~L306) + callers that resolve per planning/validation
  (`router/src/facade/stable/graph_type_catalog.rs:352`)
- **Observed behavior:** Every call takes the `binding_cache` hit path but then performs
  `definition.clone()` plus `GraphTypePropertySchema::try_from_definition(&def)` — a full
  schema rebuild — before returning. Introduced by `8709ffe8c` (2026-07-30 heap-cache
  refactor); definitions themselves grew under `5396d15f3` (2026-07-29 inline edge
  properties). Net effect: `bench_catalog_resolve_inline_medium` roughly doubled against its
  stale artifact, 120,465 → 229,580 IC (+90.6%, absorbed into re-baseline `53e01eb26`).
- **Evidence:**
  - Profile ruled out experimentally: HEAD code with the pre-`d9a4f4b3e` codegen settings
    (`lto="off"`, `codegen-units=16`) in an isolated worktree measures 250.92K IC — +9.3%
    over the landed fat-LTO 229.58K. Fat LTO improves this bench; neither lto/cgu nor any
    2026-08-24/25 index slice contributes to the delta.
  - Artifact history: the prior value 120,465 IC was recorded at `72516cf84` (2026-06-19)
    and was never refreshed through the 07-29 → 08-03 graph-catalog evolution window
    (`5396d15f3`, `8709ffe8c`, `cee561df3`, `a7a361c66`).
  - Measurement hygiene for reproduction: isolated worktree checkout of HEAD; single-bench
    pattern run (`canbench resolve_inline` from `crates/graph-catalog`); no contact with
    other panes' uncommitted trees or shared-target contention.
- **Expected or needed behavior:** Cache the resolved `GraphTypePropertySchema` beside the
  definition/binding caches so steady-state resolves are O(1) map hits; invalidate on the
  same boundaries that evict the definition caches (`OR REPLACE`, migration apply,
  upgrade rebuild via `rebuild_caches_after_upgrade`).
- **Impact:** Steady-state read-path cost proportional to definition size paid on every
  planning/validation resolve; grows as graph types get richer (records, inline edges).

## Capability and trigger-gated items (not defects)

None of these returns a wrong result, loses data or breaks a contract today. Each is either a capability
nobody has asked for yet, or a latent requirement that appears only when another piece is built, and
each states the trigger that would promote it back to a defect. Criteria for being here: (1) current
behaviour fails closed or the path is not reached at all; (2) the item needs a product or design
decision before code, not a repair; (3) the entry states the condition that would promote it.

### GAP-2026-09-12-001 — Exact-vertex bulk updates do not support EXISTS-chain policies

- **Status:** Open — deferred capability, recorded 2026-09-12.
- **Observed behavior:** Fixed-vertex SET/REMOVE admits a labeled NodeScan and property residuals.
  EXISTS policy lowering needs SemiApply/reverse-seed joins, outside that Graph input contract.
  Router deliberately rejects applicable target-label chain policies before scalar reservation
  or Graph dispatch with `NotImplemented("bulk vertex updates with EXISTS policies are not supported")`.
  Property-only conditional grants, including indexed equality, are supported. The policy is never
  ignored, and the rejected row leaves no scalar dispatch for Abort to settle.
- **Owner:** Router `policy_pushdown.rs` / `gql::lower_for_execution`; Graph
  `plan_wire_guard::validate_mutation_target_plan` owns exact-input admission.
- **Evidence:** `pure_exists_row_lowers_to_one_bounded_semi_apply_probe` checks ordinary chain
  lowering and the bound-input rejection; `bound_vertex_keeps_indexed_policy_as_a_full_residual`
  checks the supported property form. These are native tests, not an EXISTS bulk E2E claim.
- **Impact / needed behavior:** A non-tenant whose target-label visibility needs a chain cannot
  perform bulk vertex updates under that policy. Ordinary GQL policy execution is unchanged.
- **Next decision:** Specify bounded chain evaluation over the one saved vertex and its replicated
  execution path before extending the exact-input shape. Do not substitute an index-selected target
  or drop residual authorization checks.
- **Contract:** [ADR 0057](adr/0057-router-operation-api-and-durable-bulk-load.md), update-lane
  policy and exact-target constraints; [plan format](gql/plan-format.md), exact vertex mutation input.
- **Trigger to promote back to a defect:** a product requirement for EXISTS-chain policies on exact-vertex bulk updates. Today the path fails closed with a typed `NotImplemented` before any reservation or dispatch, so no policy is silently ignored.

### GAP-2026-09-11-004 — Bulk-load edge property update needs replicated resolution and retry-safe target validity

- **Status:** Open — prerequisite slice. Recorded 2026-09-11 after the edge-property SET review
  round withdrew the implemented surface (wire variant, CLI mode, Router path, docs section) from
  its slice rather than shipping a weakening contract. Edge-property SET through bulk load is
  **not implemented**. The vertex update lane's journal-first resume/abort work in the same round
  did not re-add any edge surface, identity, or lock substrate.
- **Owner:** Router bulk-load workflow (`crates/router/src/bulk_load.rs`) owns admission and
  replay. Graph owns canonical adjacency, edge-target validity, and any Router→Graph resolution
  API (`crates/graph/src/lib.rs`, GraphStore, and the underlying LARA mutation boundaries).
- **Observed behavior (confirmed):** Router ingress handlers execute in replicated mode. The
  withdrawn Router→Graph pre-read of *edge state* used the composite query
  `execute_plan_query` (`#[query(composite = true, guard = "guard_router_canister")]`), which a
  replicated-mode handler cannot call. A PocketIC run of the withdrawn edge-update lifecycle
  failed with `InvalidArgument("graph execute_plan_query call failed: call rejected: 5 - IC0527:
  Composite query cannot be called in replicated mode")`, so an `Append` handler could not
  evaluate the required exactly-one count before admission.
- **Observed behavior (what already exists, confirmed):** Edge property indexes and Router-side
  edge index lookup are implemented: `indexed_catalog::active_edge_physical_index`,
  `router/src/index_lookup.rs` `collect_edge_equal_hits_paged` (`lookup_edge_equal_page`) and
  `collect_edge_range_hits_paged` (`lookup_edge_range_page`), the Router wire helpers
  `lookup_edge_equal_wires`/`lookup_edge_range_wires` (`router/src/gql.rs`), and the planner's
  `PlanOp::EdgeIndexScan` (`gql-planner/src/plan.rs`). The earlier statement that no edge property
  index exists was wrong.
- **Replicated-call finding (2026-09-12, source/specification evidence):** Edge index paging
  endpoints are ordinary, non-composite queries. The [IC interface specification](https://docs.internetcomputer.org/references/ic-interface-spec/)
  permits update execution to call update and ordinary query methods. The earlier call-mode
  uncertainty is resolved at the protocol level, not by a new bulk-edge runtime test. These APIs
  select property values and return `EdgePostingHit { shard_id, owner_vertex_id, label_id,
  slot_index }`, not endpoint-pair adjacency or a destination/generation witness. Posting count
  alone therefore cannot establish canonical multiplicity for `(from, label, to)`. Graph's
  `execute_plan_update` is not a read-only substitute: its wire guard rejects read-only plans.
- **Target-validity finding (2026-09-12, source/test inspection):** `GlobalEdgeId` is a 16-byte
  query-time physical handle `(shard, owner, label, slot)`, not a lifetime occurrence ID. LARA's
  `unordered_scalar_insert_reuses_interior_slab_tombstone` deletes target 20 at slot 1 and inserts
  target 21 into the same slot. Graph maintenance also moves slots and relocates sidecars/postings.
  Saving the handle does not prevent an unstarted row from updating a replacement edge; checking
  the destination still cannot distinguish delete/reinsert with identical endpoints. The latter
  is an identity-model counterexample, not a newly executed test. Repairing the read API alone
  cannot establish the retry contract.
- **Selected direction (2026-09-12; planned, not implemented):** Preserve multi-edges; select and
  update all eligible matches at each input row's first Graph execution, rather than pinning a
  singleton edge before admission. Zero matches succeeds with target count zero. Exceeding bounded
  work/mutation/byte limits rejects before writes. Selection, canonical SET and durable outcome
  must complete locally without an intervening external call; retries replay recorded outcomes.
  This replaces the withdrawn zero/many-rejection requirement for edge updates, not the existing
  vertex bulk contract. See [selected direction and storage accounting](investigations/2026-09-12-bounded-edge-membership-witnesses.md#selected-direction-and-storage-accounting).
- **Evidence:** `crates/graph/src/lib.rs:80` (composite-query graph read),
  `crates/router/src/graph_client.rs:100-119` (mode→method mapping),
  `crates/router/src/gql_search.rs:1637` (query-mode dispatch),
  `crates/router/src/index_lookup.rs:185,216` (edge equality/range lookup),
  `crates/router/src/facade/stable/indexed_catalog.rs:267` (`active_edge_physical_index`),
  `crates/gql-planner/src/plan.rs:414` (`PlanOp::EdgeIndexScan`),
  `crates/graph/src/facade/store/handle.rs:10` (internal edge handle), and the failing PocketIC
  run recorded in this review round.
- **Research:** [Bulk edge SET prerequisites](investigations/2026-09-12-bulk-edge-set-prerequisites.md)
  records the API/identity evidence, existing journal/receipt extension points, alternatives, and
  validation gates against `95d791087`. No implementation or new runtime validation was performed.
- **Candidate design (2026-09-12):** Sparse edge-reference tokens
  explores a bounded Graph registration map and non-reusing allocator, without widening every
  vertex or edge. Internal LARA materialize/sibling drains use no-op observers, so existing Graph
  callbacks alone do not establish complete invalidation coverage. Bounded resolution and the
  availability cost of capacity-driven invalidation also remain gates. No design approval,
  MemoryId allocation, implementation, or runtime validation is claimed.
- **Alternative research (2026-09-12):** [Primary-source comparison](investigations/2026-09-12-edge-reference-alternatives.md)
  identifies occurrence IDs with bounded source/label lookup as an alternative that requires no
  global ID-to-location directory. Kuzu's inspected update code uses this lookup organization;
  applying it to Gleaph would require wider edge records and identity-preserving rewrites.
  The all-edge ID proposal was declined on storage/performance grounds; no measured throughput
  regression is claimed.
- **Fixed-budget research (2026-09-12):** [Logical-membership witnesses](investigations/2026-09-12-bounded-edge-membership-witnesses.md)
  combines canonical singleton selection with a fixed-size hashed revision array for edge
  insertion/deletion. Adjacency rows stay unchanged; pure movement need not notify the witness,
  and an unusable saved slot rejects rather than starting another scan. Complete membership-write
  coverage, storage-mode/work bounds, metadata-write cost, and bulk-level hash false conflicts
  remain unclosed gates. No implementation or runtime validation was performed.
- **Bounded-read prerequisite (2026-09-12 23:34:39 UTC +0000):** Implemented tree visitor
  short-circuiting in LARA; ADR 0088
  owns the contract and measurements. Previously, the topology and inline-property adapters saved
  a callback's `Break` but the underlying walkers continued through later blocks/properties.
  `tree_visit_break_stops_topology_reads` and `tree_visit_break_stops_property_reads` reproduced
  both defects and now prove physical stopping in both orders. This is not complete selection:
  `read_label_bucket_placement_info` counts the overflow chain, and selected-slot readers can
  reconstruct chains/prefetch tables outside the emitted-row count. Those existing APIs are not
  a whole-row work/byte bound; no new validity registry is needed.
- **Complete-topology prerequisite (2026-09-13 00:22:26 UTC +0000):** LARA now exposes
  `collect_edge_topology_bounded` and its forward adapter; ADR 0050
  owns the contract. A physical-slot allowance includes tombstones and linked overflow entries;
  exhaustion returns an error, never a successful prefix. No property stream or whole-leaf log
  table is read. Workspace and topology payload are bounded from the slot allowance and concrete
  edge width; this is not an independent byte-budget API. Six native contracts and focused
  canbench cover the storage capability, not bulk SET or policy/mutation atomicity.
- **Inline-read prerequisite (2026-09-13 01:26:43 UTC +0000):** LARA exposes a complete topology plus
  `InlinePropertyBytes` collector with physical-slot and value-body allowances; ADR 0050
  owns the bounds. Value admission precedes property reads, reserves wide-blob lookahead, validates
  exact property-log exhaustion, and preserves slab live ordinals/tree physical slots. Six native
  contracts and focused canbench validate this read capability, not policy/SET atomicity. The tree
  property helper's out-of-range block-zero sentinel was replaced with a typed rejection.
- **Sidecar pre-read blocker (2026-09-13, source inspection):** `facade/stable/edge_properties.rs`
  stores unbounded `StoredPropertyValue`s. The ic-stable-structures 0.7.2 B-tree getter materializes
  the whole encoded value before its `Storable::from_bytes` call; `ensure_persistable` only checks
  binary encoding. A size check after the ordinary getter cannot establish a pre-read byte cap.
  No sidecar format, length map, dependency fork or whole-row mutation preflight was introduced.
- **Sidecar node-discovery evidence (2026-09-13 01:52:13 UTC +0000):** A native 0.7.2 B-tree probe
  with fixed 14-byte keys and unbounded raw values confirms that a ten-byte lookup, a missing-key
  lookup and key-only iteration all perform more metadata reads as an unselected neighbor grows.
  `Node::load_v2` reconstructs the whole node overflow list before key search, so exposing only a
  value length would not close the work bound. The investigation and reproducer
  compare a dependency-owner extension, a global property cap and out-of-line storage. That
  investigation recommended an extension as the minimum layout-preserving change; the design
  direction below supersedes that priority. This is primitive read evidence, not Graph codec,
  write-budget, policy or bulk SET validation.
- **Property-value separation design (2026-09-13 03:57:44 UTC +0000):** The
  design keeps per-property
  keys and bounded small cells in the existing vertex/edge directories, with independent large
  bodies owned by each PropertyStore. A reclaimable fixed-block allocator is an experiment, not
  an accepted production layout. Threshold, fragmentation, common-path cost, rekey ownership and
  whole-row preflight remain validation gates. No production Rust, MemoryId, persisted codec,
  dependency or public API changed; no extra adjacency IDs or reference journal are proposed.
- **Value-separation experiment (2026-09-13 06:23:23 UTC +0000):** Two native tests over 24
  configurations passed, including body admission before reads, zero-write rejection, ownership
  transfer and persistent block reuse. The results
  demonstrate removal of unselected-body read/write coupling. They do not select the fixed-block/
  replacement-body candidate: short-body waste, retained high-water and ordinary-path preparation
  cost require further design. A partial-pair reopen defect was found and fixed in the new probe,
  not in production Graph. No Graph codec, Wasm instruction, policy, whole-row SET or IC rollback
  proof is claimed; the existing storage and public capability remain unchanged.
- **Comparison-first follow-up (2026-09-13 09:36:59 UTC +0000):** The
  B-tree body comparison measures five
  whole/chunk configurations, with two native tests and 188 I/O rows. Default-geometry 4 KiB chunks
  reduce the small external-body neighbor rewrite from 1048708 to 16582 bytes, but rewrite a 1 MiB
  body with about 5.30× the whole-body write volume. Declared 4 KiB bounds occupy 27 native pages
  for the tested 256 short bodies versus one with default geometry; shrink can also allocate during
  tree mutation. These are diagnostic observations, not Graph instruction or workload acceptance.
  The extent proposal was not measured
  by this B-tree slice; its later native checkpoint is recorded below, without production selection. Body-key/format/move ownership, decoder and
  total-work admission, whole-row co-write and IC lifecycle remain open; no production region,
  allocator, dependency or public capability changed.
- **IC body-lane comparison (2026-09-13 11:08:59 UTC +0000):** The
  stable-memory follow-up
  completed 32 canbench cases using direct Ic0StableMemory and the shared native body algorithm.
  Default-geometry 4 KiB chunks reduce a small external-body neighbor rewrite from 2.62M to 0.188M
  instructions, but a full 1 MiB replacement costs 28.32M versus 6.94M, and shrink 38.27M versus
  5.06M. Ordinary Whole point-get is also retained as a faster read control than range/assembly.
  All measured heap/stable page deltas are zero after setup; this does not mean zero allocation.
  The two native tests and all 188 I/O rows remain unchanged. Query benchmarking is not Graph
  commit/rollback or workload acceptance; no production layout or custom allocator is selected.
- **Workload relevance (2026-09-13 11:35:15 UTC +0000):** The
  codec-based input profile covers
  Knowledge and Social 1x1/5x20 typed load artifacts. Maximum Value size is 143 bytes; none exceeds
  4 KiB. Social scaling repeats 71 post texts, not a sampled large-body tail. At hypothetical T=128,
  300/35932 scaled vertex-property occurrences and 0/94460 edge-property occurrences remain external,
  but counts are not access frequencies (all Social prepared queries project Post.body). No runtime
  read/rewrite/shrink history is available from these inputs; large-row test fixtures are synthetic.
  This does not select a cap/threshold or justify custom allocation; representative old/new sizes
  and operation counts remain necessary for workload-weighted acceptance.
- **Chunk-size sensitivity (2026-09-13 12:30:53 UTC +0000):** The
  wider-chunk comparison extends
  the same body algorithm to 16/64 KiB default-geometry caps: two native tests, 260 I/O rows and
  48 IC query benchmarks pass; the original 188 native rows/32 IC counters are unchanged. Wider
  chunks improve some costs versus 4 KiB, but 1 MiB replacement still costs 3.44×/3.85× Whole and
  shrink 5.28×/5.12×. Neighbor isolation worsens; the 16 KiB shrink adds one stable page. This is
  size sensitivity, not workload acceptance, a production cap or custom-allocation authorization.
- **Native extent checkpoint (2026-09-13 14:02:33 UTC +0000):** After explicit authorization, the
  allocator-only comparison passed
  six native tests/36 extent rows; all 260 B-tree reference rows remain unchanged. Existing 0.7.2
  exposes no selected-node batch replacement/removal API; no fork was introduced. Contiguous
  1 MiB replacement writes 1048592 bytes versus 5559316 with 4 KiB chunks. Repeated hot shrink
  writes 260 bytes but still reads the full old 1 MiB value. Exact partition/index/owner oracles,
  pre-effect rejection, post-allocation retirement and nine paired reopens pass. The extra index
  doubles the raw short-body floor (two pages versus one); fragmentation and relocation can retain
  more capacity. These are native I/O results, not IC instructions, rollback/upgrade, directory
  atomicity or whole-row work bounds. The managed IC follow-up is recorded below; production
  selection remains pending.
- **Managed IC extent checkpoint (2026-09-13 20:50:20 UTC +0000):** The
  91-case comparison uses the same
  four-page variable-manager policy for one-region B-trees and two-region extents. All91 query
  cases pass; six native tests and296 numeric rows remain unchanged. Extent1MiB replacement/shrink
  costs3.15M/2.11M instructions versus Whole7.36M/5.86M and chunks26.71–32.31M/29.54–44.75M.
  Adverse results remain: Whole point-get1.43M beats extent read2.10M; allocation from already-
  coalesced space atF128 costs68.65K versus38.08–38.12K. Extent retains four extra physical pages
  in these fixtures (ten versus six small;26 versus22 large). Five initial grows add16 physical
  pages each; three also grow heap. Query measurement/local collection reload is not persistent-
  directory atomicity, Graph work admission or IC update rollback/upgrade proof. A separately
  reviewed integration design is justified, not production activation or a workload-weighted win.
- **Native PropertyStore checkpoint (2026-09-14 01:10:06 UTC +0000):** The
  comparison implements actual
  8/14-byte keys, Graph Value codec, directory ownership and single-property moves for Direct,
  directory+B-tree4/16/64KiB and directory+custom extents. Ten tests pass;40 full stores produce
  2640 region rows, with all260+36 raw rows preserved. Candidates pre-admit selected bytes; Direct
  remains an unbounded admission reference. Small-directory isolation helps all candidates, but
  small mutations add reads and eager lanes retain backing. Chunk writes/moves amplify I/O;
  extent relocation retains holes/high-water, while B-tree deletion can also grow backing.
  These native counts do not establish IC speed or total work bounds. The separate managed
  full-store measurement follows below; frozen0357/0358 sources preserve historical provenance.
  Fine bucket/zero-fill/free-lookup optimizations remain deferred. No production format, whole-row
  safety, durable edge outcomes or bulk edge capability is selected.
- **Managed PropertyStore checkpoint (2026-09-17 22:24:02 UTC +0000):** The
  full-store IC comparison passes
  all210 full-store cases plus91 reused body controls. Actual keys, Value validation/codec,
  previous values and all regions are included. For edge keys, Direct ordinary1MiB get/replacement
  costs5.36M/9.85M instructions versus extent6.04M/10.25M; extent scalar insert/replace is about
  37%/60% more expensive. Extent large moves improve26.55M→12.11M, and small-neighbor isolation
  helps every separated candidate. Extent coalesced allocation costs118.36K versus Direct46.81K.
  Small physical totals are Direct6/chunks10/extent14 pages;1MiB point totals22/26/30. These are
  independently reserved capacities, not per-edge metadata or automatically wasted bytes. C64
  large move/deletion each grows four physical pages; extent relocation retains high-water.
  Native2640+296 rows reproduce. No production integration, total-work/whole-row proof,
  update/upgrade lifecycle validation or workload-weighted winner follows.
- **Outcome design (2026-09-22 09:41:27 UTC +0000; planned):**
  [Durable outcomes and retry ownership](investigations/2026-09-22-bulk-edge-set-outcomes.md) proposes
  a typed row family in the existing Graph/Router journals: positive and zero success, definitive
  rejection, exact replay, separate input-row/matched-edge counts, Abort settlement and explicit
  retirement. It requires a fresh actual-send gate and a fixed Router/Graph sender pair; a timeout
  or missing journal is not cancellation. Existing variants do not represent this unchanged.
  Exact encoding/API, endpoint/policy semantics, production bounds and whole-row commit remain
  prerequisites. No code, new memory region, occurrence identity or runtime validation was added.
  The independently discovered scalar retention mismatch is tracked as GAP-2026-09-22-001.
- **Impact:** Bulk-load edge SET remains unavailable. The selected direction needs bounded local
  selection/SET and durable terminal replay, not a cross-message edge-reference registry. Bulk-load
  edge inserts and vertex SET/REMOVE contracts are unchanged; ordinary GQL edge `SET` remains
  available. The tree, topology and inline-property read prerequisites do not expose a bulk operation.
- **Next decision:** Specify endpoint/policy semantics, local work/mutation/byte limits, exact
  positive/zero/rejection outcome representation, input-row versus matched-edge counts, and
  retention/Abort behavior before implementation. The existing exact-vertex seed and receipt
  contract do not represent this behavior as-is. No per-edge field or generation table is selected;
  recovery state belongs in the existing scalar journals and chunk receipts. Include actual
  serialized record/outbox/high-water measurements in the bounded validation plan.
- **Trigger to promote back to a defect:** a product requirement for edge-property SET through bulk load. The surface was withdrawn rather than shipped weak, and the lane fails closed today.

### GAP-2026-09-11-002 — Cross-shard traversal fails closed on remote-vertex expand (federated scan limitation)

- **Status:** Open — non-blocking; single-shard execution (the only exercised topology)
  is unaffected. Recorded 2026-09-11 as one bundled entry during the GQL-execution
  Unsupported-path survey.
- **Owner:** Graph federation expand (`crates/graph/src/federation/expand.rs`) together
  with the streaming expand and WCOJ paths.
- **Observed behavior:** A traversal touching a vertex placed on another shard fails
  closed: `UnsupportedOp("cross-shard expand (remote vertex binding)")`
  (`federation/expand.rs:93`; sibling arms `:38,43,64,97,122`),
  `UnsupportedOp("Expand.var_len.remote")`
  (`plan/query/executor/scan/streaming.rs:570`), the limited-streaming remote-source
  arm (`streaming.rs:525`), and `WorstCaseOptimalJoin.remote_vertex` / `.var_len`
  (`plan/query/executor/wcoj.rs:21,154`). Relation to GAP-2026-08-25-003: that entry
  covers cross-shard *ordering* (concatenated sorted fragments); this entry covers
  cross-shard *traversal* (no remote-vertex resolution). Both stem from shard-local
  execution without a cross-shard fan-out.
- **Evidence:** source paths above; PocketIC fixtures are single-shard, so no E2E
  coverage exists for any of these arms.
- **Expected or needed behavior:** Either a remote-vertex resolution fan-out or an
  explicit documented federated-traversal limitation.
- **Impact:** Multi-shard deployments cannot traverse shard boundaries; queries fail
  with an explicit error rather than silently dropping rows.
- **Next decision:** Resolve inside the slice that introduces cross-shard resolution,
  if ever demanded; until then no action.
- **Trigger to promote back to a defect:** a multi-shard deployment that must traverse across shards. Single-shard execution is the only exercised topology, and cross-shard expand fails closed rather than returning a partial answer.

### GAP-2026-08-25-003 — Cross-shard global order for ordered-delivery and plain ORDER BY results (merge-aware union deferred)

- **Status:** Open — non-blocking follow-up recorded while landing ADR 0081 Slice A
  (2026-08-25). Not a regression introduced by that slice: Federation v1 already merged
  shard-local `ORDER BY` fragments by concatenation.
- **Owner:** Router federation merge (`crates/router/src/federation/merge.rs`
  `FederatedMergeMode::UnionRows` → `GqlWireRows::merge_optional_batch_blobs`)
  together with the future per-shard cursor-stream fan-out described in
  ADR 0081 §Decision 3.
- **Observed behavior:** Every current index read path delivers one globally ordered
  hit stream (native single posting map; single index canister per logical graph via
  `RouterIndexLookup::require_single_target`), so ADR 0081's R-way merge degenerates to
  identity and shards return ascending fragments. When a query fans out over multiple
  graph shards, the router concatenates those sorted fragments (`UnionRows`), so global
  cross-shard ordering is not guaranteed — both for the new ordered-delivery plans and,
  unchanged, for every pre-existing `Sort`/`TopK` plan executed per shard.
- **Evidence:** `design/gql/plan-format.md` §"IndexScan ordered-delivery intent";
  `crates/router/src/index_lookup.rs:315` (`require_single_target`);
  `crates/router/src/federation/merge.rs` UnionRows branch.
- **Expected or needed behavior:** When per-shard cursor streams exist, the federation
  bind boundary should run an R-way heap merge of the ascending streams (ADR 0081 §3)
  or, at the router, a merge-aware union for batches whose plans carry
  `IndexScan { ordered_by_sort }`.
- **Impact:** Multi-shard deployments cannot rely on router-level result ordering for
  `ORDER BY` queries; single-shard execution (the only mode exercised by native stores
  and current canister topologies) is unaffected.
- **Next decision:** Fold merge-aware union into the slice that introduces per-shard
  cursor fan-out; until then no action.
- **Status detail:** Blocked on the cursor-stream fan-out prerequisite; revisit when
  sharded postings land.
- **Trigger to promote back to a defect:** per-shard cursor streams landing (ADR 0081's merge-aware union). Until those exist there is nothing to order, and no result is unordered today.

### GAP-2026-07-29-007 — Edge uniqueness and index-canister sharding remain design work

- **Status:** Planned
- **Severity:** P3 product/capacity capability
- **Owner:** Router DDL/catalog for uniqueness; graph-index deployment and routing for sharding
- **Observed behavior:** Edge property indexes provide equality/range candidate postings but do not
  enforce uniqueness. Per-graph index clusters exist, while subject/range split axes across multiple
  index canisters remain planned.
- **Expected or needed behavior:** If uniqueness is exposed in DDL, the owning mutation boundary
  must reserve/check the key atomically with the canonical write. If an index is split, Router
  routing must preserve graph, subject, label, and range completeness without changing posting
  ordering semantics.
- **Evidence:** `design/index/property-index.md` Phase E and Non-goals; ADR 0010;
  current edge posting APIs in `crates/graph-index/src/facade/store/edge_postings.rs`.
- **Impact:** Declaring these capabilities prematurely would either allow duplicate values or make
  range/equality results incomplete across index canisters.
- **Next decision:** Keep both capabilities out of the public contract until their owner boundary,
  atomicity, routing, and rebuild semantics receive separate design decisions.
