# Bulk load commits a budget-bounded prefix per call

A `bulk_load` Append sends a candidate batch; the Graph shard runs it in `Resumable` mode, checking the measured instruction cost before each portion of it (edges go in portions of up to 64 while those stay cheap, vertices one at a time), commits the prefix that fits as one atomic ordered chunk, and returns `next_offset` for the client to continue from. Only the executing canister knows the real cost, so a fixed operation cap or a static worst-case estimate either risks the instruction limit or badly under-fills chunks (a 500M-per-operation estimate admitted 70 operations where about 3000 had fit). `atomic_insert`, which must commit all or nothing, keeps the hard `MAX_ATOMIC_INSERT_OPERATIONS` cap and an admission check seeded by that estimate.

## Considered Options

- A larger fixed cap: cannot adapt to data shape or the deployed version, and leaves sizing to the client.
- Client-side sizing by encoded bytes: bytes do not bound instruction cost.
- Tune the static per-operation estimate: keeps the over-reservation.
- Router-side chunk splitting: the Router does not know Graph's measured cost.
- Drive bulk load through unordered `execute_plan_batch`: loses ordinal receipts and chunk atomicity.

## Consequences

- The cutoff predicate, cost tracker and budget constants live in the standalone `gleaph-instruction-budget` crate, kept apart from the host-side `gleaph-message-sizing`.
