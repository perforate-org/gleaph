# Vector index

Vector search is a candidate-generation path inside graph queries (`SEARCH`). It does not make
Gleaph a standalone vector database. The decisions are: the vector canister owns embedding bytes and
Router stamps order ingest ([ADR 0064](../adr/0064-vector-canister-redesign-ownership-layout-fencing-ingest.md)),
`CREATE VECTOR INDEX` DDL ([ADR 0065](../adr/0065-create-vector-index-ddl.md)), authorization-aware
deepening ([ADR 0078](../adr/0078-authz-aware-vector-search.md)), anchors through the virtual
`embedding` field ([ADR 0121](../adr/0121-anchor-embedding-vector-search.md)), and the verified core
([ADR 0140](../adr/0140-vector-state-in-a-verified-core.md)).

## Boundaries

| Layer | Owns | Never owns |
| --- | --- | --- |
| Router | Definitions with their label sets, readiness, stamp allocation, fan-out and merge, and the durable direct-ingest outbox, which holds payload bytes until the vector canister has applied them | Per-subject state |
| Graph | The canonical data embeddings are derived from, vertex existence, label membership | Embedding bytes, not even transiently |
| Vector canister | Indexed embedding bytes, the per-subject clock, partitions | Graph rows, traversal, property filters, vertex existence, authorization |

An embedding is derived from graph data by an external model, so the graph cannot regenerate it.
If the vector canister loses its data, recovery means the client ingests again.

## Semantics a user relies on

- **One index = one model.** One embedding name, one label set, one encoding, one dimension and
  one metric. Different models need different indexes. Search never mixes encodings in one index.
- **The label set is fixed at creation.** Changing it means drop and recreate. When a vertex loses
  every indexed label, or is deleted, its embedding is removed. Unlike Memgraph and Neo4j, the
  embedding does not outlive label membership.
- **Wire vectors are always `f32`.** Ingest and query vectors are canonical `f32`. The canister
  encodes them into the index's stored encoding. Cosine indexes store unit-normalized vectors and
  reject zero vectors.
- **Results are approximate.** A search scores every centroid, then scores the rows of the nearest
  partitions exactly. A true neighbour in a partition that is not probed is missed. Quantized
  encodings (`I8`, `U8`, `F16`, `Bf16`, `Binary`) are approximate by contract as well. Measure recall
  on your own embeddings before choosing one. Ties are broken by subject, so results are
  deterministic.
- **Ingest is at-least-once with ordering, not exactly-once.** A `Pending` ingest result means a
  durable phase still owns the request. It does not claim that Graph accepted it or that search can
  see it. Every operation carries a Router-allocated `mutation_id`. The vector canister ignores an
  older stamp, treats the same stamp with the same content as a duplicate, and rejects the same
  stamp with different content as a conflict.
- **Physical index parameters stay out of GQL query syntax.**

## Why ingest takes two calls

The Router persists the request with its bytes, asks Graph to validate the vertex, its labels and
the embedding metadata (Graph stores nothing), and then sends the bytes to the vector canister.
Bytes cross a subnet once. The Graph call cannot be skipped. Ingest stamps must be comparable with
the stamps of the removes Graph emits on vertex delete and label loss, and Graph is the only
component that sees both kinds of write.

## Deleted-subject clocks

The clock of a deleted subject is kept so that a late replay of an older upsert cannot bring the
subject back. It is collected only once both the graph's acknowledged stamp and the Router's
published frontier for that shard have passed it. This is sound only because a shard never reissues
a vertex id. No finite bound on how many deleted clocks are kept is claimed.

## Dropping an index

All vector indexes of a graph live on the graph's one vector canister, so dropping an index retires
its id inside the canister in bounded steps and never deletes the canister. A retired id stays
recorded permanently. Router index ids are never reused, and the record is what stops a late sync
operation from recreating the index.

## Capacity

At 1536 dimensions, `F32` costs about 6 KiB per subject, so 10^8 subjects (about 616 GB) do not fit
in one canister's 500 GiB of stable memory. Large high-dimensional indexes need a smaller encoding
(`I8` is a quarter, `Binary` a thirty-second) or a split across canisters.

## Open

- **Split across canisters.** The first axis is a shard-group split: each vector canister owns a
  contiguous range of graph shards, the Router fans out and merges a global deterministic top-k
  (scores are comparable because the metric, dimension and encoding are the same), and each canister
  maintains its own partitions. A partition-based split (global centroids, partitions owned by
  canisters, routing by query) needs global training and a routing design, and is deferred.
- **Graph-based (HNSW) or product-quantized indexes** are not planned. HNSW needs random reads,
  has no bound on instructions per query, needs repair on delete, and would have edges that cross
  canisters. Product quantization costs recall.
