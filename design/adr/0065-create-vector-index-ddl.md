# CREATE VECTOR INDEX is a named Router definition, separate from its embedding field

`CREATE VECTOR INDEX name FOR (d:Label) ON d.field OPTIONS {...}` is parsed by `gleaph-index-ddl` and executed by the Router, never by the generic GQL crates. The index name is a logical name in the graph-scoped index-name catalog, distinct from the embedding field it indexes. The physical `index_id` is allocated by the Router, increases monotonically, is never reused and is never exposed. The embedding field is not a Graph property: its dimensions and encoding are typed metadata in the same definition, and the vector canister owns the bytes. Graph therefore has nothing to backfill from, and a new index stays empty until clients ingest embeddings. When a provisioner is configured, creation provisions the graph's single vector canister (made idempotent by the Provision request store) and attaches every live shard; without one it stores a targetless definition. In a schema migration a vector index is recorded `Applied` synchronously, unlike resumable property-index builds, because there is no cross-canister build to resume.

## Considered Options
- Alias the index name to the embedding field: contradicts the published syntax and blocks several indexes or model versions per field.
- A standalone embedding-schema catalog with synchronous remote creation: a second schema lifecycle with pending/ack states, and still nothing to backfill from.

## Consequences
- A graph has at most one vector index per embedding field. Label, metric, dimensions and encoding are fixed at creation. An identical re-declaration converges and any difference conflicts.
- When a provisioner is configured, creation provisions the graph's single vector canister (made idempotent by the Provision request store) and attaches every live shard. Without a provisioner it stores a targetless definition, which cannot be searched until an operator attaches a target.
- In a schema migration a vector index is recorded `Applied` synchronously, unlike resumable property-index builds, because there is no cross-canister build to resume.
- All vector indexes of a graph share its canister, so `DROP VECTOR INDEX` retires the index on that canister (it stays `Dropping` until the purge finishes) instead of deleting the canister.
