# `CREATE GRAPH` provisions the graph's shard and claims the home graph

GQL `CREATE GRAPH` for a name the Router does not yet know runs the Provision admission flow (`create_graph_admission`: one indexless `GraphShard(0)` owned by the caller) before writing the schema binding, and the first graph created this way becomes the Router's single home graph. This makes one DDL statement the public way to get a usable graph, so shard principals, index placement and the graph-shard wasm stay out of the public API and CLI, at the cost of a DDL statement with a cross-canister side effect.

## Considered Options
- Keep `CREATE GRAPH` as pure schema DDL over a graph registered out of band by `register_graph`: rejected; graph creation was split across a control-plane call and DDL, and the control-plane call leaked physical placement.

## Consequences
- Provisioning runs before the binding write, so `CREATE GRAPH` is not atomic the way a schema-only statement is; a retry converges through the pending-provisioning records.
- A pure catalog-DDL program runs before graph-context resolution, so the first `CREATE GRAPH` needs no home graph.
- Without a configured provisioner (dev mode) the bridge fails closed; shards are then registered explicitly with `register_graph`.
- There is one home graph per Router, not per caller; a later `CREATE GRAPH` never moves it.
