# Federated query semantics

## Rules

- The Router owns index access. It looks up the anchor (equality, intersection or label postings)
  on graph-index, slices the hits by shard and sends each shard only its own vertices as seeds. A
  shard never receives another shard's hits and does not call graph-index for anchors on the
  query path.
- Intersection happens inside graph-index on `(shard_id, vertex_id)`, with no Graph calls.
- A read with no index anchor runs only on a single-shard graph; on a multi-shard graph it is
  rejected. (An insert-only write is placed instead; see [operations.md](operations.md).)
- Each shard executes against its own vertices and edges. A hop across a remote edge binds the
  vertex on the other shard as a remote vertex; a further hop from it fails with `UnsupportedOp`,
  and a property of a vertex on another shard cannot be projected.
- The Router merges shard results: independent row batches are unioned and partial aggregates
  merged by group key ([ADR 0003](../adr/0003-federated-aggregate-merge.md)).
- A federated read has no shared snapshot; each shard and projection is read at its own point,
  and `ReadMode::AtLeast` waits only for the projections of one mutation
  ([ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md)).

## Open

- Cross-shard traversal: a remote edge has a copy on each of its shards, behind proxy nodes
  ([ADR 0161](../adr/0161-a-remote-edge-keeps-a-copy-on-each-shard-behind-a-proxy-node.md)), so
  both its out- and in-edges are found on a vertex's own shard; the Router carrying each hop's
  remote frontier to its shards is not built yet.
- Multi-shard label-only anchors (for example `ANY SHORTEST` between two labeled endpoints) wait
  for cross-shard traversal; on a multi-shard graph they stay rejected.
- Merging what is not an independent union: non-mergeable aggregates (`AVG`, `DISTINCT`, ordered
  `COLLECT`) and joins across shard fragments.
