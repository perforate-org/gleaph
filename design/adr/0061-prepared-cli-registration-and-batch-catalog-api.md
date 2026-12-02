# Prepared queries are registered from source files by a dedicated CLI, in all-or-nothing batches

Operators register prepared queries from a `prepared/` directory (one `<name>.gql` per operation, an optional strict `<name>.toml` sidecar for explicit metadata only) through `gleaph prepared`, not through `gleaph migration`, because migrations are immutable, checksummed, single-statement schema changes with a ledger, while prepared queries are full transaction programs replaced in place by an idempotent upsert. The Router's `prepare` takes a bounded batch (`MAX_PREPARED_BATCH`) that plans every operation before writing any, and the Router, not the CLI, completes parameter types and the result schema from the source and the graph type catalog, so the source file is the only thing an operator authors.

## Considered Options
- Fold registration into `gleaph migration`: rejected; it would weaken migration statement validation and fill the schema-migration ledger with application-query history.
- Register a `PreparedManifest` JSON: rejected; source and metadata would be two sources of truth, and the manifest stays a codegen output.
- A separate `prepare_many` beside a single-operation `prepare`: rejected; one batch surface keeps one atomic contract.
- Per-operation atomicity with partial-failure reports: rejected; all-or-nothing keeps `status`/`apply` simple, and the idempotent upsert makes a failed batch converge on retry.

## Consequences
- `get_prepared` exists for drift detection (`gleaph prepared status`); `list_prepared` stays the metadata-only codegen input.
- Result columns whose type has no `SemanticType` (vertex, edge, union) are left out of the completed schema rather than failing registration.
