# Graph-local shard ids and one index cluster per logical graph

A `ShardId` is meaningful only together with a `GraphId`: the Router issues each graph's shard ordinals from 0 through a per-graph high-water (`next_shard_id`) that never rewinds, keys the shard registry by `GraphShardKey { graph_id, shard_id }`, and gives every logical graph its own index cluster, routed by `group_index = shard_id / index_group_size`. Because the graph partition is carried by execution context and the index canister boundary, `GlobalVertexId`, `GlobalEdgeId`, encoded element ids and posting keys do not embed `GraphId`, which keeps them fixed-width and small; each graph instead gets its own `ElementIdEncodingKey`, drawn from `raw_rand` at registration, so equal canonical ids in two graphs do not encode to the same bytes. Index partitioning is expressed only by which canister holds a shard's postings: posting keys carry `shard_id` and the local vertex id but no graph or group prefix, so splitting an index is a new canister plus backfill, never a key rewrite. Until cross-canister merge exists, intersection lookups require a single index canister per graph (`RouterIndexLookup::require_single_target`).

## Considered Options
- Federation-global contiguous `ShardId` (the earlier rule): a graph's first shard is not 0, it leaks other tenants' layout, and `shard_id / GROUP_SIZE` routing is ill-defined.
- Embed `GraphId` in element ids or posting keys: wider wire ids and posting keys on every row, duplicating what the canister boundary and execution context already fix.
- Reuse a retired shard ordinal: delayed work and previously issued element ids could alias a different shard; never-reuse fences this without an incarnation field on every identifier.
- One index cluster shared by all graphs, or one global element-id encoding key: cross-graph posting buckets, and identical encoded bytes for identical graph-local ids.

## Consequences
- Any code that crosses graph boundaries must carry `GraphId` alongside physical ids; encoded element ids are only valid with the graph context that encoded them, so cross-graph handles, caches and logs must key on `(GraphId, encoded id)`.
- Retired shards leave gaps in a graph's ordinal space, and each logical graph costs at least one index canister.
