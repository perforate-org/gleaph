# Graphs bootstrap indexless; derived indexes are added on demand

Provisioning a logical graph creates only the Router, the graph and its first Graph shard; a Property, Vector or Text index is a separate, later resource that is retrofit-attached to existing shards, because an optional derived index should not be a prerequisite, or a cost, of a usable graph. An indexless shard stores `Principal::anonymous()` as its index canister in both the Router registry and the shard's `FederationRouting`, scans run without an index, and an operation that needs one fails with an explicit no-index error.

## Considered Options
- Always provisioning Router, Graph and Property Index together: makes optional derived state a bootstrap prerequisite and allocates canisters that may never be used.
- Letting Provision own graph topology: duplicates the Router's graph and routing catalogs (ADR 0035).

## Consequences
- Label-anchored `MATCH` needs Property Index postings, so a fresh graph answers those queries only after its first `CREATE INDEX` provisions and attaches an index canister.
