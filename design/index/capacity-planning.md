# Index capacity planning

How to estimate the stable memory of a graph's index canisters and when to act, so each one stays
well below the Internet Computer's per-canister stable-memory limit.

## Platform limits

From the [IC resource limits](https://docs.internetcomputer.org/references/resource-limits/):

| Limit | Value | Consequence |
| --- | --- | --- |
| Stable memory per canister | 500 GiB | Hard ceiling for all posting regions of one index canister |
| Stable reads/writes per replicated update | 2 GiB | Backfill and large range work run in bounded, resumable steps |
| Wasm heap | 6 GiB | Query paths read postings page by page and never load a full bucket |
| Inter-canister request payload (cross-subnet) | 2 MiB | Posting and text batches between canisters are capped at 2 MiB |

## Thresholds (operator policy)

| Threshold | Stable bytes | Action |
| --- | --- | --- |
| Soft | 350 GiB | Plan a split. Do not add new `CREATE INDEX` to this canister |
| Hard | 400 GiB | Stop index-maintaining writes until the split is done |
| Critical | 450 GiB | Emergency backfill into a new canister only |

Keep at least 100 GiB below the limit for B-tree internal nodes, memory-manager bookkeeping and
upgrade margin. The same thresholds apply to each text canister. Nothing in the code enforces them.

## What grows

In typical production, from largest to smallest:

1. **Label postings**: one key per `(label, shard, vertex)` membership. They are not opt-in, so they
   grow with every labeled vertex.
2. **Vertex property postings**: one key per indexed, indexable, non-null value.
3. **Edge property postings**: one key per indexed edge value. These dominate when edges times
   indexed edge properties is large. Prefer indexing on the vertex side or a narrow edge label.
4. **Catalogs**: proportional to distinct names, negligible.

A low-cardinality property still costs one key per vertex: postings are proportional to the
vertices that carry the property, not to its distinct values. A high-cardinality indexed string
(UUID, hash) costs about as much as a second label per vertex.

## Estimate

```text
S_index ≈ η × (L × k_label + P_v × (k_vertex + V) + P_e × (k_edge + V))
```

- `L`: label memberships, `P_v` / `P_e`: indexed vertex and edge values.
- `k_label`, `k_vertex`, `k_edge`: fixed key bytes, `V`: the average encoded sortable value. The key
  layouts are in `crates/graph-index/src/{label_key,key,edge_key}.rs` (`encoded_len`). Measure `V`
  on a sample of real values (`value_to_index_key_bytes`). It ranges from a few bytes for numbers to
  tens of bytes for UUID text and is capped at 4096.
- `η`: B-tree overhead. Use 2.0 by default, 1.5 for dense small keys, 2.5 to be conservative.

Re-estimate after a schema change or a new `CREATE INDEX`.

## When to split

1. If the estimate exceeds the soft threshold, schedule a split.
2. If a graph shard's own stable memory nears the soft threshold, split the graph first. The index
   follows the shard groups, and canonical graph data usually grows faster than what is indexed.
3. Reject a new `CREATE INDEX` on a canister whose projected size would cross the soft threshold.

Postings are derived, so a split means a new canister, a backfill and a Router cutover. The shard
group split (one index canister per group of graph-local shards) is the axis that exists
([ADR 0019](../adr/0019-graph-local-shard-id-and-index-clusters.md)). Moving catalogs between
canisters does not change capacity, so catalog placement is decided by ownership, not size.

## Open

- **Split by subject or property.** Separate canisters for label, vertex and edge postings, or for
  bands of `property_id`, with the Router fanning out by plan anchor and merging results.
- **Value dictionary for postings.** Today every posting repeats the full sortable value. Storing
  each distinct `(property, value)` once with a dense `u32` ordinal that preserves value order, and
  keying postings by `(property, ordinal, shard, vertex)`, would shrink low-cardinality indexes a
  lot (one value copy instead of one per vertex) and change little for high-cardinality ones.
  Compression such as zstd cannot be used for this, because it breaks the byte order that range
  scans depend on. Lookup, range, intersection and grouping keep their asymptotics; a value change
  moves the posting between ordinals.
- **Capacity metrics.** Posting counts and average key length per canister, so that `CREATE INDEX`
  can be checked against a projection instead of a hand estimate.
