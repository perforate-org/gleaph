# The GQL graph-type catalog lives on the Router

Graph types and graph schema bindings (`CREATE/DROP GRAPH TYPE`, `CREATE/DROP GRAPH`) are stored on the Router in `gleaph-graph-catalog`'s `GraphCatalog`, with bindings keyed by the same `GraphId` as the registry, index catalog and prepared plans; graph shards never read it. The Router already runs catalog DDL and resolves graph context, so keeping the schema there gives planning and validation one owner without an extra call.

## Considered Options

- Store the catalog on each graph shard: splits a graph-wide schema across owners.
- A separate catalog canister: an extra hop on every plan.
- Embed the schema in `GraphRegistryEntry`: mixes registration with GQL DDL and bloats registry rows.
- String-keyed bindings: inconsistent with the `GraphId` keys used everywhere else.

## Consequences

- Graph-type-aware planning and validation happen only at Router ingress; graph shards execute plan blobs without the schema.
