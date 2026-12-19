# Data-plane privileges are per-graph grants, separate from administrative capabilities

Gleaph is a shared database for principals that do not trust each other, possibly governed by a DAO. It must be able to answer questions like "may this caller traverse FOLLOWS incoming on graph X", and administrative authority must not imply reading tenant data. Authorization therefore has two orthogonal parts: global `AdminCaps` bits for platform, catalog, prepared-query and procedure operations, and per-graph `(principal | PUBLIC) × privilege` grant rows for data. The default is deny, and the two parts are never unioned. The Router checks the plan at plan time against the caller's grants, PUBLIC grants and graph ownership. Shards trust the Router and evaluate nothing.

## Considered Options
- The old role ladder (`Executor < Read < Write < Manager < Admin`) plus a per-graph owner ACL: cannot express sharing part of a graph.
- Named roles and tenant scopes (`Principal → RoleBinding → Role → Privilege`): duplicate ownership knowledge before any need was shown, while direct grants are as expressive with fewer concepts. Roles may come later as sugar that lowers to grant rows.
- Explicit DENY rules: break additive composition and cacheability.
- Shard-side capability checks: would put signed contexts into every wire protocol without a demonstrated threat.
- Canister-global privileges: labels and properties have graph-local ids, so grants must be scoped to a graph.

## Consequences
- The privileges are `MATCH`, `TRAVERSE`, `READ`, `CREATE`, `UPDATE` and `DELETE` on vertex and edge labels, plus `READ_PROPERTY` per property. `TRAVERSE` carries a logical direction and does not imply read, so an edge can count for reachability without being readable. Reading a whole vertex value requires `READ_PROPERTY` on every property the graph type declares for its label when the demand is evaluated, so a prepared query's stored requirement set also covers a property declared after registration. A path value carries element identities only and demands nothing beyond the traversal that bound it; a quantified-subpath vertex group carries its members' property maps without a label the plan can attribute, so returning it whole requires graph tenancy.
- Graph ownership is the implicit root of data authority. It is evaluated from the registry, never stored as grant rows, and grant listings show it as a synthesized entry.
- `PUBLIC` is a virtual subject, never a stored principal. A prepared query is published with `GRANT EXECUTE ... TO PUBLIC`, which requires the granter to hold every privilege the query needs, so publishing cannot escalate privileges. Prepared queries run with the invoker's privileges.
- `CALL` requires the `CALL_PROCEDURE` capability, so a PUBLIC program cannot contain one.
- A denial returns one generic error that names neither the privilege nor the resource. Diagnosis goes through `EXPLAIN AUTHORIZATION`.
- Operators read metadata through time-boxed, approved grants, not through a bypass.
- This model separates authority inside the system only. Controllers can still upgrade the wasm.
