# Federated query semantics

## Rules

- The Router owns index access. It looks up the anchor (equality, intersection or label postings)
  on graph-index, slices the hits by shard and sends each shard only its own vertices as seeds. A
  shard never receives another shard's hits and does not call graph-index for anchors on the
  query path.
- Intersection happens inside graph-index on `(shard_id, vertex_id)`, with no Graph calls.
- A read with no index anchor runs only on a single-shard graph; on a multi-shard graph it is
  rejected. (An insert-only write is placed instead; see [operations.md](operations.md).)
- Each shard executes against its own vertices and edges. A read's walk that reaches a vertex of
  another shard goes on there: the shard hands the row, with what it read, back to the Router, which
  runs the rest of the plan on the vertex's shard
  ([ADR 0162](../adr/0162-a-walk-that-reaches-another-shard-continues-there-with-what-it-carries.md)).
  A variable-length path carries the path so far and walks on from the vertex it reached
  ([ADR 0163](../adr/0163-a-variable-length-path-that-reaches-another-shard-walks-on-there.md)).
  A shortest path's search does the same; every path it finds is a candidate, and the Router
  keeps the shortest for each search and destination
  ([ADR 0164](../adr/0164-a-shortest-path-across-shards-is-chosen-by-the-router-among-candidates.md)).
  `SHORTEST k` and a lower bound above one hop let a path go on unless enough others can stand in
  for it ([ADR 0165](../adr/0165-a-k-shortest-or-bounded-search-across-shards-keeps-paths-others-cannot-stand-in-for.md)).
  A join hands its left arm's rows to every shard whose vertices its right arm may meet
  ([ADR 0166](../adr/0166-a-join-across-shards-meets-every-shard-with-its-left-rows.md)).
  An `OPTIONAL MATCH` pads a row only once no shard matched its pattern
  ([ADR 0167](../adr/0167-an-optional-match-across-shards-pads-a-row-only-when-no-shard-matched.md)).
  A write walks its read prefix with nothing written, then writes each row on every shard of the
  elements it changes, each shard its own
  ([ADR 0168](../adr/0168-a-write-across-shards-reads-everything-before-writing.md)).
- The Router merges shard results and finishes them: rows are unioned, partial aggregates merged
  by group key, and `ORDER BY`, `LIMIT`/`OFFSET`, `DISTINCT` and `HAVING` applied again to the
  merged rows ([ADR 0169](../adr/0169-a-read-across-shards-finishes-on-the-router.md)).
- A federated read has no shared snapshot; each shard and projection is read at its own point,
  and `ReadMode::AtLeast` waits only for the projections of one mutation
  ([ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md)).

## Open

- Writes across shards a row cannot split: writing an edge another shard carried, or inserting a
  vertex or writing an inserted element in a row that writes several shards.
- Multi-shard label-only anchors (for example `ANY SHORTEST` between two labeled endpoints) wait
  for cross-shard traversal; on a multi-shard graph they stay rejected.
- Merging what is not an independent union: non-mergeable aggregates (`AVG`, `DISTINCT`, ordered
  `COLLECT`) and joins across shard fragments.
