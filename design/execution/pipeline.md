# Execution rules

Rules that span the Router and the Graph shard's executor and that the code in either alone does
not state.

## Message ceilings

- Every client reply is checked against the ICP reply ceiling of its call kind: 3 MiB for
  non-replicated execution (`gql_query`, `sql_query`, `cypher_query`, `prepared_query`, `ask`)
  and 2 MiB for replicated execution (`gql_mutate`, `sql_mutate`, `cypher_mutate`,
  `prepared_mutate`). The Graph shard does not check its own reply, so the Router checks each
  shard result and the merged result as it merges. An oversized result is a `ResponseTooLarge`
  error the client can retry with a narrower query; rows are never truncated.
- Inter-canister requests are sized against the 2 MiB cross-subnet message limit, aiming 500 KiB
  below it, with a final encode check by the caller (`gleaph-message-sizing`).
- `SEARCH`'s top-k bound limits search hits only, not the rows later expansion or joins produce.

## Planning fails closed

A clause that parses but whose semantics are not lowered is a planner error; it is never planned
as if it were absent.

## Seeded execution

When the Router resolves a plan's leading index or label anchor and sends the matching local
vertices as seeds, the shard skips that anchor but stays the authority on what matches: it
checks each seed's existence and labels against current state and still runs every residual
filter. A bound that would be exceeded (candidates, payload, instructions) makes the query fall
back or fail explicitly, never return a truncated result.

## Non-leading SEARCH

The Router runs the vector or text search and sends each shard the hits for its own vertices; the
shard applies them as an inner join on the bound vertex, preserving row multiplicity. A shard that
receives a `SEARCH` without resolved hits fails rather than skipping it.
([ADR 0078](../adr/0078-authz-aware-vector-search.md),
[ADR 0092](../adr/0092-chain-survivor-receipts-for-nonleading-search-deepening.md),
[ADR 0141](../adr/0141-filtered-text-score-top-k.md))

## Element identity across operators

A projected column that is a plain variable reference, aliased or not, keeps its vertex, edge or
path binding instead of being turned into a value, so a later DML statement in the same program
can act on the matched element. Only computed expressions are materialized early.

## Related

- Edge inline property reads and writes: [labeled-edge-inline-properties.md](../storage/labeled-edge-inline-properties.md)
- Vertex embedding ingestion: [ADR 0064](../adr/0064-vector-canister-redesign-ownership-layout-fencing-ingest.md)
- Atomicity of a mutation: [ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md)
