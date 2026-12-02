# Derived-state query semantics

What queries observe when derived state (property and label postings, the Router's label stats
projection, text and vector indexes) lags the canonical graph data, and what an operator does about
it. The consistency model is [ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md);
the label stats projection is [ADR 0015](../adr/0015-label-stats-projection-log.md); online index
builds are [ADR 0059](../adr/0059-create-index-migration-backfill.md).

## Principles

1. **Canonical wins.** Vertex rows, properties, labels and edges on the graph shard are the truth.
   Derived stores are projections for reading. Derived state is never used to recover canonical
   data.
2. **No liveness check at the index.** Property and label index reads do not check the graph shard
   for live vertices. A stale posting is a sync or backfill problem, not something a query filters.
3. **A value that is not indexable is not lag.** Null values, values without a sortable key and
   keys over 4096 bytes are left out of the index on purpose (see
   [property-index.md](property-index.md)).
4. **Maintenance cursors are not data.** Backfill cursors and pending queues track repair progress
   and are never read as membership or counts.
5. **A durable canonical write is not a freshness barrier.** A mutation can be committed on its
   shard while a projection is still pending. A mutation reports its phase (`ProjectionPending` vs
   `Completed`) and returns a token with per-shard watermarks. A read with `ReadMode::AtLeast(token)`
   is served only when every shard in the token has caught up, and otherwise fails with a retryable
   `ProjectionLag`. It never serves stale state.
6. **Only an `Active` index is visible to the planner.** An index still building, sealing or
   aborting is never used. Queries use the previous active index or a scan without an index.

## Consistency per Router entrypoint

| Entrypoint | Contract |
| --- | --- |
| `gql_query` | `Eventual` by default: label-only counts may under-count and postings may lag. `AtLeast(token)` gives read-your-writes or `ProjectionLag`. |
| `gql_mutate` | The canonical write is atomic within one shard. The label stats projection is advanced inline, or the mutation fails with `label stats projection lag`. Posting delivery may be deferred, which leaves the mutation `ProjectionPending`. Multi-statement DML on a multi-shard graph is accepted only when it cannot read across shards (see ADR 0029). Index and catalog DDL apply within the call. |
| `prepared_mutate` | Same as `gql_mutate`. The multi-statement check runs when the query is prepared. A multi-DML plan whose single anchor might reach one shard is still rejected, because the shard count is not known at that point. |
| `atomic_insert` | One request goes to one shard and commits in full or not at all. A returned vertex id can be used by a later edge insert before the Property Index has caught up, because Graph checks vertex existence itself. The receipt can be fetched again after a lost response while the Router keeps the record. |
| `bulk_load` | Each accepted chunk commits as a durable prefix. The job as a whole is not atomic. Finalization completes only after canonical writes and the required projections converge. Edges address vertices through receipt ids, not through an index lookup. |

After a `Completed` mutation, label-only counts are read-your-writes, because the projection is
drained before the mutation completes. Index-backed shapes can still lag even after `Completed`,
because posting delivery is tracked separately. Use the token with `AtLeast` when that matters.

## What lags and what it looks like

| Derived store | Updated by | When it lags |
| --- | --- | --- |
| Property postings | Graph DML through a durable outbox, failed deliveries through a repair journal | Under-posted: equality, range and seeds miss live vertices. Over-posted: extra hits until the remove arrives. |
| Label postings | Same as property postings | Label export, sieve and intersection miss or over-include vertices. |
| Edge property postings | Same, for edges | Edge index scans miss or over-include edges. |
| Router label stats | Ordered per-shard delta log, applied up to a contiguous prefix | `MATCH (n:L) RETURN count(*)` under-counts. The read path does not check the cursor. DML fails instead of proceeding. |
| Text index | Durable outbox rows delivered to the text canister, then a flush into a segment | `text_score` misses new documents and still ranks deleted ones until the flush. |
| Vector index | Router ingest outbox; removes from Graph DML | Search can miss new embeddings or return removed ones until delivery (see [vector-index.md](vector-index.md)). |

Only label-only count queries read the label stats projection. Vertex lists, `GROUP BY` on a
property and label plus property filters read postings, so projection lag does not affect them.

The label stats projection cannot be rebuilt by scanning labels. Recovery depends on the graph's
delta log still holding the deltas that have not been acknowledged. Projection cursors survive
Router upgrades, and the delta log survives graph upgrades.

A `text_score` query reads the text canister when it is dispatched, so a `ReadMode::AtLeast` barrier
does not cover text freshness. A text index is visible only once its build has converged. Before
that, `text_score` fails as an unknown function and never falls back to a degraded scan.

## Operator runbook

| Symptom | Likely cause | Remedy |
| --- | --- | --- |
| Index miss for a known property value | Value not indexable (null, no sortable key, key over 4096 B), delivery pending, or backfill incomplete | Check the value. Poll `get_graph_sync_status` until `converged`. Run `advance_backfill` for the property if it stalls. |
| Index-backed `MATCH` misses a vertex after a large batch | Delivery deferred to the durable outbox or repair journal | Poll `get_graph_sync_status` until `converged` before dispatching work whose anchors must see the batch. |
| Extra index hit for a deleted vertex | Remove not yet delivered | Wait for convergence. If it persists, it is a bug in the DML index path. |
| `count(*)` for a label under-counts after a Router restart | Projection lag on the read path | Call `admin_label_stats_projection_step` for each shard until `done`. |
| DML fails with `label stats projection lag` | Inline advance could not reach the shard's emitted delta | Drain the projection for that shard, then retry the mutation. |
| DML fails with `label stats projection gap` | A sequence is missing from the graph's delta log | Restore log continuity first. The cursor never advances past a gap. |
| Edge index scan wrong | Edge posting lag, or the property is not indexed | Run `backfill_edge_property_postings`. Check the index definition. |
| `text_score` misses new documents or ranks deleted ones | Text flush has not run yet | Call `admin_flush` on the text canister until `done`. |
| `text_score` fails with "no ready TEXT index" | Build not converged, or the label/property is wrong | Drive the schema migration to applied. Check `(label, property)`. |

`get_graph_sync_status` reports the raw lengths of the outbox and repair journal and whether both
are empty. It is required before an index is published, but it is not enough: a build also needs its
own cursor, touched set and seal to converge (ADR 0059).
