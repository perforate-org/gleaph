# Chain-survivor receipts decide NonLeading SEARCH deepening

For `MATCH ... SEARCH` where the search is not the leading clause, the Router must deepen when the authorization chain filtered candidates out (so k authorized rows still come back) but must stop when candidates merely joined sparsely (the global top-k was consumed and a short or empty answer is correct, with join multiplicity uncapped); the joined row count cannot tell the two apart, and the vector canister's raw hits are pre-authorization. So the graph executor evaluates the lowered authorization chain on each search candidate before prefix matching and returns a per-shard, per-round receipt of `dispatched` and `chain_survivors` (`search_chain_receipt`); the Router deepens only while survivors are below k and fewer than dispatched, treats `survivors == dispatched < k` and exhausted candidates as complete and non-truncated, and marks only budget exhaustion as truncated.

## Considered Options
- Converge on joined row count, or on raw ANN hit count: each was tried and each broke one of the two contracts (authorized-k recovery, or top-k-before-join sparsity and multiplicity).

## Consequences
- A SEARCH-bearing graph result without a receipt fails closed at decode, so Router and graph must ship together.
- The receipt is ephemeral control data: never persisted or exposed to clients, and defined for one SEARCH binding per query.
