# Gleaph design documents

The code is the single source of truth for what Gleaph does. These documents hold only what the code
cannot say: why decisions were made (ADRs), the language we use (the glossary), rules that span
components, semantics users rely on, and dated records that still bear on the current code. How they are
written and kept is in `AGENTS.md` (Design Documents).

## Map

### Overview

- [System overview](architecture/overview.md)
- [Glossary](glossary.md)
- [Consistency contract](architecture/consistency.md)
- [Accounts, the CLI and Router issuance](architecture/account-and-provisioning.md)

### Decisions

- [Architecture Decision Records](adr/README.md)

### Query language and execution

- [GQL stack layers](gql/layers.md)
- [Gleaph GQL extension syntax](gql/extension-syntax.md)
- [GQL syntax support](https://github.com/perforate-org/leaph/blob/main/docs/syntax-support.md) (in perforate-org/leaph, with the parser)
- [Physical plan contract](gql/plan-format.md)
- [Execution rules](execution/pipeline.md)
- [Group variables](execution/group-variables.md)

### Federation

- [Federation model](federation/model.md)
- [Federated query semantics](federation/query-semantics.md)
- [Federation operations](federation/operations.md)

### Indexes

- [Property index](index/property-index.md)
- [Text index](index/text-index.md)
- [Vector index](index/vector-index.md)
- [Derived-state query semantics](index/derived-state-query-semantics.md)
- [Index capacity planning](index/capacity-planning.md)

### Storage

- [Edge inline properties](storage/labeled-edge-inline-properties.md)
- [Bulk ingest finalize](storage/bulk-ingest-finalize.md)
- [Social demo data](storage/social-demo-config.md)

### Security and operations

- [Authorization and prepared queries](security/rbac-and-prepared.md)
- [Provision recovery runbook](operations/provision-recovery-runbook.md)
- [Fiat launch decisions](operations/fiat-launch-decisions.md)

### Demos

- [Knowledge graph demo](demo/knowledge-graph-demo.md)
- [Social graph comparison demo](demo/social-graph-rag.md)
- [Graph Explorer](demo/graph-explorer-roadmap.md)

### Research

- [Gleaph のトランザクション境界と IC のメッセージ実行特性](research/gleaph-mvcc-and-ic-atomicity.md)

### Records

- [Discovered Implementation Gaps](implementation-gaps.md)
- [Bulk edge SET without widening adjacency records](investigations/2026-09-12-bounded-edge-membership-witnesses.md)
- [Bulk edge SET prerequisites](investigations/2026-09-12-bulk-edge-set-prerequisites.md)
- [Bulk edge target validity: alternatives from primary sources](investigations/2026-09-12-edge-reference-alternatives.md)
- [PropertyStore comparison: library B-tree bodies versus custom extents](investigations/2026-09-13-property-store-comparison-design.md)
- [Bulk edge SET: durable outcomes and retry ownership](investigations/2026-09-22-bulk-edge-set-outcomes.md)
- [Scalar journal retention cost: correction (2026-11-07)](investigations/2026-11-07-scalar-retention-cost.md)
- [Further optimization options for canister inference (research, 2026-11-10)](investigations/2026-11-10-canister-inference-optimization-research.md)
- [Toward a Gleaph-specific decision model: DecisionRAG, Latent Sparse Attention, and what to build first](investigations/2026-11-09-gleaph-decision-model-research.md)
- [General routing: Rust parity and canister cost benchmark (2026-11-12)](investigations/2026-11-12-general-routing-benchmark.md)
- [Movie real-query gate seed (2026-11-12)](investigations/2026-11-12-movie-real-query-gate.md)
- [バグ誘発パターン監査: DRY / newtype / enum / wildcard / カプセル化 / RAII](investigations/2026-11-14-bug-prone-pattern-audit.md)
- [Question sources for the held-out graph-type routing gate (2026-11-16)](investigations/2026-11-16-routing-gate-question-sources.md)
- [Bug-prone audit remediation status (2026-11-19)](investigations/2026-11-19-bug-prone-remediation-status.md)

## Placeholders in the records

Records in `design/investigations/` quote commands and paths from the run that
produced them. Those paths belong to the author's machine, so they appear as placeholders rather than
absolute paths:

| Placeholder | Means |
| --- | --- |
| `$REPO` | a checkout of this repository |
| `$TMPDIR` | the author's temporary directory (the dump is not retained) |
| `$GLEAPH_EVIDENCE` | the author's evidence store, outside this repository |
| `$AUTHOR_SKILLS` | the author's local agent skills; not part of this repo |
| `$LARA_REPO`, `$LARA_RUNS` | a checkout of the external LARA prototype and its run output |

A record that needs a path to resolve inside this repository uses a relative link instead.
