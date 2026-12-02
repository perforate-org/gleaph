# One stable-memory region per ownership boundary

Each canister gives every store with its own owner, growth rate, access pattern or rebuild path its own `MemoryId` region, inventoried in `gleaph_graph_kernel::stable_layout`, and merges regions only when a wasm32 canbench shows a hot-path win. Separate regions keep canonical, derived, maintenance and telemetry state apart for corruption isolation and independent rebuild, while the measured cost of an extra region (a cold `MemoryManager` touch, roughly linear per region) was too small to justify merging.

## Considered Options

- Group the paired Router catalog regions (name to id, id to name): catalog intern cost was dominated by map work, not region count, so they stayed separate.
- One monolithic region per canister: loses the canonical/derived split and per-store isolation.
- Consolidate to reduce the `MemoryId` count alone: the count was never a measured problem.

## Consequences

- Reassigning or merging a `MemoryId` changes the persisted layout: a fresh install before launch, a migration after.
