# SQL is a second entry that lowers into the GQL pipeline

The Router answers SQL through two new canister methods, `sql_query` (composite query) and `sql_mutate` (update), beside `gql_query` and `gql_mutate`. Both take the same `GqlQuery` and return the same results. The SQL text goes through `leaph_sql::to_program` (perforate-org/leaph), which parses PostgreSQL's syntax cut down to what it lowers, reads `GRAPH_TABLE ( … )` operands with the shared GQL parser (SQL/PGQ, SQL:2023 Part 16) and lowers the statement to a `GqlProgram`. From there the call takes the GQL path unchanged: classification, authorization, the execution-path check, validation, the plan cache (keyed with a `\0sql\0` prefix so that the two languages never share an entry) and dispatch. SQL therefore has no planner, executor or permission rule of its own, and every feature of the GQL pipeline applies to it at once.

A table is a label of the default graph; `GRAPH_TABLE (g MATCH …)` or `g."Label"` names another graph. The Router lowers against the default graph's typed schema, so `SELECT *` expands to its declared columns, and lowers again against an open schema when the statement names a graph of its own. Writes cover vertex tables (INSERT, UPDATE, DELETE); edge tables come later. SQL DDL changes the graph's own type ([ADR 0146](0146-graph-types-change-in-place.md)).

leaph-sql parses SQL with a parser of its own because of the canister's 12 MiB code-section limit. With sqlparser-rs the Router's code section grew from 10.77 MB to 13.37 MB, past the limit, and to 12.48 MB with sqlparser built at `opt-level = "z"`, which left 0.1 MB. With the parser of its own it is 10.95 MB, and planning a SQL point read takes 11.5 µs where sqlparser took 16 µs (leaph PR #8).

## Considered Options
- sqlparser-rs: it parses every statement of every dialect, so the Router pays for far more syntax than it lowers.
- A `language` argument on `gql_query`/`gql_mutate`: one method pair, but the Candid surface would no longer say which language a method speaks, and every existing client would carry an argument it does not use.
- Executing SQL with DataFusion: it plans over Arrow batches and expects its own catalog and runtime, which do not fit a canister's instruction limits and wasm size, and it would be a second planner beside the GQL one.

## Consequences
- SQL folds unquoted identifiers to lower case, so CamelCase labels and properties are written quoted (`SELECT name FROM "Person"`).
- A SQL feature reaches Gleaph when leaph-sql lowers it; Gleaph moves its leaph pin to pick it up.
- An error is reported against the SQL text when lowering fails, and against the lowered GQL after that.
- leaph-sql and leaph-gql-planner are built at `opt-level = "s"`. As SQL grew (upserts, arrays, intervals, JSON, 38-digit decimals), the Router with its PocketIC endpoints reached 12.71 MB, past the limit; with both at `s` it is 12.07 MB. On a native build, lowering a SQL point read takes 4.1 µs instead of 3.0 µs, and decoding the plan of a two-hop aggregate 5.7 µs instead of 4.4 µs. The whole Router at `s` would be 11.43 MB, but its benchmarks take 21% more instructions at the median and up to twice as many. The Router alone also takes a standard library built for size (`cargo build-router`, the one command of every build path): its deployed module went from 12.10 MB to 11.58 MB, and of its 35 benchmarks only the two that sort 4,096 hybrid hits take more, 8 to 9%.
