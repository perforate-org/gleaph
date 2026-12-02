# CREATE INDEX builds online in an unpublished namespace

A migration's `CREATE INDEX` allocates a never-reused `PhysicalIndexId` that is both the build generation and the posting namespace; graph-index pulls canonical values from each Graph shard through one Graph-owned opaque-cursor export, and the Router publishes the index (`Active`) only after a short per-index seal drains already-admitted writes, while the planner ignores every non-`Active` namespace. Writes that race the build are recorded first in a per-namespace touched-subject set so a later base-seed page never overwrites a newer value. This avoids a graph-wide write pause, a second scan, and a partially built index giving false-negative reads.

## Considered Options

- Pause all writes during the scan: a simple proof, but an unbounded write outage.
- Reuse the Router-driven backfill flow: extra orchestration hops and no generation, touched set or lifecycle.
- A new Graph delta log for the build: duplicates the existing outbox/repair ordering and replay.
- A shadow index with an atomic catalog swap: doubles lifecycle and storage ownership.
- Router pushing pages into the index (text indexes included): moves pull state and instruction pressure onto the Router.
- A generic backfill-service canister: a new execution domain and deployment surface.

## Consequences

- Every export, posting batch and lifecycle transition carries the `catalog_epoch` and `PhysicalIndexId`; a stale worker is rejected and never allocates a replacement namespace.
- The target shard set and topology epoch are captured when the build is prepared.
- In a multi-index migration, earlier sub-builds stay `Active` when a later one fails (`Active` is not abortable), and index names stay interned, so a retry needs fresh names.
