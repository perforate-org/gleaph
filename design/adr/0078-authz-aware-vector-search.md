# Vector search filters candidates through the plan, deepening until k are visible

Top-k from the vector index followed by authorization filtering returns fewer than k rows, and not the top-k of anything, when hidden vertices rank high, while the vector canister must stay policy-blind (ADR 0075). Candidates therefore seed the ordinary graph tail plan, where grants and policy predicates run as normal ops, and the Router deepens: round `r` asks the index for `ceil(k * 2^r)` candidates (capped by `MAX_VECTOR_SEARCH_FILTER_CANDIDATES`) until k rows survive, candidates run out, or the query instruction budget does (`crates/router/src/gql_search.rs`). Searching also requires the same privileges as a `MATCH` over the source labels, checked before any ANN work.

## Considered Options
- Filtering inside the vector canister: breaks the policy-blind boundary, and policy property values are not in its subject space.
- Per-caller candidate bitmaps or partitioned indexes: per-caller state with no measured need.
- A Router-side batch-probe evaluator: a second predicate evaluator duplicating plan-op semantics.

## Consequences
- A result with fewer than k rows carries an explicit `truncated` marker; it is never silent.
- Restricted callers on hidden-heavy graphs pay more ANN and dispatch rounds.
- Edge-subject vectors follow the same rule: bytes of invisible edges never appear as candidates.
