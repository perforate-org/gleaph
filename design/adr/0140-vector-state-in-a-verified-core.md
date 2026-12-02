# Vector canister state changes go through a Verus-verified core

The vector canister's earlier slab page store had a compaction bug that corrupted data and wasted
stable memory, and patching that class of bug one case at a time gave no assurance. Every state change
of the vector index now goes through `crates/vector-core`, plain Rust that Verus checks
(`cargo verus verify -p gleaph-vector-core`); the canister crate keeps only Candid, authorization,
timers and inter-canister calls. Search probes the nearest partitions and scores their rows exactly,
so any speedup (SIMD, early abandon) must return the same hits as a full scan of those partitions,
with early abandon allowed only behind a proven floor on the final distance.

## Considered Options
- Patch the slab page store: rejected; its compaction and space accounting were the problem.
- A quantized code tier scored before exact rows: dropped with the rebuild; the probed rows are scored
  exactly instead.

## Consequences
- The verified core and the thin canister must stay separate: logic added to the canister crate is
  unverified.
- Partition splits run from the maintenance timer in bounded steps, not inline with writes.
- A remove carrying the same stamp as a live upsert is a conflict, acknowledged without applying.
- Collecting deleted subjects' clocks relies on vertex ids never being reused.
