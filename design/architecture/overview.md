# System overview

Gleaph is a graph database that runs as a set of canisters on the Internet Computer. This page names
the canisters and the rules that hold across them; the code shows how each one works.

## Canisters

```mermaid
flowchart TB
    User["User / dapp"] --> Router["Router<br/>auth, plan, dispatch"]
    Router --> G0["Graph shard 0"]
    Router --> G1["Graph shard 1"]
    Router --> Idx["Graph index"]
    Router --> Vec["Vector"]
    Router --> Txt["Text"]
    Prov["Provision"] -. issues .-> Router
    Acct["Account"] -. first Router .-> Prov
```

- **Router** is the only canister that accepts GQL. It authorizes, parses, plans, resolves the graph
  ([ADR 0011](../adr/0011-gql-graph-resolution-and-catalog-scoping.md)) and dispatches plans. Its
  public surface is layered ([ADR 0056](../adr/0056-router-api-surface-layering-and-consolidation.md)).
- **Graph shards** hold graph state and execute plans. They never accept arbitrary GQL from end users,
  only encoded plans from the Router (or from sibling shards for federation helpers). Vertex existence
  is decided here ([ADR 0017](../adr/0017-graph-vertex-existence-ssot.md)); the topology store is
  `lara-next` ([ADR 0160](../adr/0160-lara-next-is-the-topology-store-and-names-edges-by-rank.md)).
- **Graph index**, **Vector** and **Text** canisters hold derived, optional state. A graph starts
  without them and they are activated on demand
  ([ADR 0054](../adr/0054-provisioned-logical-graph-topology-and-resource-activation.md)).
- **Provision** issues canisters from the artifact catalog
  ([ADR 0035](../adr/0035-provision-canister-and-issuance-protocol.md),
  [ADR 0036](../adr/0036-versioned-wasm-artifact-catalog.md)); **Account** owns developers and issues
  each one's first Router ([ADR 0068](../adr/0068-account-canister-and-per-developer-router-issuance.md)).

## Rules that span canisters

- Atomicity ends at one graph-shard message; cross-canister state rolls forward
  ([ADR 0029](../adr/0029-shard-local-atomicity-and-cross-canister-consistency.md)).
- A read runs as a Router composite query and may only call graph query methods, because an IC
  composite query cannot call an update method. Writes run as Router updates.
- The portable GQL crates (`leaph-gql`, `leaph-gql-planner`) stay free of IC- and Gleaph-specific
  semantics (see `AGENTS.md`); IC extensions such as `IC.PRINCIPAL` and `MSG_CALLER()` live in the
  IC bridge and the executor.
- Deferred physical reclamation is drained by a maintenance timer and is visibility-neutral
  ([ADR 0020](../adr/0020-deferred-maintenance-timer-drain.md)).
