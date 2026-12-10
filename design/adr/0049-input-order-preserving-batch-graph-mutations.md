# Atomic insert is one ordered, single-shard, all-or-nothing request

The public bulk write is `atomic_insert`: one list of `Vertex` and `Edge` operations, given by name and in the caller's order. Edges may point to vertices created earlier in the same request by ordinal. The whole request must resolve to one Graph shard and fit in one Graph message. Graph runs it shard-locally atomically, and exact retries are deduplicated by `(mutation_id, Graph request fingerprint)`.

## Considered Options
- Fanning one request out across shards: rejected. One shard could commit while another deterministically rejects. That leaves a partial state that cannot become `Failed` or be rerouted, and the aggregate receipt cannot report it. Fixing that needs a cross-shard prepare/commit protocol.
- Splitting one request into several Graph chunks: rejected. Keeping order across chunks needs a durable sequencer. Callers send several smaller requests under separate mutation keys instead.

## Consequences
- Ordered journal entries are written `Active`. The Router retires them only after the label-stats projection converges, so Graph keeps them for as long as the Router can still re-dispatch the request.
