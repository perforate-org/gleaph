# Federation model

How identity and existence are shared between the Router, Graph shards and the graph-index
canisters. The decisions are in ADRs
([0005](../adr/0005-vertex-identity.md), [0017](../adr/0017-graph-vertex-existence-ssot.md),
[0019](../adr/0019-graph-local-shard-id-and-index-clusters.md),
[0090](../adr/0090-edge-element-id-label-attribution.md)); this page states the invariants that
tie them together.

## Invariants

1. The Graph shard is the authority on whether a vertex or edge exists. The Router keeps the shard
   registry and encodes wire ids; it never records per-vertex existence.
2. A shard never reissues a local vertex id, even after a delete or an upgrade, so a stale global
   or encoded id resolves to a missing vertex, never to a different one.
3. A graph never reissues a shard id after the shard is retired, so delayed work and previously
   issued element ids cannot bind to a later shard.
4. Index postings and Router label stats are projections of shard state. A vertex delete removes
   its postings before the vertex goes, and a stale posting is a sync bug, not something readers
   filter at query time.
5. An edge's global id names its rank among its parallel edges, which inserting or deleting one
   of them changes, so an encoded edge id is not a durable key.
6. Property and label names resolve to ids only on the Router, per graph
   ([ADR 0018](../adr/0018-graph-scoped-label-property-catalogs.md)); shards store ids, never
   names.
7. The topology store (`lara-next`) knows nothing of global ids or routing; federation semantics
   live in `gleaph-graph` and `gleaph-router`
   ([ADR 0160](../adr/0160-lara-next-is-the-topology-store-and-names-edges-by-rank.md)).
