# Atomic insert is one ordered, single-shard, all-or-nothing request

The public bulk write is `atomic_insert`: one list of `Vertex` and `Edge` operations, given by name and in the caller's order. Edges may point to vertices created earlier in the same request by ordinal. The whole request must resolve to one Graph shard and fit in one Graph message. Graph runs it shard-locally atomically, and exact retries are deduplicated by `(mutation_id, Graph request fingerprint)`. For edge labels declared `ORDER BY INSERTION`, each adjacency bucket `(orientation, owner, label)` gets its new rows appended in input order, so callers can preorder feeds or event lists without paying per-edge mutation cost. Order is kept per bucket, not across buckets.

## Considered Options
- Fanning one request out across shards: rejected. One shard could commit while another deterministically rejects. That leaves a partial state that cannot become `Failed` or be rerouted, and the aggregate receipt cannot report it. Fixing that needs a cross-shard prepare/commit protocol.
- Splitting one request into several Graph chunks: rejected. Keeping order across chunks needs a durable sequencer. Callers send several smaller requests under separate mutation keys instead.
- A per-edge sequence id for one global order: rejected. It would enlarge the traversal row or add another stable index, too much for an order that only needs to hold within a bucket.
- Keeping an unordered public batch API next to the ordered one: rejected. It would add a second semantic surface with no measured need. Labels whose order does not matter already get unordered placement from their schema policy (ADR 0052), with no separate endpoint.
- Sorting forward and reverse projections independently: rejected. It breaks equal-neighbor pair rank for parallel edges, which counterpart resolution depends on.

## Consequences
- Ordered journal entries are written `Active`. The Router retires them only after the label-stats projection converges, so Graph keeps them for as long as the Router can still re-dispatch the request.
- In `Insertion` buckets, insertion never fills a tombstone hole that precedes a live row. Such holes stay until order-preserving compaction reclaims them.
