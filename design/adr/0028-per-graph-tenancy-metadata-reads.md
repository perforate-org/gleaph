# Per-graph tenancy on Router metadata reads

Graph-scoped Router metadata (shard topology, graph ids, indexed-property catalog, the schema dictionary) is visible only to the graph's tenants, through one predicate, `caller_may_access_graph`, behind `resolve_graph_id_authorized`; a caller outside the tenancy gets `NotFound`, never `Forbidden`, so it cannot tell a forbidden graph from a missing one. The predicate also admits the graph's own registered shard canister (`ROUTER_SHARD_BY_GRAPH`), because shard attachment and federation routing call these endpoints inter-canister with the shard's principal, and registration rejects the anonymous principal as owner or admin, since that would make the graph readable by every unauthenticated caller.

## Considered Options
- Canister-global `Role::Read` gating: authenticates but does not isolate tenants from each other.
- Returning `Forbidden` to non-tenants: discloses that the graph exists.
- Adding every shard principal to `admins`: mixes infrastructure identities into the tenant ACL when `ROUTER_SHARD_BY_GRAPH` already says which canister is a shard of which graph.
- Forcing `owner = msg_caller()` at registration: removes provisioning a graph on a tenant's behalf; rejecting the anonymous principal closes the hole on its own.
- A global-Admin superuser arm: we had it, and dropped it; administrative capability now confers no metadata access, and cross-tenant reads go only through time-boxed elevation grants (ADR 0080).

## Consequences
- `list_visible_graph_ids` and `resolve_home_graph_id` admit only owners, admins and grant holders, because they answer which graph is the caller's own; a bypass there would make HOME resolution ambiguous across graphs.
