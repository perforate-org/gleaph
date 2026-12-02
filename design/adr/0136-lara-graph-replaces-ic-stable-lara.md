# lara-graph is the Graph shard's topology store

A Graph shard stores its vertices, edges, edge labels and inline edge values in the external `lara-graph` crate (git dependency pinned by `rev`), replacing the in-repo `ic-stable-lara`, because lara-graph finishes every update within a bounded cost, moves positions only in caller-driven `compact` steps, and resolves counterparts by lookup. Only `crates/graph/src/facade/topology` imports it (enforced by `scripts/check-dependency-direction.sh`), and Gleaph keeps its own persisted vocabulary: `VertexId` is a lara-graph `NodeId`, and the tagged edge label `u16` (directed bit plus catalog label) is translated to lara-graph's `(Label, Direction)` at that boundary, so `EDGE_PROPERTIES`, index keys, wire formats and `GlobalEdgeId` keep their shape.

## Considered Options
- Keep `ic-stable-lara`: it was dropped because its durable maintenance queue and store-internal work items were the unbounded-cost problem lara-graph was written to remove; its forward/reverse pair of one-orientation graphs, removal-time slot moves and rank-based counterpart scan went with it.
- A trait with both stores behind it: rejected, nothing selects a backend at run time and the fresh-install format break leaves no state for both to serve.
- Persisting `(Label, Direction)` instead of the tagged `u16`: rejected, it would change every key and wire format for a lossless re-encoding.
- Keeping vertex labels in `VertexLabelStore`'s B-trees: rejected, lara-graph stores node labels with their postings in one call and a membership check is a node read instead of a B-tree descent.
- One-sided remote edges (a flagged target id resolved through a map): rejected, nothing would index the local edges that point at a remote vertex, so deleting it needs a scan, and it breaks lara-graph's rule that every edge has both halves.
- Proxies as ordinary nodes: rejected, they would mix into `node_count` and node scans and need a read to tell a remote neighbor apart.

## Consequences
- lara-graph keeps no queue, so Gleaph owns the maintenance work list (`topology::work`, its own MemoryId): detaches first, then (reserved) width migrations, then compactions. A bucket is listed for compaction when a removal leaves `holes >= live`, for append-only and hole-reusing labels alike, because refilling holes alone lets a bucket keep the peak size its degree ever reached.
- Labels ordered `ORDER BY INSERTION` insert with `Placement::Append`; others with `Placement::ReuseHoles`.
- Remote edges, once sharding writes them, go through proxy nodes in lara-graph's own id range (bit 31), so a traversal recognizes a remote neighbor from its id and the local half stays canonical. What a proxy stands for lives in Gleaph tables, not in lara-graph, which keeps topology only.
- A label's value width is fixed on first use (`WidthConflict` otherwise); changing it needs lara-graph's `change_width` and caller-driven `migrate_values`, which waits for the Router to allow profile changes.
