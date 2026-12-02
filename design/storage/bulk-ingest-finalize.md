# Bulk ingest finalize

After a batch of edge inserts, a caller can ask a Graph shard to compact the adjacency buckets of
named hot vertices, so the first reads after ingest do not pay for holes left by deletes. Ordinary
DML never needs it: inserts and the maintenance timer keep the store correct on their own, and
`bulk_load` and fresh inserts leave no holes, so finalize usually finds nothing to do.

## Contract

- GQL, on the mutation path only (a named `CALL` makes the program a write):
  - `CALL GLEAPH.FINALIZE_BULK_INGEST(forward_list, reverse_list)` compacts the listed vertices'
    outgoing and undirected buckets (`forward_list`) and incoming buckets (`reverse_list`).
  - `CALL GLEAPH.FINALIZE_FORWARD_EDGE_SPAN(vertex)` does the same for one vertex's forward side.
  - `CALL GLEAPH.DRAIN_DEFERRED_MAINTENANCE()` drains already listed work without listing more.
  - `GLEAPH.VERTEX_LIST(v, ...)` turns bound node variables into the list argument.
  - `YIELD` reports `queued_forward`, `queued_reverse`, `processed_work_items`,
    `remaining_queue_len`, `instruction_budget_exhausted`, `instructions_used`.
- One call does as much as its instruction budget allows and arms the maintenance timer for the
  rest ([ADR 0020](../adr/0020-deferred-maintenance-timer-drain.md)); a caller that needs the
  work done before reading retries `DRAIN_DEFERRED_MAINTENANCE` until `remaining_queue_len` is 0.
- Finalize is shard-local: each shard compacts only its own vertices.
- The Router finalizes on its own after a DML batch that inserted many forward edges from one
  source (the Graph reports these as `hot_forward_vertices`, and the hint is journaled so a retry
  after a lost reply still finalizes), unless the program already contains an explicit
  `GLEAPH.FINALIZE_*` call.
- Gleaph procedure names stay out of the portable `gleaph-gql` and `gleaph-gql-planner` crates; the
  Graph mutation executor recognizes them.
