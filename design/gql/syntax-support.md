# GQL syntax support

Which ISO/IEC 39075 surfaces Gleaph runs, and which part of the stack refuses the rest. The parser
accepting a construct is not a promise that it executes.

The machine-checked ledgers are the source of truth for the parse, format and plan axes:
`crates/gql/tests/syntax_conformance.rs` (one row per construct family; a missing §6–§21 family fails
the build) and `plan_time_rejections_match_the_ledger` in `crates/gql-planner/tests/planner_tests.rs`.
Both use the same construct ids, `s<grammar-section>-<construct>`. This page does not repeat their
rows.

## Who refuses what

| Class | Meaning | What the caller sees |
| --- | --- | --- |
| Supported | Parsed, planned and executed | a normal result |
| Parse error | The parser does not accept the construct | a parse error at the offending token |
| Validate-rejected | Parsed, then refused by `gleaph_gql::validate` before any plan or catalog write | a validation error |
| Plan-rejected | Parsed, but the planner does not lower its semantics | `PlannerError` with a stable message |
| Catalog-rejected | Planned as an empty plan; the Router catalog refuses the definition | `RouterError::InvalidArgument` |
| Exec-rejected | Planned; the executor refuses the operator or expression | `PlanQueryError::UnsupportedOp` / `UnsupportedExpression` |
| Format-unsupported | Runs, but the AST formatter refuses it | `FormatError::Unsupported(<reason>)`, never invented text |

Silent semantic degradation is not a class: a parsed clause either changes the plan or fails.

## Dialect choices

- The implicit match mode is REPEATABLE ELEMENTS, so writing it out, `WALK`, or a `KEEP` of the
  default prefix is a no-op ([ADR 0108](../adr/0108-implicit-match-mode-and-no-op-prefixes.md)).
- `"..."` is always a delimited identifier, never a string literal, so `DATE "2024-01-01"` does not
  parse; write `DATE '2024-01-01'`.
- A `SELECT` result cannot end a data-modifying statement; `RETURN` and `FINISH` can. The parser
  enforces this once through the derived statement kind
  ([ADR 0105](../adr/0105-linear-statements-one-container-derived-kind.md)). The AST stores `SELECT`
  as a result statement, whereas ISO lists it among the simple query statements.
- `SELECT ... FROM` is planned as the standard's rewrite into `CALL { ... RETURN ... }` for every
  source shape (ISO/IEC 39075:2024 §14.12).
- Quoted parameter names (`$"a b"`) are out of scope.

## Variables cannot be rebound

`LET`, `FOR` and `LET ... IN ... END` introduce variables, and a name already in scope is rejected,
never rebound (§14.7 with §10.3 SR 7; §14.8 SR 10–11; §20.5 SR 3–4). The executor enforces the same
rule at run time, so a plan that bypasses validation cannot overwrite a binding either. A `LET` value
reads only the incoming working record, not an earlier item of the same list (§14.7 SR 7): write
`LET x = n.k + 1 LET y = x * 2`, not `LET x = n.k + 1, y = x * 2`.

## Not supported

- **Plan-rejected:** `DIFFERENT EDGES`; path modes `TRAIL`/`SIMPLE`/`ACYCLIC` and path variables
  declared with a mode; `ALL`/`ANY` non-shortest path searches; a path count given as a parameter
  (`SHORTEST $k`); ambient `SET`/`REMOVE`/`DELETE`; `CREATE`/`DROP SCHEMA`.
- **Catalog-rejected:** `CREATE GRAPH TYPE ... LIKE <graph>` and `AS COPY OF` sources
  ([ADR 0013](../adr/0013-gql-graph-type-catalog-on-router.md)).
- **Exec-rejected:** the predicates `IS TYPED`, `IS NORMALIZED`, `IS DIRECTED`, `ALL_DIFFERENT`,
  `SAME`, `PROPERTY_EXISTS`, `IS SOURCE OF` / `IS DESTINATION OF`, `EXISTS { ... }`; the functions and
  expressions `UPPER`, `LOWER`, `TRIM`, `NORMALIZE`, `CHAR_LENGTH`, `BYTE_LENGTH`, `PATH_LENGTH`,
  `ELEMENTS`, `LET ... END`, `VALUE { ... }`, `PATH [ ... ]`; named `CALL <procedure>` outside the
  Gleaph procedures (inline `CALL { ... }` runs); edge-property aggregates over a variable-length
  edge group.
- **Parse errors** (valid ISO the parser does not accept yet, each a `Parse::Err` ledger row): bare
  `{ ... }` blocks and juxtaposed statements without `NEXT`; `OPTIONAL { ... }`; `RETURN *` with
  `ORDER BY`/`GROUP BY`/`LIMIT`; `NEXT` chains inside procedure bodies; several graph-type element
  forms (`NODE TYPE`, `IMPLIES`, multi-label edge endpoints); `TABLE`/closed reference types and
  `PROPERTY VALUE`; relative catalog references (`../s/g`); `VARIABLE` object expressions;
  `GRAPH`/`TABLE` value expressions; `CASE x WHEN = 1`; non-ASCII whitespace.

## Formatter canonicalizations

The formatter renders every expression the parser produces and re-parses to the same AST. Where the
AST does not keep which spelling was written, it picks one:

| Input | Rendered as |
| --- | --- |
| `IS :: T` | `IS TYPED T` |
| `COUNT(ALL x)` | `COUNT(x)` |
| `age :: INT64` in a graph type | `age INT64` |
| `CONNECTING (A -> B)` | `CONNECTING (A->B)` |
| `CALL p()` | `CALL p` |
| a reserved word used as a name | a quoted identifier |
| `PROPERTY GRAPH g = h` / `BINDING TABLE t = b` | `GRAPH g = h` / `TABLE t = b` |
| `MATCH ANY PATHS ...` with no count | `MATCH ANY ...` |
