# Linear statements are one container with a derived kind

ISO GQL's linear query, data-modifying and catalog-modifying statements differ only in which simple statements they admit and which result may follow. The AST keeps one container, `LinearQueryStatement`, whose parts are an exhaustive enum, and derives `LinearKind` from the parts instead of storing it; the parser, as the only constructor, enforces the result rule once (a data-modifying body ends in `RETURN` or `FINISH`, never `SELECT`).

## Considered Options
- One `Statement` variant per linear kind behind a shared trait: rejected; every consumer (planner, validator, `program_modification`, formatter) branches on the part kind anyway, so the trait removes no match arm, and a `dyn` trait would lose the exhaustiveness check.
- A stored `kind` field: rejected, it duplicates derivable state and admits a `kind`/`parts` disagreement.

## Consequences
- `SELECT` stays a result statement although ISO lists it among simple query statements; moving it changes the planner and formatter contracts and waits for `SELECT ... FROM` support.
- Catalog statements are meant to join as a part variant, adding `LinearKind::CatalogModifying`, rather than as a second container.
