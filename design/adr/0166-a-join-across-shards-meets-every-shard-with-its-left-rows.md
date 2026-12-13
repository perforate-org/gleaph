# A join across shards meets every shard with its left rows

The right arm of a join (disconnected patterns, `CartesianProduct`; shared variables,
`HashJoin`) scans a variable, and each shard scans only its own vertices, so rows of the left
arm meet only one shard's share of the right arm. Inside a walk (ADR 0162), a shard runs the left
arm and hands each of its rows on to where the right arm's scan can meet it. A row that binds the
scanned variable to another shard's vertex goes to that shard only. A row that binds none goes to
every other live shard of the graph, which the Router spreads it to, and stays here as well. Each
receiver runs the right arm over the rows on its own vertices, then the rest of the plan. Each pair
of rows is made once: on the shard whose vertex the right arm's scan meets. A left-deep join of
three or more patterns meets every level in turn. A receiver that joins an inner level finishes the
levels around it, and meeting there may spread the rows again.

A shard walks such a read when the Router says the graph has other live shards, even with no
edges to them.

## Considered Options
- The Router collecting each arm's rows from every shard and joining them itself: the Router
  would run the join and the rest of the plan, which only shards run.
- Broadcasting the right arm's rows instead: the right arm is often unselective (a label scan)
  while the left one is anchored by an index.

## Consequences
- A join costs one more round, and sends the left arm's rows to every shard unless they bind the
  scanned variable.
- `OPTIONAL MATCH` across shards still stays on its shard: padding with nulls needs to know that
  no shard matched.
