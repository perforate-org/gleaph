# Atomic only inside one graph-shard message; cross-canister state rolls forward

The IC commits one message handler atomically and every inter-canister `await` is a commit point, so the only atomic write boundary is one canonical mutation segment on one graph shard with no `await` inside it (guarded by `CanonicalSegmentGuard`). Everything across canisters (graph-index postings, Router label stats, federated multi-shard mutations) is a durable, idempotent, roll-forward projection or Router saga keyed by `mutation_id`, never a distributed rollback, and readers choose `ReadMode::Eventual` or `AtLeast(token)` to wait for the projection watermarks of a mutation. This uses IC message atomicity where it is strongest instead of paying for cluster-wide locks, MVCC or two-phase commit before a requirement justifies them.

## Considered Options

- One graph-wide lock serializing updates: discards shard concurrency, and a lock held across `await` has recovery and liveness problems.
- Distributed or range locks: blocking, deadlock and lease failures, while projections still need repair.
- Cluster-wide MVCC and two-phase commit: versioned storage, staged writes and a timestamp authority with no demonstrated need.
- Untracked eventual consistency: acceptable only with durable intent, idempotent apply, observable progress and a recovery path.

## Consequences

- A federated mutation can be partially visible while its saga runs; `Failed` is terminal only when no canonical write committed.
- Inside the segment, every fallible check and capacity reservation precedes the first canonical write; a failure after it traps so the whole message rolls back, instead of returning `Err`.
- Federated multi-DML programs are admitted only when they read no cross-shard state (pure inserts, or one leading anchor); others fail with `UnsupportedMultiDmlBundle`.
- Background recovery never re-dispatches canonical DML; unfinished canonical writes resume only on an explicit retry with the same client key.
- Stronger cross-shard protocols (such as uniqueness reservation) are added per named invariant, each shard step itself a shard-local segment.
