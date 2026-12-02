# Bound the client-mutation journal on the write path, without a timer or a time index

The Router's idempotency journal (`ROUTER_MUTATION_BY_CLIENT_KEY`) gained one record per client key and never removed any, so it grew without bound under ordinary traffic. Each new reservation in `reserve_mutation_id_for_client_key_at`, the journal's only source of growth, also runs `gc_expired_client_mutation_keys`, which moves a heap-only round-robin cursor over `MUTATION_GC_BUDGET` records and removes those whose `terminal_at_ns` is older than `CLIENT_MUTATION_KEY_TTL_NS`. Eviction keeps pace with insertion with no timer and no second stable index. Completed records drop their resolved tables and shard fan-out, keeping only what replay and terminal validation read. An admin endpoint, `admin_sweep_expired_client_mutation_keys`, runs the same eviction in pages to drain a backlog.

## Considered Options
- A time-ordered secondary index in a new stable region: gives exact oldest-first eviction, but adds a region and duplicates the timestamp ordering. The round-robin lap bounds how long an expired record can outlive its TTL to one lap.
- An operator-only sweep: bounded only if someone runs it.
- A Router timer: retention stays on the write path. The recovery timer added later finishes unfinished sagas and never evicts.

## Consequences
- Only terminal records (`Completed` or `Failed`) are evicted, measured from when they became terminal, so a saga the recovery driver still has to finish is never dropped however old it is.
- The cursor resets on upgrade, which only restarts the lap.
- A client key reused after it has been evicted is treated as a new mutation instead of being rejected as expired.
- If writes stop, eviction stops too; the admin sweep reclaims the rest.
