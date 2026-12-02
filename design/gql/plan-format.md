# Physical plan contract

A `PhysicalPlan` built by `gleaph-gql-planner` is the single source of predicate and join semantics.
The Router may add inputs alongside it (seeds, resolved search relations, resolved edge labels), and
the Graph executor runs it. This page states what each side may assume of the other; the types are in
`gql-planner` and `graph-kernel::plan_exec`.

## The planner stays portable

The planner emits ordinary scans, expands and joins with no shard ids, canister calls, constraints or
Property Index concepts. The Router may run the same plan on several shards, and Gleaph-specific
lowering happens at the Router/Graph boundary, never inside the planner. A declared constraint may
select an equivalent fast path, but observed data uniqueness is never a plan contract.

Router and Graph must run compatible planner versions; the plan wire has one version
([ADR 0135](../adr/0135-pre-launch-format-version-policy.md)).

## Results never depend on pushdown

When a predicate is fused into an index anchor (equality, `IN`, range, `STARTS WITH`, a literal
`LIKE` prefix), the original predicate stays as a residual check unless the anchor is exactly as
strict as the predicate. A bound that cannot be resolved (a missing parameter, an unsupported value
domain) fails closed or falls back to a scan; it never narrows or widens the result.

## Router inputs are candidates, not rows

- **Seeds.** Router-resolved seed bindings are candidates. The Graph revalidates existence,
  tombstones, labels, properties and edge endpoints against canonical state before using them, and
  re-checks any leading anchor operator it skips. A candidate relation and an exact mutation target
  are different wire variants and cannot be mixed. An exact mutation target that is missing or
  filtered out completes with zero effect; it never triggers a scan for a replacement
  ([ADR 0057](../adr/0057-router-operation-api-and-durable-bulk-load.md)).
- **Resolved search.** A non-leading `SEARCH` executes only against a Router-supplied relation
  ([ADR 0078](../adr/0078-authz-aware-vector-search.md)). A shard with no hits gets an explicit empty
  relation, so the rest of the plan (including a global aggregate) still runs; a `SEARCH` that reaches
  the Graph without one fails closed. Filtered search collects a bounded candidate set from the
  Property Index and errors rather than truncating when the bound is exceeded.
- **Resolved edge labels.** Ordering policy and inline property schema are Router-owned
  ([ADR 0008](../adr/0008-edge-inline-property-profile-router-ssot.md),
  [ADR 0052](../adr/0052-per-label-adjacency-order-and-tombstone-reuse.md)) and reach the Graph with
  each plan. The Graph validates them but never persists or infers them. An inline property is read
  only from the edge's inline bytes, and malformed bytes fail closed rather than falling back to the
  sidecar property store.

## NEXT / YIELD bindings (user-visible)

- With `YIELD`, the next statement sees only the yielded columns.
- Without `YIELD`, every graph binding (vertex, edge, path) that survived stays in scope as the same
  element, so `MATCH (a), (b) NEXT INSERT (a)-[:L]->(b)` connects the matched vertices rather than
  creating new ones. Values and computed columns are not carried over; yield them explicitly.
- Top-level DML keeps its input binding table, so a following `NEXT` acts on the same elements.

## Ordered delivery

A vertex `IndexScan` that the planner has proven delivers rows in ascending order of the sort
property lets the plan drop or shorten its `Sort`. Only the planner sets that intent. When the Router
seeds the leading anchor away, the annotated scan is not executed and the executor falls back to a
full sort, so seed order can never break the result order.
