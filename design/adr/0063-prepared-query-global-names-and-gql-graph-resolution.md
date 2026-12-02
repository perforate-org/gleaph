# Prepared operation names are Router-global; the graph comes from the hidden GQL

Callers invoke prepared operations by name and never see the query text, so the target graph is an implementation detail of the operation: the prepared catalog is keyed by name alone (`PreparedPlanKey { name }`), the graph is resolved once at registration from the hidden source (`USE GRAPH` / session / HOME resolution) and stored on the record, and execution looks the operation up by name without re-resolving a graph from the caller. Name collisions across graphs and tenants are the operator's responsibility: re-registering a name replaces the record whatever graph it was bound to, and `get_prepared` answers a caller who fails the bound graph's visibility gate with the same `NotFound` as an unknown name, so the global namespace does not disclose which operations exist.

## Considered Options
- An optional `graph_name` argument on `prepared_query` / `prepared_mutate`: a second source of truth for the graph beside the hidden `USE GRAPH`, needing priority rules.
- Keep per-graph keys and find the graph by scanning the caller's visible graphs (the previous behavior): redundant with registration, made the visibility scan an accidental access gate, and raised an ambiguity error when two graphs held the same name.
- Keep per-graph keys and take the graph from the caller's session or HOME: the plan, and so the hidden source's graph, is only available after the graph is known.
