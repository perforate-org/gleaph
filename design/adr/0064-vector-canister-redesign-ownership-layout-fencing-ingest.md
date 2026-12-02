# The vector canister owns embedding bytes; Router stamps order ingest

Embeddings are large (6 KiB a vertex at 1536 `F32` dimensions), are read only by vector search, and are placed by vector-space cluster rather than by graph shard, so the vector canister is the only owner of indexed embedding bytes and Graph holds no embedding state at all. Ingest goes from the Router to the vector canister and never through Graph: the Router allocates a nonzero `mutation_id` stamp, Graph's `stamp_embedding` only validates the vertex, its labels and the embedding metadata, the Router keeps the bytes in a durable outbox until the vector canister has applied them, and the vector canister keeps a per-subject clock so an older stamp is a no-op, comparable with the stamps of the DML removes Graph emits when a vertex is deleted or loses a label.

## Considered Options
- Embeddings stored on Graph as node data and relayed to the index: a second full copy on the capacity-bound Graph canister, and every ingest amplified through it.
- Graph as the ingest relay: the bytes would cross canisters twice.

## Consequences
- Graph cannot re-derive an embedding, so recovery from loss of the vector canister is client re-ingestion.
- A vector index definition carries a creation-fixed label set; Graph decides from its own labels whether to notify (an upper bound, so it may over-notify) and the vector canister's subject map is the exact authority. Losing a label removes the embedding.
- Deleted-subject clocks are garbage-collected only below `min(graph_watermark, router_watermark)`, and no finite bound on their growth is claimed.
