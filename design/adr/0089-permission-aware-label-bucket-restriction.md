# Unconstrained vertex scans see only the caller's granted labels

A vertex scan with no single label (`MATCH (n)`, `(n:A|B)`) cannot be attributed to one grant, and denying it outright to every non-tenant made whole-graph reads (such as the graph explorer's) impossible for callers with partial grants. The Router instead rewrites such a scan into per-label scans of the caller's `MATCH`-granted vertex labels (`specialize_plan_for_caller`), which is cheap because the grant unit (a label) is also the storage unit (a label bucket); the walker demands `MATCH` on at least one vertex label, and `NODES *` grants all of them in one row.

## Considered Options
- Require `MATCH` on every label of the graph: simpler, but denies any caller with partial grants.
- Filter rows in the Graph executor (Neo4j's model): unnecessary per-row work and executor changes, since label buckets already match the grant unit.

## Consequences
- Partial visibility covers topology only: an unconstrained scan that reads properties stays tenancy-only, and an unreadable property is never replaced with NULL.
- `NOT` and wildcard label expressions describe a complement, not a union of buckets, and stay tenancy-only.
- A tenant holds no grant rows, so tenants are exempt from the rewrite; probe and rewrite derive from one evaluation (`vertex_scan_authority`) so they cannot disagree.
- A caller can observe which of their granted labels have data.
