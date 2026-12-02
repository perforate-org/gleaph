# Fiat payments become Provision credit through an idempotent grant by one billing authority

Fiat customers pay the operating company off-chain, so Provision needs only a way to turn a confirmed payment into deployment credit exactly once. `grant_credit` may be called only by `ServiceConfig.billing_authority`, adds to the deployment's credit without receiving cycles (the company backs it), and records each grant under `(authority, external payment id)` in `BILLING_GRANTS`, so a retried webhook replays instead of crediting twice and a reused id with a different payload is rejected.

## Considered Options
- Attached cycles only: rejected; fiat customers should not need ICP.
- An off-chain credit balance: rejected; provisioning must check and debit a durable on-chain credit.
- Governance approving each payment: rejected as too slow and noisy.
- Accepting fiat on-chain: rejected; the company is the merchant and customer money stays off Provision.

## Consequences
- Credit granted this way is a company liability until consumed; grant records are never removed.
