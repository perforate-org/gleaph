# Edge endpoints are checked when written

A graph type says which vertices an edge type connects: `(Person)-[:LIVES_IN]->(City)`. Until now that rule only narrowed reads; nothing stopped a write from breaking it. Graph now refuses a write that leaves an edge between vertices its type does not connect, whether the write came from GQL or SQL.

The Router owns the graph type (ADR 0013), so it resolves the rule. `resolve_plan_labels` gives each edge label in the plan's label table the endpoint pairs its type allows, as vertex label ids (`ResolvedEdgeLabel::endpoints`). When the plan takes a label off a vertex, the table also lists every edge label whose endpoints are constrained, since removing a label can break an edge the plan never names. Graph checks the rule at the two writes that can break it, before writing:

- **Inserting an edge:** the source and destination, read in the edge's direction, must fit one pair. An undirected edge fits a pair either way round.
- **Taking a label off a vertex:** every edge at the vertex whose label's endpoints name that label must still fit with the labels the vertex keeps.

A vertex fits an endpoint when it has one of the labels the endpoint's node type has, the rule the type checker already uses for patterns. An edge label without constrained endpoints, or a graph without a type, connects any vertices. Adding a label never breaks an edge under this rule, and deleting a vertex is already refused while edges remain.

A refused write fails the statement with `EdgeEndpointLabels`, and the message traps, so no row of the statement is applied.

Ordered batches and bulk loads resolve their edge labels through `resolve_ordered_edge_catalogs`, which adds the same endpoints. Graph checks every edge of the request before its first write: an edge batch reads the labels of the stored vertices, and a mixed batch takes a new vertex's labels from the request, before the vertex phase. A `Resumable` edge batch checks the candidate it was sent; a refused edge refuses that chunk, and chunks earlier messages committed stay, as they do for any other error.

## Considered Options

- **Check in the planner or the SQL front end.** It knows the labels a pattern names, not the labels a vertex has. `MATCH (v {id: $x}) INSERT (v)-[:LIVES_IN]->(c)` names no label at all.
- **Check in the Router before dispatch.** The Router does not hold vertex labels, and asking the shard for them first costs a round trip per write.
- **Check only edges written through SQL edge tables.** GQL writes would still break the rule, so the type would still only describe what reads may assume.

## Consequences

- An edge to a vertex on another shard is not checked when a label comes off its local end: the remote vertex's labels are not on this shard. Edges a plan inserts have both ends on the shard.
- Changing an edge type's endpoints with `ALTER GRAPH TYPE` (ADR 0146) does not check the edges already stored.
- Plans whose node pattern has a label expression (`A&B`, `A|B`, `!A`) now filter on it after a full scan. The planner used to drop the expression there and return every vertex; leaph#18 fixes that, found while testing this check.
