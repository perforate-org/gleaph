# Cypher is a third entry that reads into the GQL pipeline

The Router answers openCypher through two canister methods, `cypher_query` (composite query) and `cypher_mutate` (update), beside the GQL and SQL pairs ([ADR 0145](0145-sql-lowers-into-the-gql-pipeline.md)). They take the same `GqlQuery` and return the same results. `leaph_gql::parser::parse_cypher` (perforate-org/leaph, feature `opencypher`) reads the Cypher text into the `GqlProgram` that means the same, and the call then takes the GQL path unchanged: classification, authorization, the execution-path check, validation, the plan cache (keyed with a `\0cypher\0` prefix) and dispatch. Cypher therefore has no planner, executor or permission rule of its own.

Cypher is read by the GQL parser in a Cypher mode rather than by a parser of its own, because most of its grammar (patterns, expressions, `RETURN`) is GQL's. The mode differs only where the two languages spell one thing differently: `"…"` is a string, `--` is an edge, `:A:B` is `:A&B`, `*1..3` sits inside an edge's brackets, `WITH` is `RETURN … NEXT`, `UNWIND` is `FOR`, `CREATE` is `INSERT`, and functions GQL names differently are renamed. The Gleaph `SEARCH` clause reads in Cypher as it does in GQL.

## Considered Options
- Widening the `cypher` feature (Cypher-style expressions inside GQL) until GQL text accepts Cypher: the same characters mean different things in the two languages (`"…"`, `:A:B`, whether a pattern may bind one edge twice), so GQL text would change meaning with the feature.
- A Cypher parser of its own beside the GQL one: it would repeat the pattern and expression grammar.

## Consequences
- `MERGE`, `CALL`, `FOREACH`, `LOAD CSV`, `USE` and `id()` are refused by name until leaph reads them.
- Cypher's `MATCH` never binds one relationship twice. Until the planner plans that (a plan operator that drops rows binding an edge twice, which also gives GQL `DIFFERENT EDGES` and `TRAIL`), a pattern that can walk one relationship twice may return rows Cypher would not.
- A Cypher feature reaches Gleaph when leaph reads it; Gleaph moves its leaph pin to pick it up.
- The Cypher mode adds 36 KB to the Router's code section (11.51 MB to 11.55 MB, release wasm32), well inside the 12 MiB limit.
