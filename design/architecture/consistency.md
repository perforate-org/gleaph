# Consistency contract

Gleaph does not offer cluster-wide ACID transactions. The governing decision is
[ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md): a write is atomic
only inside one canonical mutation segment on one graph shard, and everything across canisters rolls
forward. Every supported operation names its atomicity scope, visibility boundary, retry behavior and
projection freshness; there is no single "ACID compliant" label.

## Who owns which fact

| Fact | Owner |
| --- | --- |
| Vertices, edges, properties, label membership | Graph shard (canonical) |
| Shard-local mutation outcome | Graph shard mutation journal |
| Router label counts | Router, a projection of per-shard delta logs ([ADR 0015](../adr/0015-label-stats-projection-log.md)) |
| Property and label postings | Graph index, derived from graph state ([ADR 0023](../adr/0023-federated-index-consistency-upgrade-compaction.md)) |
| Client request identity and federated progress | Router client mutation journal ([ADR 0025](../adr/0025-client-mutation-journal-retention-sweep.md)) |

Canonical state must be recoverable without consulting derived state, and each derived store has one
update path and, where possible, one rebuild path; graph-index and Router aggregate state are never
treated as canonical data. A derived projection is
updated as: canonical commit, durable projection intent, at-least-once delivery, idempotent apply,
durable contiguous watermark, then optional acknowledgement and retention.

A graph-shard journal `Completed` means a shard-local, replayable outcome; the Router's `Completed`
for a mutation means every tracked shard and projection has finished. The two are never conflated.
Readers choose freshness explicitly (`Eventual` or `AtLeast(token)`); a read that cannot meet its
barrier fails retryably instead of serving a stale projection.

## Required outcome at each failure point

| Failure point | Required outcome |
| --- | --- |
| Validation before canonical mutation | No canonical or projection state changes |
| Trap inside the canonical segment | Whole segment rolls back |
| Reject after canonical commit | Canonical outcome and projection intent stay recoverable |
| Router trap after shard success | Retry discovers the graph journal outcome |
| Duplicate shard dispatch | Cached outcome; no duplicate canonical write |
| Duplicate projection delivery | Idempotent no-op or the same final state |
| Gap in an ordered projection stream | Cursor stops before the gap |
| Graph, index or Router upgrade | Progress resumes from the same monotonic boundary |
| Client abandonment | Router recovery continues, or exposes a bounded operator action |

## Stronger guarantees

A cross-shard all-or-nothing protocol is added only for a named invariant, through its own ADR that
names its prepare/commit/cancel states, canonical owner, staged storage, read visibility, timeout
recovery, retention, upgrade behavior and conflicts, with failure injection at every message boundary
and canbench evidence of its overhead. The only such invariant so far is cross-shard uniqueness
([ADR 0030](../adr/0030-cross-shard-uniqueness-tcc-reservation.md)); it is not generalized into a
reusable engine.

Canonical storage keeps one version of each row. A `MutationToken` is a per-shard watermark set, not
a snapshot timestamp. No version fields are reserved in stable storage for a future MVCC, because a
reservation would be paid forever for a need that may never come.

## Open

Candidate invariants that may one day need a stronger protocol: quota or capacity reservation,
atomic schema publication, compare-and-set across owners, and externally required all-or-nothing
multi-shard visibility. Cluster-wide MVCC, a timestamp oracle and general two-phase commit stay out
of scope until one of them meets the gate above.
