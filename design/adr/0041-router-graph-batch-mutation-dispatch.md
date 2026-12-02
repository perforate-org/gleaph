# Router-to-Graph mutation batches are transport aggregation, not atomic units

Each inter-canister call and update message carries a fixed cycle cost. To avoid paying it per mutation, the Router groups ordinary GQL mutations by target Graph canister and sends them through `execute_plan_update_batch`, in chunks sized by encoded payload and the Router's instruction budget. Each item keeps its own `mutation_id`, journal entry and shard-local atomicity. A failed item is reported in its own result and does not roll back earlier items. A retry resends the same ids. The batch changes only the transport, so the per-mutation idempotency and recovery contracts stay as they were.

## Considered Options
- One Graph call per mutation: rejected. It pays the fixed call cost for every mutation.
- Merging a page of mutations into one GQL statement block: rejected. It would collapse independent idempotency and failure boundaries into one, and would need a new sub-mutation journal and recovery contract.

## Consequences
- A batch can partly succeed, and callers must read each item's result.
- Graph rejects an oversized request before running its first item. Sizing follows the shared portable payload ceiling, so the transport stays valid if canisters move between subnets.
