# Graph context comes from the GQL program, resolved by the Router

Router ingress takes the target graph from the program itself (`SESSION SET GRAPH`, `USE GRAPH`, `CURRENT_GRAPH`, `HOME_GRAPH`) in `resolve_graph_context`, not from a separate API argument; with no session graph it uses the caller's single `is_home` graph, else its single visible graph. A transport argument beside the program gave two sources of truth that could contradict GQL semantics, and the Router already owns the registry, index catalog and RBAC needed to resolve the name. Graph and index names are interned to `GraphId` and per-graph `IndexNameId` through `BidirectionalCatalog`, so stable keys stay fixed-width and survive renames.

## Considered Options

- A `logical_graph_name` argument on query APIs: we had it and dropped it, because it could disagree with the program's `SESSION SET GRAPH` / `USE`.
- Require `SESSION SET GRAPH` in every query: too verbose for single-graph deployments.
- Resolve the graph on the graph shard: the shard has no registry or index catalog.
- String `(graph, index_name)` keys in stable maps: blocks renames and fixed-width keys.
- A session persisted across IC calls: one program is the session boundary instead.
