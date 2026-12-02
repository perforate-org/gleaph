# Virtual memories grow in doubling extents from a per-region first extent

`ic-stable-structures`' `MemoryManager` gives every virtual memory the same bucket size, so a small region reserves a whole bucket and a large one is limited by a single global stride. Gleaph uses its own manager, `ic-stable-variable-memory-manager`, whose `VirtualMemory` implements the upstream `Memory` trait directly, so stable structures and lara-graph are unchanged. Each region's policy is its first extent: eight extents of that size follow, then eight of twice it, and so on. Extents are drawn from one shared, append-only pool of `MAX_EXTENTS` (65,536) and are never reclaimed. An empty region takes nothing, a small one takes its first extent, unused tail space stays under a fifth of what a region has allocated, and 64 GiB takes 137 extents. Sizes are powers of two, so finding the extent that holds an offset takes a bit scan and shifts.

## Considered Options
- One global bucket size (upstream): rejected, since no single size keeps slack low for small regions and still lets large regions grow.
- Several upstream managers over fixed `RestrictedMemory` partitions: rejected, since each partition caps its region in advance and one hot region can hit its limit while others are empty.
- Forking the upstream manager: rejected, since every storage change would then require keeping the fork in sync with upstream.
- A fixed bucket size per `MemoryId`: we did this, then dropped it, because a region's first write cost a whole bucket however little it held, and a large region used up the shared extent budget quickly.

## Consequences
- The manager owns a persisted format and an address translator. Reopen rebuilds each region's extents from the owner table, and a policy that does not match the persisted one fails closed.
- `MAX_EXTENTS` is not raised; capacity beyond one shard comes from more graph shards. Raising it would change the metadata layout, and the per-message stable-I/O limits make one huge shard costly to rebuild, repair and upgrade anyway.
- A region with a one-page first extent grows more often, which costs a few percent of instructions on tiny workloads.
