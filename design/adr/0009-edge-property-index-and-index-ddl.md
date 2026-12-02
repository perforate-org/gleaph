# Edge property postings live on graph-index, and indexes are opt-in by DDL

Edge property equality postings used to sit on each graph shard, which kept a leading `EdgeIndexScan` from being resolved once per logical graph and kept vertex and edge predicates from being intersected in the index plane. They live on graph-index instead, in their own store keyed `(property_id, value, label_id, shard_id, owner_vertex_id, slot_index)` (`crates/graph-index/src/edge_key.rs`), beside the vertex postings, and the Router reads both. A property is indexed only when an administrator registers it with Gleaph's `CREATE INDEX ... FOR (n:L) ON (n.p)` / `FOR ()-[e:L]-() ON (e.p)` extension DDL (`crates/index-ddl`), so graph DML writes postings only for registered properties and write cost follows query benefit.

## Considered Options
- Keep edge postings shard-local: no federated edge anchor and no vertex-and-edge intersection.
- Index every indexable property value implicitly: storage and write work for properties the planner never uses.

## Consequences
- An edge property write may need an inter-canister posting update instead of a synchronous shard-local one.
- `label_id` precedes `shard_id` in the key, so an unlabeled edge arm cannot be sieved per owner as a contiguous range. Edge and mixed intersection exist in graph-index but no plan reaches them yet; only vertex intersection is streamed.
- Unlabeled edges cannot be indexed: the DDL requires an edge label.
