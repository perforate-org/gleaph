# Row-level policies are grant predicates the Router compiles into the plan

Shared graphs need row-level visibility ("posts the caller owns or that are public"), but row values live on graph shards and shards, index and vector canisters must stay policy-blind. A grant row may carry a predicate (comparisons of a property with a literal or `MSG_CALLER()`), and after authorization the Router lowers every applicable predicate into ordinary plan machinery with `MSG_CALLER()` replaced by the caller as a constant (`crates/router/src/policy_pushdown.rs`): an equality on an indexed property seeds the index anchor, everything else becomes a `PropertyFilter`. Shards and indexes execute lookups and filters they cannot tell from user-written ones, and policies are always ANDed onto the query, so hidden rows are absent rather than errors.

## Considered Options
- Standalone `POLICY` objects referenced by grants: a second identity and lifecycle for one rule.
- Shard-side evaluation with the caller's identity propagated: changes every wire protocol and the trust model.
- Router post-fetch filtering: pulls unauthorized values into Router memory and loses index selectivity.

## Consequences
- A user-written `MSG_CALLER()` is still evaluated on the shard: the Router passes the caller in `ExecutePlanArgs` beside the plan blob, not substituted into it, so one encoded plan and one plan-cache entry serve every caller.
- Vector search and other candidate generators must filter through the same plan (ADR 0078).
