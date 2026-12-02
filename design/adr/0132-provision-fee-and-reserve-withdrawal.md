# Withdraw withheld fees by debiting first and never restoring an uncertain transfer

Admissions keep platform fees and a compensation reserve as cycles in the Provision canister, and cycles can leave a canister only through `deposit_cycles` to another canister, never to a user principal. `withdraw_fees` (operator only, to a destination canister, keyed by an idempotency key) debits the selected pool and records the withdrawal as `Pending` in the same message, before any await, so concurrent withdrawals cannot spend the same cycles. A successful deposit marks it `Completed`, and an exact replay returns that result without a second transfer. A definitive rejection restores the pool and marks it `Failed`, and that key stays terminal (`PreviousAttemptFailed`).

## Consequences
- On `SysUnknown` or `SysTransient` the deposit may have landed, so the withdrawal stays `Pending` and returns `TransferPending` instead of restoring the pool; the record and ledger are the evidence for reconciliation.
- The ledger fields are the cycles still withheld, not lifetime totals.
- Converting withdrawn cycles to fiat happens outside Provision.
