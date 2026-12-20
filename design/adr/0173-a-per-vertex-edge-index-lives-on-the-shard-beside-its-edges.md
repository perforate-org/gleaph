# A per-vertex edge index lives on the shard, beside its edges

`CREATE INDEX posts_by_time FOR (u)-[r:POSTED]->() ON (u, r.at)` declares a per-vertex edge index:
each vertex's `POSTED` edges ordered by `r.at`, so `MATCH (u {id: $me})-[r:POSTED]->(p) RETURN p
ORDER BY r.at DESC LIMIT 10` reads the top ten of `u`'s range instead of every edge of `u` (the
planner marks the `Expand`, leaph's `Expand::ordered_by`). It is the vertex-centric index of
JanusGraph and ArangoDB, and like theirs it orders by the edge's own property, never the far end's.
`ON (r.at)` without the leading vertex variable keeps meaning the graph-wide edge index of ADR 0009.

Unlike ADR 0009's graph-wide edge postings, these postings stay on the graph shard, in its own
stable memory, keyed `(physical index, owner, value, target, rank)` in a `PostingLists`
(`gleaph-posting-lists`, the chunked set graph-index uses). They follow the home copy of an edge
(ADR 0161), which holds its sidecar properties: the shard writes them in the same step as the edge
and the property, from the same posting operations it queues for graph-index for a graph-wide
index, rank moves (ADR 0160) included. An edge without the property is posted with `NULL`, which
orders above every value, so `ORDER BY r.at DESC` (NULLs first) and `ASC` (NULLs last) both read the
index in its own order.

## Considered Options
- On graph-index beside ADR 0009's postings: each read of one vertex's top rows would cost an
  inter-canister call, and a new edge would show only after the statement's postings are sent.
- Leaving edges without the property out: then `DESC`, whose default puts NULLs first, could not
  use the index without proving no such edge exists.
- Ordering by a property of the far end: no other database does it, and keeping it would mean
  rewriting entries on another vertex's shard whenever that vertex's property changes.

## Consequences
- Only `->` is accepted: the owner is the edge's source, whose shard holds the home copy and the
  property. An index on `<-` or `~` would need entries on the far end's shard, which has only the
  mirror copy.
- Postings are written with the edge, so a vertex's own new edge is in its next read.
- The index costs stable memory on the shard, about 20 to 35 bytes an edge with the front-coded
  keys of the generic layout.
- The owner stays unlabeled (`FOR (u)-[r:L]->()`, not `(u:User)`): a label on it would make the
  index follow vertex label changes as well as edges.
- The catalog records it as its own kind, `IndexedPropertyKind::PerVertexEdge`, so no graph-wide
  edge lookup, graph-index maintenance or posting purge can pick it up by mistake. Schema
  migration does not build it; `CREATE INDEX` does.
- `CREATE INDEX` makes writes keep the index at once; the edges already there are posted by the
  Router's recovery lane, one bounded step per shard, and a shard reads the index only once it
  reports its build finished. What writes post for an edge the build has not reached yet is
  already right, so posting each edge's current state again converges to an exact index. A shard attached after `CREATE INDEX` never builds
  it and keeps expanding edges. `DROP INDEX` turns the same job into removing the postings.
- A read takes each source's `NULL` postings whole and stops in its valued postings once
  `OFFSET + LIMIT` rows pass the operators before the `TopK`, which still sorts. A value with no
  index key (NaN, an oversized string) is posted as `NULL`, so it is read every time and the
  `TopK` places it; an owner with many edges without the property reads them all.
