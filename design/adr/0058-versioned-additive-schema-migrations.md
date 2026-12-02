# Schema migrations are immutable artifacts with a Router-owned ledger

Operators apply catalog changes through `gleaph migration` artifacts. Each is a directory with `migration.toml` (id and parent) and an exact `up.gql` payload of additive statements. The CLI validates the local root-to-head chain and checksums, then submits only what the Router ledger (`ROUTER_SCHEMA_MIGRATIONS`) does not yet hold. The Router recomputes the checksum (`schema_migration_checksum`, over the id, parent, graph selector and exact payload bytes, but not the description), checks that the parent is the current head, and writes the catalog change and the ledger record in one update. Re-applying the same envelope is a replay, and reusing an id with different bytes is a conflict.

## Considered Options
- Migration metadata in graph-type catalog rows: couples deployment history to schema records and cannot record an exact-byte checksum or the actor.
- Arbitrary GQL or a generic step list: widens authorization and replay semantics to DML and maintenance without a bounded invariant.
- Local-only files plus ordinary GQL calls: no Router-owned history, no authorization boundary, and no atomic write of catalog and history.

## Consequences
- Only additive catalog statements are accepted, and there is no `down`: reversing a change means a new forward migration.
- `CREATE INDEX` migrations cannot finish in one message, so the ledger records them as pending and the same envelope resumes them.
- There is one global linear chain, and forks are rejected.
