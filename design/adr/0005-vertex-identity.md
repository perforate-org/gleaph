# Vertices are keyed by their physical location; clients see encoded ids

The authoritative location of a vertex is already `(shard_id, local_vertex_id)`, so that pair, `GlobalVertexId`, is the only graph-scoped vertex key used by the Router, the index postings and federation APIs; there is no separately allocated logical vertex id. Clients never see it raw: `ELEMENT_ID` and path elements carry `EncodedVertexId` / `EncodedEdgeId`, a deterministic bijection (Feistel rounds, `crates/graph-kernel/src/federation/encoded.rs`) under a per-graph key the Router draws at graph registration, so ids round-trip without exposing insertion order or shard layout at a glance. Shard-local `RemoteVertexId` handles never leave the graph shard.

## Considered Options
- A Router-allocated `LogicalVertexId`: duplicated the physical key and needed extra stable maps, Router allocation and a reverse map.
- Raw `(shard_id, local_vertex_id)` on the wire: reveals insertion order and shard layout.
- A one-way hash: clients send ids back, so the encoding must be invertible.

## Consequences
- The encoding obfuscates; it is not a security boundary.
- Encoded ids are wire-only types (no `Storable`) and are bound to a graph: code that crosses graphs carries `GraphId` beside them.
- `GlobalEdgeId` is a query-time physical handle, not a stable logical edge id.
