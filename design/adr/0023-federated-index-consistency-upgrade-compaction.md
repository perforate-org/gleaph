# Shards get the index catalog from the Router per operation and repair postings from a durable journal

Graph-index postings must equal the shard's property store projected onto the indexed properties, across mutations, compaction and upgrades, without cross-canister atomicity. The old shard-local index registry lived only in memory and was empty after an upgrade, so postings were silently skipped. Now the shard keeps no catalog. The Router sends the indexed-property catalog in `ExecutePlanArgs.indexed_properties`. The maintenance timer tick is async and fetches the catalog from the Router once per pass before compacting, because compaction moves edge slots and must re-key their postings. If the fetch fails, the pass is deferred rather than run without a catalog. Emits are precise (indexed properties only), and `DROP INDEX` purges its postings as the only remover of orphans. A failed flush is written to a durable repair journal and re-applied idempotently instead of trapping. The happy path journals nothing.

## Considered Options
- A durable shard catalog pushed by the Router: N persisted derived copies to keep in sync and rebuild.
- graph-index holds the catalog and shards send every property change: ships non-indexed data on every delete and compaction move.
- Blind idempotent emits (`move-if-exists`): turns local no-ops into cross-canister calls.
- A dirty marker that forces a full rebuild on any failure: too heavy a tool for transient failures, and the journal alone converges.
- A durable journal for every operation: adds persistence to the hot write path.

## Consequences
- Maintenance progress depends on the Router being reachable, at one catalog call per pass per shard.
- A pass uses a snapshot of the catalog. A concurrent CREATE or DROP INDEX is reconciled by its own backfill or purge.
- A canonical mutation can complete while its postings are still pending in the journal, so mutation success is not a cross-canister freshness barrier.
