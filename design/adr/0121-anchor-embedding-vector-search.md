# Vector search takes its anchor from the Vector canister through a virtual `embedding` field

A similarity query needs the anchor's stored vector, and having clients supply it would ship the embedding asset to browsers and let it drift from the index. `SEARCH ... FOR anchor.embedding` (a bound vertex) or `FOR $anchor.embedding` (an encoded element id) makes the Router read the anchor's vector from the Vector canister (`vector_embedding`), the only owner of embedding bytes, and then run the ordinary search on the same index; this keeps Neo4j's source-expression shape without storing embeddings in the Graph and without adding a `similar()` function beside `SEARCH`.

## Considered Options
- Client-supplied anchor vectors: rejected; browsers would need the embedding asset and stale copies would drift.
- A Router `similar()` function: rejected; it would duplicate `SEARCH`, its authorization and its prepared-query surface.

## Consequences
- The bound form runs the anchor prefix twice, once to resolve the vector and once in the dispatched plan, so the anchor and its prefix bindings stay usable after `SEARCH`.
- The bound form checks that the caller can read the anchor row; the parameter form accepts an opaque id without that check.
- A missing or deleted anchor fails closed. On a graph with more than one live shard a bound-anchor search is refused.
