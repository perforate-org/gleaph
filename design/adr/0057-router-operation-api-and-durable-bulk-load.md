# Atomic insert and durable bulk load are separate Router operations

The Router names its mutating operations by their contract, because an earlier shared "batch" name hid incompatible atomicity, replay and failure rules. `atomic_insert` is a bounded typed insert that maps to one Graph shard and commits all or nothing, and its receipt returns the allocated vertex ids, so a client can address new vertices without waiting for the property index. `bulk_load` is a durable job keyed by `(caller, logical graph, client_bulk_key)` and pinned to one Graph shard: the client drives `Start`, sequential `Append`, `Finalize` and `Abort`; each chunk is one atomic insert, the job commits as a prefix of chunks, `Abort` rolls nothing back, and canonical work is dispatched only from an explicit client command, never by background recovery.

## Considered Options
- A caller-resumable cursor list of independent mutations: no job identity, no receipts, and the caller had to keep the whole input.
- Symbolic vertex references across chunks: the client passes ids from a committed vertex chunk into later edge chunks instead.

## Consequences
- Bulk update chunks resolve each row's match key once at admission and pin the vertex id, so a row that changes a match property cannot retarget a later row.
- `RouterError::Busy` tells the client to retry after a pending append or abort settles.
