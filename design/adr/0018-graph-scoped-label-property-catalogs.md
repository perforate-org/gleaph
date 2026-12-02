# Label and property ids are scoped per graph

Vertex-label, edge-label and property ids are allocated per `GraphId` (`GraphScopedNameCatalog`, the pattern index names already used). This way the same name can mean different things in two graphs, and `DROP GRAPH` removes the graph's vocabulary (`remove_graph`). A raw id means nothing without its `GraphId`: the Router resolves names against the focused graph at ingress, and every Router map keyed by a label or property id (inline property profiles, label stats, per-shard live counts) also carries `GraphId`. Graph shards and graph-index posting keys keep bare ids, because a shard belongs to exactly one graph and postings are already scoped by shard. Graph shards keep no label or property names: the Router is the only allocator of name to `PropertyId` / `VertexLabelId` / `EdgeLabelId`, and graph shards store values keyed by the ids the Router sends on the plan and mutation wire, because two allocators would let the planner, the graph and the index disagree on an id and silently misroute index lookups.

## Considered Options
- Global catalogs (the earlier policy): one intern table and simpler wiring, but names collide across tenants and a dropped graph's vocabulary cannot be reclaimed.
- `GraphId` in posting keys or in every shard DML: redundant, since shard identity already scopes them.
- Qualified names in GQL (`g.Person`): a non-standard surface.
- One Router per logical graph: costs more to operate and does not fit the single-Router federation.
- Scoping by `GraphTypeId`: several graphs share a type, but vocabulary belongs to a graph instance.

## Consequences
- Debug dumps need the `GraphId` to interpret label and property ids.
