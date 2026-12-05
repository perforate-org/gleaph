# The implicit GQL match mode is REPEATABLE ELEMENTS

ISO GQL leaves the implicit match mode implementation-defined (ID086). Gleaph declares it to be `REPEATABLE ELEMENTS`, the unrestricted mode the planner has always executed. Spelling it out, and the equally unrestricted `WALK` path mode, are therefore no-ops. `KEEP <prefix>` is distributed in the planner to the path patterns that declare no prefix of their own, so a prefix the lowering cannot plan is rejected with that prefix's own message.

## Considered Options
- Making `DIFFERENT EDGES` the implicit mode (Cypher's relationship-isomorphism behaviour): rejected. It would change the meaning of every pattern already planned.
- Accepting `DIFFERENT EDGES` as a no-op: rejected. It is observably different, because `(a)-[e]->(b)<-[e]-(c)` binds one edge twice. It stays rejected until the executor can check edge disjointness per match.

## Consequences
- Changing the default later is a silent behaviour change that the bare-pattern tests would not catch.
- `DIFFERENT EDGES` and `TRAIL` are now planned with the `DistinctEdges` operator ([ADR 0151](0151-cypher-reads-into-the-gql-pipeline.md)); the implicit mode stays `REPEATABLE ELEMENTS`.
