# Router label stats are a projection of per-shard delta logs

The Router keeps label cardinalities for count-only queries such as `MATCH (n:L) RETURN count(*)`, while label membership is owned by the graph shards. Each shard appends its label count changes to an ordered `LABEL_STATS_DELTA_LOG`, and the Router keeps one cursor per shard (`ROUTER_LABEL_STATS_PROJECTION`) and applies only the contiguous prefix after it, through one function (`advance_label_stats_projection`) used by DML dispatch, admin repair and mutation recovery. The shard's `GRAPH_MUTATION_JOURNAL` records only the sequence range a mutation emitted, so the delta payloads are stored once and the cursor is the idempotency boundary.

## Considered Options
- A Router set of applied `(shard, seq)` event keys: robust to duplicates but grows with history and hides ordered progress.
- Copying the emitted events into the mutation journal and applying them inline from results: payloads in three places and several apply paths that must agree.
- Counting from graph-index label postings: postings answer membership, and a count-only query should not need an export scan.

## Consequences
- The Router stops on a gap and never advances past a missing sequence; a shard drops deltas only through the acknowledged cursor.
