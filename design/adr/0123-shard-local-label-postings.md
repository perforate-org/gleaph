# A shard keeps label membership in both directions, and labeled scans read the postings

A labeled `NodeScan` of an unbound variable used to probe every vertex id in the shard, so its cost grew with the shard instead of with the label. `VertexLabelStore` now keeps, beside the canonical vertex-to-label-set map, a key-only `(label u16, vertex u32)` posting map. A labeled scan pages through that map in id order and stays lazy, so `LIMIT` still stops early. Both maps are written only by `set_labels`, so the postings are always the exact inverse of the sets. Per-vertex checks (`vertex_has_label`, `IS LABELED`) still read the label set, which measured cheaper than a posting probe.

## Considered Options
- A cheaper per-vertex label check, such as a key-only probe or labels inline on the vertex row: rejected. A key-only probe measured slower than the set read plus blob decode, because the stable B-tree descent is the cost, not the decode. Labels inline on the row would cap labels per vertex, and the scan would still be O(vertex count).
- Reading graph-index label postings (ADR 0004): not possible. A shard's synchronous scan cannot call another canister, and graph-index exists only when the graph is federated.

## Consequences
- Each label gained or lost costs one stable B-tree insert or remove of a 6-byte key. Labeled bulk inserts got measurably slower, and scan-heavy queries got much faster.
