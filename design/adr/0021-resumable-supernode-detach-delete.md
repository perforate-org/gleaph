# DETACH DELETE marks the vertex first and purges its edges in bounded steps

A synchronous `DETACH DELETE` does O(degree) work in one message, so a high-degree vertex hit the instruction limit, trapped, and could never be deleted. The delete now marks the vertex `Detaching` in O(1) and purges its incident edges (both halves, plus their sidecars) in bounded steps from the deferred-maintenance work list. A small vertex still finishes inline. Until the purge drains, neighbours still hold back-edges to the vertex, so the query executor hides any edge whose counterpart is detaching. The existence invariant becomes "a deleted vertex has no *visible* incident edges".

## Considered Options
- Refuse over-budget deletes with a clean error: no read-path cost, but super-node deletion stays unsupported and every client must chunk it. This shipped as a stopgap and was later removed.
- A Router-driven resumable loop: one GQL statement runs in one message, so this splits statement atomicity and still needs the read filter.
- Filter inside the storage traversal: there are too many yield sites, and the purge itself must still see the edges.
- A separate pending-purge bitmap on the graph (the first implementation): dropped once the topology's own `VertexState::Detaching` recorded the same fact.

## Consequences
- The gate sits at `ExpandDst::from_edge`, the executor's single edge-yield point, so it also hides edges to anonymous targets (`(n)-[e]->()`). The edge-property index scan binds edges without passing through it, so it gates both endpoints itself. Internal facade reads are not gated, because the purge and alias rebuild need those edges.
- In steady state the gate costs one branch (`work::any_detaching()`).
