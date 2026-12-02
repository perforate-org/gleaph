# GQL stack layers

The portable GQL crates and Gleaph's execution are kept apart so that IC state, storage and canister
calls never leak into ISO-oriented code (`AGENTS.md`: Gleaph- and IC-specific behavior stays out of
`gleaph-gql` and `gleaph-gql-planner`).

```mermaid
flowchart TB
    Q["Client query string"] --> GQL["gleaph-gql<br/>parse, validate, AST"]
    GQL --> PL["gleaph-gql-planner<br/>PhysicalPlan"]
    PL -->|plan blob| RT["gleaph-router<br/>auth, resolve graph, dispatch"]
    RT --> GR["gleaph-graph<br/>execute"]
```

| Layer | Must not contain |
| --- | --- |
| `gleaph-gql` | IC principals, shard ids, canister calls |
| `gleaph-gql-planner` | Graph storage, federation, stable memory |
| `gleaph-gql-integration` (Gleaph policy shared by Router and Graph) | IC principals, shard ids, canister calls, storage layout, generic GQL syntax, planner cost internals |
| `gleaph-gql-ic-wire` (the one home of the Candid value and row types) | graph-kernel, planner, storage |
| `gleaph-router` | Topology-store mutation |

## What may live in the portable parser crate

- The **AST formatter** (feature `format`), because formatting is a language concern of the AST the
  parser owns. It carries no Router, Graph, storage or IC semantics; Gleaph dialect formatting also
  needs the `gleaph` feature. Hosts (the demo's WASM adapter, a CLI, an LSP) call it rather than
  growing their own formatting rules.
- **Lexical highlighting**, because token spans and keyword reservation are already the lexer's. It
  returns token kinds only, no colours, so hosts map kinds onto their own themes. Source that does not
  lex yet is an error, so an editor keeps its previous spans rather than painting invented ones.
- One linear-statement container with a derived kind
  ([ADR 0105](../adr/0105-linear-statements-one-container-derived-kind.md)).

IC extensions (`IC.PRINCIPAL`, `MSG_CALLER()`) and `GLEAPH.*` procedures are Gleaph extensions, not
portable GQL: they are evaluated in the IC bridge and the graph executor, and procedures parse as
standard `CALL` ([extension-syntax.md](extension-syntax.md)).

## USE GRAPH is not federation

| Term | Meaning |
| --- | --- |
| Session current graph | Set by `SESSION SET GRAPH`; the default for a plain `MATCH` with no `USE` ([ADR 0011](../adr/0011-gql-graph-resolution-and-catalog-scoping.md)) |
| Home graph | The graph used when nothing else names one |
| `USE GRAPH` | Scopes a sub-plan to another logical graph; the Router splits the program per graph and joins or unions the results |
| Federation | The shards of **one** logical graph |

Query APIs take no separate graph-name argument: the graph comes from the program and the session.
`USE GRAPH` on a remote graph is read-only; DML inside a remote `USE` and multi-graph prepared plans
are not supported.

## Program classification is a security input

`gleaph_gql::program_modification::classify_program` decides whether a program needs the write path
(DML, catalog DDL or `CALL`). The Router authorizes from it, and rejects a write program sent as a
query call or a read-only program sent as an update call.
