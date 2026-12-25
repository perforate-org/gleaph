# Authorization and prepared queries

Gleaph's in-canister access model. The decisions are in the ADRs: two orthogonal dimensions,
administrative capabilities and per-graph data-plane grants
([ADR 0074](../adr/0074-data-plane-authorization-core.md)); per-graph tenancy on metadata
([ADR 0028](../adr/0028-per-graph-tenancy-metadata-reads.md)); conditional policies
([ADR 0075](../adr/0075-conditional-policies-constant-pushdown.md)) and bounded `EXISTS` chains
([ADR 0082](../adr/0082-rebac-bounded-exists-traversal.md)); authorization-aware vector search
([ADR 0078](../adr/0078-authz-aware-vector-search.md)); time-boxed metadata elevation
([ADR 0080](../adr/0080-jit-metadata-elevation.md)) and its retention
([ADR 0083](../adr/0083-authorization-audit-log.md)); `EXPLAIN AUTHORIZATION`
([ADR 0084](../adr/0084-explain-authorization-diagnosis.md)); label-restricted unconstrained scans
([ADR 0089](../adr/0089-permission-aware-label-bucket-restriction.md)). The grant syntax is in
[extension-syntax.md](../gql/extension-syntax.md#authorization-statements). This page keeps the
rules that span those decisions.

IC controllers can still upgrade the wasm; this model separates authority inside the system only.

## Where authorization happens

Only the Router authorizes. Graph shards accept plans from the Router and evaluate no privileges, so
a compromised user principal cannot bypass policy without forging Router calls. Every request that
reaches dispatch passes, in order:

1. **Visibility.** The graph must be visible to the caller: a tenant (owner or admin), a holder of at
   least one unexpired grant row on it (its own or `PUBLIC`), a metadata elevatee, or the graph's own
   shard. Otherwise the answer is `NotFound`, never `Forbidden`, so a caller cannot learn that a graph
   exists. Visibility only admits; it never covers data.
2. **Plan-time coverage.** After planning, the Router extracts every privilege the plan needs and
   checks it against `caller ∪ PUBLIC ∪ ownership`. Any gap fails the whole query with one generic
   `Forbidden` that names neither privilege nor resource. The check runs on cached plans too, so a
   cache never widens what a caller may run.
3. **Policy lowering.** Conditional policies are compiled into the plan after coverage. They narrow
   outputs and never add requirements.

Administrative capabilities never imply data-plane access, visibility, or each other.

## What a query demands

Requirement extraction matches every plan operator exhaustively, so a new operator does not compile
until its demand is defined. Where the plan cannot name a resource, the demand degrades to tenancy
only: owners and admins proceed, others are denied.

| Plan fact | Demand |
| --- | --- |
| Labeled vertex scan | `MATCH` on the label; a full property map adds `READ`, an explicit property adds `READ_PROPERTY` |
| Traversal hop | `TRAVERSE` rows from pattern direction × declared directedness, mirroring how grants lower |
| Edge inline property bytes, `GLEAPH.VECTOR.*` on an edge | covered by the edge label's `TRAVERSE` row |
| `ELEMENT_ID(v)` / `ELEMENT_ID(e)` | nothing beyond the element's own `MATCH` or `TRAVERSE` row |
| Property reads in filters, projections, aggregates | attributed through the variable's label |
| Whole-vertex use (`RETURN v`, `collect(v)`, a sort key, ...) | `READ_PROPERTY` on every property the graph type declares for the label, so it is never cheaper than naming each property |
| Identity-only use (`COUNT`, `IS NULL`, `IS LABELED`, comparison of variables, ...) | nothing |
| Unlabeled or wildcard scans, `DETACH DELETE`, unresolvable names | tenancy only (but see [ADR 0089](../adr/0089-permission-aware-label-bucket-restriction.md)) |
| Inserts / `SET`, `REMOVE` / deletes | `CREATE` / `UPDATE` / `DELETE` on the bound labels |
| Vector `SEARCH` | the scan demand on every label the index spans, checked before any ANN work |
| `USE GRAPH` segment | resolved against that segment's own graph |

A vertex element id is a stable client reference; an edge element id is a query-time physical handle
that compaction can invalidate ([ADR 0005](../adr/0005-vertex-identity.md),
[ADR 0090](../adr/0090-edge-element-id-label-attribution.md)). The CLI warns when a prepared query
projects an edge element id. That warning is about stability, not authorization.

## Grants compose by union

- Grants are additive; there is no DENY. Each conditional row is an `AND` of comparisons, and a
  caller covered by several rows on one label sees the union of their matches.
- A conditional row filters every vertex a variable binds, whichever operator binds it: scans, index
  anchors, expansion destinations of any length, edge endpoints, cyclic joins. Where the pattern does
  not prove the label, the condition applies to the vertices that carry it. The vertices a
  variable-length or shortest path passes through without binding them are `TRAVERSE` reachability,
  not reads ([ADR 0074](../adr/0074-data-plane-authorization-core.md)), so no condition filters them.
- Ownership is the implicit root. It is read from the registry, never stored as rows, and never
  narrowed by a conditional policy.
- A relationship (`EXISTS` chain) is a semi-join gate: it never duplicates rows, never projects chain
  values, and its own traversal adds no demand.
- Label and property ids are never reused. When a graph is torn down, its grant rows go in the same
  step; a stored prepared requirement set that names dropped ids stays denied until the query is
  re-registered.
- Plans lowered with policies are cached per exact set of applicable rows and resolved caller, and
  any grant write invalidates the cache, so grants and revocations take effect at once.

## Anonymous principal

The anonymous principal holds no capabilities and can never hold a stored grant; its only path is
`PUBLIC`. It also cannot be a graph owner or admin, or a configured Router or Index identity, because
any of those would open the resource to every unauthenticated caller. Each owning canister rejects it
at its own write or configuration boundary (auth state, graph registration, graph metadata, index
init) before any state changes, and the read paths and canister guards reject it again as defense in
depth.

## Prepared queries

Prepared queries let a frontend call registered operations with parameters only, so untrusted
callers never trigger arbitrary parsing or planning.

- **Registration** needs `PREPARE_REGISTER` or tenancy of the bound graph
  ([ADR 0115](../adr/0115-graph-owner-routing-authority.md)). It stores the query's static
  requirement set, proven equal to a fresh plan walk, and publishes nothing. The file-based workflow
  is [ADR 0061](../adr/0061-prepared-cli-registration-and-batch-catalog-api.md).
- **Publication** is only `GRANT EXECUTE ON PREPARED QUERY`, by the bound graph's owner or a
  `PREPARE_REGISTER` holder, and only when the granter's own privileges cover the whole requirement
  set: publishing never escalates. Replacing or dropping a query removes its EXECUTE rows, so a
  re-registered name never inherits old grants.
- **Execution** is default-deny and runs with the invoker's privileges. The stored requirement set is
  checked first; if it denies, a live walk of the current plan decides, which covers catalog drift.
  `MSG_CALLER()` in policies is re-resolved for each invoker.

## Metadata elevation

Cross-tenant metadata reads exist only as time-boxed grant rows issued by request and approval from
a different principal; expired rows read as absent with no human action. Self-elevation without
approval needs `EMERGENCY_ELEVATE` and is flagged in the row. Metadata rows and data rows share one
store but never cover each other. Expired rows stay for a review window, then a background sweep
removes them; standing rows are never swept.
