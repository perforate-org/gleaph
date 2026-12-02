# Vertex existence is decided on the graph shard, not by a Router registry

The Router once recorded each vertex's placement on every insert and delete, which added inter-canister calls and let the Router and the shard disagree about whether a vertex was live. Only the owning graph shard decides whether a vertex or edge exists, from its own tombstones, through `GraphStore::is_vertex_live` and `GraphStore::resolve_local_vertex`. The Router keeps only the mapping from shards to canisters (`ROUTER_SHARDS`), and property and label postings are projections that delete DML clears before tombstoning the vertex.

## Considered Options
- Keep the Router registry as a cache: rejected, since it adds drift without helping dispatch, which never read it.
- Have the Router verify existence on every encoded-id dispatch: rejected, since that needs an inter-canister call on the query hot path.
- Infer liveness from index postings: rejected, since postings are derived and may lag.

## Consequences
- Tools that need to know whether a vertex exists ask the owning shard, or materialize `ELEMENT_ID`; there is no Router endpoint for it.
- Moving a vertex to another shard later must tombstone the source row on its shard; the Router holds no transition state.
