# Property index

The Property Index (graph-index canister) holds derived equality and range postings for indexed
vertex and edge properties, plus vertex label postings, for one graph's index cluster. The Router
reads it to seed graph shards. Graph shards stay the owners of the canonical values.

Related decisions: label postings and how the query shape picks a source
[ADR 0004](../adr/0004-label-index.md), edge postings and opt-in DDL
[ADR 0009](../adr/0009-edge-property-index-and-index-ddl.md), edge direction
[ADR 0012](../adr/0012-edge-index-direction-in-ddl.md), graph-scoped ids
[ADR 0018](../adr/0018-graph-scoped-label-property-catalogs.md), index clusters
[ADR 0019](../adr/0019-graph-local-shard-id-and-index-clusters.md), per-operation catalog and repair
journal [ADR 0023](../adr/0023-federated-index-consistency-upgrade-compaction.md), on-demand index
canisters [ADR 0054](../adr/0054-provisioned-logical-graph-topology-and-resource-activation.md),
online `CREATE INDEX` [ADR 0059](../adr/0059-create-index-migration-backfill.md), nested vertex
indexes [ADR 0073](../adr/0073-vertex-nested-property-indexes-share-dotted-path-domain.md).

## Invariants across components

- **Postings reflect live canonical values, and the index never checks liveness.** Graph DML adds
  and removes postings. A vertex or property delete removes them. Index reads never consult graph
  tombstones, so a stale posting means a sync bug or a delivery that is still pending. A read never
  filters it out. What a lagging index returns is in
  [derived-state-query-semantics.md](derived-state-query-semantics.md).
- **Keys carry no `GraphId` and no principal.** A posting is keyed by a Router-issued id, scoped by
  the graph the operation is dispatched for, and a graph-local `shard_id`. One index cluster serves
  one graph, and the Router drops hits for shards that are no longer live.
- **An index canister is unusable until the graph's shards are attached to it.** So a
  `CREATE INDEX` that provisions an index canister also attaches every live shard of the affected
  groups in the same DDL call. A retry provisions again for any group whose shards were not
  attached.
- **Intersection happens inside the index.** Equality intersection, and a range combined with
  equalities, runs in one index call per page. The Router slices the surviving hits by shard and
  never intersects posting lists itself. This also holds when a cluster has several index
  canisters: each intersects the shard group it owns, and the Router only merges and deduplicates.
- **No query path materializes a full posting bucket in heap.** Query paths read postings one page
  at a time. The non-paginated lookups exist for small buckets and tests. The reason is the Wasm heap
  and the per-message instruction limit (see [capacity-planning.md](capacity-planning.md)). The paged
  intersection picks its walk arm by canonical `(property_id, encoded value)` order, so paging does
  not depend on the order in which the caller listed the arms.
- **Edge and mixed vertex/edge intersection is not streamed.** It still builds one set per arm, but
  no GQL plan produces it, because the planner binds an intersection variable as a vertex. Streaming
  it is harder because edge keys order `label_id` before the owner, so the existence of an owner
  across all labels is not a contiguous range. Revisit this when the planner can produce an
  edge-led or mixed intersection.
- **An unlabeled vertex maintains every namespace that indexes the property.** It cannot be
  excluded from any label scope. This matches the Router's label-less lookups, which serve such
  postings without a label sieve. A labeled vertex maintains the wildcard-label namespaces and the
  ones whose label it carries.

## What a user sees

- **Property indexes are opt-in.** Only properties named by `CREATE INDEX` get property postings.
- **Stored but not indexed.** A value can be stored but get no posting: null, non-finite floats,
  values with no sortable key (composites, and extensions without one), and values whose encoded
  key is longer than 4096 bytes. Index-backed scans do not find those rows. An oversized literal in
  a query is rejected before the index is called. It is not treated as an empty range.
- **Range predicates stay inside the literal's comparison domain.** `p < x` scans only keys in
  `x`'s own domain (numeric, text, bytes, or one temporal subtype). So a property that holds mixed
  types never returns rows of another type. Booleans, lists, records, paths, extensions, null and
  durations have no ordered interval. For them, `MATCH` falls back to a scan with a residual filter,
  and `SEARCH ... WHERE` rejects the query. An interval that clamps to empty returns no rows without
  calling the index.
- **`!=` never uses an index.** It is always a residual filter over whatever scan produced the
  candidates.
- **A nested path that does not resolve has no value. It is never an error.** A declared nested
  index (`ON (n.stats.score)`) posts nothing for a vertex whose path is missing, passes through a
  non-record, or ends in a list or record.
- **`SEARCH ... WHERE` filter membership comes from postings.** Every filter arm needs an `Active`
  index for its exact `(graph, label, property)`. The candidates are not checked again against the
  canonical properties, so they are eventually consistent like any other index read. The accepted
  filter shapes are documented in `crates/router/src/gql_search.rs`.

## Related documents

- [derived-state-query-semantics.md](derived-state-query-semantics.md)
- [capacity-planning.md](capacity-planning.md)
