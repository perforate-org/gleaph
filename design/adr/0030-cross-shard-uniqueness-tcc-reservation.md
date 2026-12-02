# Graph-wide uniqueness by Router-local TCC reservation

A unique constraint is a negative guarantee that the roll-forward cross-shard saga cannot give, and no shard sees values on other shards, so the Router, the only graph-wide serialization point on the write path, owns a reservation table: Try is a stable compare-and-set inside one message with no inter-canister `await`, the shard write stays an ordinary saga segment, and Confirm and Cancel are Router-local. The shard records each `Acquire`/`Release` of a constrained value in a pinned unique-effect outbox that is kept until the Router acks it, because the 9-day mutation journal evicts, and recovery may only conclude "never committed" from an authoritative absence.

## Considered Options
- Shard-local uniqueness only: misses a duplicate on another shard.
- A key-authority shard (`hash(value)` owns the reservation): brings back cross-canister prepared state and the coordinator-trapped-between-prepare-and-commit recovery, for no gain while one Router serves a graph.
- Blocking 2PC across shards for every unique write: makes a strong protocol the default.
- Write, then detect and delete the loser: the compensation is itself a cross-shard race that can delete both rows or neither.

## Consequences
- A constraint is its own catalog entity, not a property of an index; indexes are only access paths.
- Constraints are declared only on a brand-new label (declare-on-empty), because validating existing data would need `await`s and a write fence.
- Only Router-resolvable single-element `INSERT` acquires; release-only `DELETE`/`REMOVE` is admitted at any cardinality, and `SET` of a constrained value is rejected until a two-round protocol exists.
- Reclaim is proof-based, never a timer: it fences dispatch with a persistent `reclaim_generation` and reads the outbox through a replicated read, so a same-claim retry cannot commit while recovery cancels.
- A `Release` that arrives before its `Acquire` is reconciled stays pinned, or a late `Acquire` would recreate a deleted element's reservation.
- A constraint on a graph with exactly one live shard is frozen at CREATE as `ShardLocalGlobal`: the shard enforces it in its own table inside the write segment, a second shard cannot register while it exists, and a topology mismatch fails closed rather than falling back to `FederatedTcc`, which could not see the local values.
- `DROP` marks the constraint `Dropping` and frees its name only after every reservation, pending effect and pinned mutation for it has drained.
