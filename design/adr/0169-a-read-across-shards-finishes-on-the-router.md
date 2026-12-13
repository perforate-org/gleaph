# A read across shards finishes on the Router

Each shard answers its own part of a read, so anything that needs every row is wrong if it only runs
on each shard: concatenating the shards' rows lists every shard's own groups, top rows and distinct
values. On a graph of several shards the Router therefore rewrites the plan each shard runs so its
rows can still be finished, and finishes the merged rows itself, in the order the plan would have:
averages, `HAVING`, `DISTINCT`, `ORDER BY`, then `OFFSET`/`LIMIT`.

- A shard keeps the first `offset + count` rows and skips none, and returns any sort key it does
  not project as a hidden column. An `ORDER BY` whose `Sort` the planner dropped because the
  leading index scan delivers in order is sorted again too.
- An aggregate's groups merge by every grouping value (hidden when not projected), COUNT, COUNT(*),
  SUM, MIN and MAX re-apply to their partials, and `avg` is answered as a hidden `sum` and `count`.
  A shard neither orders nor cuts its partial groups, and runs no `HAVING`; an aggregate a `HAVING`
  reads without returning it comes back hidden.
- A `COUNT(*) GROUP BY` on one indexed vertex property, or a label-only `count(*)`, with nothing
  else to finish, is answered from index posting counts or Router label stats without the shards.

## Considered Options
- Concatenating the shards' rows, merging only aggregates of the plain shape: every `ORDER BY`,
  `LIMIT`, `DISTINCT`, `avg` and ordered or cut aggregate was answered per shard.
- Running the whole read on the Router from the shards' raw rows: correct, but a `LIMIT` or an
  aggregate would ship every row.

## Consequences
- An aggregate that does not merge (`DISTINCT`, `FILTER`, an ordered or second argument, `COLLECT`,
  percentiles, deviations, an aggregate inside an expression) is refused once two shards answer
  rows, rather than listed per shard. Anchored on one shard it still runs.
- `ORDER BY` of a `RETURN DISTINCT`, and of an aggregate, sorts by returned columns (or grouping
  keys); `LIMIT` and `OFFSET` take a literal or a parameter.
- Only the last statement of a chain is finished.
