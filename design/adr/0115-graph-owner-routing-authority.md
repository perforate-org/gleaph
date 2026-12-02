# Graph tenants manage their own graph's prepared operations; names stay global

`prepare`, `drop_prepared`, the ask configuration and the calibration diagnostic accept either the global `PREPARE_REGISTER` capability or tenancy of the graph the operation binds to, while prepared names stay Router-global because execution is name-only (`prepared_query(name, ...)`). Graph owners can then build their routing surface without a platform operator, and the graph each operation binds to, resolved from its hidden GQL source before any write, remains the single source of ownership.

## Considered Options

- Graph-scoped prepared names: needs a graph argument on execution that duplicates the binding in the hidden source.
- A separate owner registration API with an explicit graph argument: two sources of truth for the target graph.
- Owner-only names that exclude the operator: removes the cross-graph repair path.

## Consequences

- Replacing a name bound to another graph requires the global capability, so a tenant cannot take over another graph's operation; batches are all or nothing.
- A caller with neither the capability nor any graph tenancy gets a bare `Forbidden` before any operation is parsed.
- Tenancy widens only routing metadata; publishing an operation to non-tenants still goes through the execution-grant path.
