# EXPLAIN AUTHORIZATION diagnoses coverage without weakening uniform denial

Data-plane enforcement denies with a uniform `Forbidden` that never names the missing privilege, so that callers cannot probe the authorization topology, and that left deny-by-default failures undiagnosable. `EXPLAIN AUTHORIZATION FOR PREPARED QUERY <name> [BY <principal>]` is a separate, read-only statement that runs the enforcer's own requirement extraction and coverage check in report mode. Execution paths are unchanged byte for byte. The statement's authority is visibility, not privilege. In self mode the asker must see every graph the query touches. In owner mode, which explains another principal, the asker must be a tenant of every such graph. Any invisible graph yields the same `NotFound` used everywhere else, so the tool cannot become an existence oracle.

## Considered Options
- A Candid endpoint instead of a statement: rejected, since it duplicates ingress and skips the statement classification every other surface uses.
- Letting `MANAGE_AUTHORIZATION` holders explain anyone anywhere: rejected, since it recreates standing cross-tenant privilege; cross-tenant need goes through an elevation that makes the graph visible.
- A dry-run execution mode: rejected, since it pays shard instructions to answer what the requirement set answers statically.
- Explaining ad-hoc inline programs: deferred, since it would put untrusted parse and plan on the diagnosis path.

## Consequences
- Self mode names only source classes (your grant, `PUBLIC` grant, graph tenancy), never other principals. Owner mode shows full grant rows, which the owner can already list.
- Conditional-policy predicates do not appear: policies filter results after coverage and never deny.
- Requirement extraction now has a second consumer and keeps its exhaustive-match discipline, so a new plan operator fails to compile until the report path handles it.
