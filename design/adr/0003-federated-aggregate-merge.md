# The Router merges partial aggregates from shards

A multi-shard query with `PlanOp::Aggregate` gets partial groups from every graph shard, so the Router merges them by GROUP BY key and re-applies COUNT, COUNT(*), SUM, MIN and MAX (`crates/router/src/federation/aggregate_merge.rs`) instead of concatenating rows. Shards receive the plan with the post-aggregate `HAVING` filter stripped and the Router applies it after the merge, because a shard-local `HAVING` would drop groups whose global value passes. A `COUNT(*) GROUP BY` on one indexed vertex property, or a label-only `count(*)`, never reaches the shards: it is answered from index posting counts per value or from Router label stats (`aggregate_index_fast_path.rs`).

## Considered Options
- Concatenate shard rows as for other fragments: wrong, every shard returns its own partial group.
- Keep `HAVING` on the shards: drops partial groups before they are merged.

## Consequences
- Only aggregates without `DISTINCT`, `FILTER`, an ordered argument or a second argument, and of the five mergeable functions, take the merge path; anything else (`AVG`, `COLLECT`, ...) falls back to union merge of the shard rows.
- The Router must inspect physical plan ops to pick the merge mode before dispatch.
