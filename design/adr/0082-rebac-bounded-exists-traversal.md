# Relationship-based grant conditions as a bounded EXISTS chain

A conditional grant may require that a 1-2 hop vertex chain from the granted row reaches a destination matching AND-only conjuncts (typically `principal_id = MSG_CALLER()`), so visibility follows a relationship in the graph instead of a membership list copied onto every row. The Router compiles the chain into the grant row, substitutes the caller as a literal, and lowers it to `SemiApply`, a general semi-join `PlanOp` in the planner that shards execute like any other op, so shards stay policy-blind, cost rides the existing instruction budgets, and membership changes take effect on the next execution with no cache invalidation.

## Considered Options
- Denormalizing relationships into row properties: write amplification on every membership change and stale visibility.
- A Router-side probe loop: one shard round trip per probe does not scale to filtering arbitrary row sets.
- Passing the `EXISTS` AST opaquely inside a `Filter`: the shard would need a correlated subplan anyway, and an opaque expression hides the authorization shape from the exhaustive plan walker.
- Reading organization membership from the Account canister: a new dependency direction, account availability on the query path, and relationship data duplicated outside the graph.

## Consequences
- A chain runs shard-locally like any traversal, so it does not find an intermediate or destination vertex on another shard.
- When the terminal conjunct is equality on `MSG_CALLER()`, an index covers that property and exactly one grant row covers the label, the chain is seeded from the destination and expanded in reverse, so a large group's membership list is not scanned per source row.
- The caller's own grants do not gate the chain's internal reads; the relationship is the gate.
