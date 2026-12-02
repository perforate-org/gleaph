# Billing grants are reversed in full or not at all

A fiat payment can be refunded or charged back after its credit was granted, but deployment credit is pooled, so nothing records which grant funded which consumed cycles. `reverse_credit(grant_authority, idempotency_key)`, callable only by the current `billing_authority`, debits the whole grant amount if the deployment still holds it and marks the grant reversed. A repeat call is an idempotent replay. If the credit is insufficient, the reversal fails with `InsufficientCredit`, and the operating company covers the shortfall off-chain.

## Considered Options
- Partial reversals: rejected, since pooled credit has no per-grant consumption history and a partial debit would invent an allocation rule.

## Consequences
- Credit that has already been consumed cannot be clawed back on-chain; the company carries that receivable.
- The caller names the authority that made the original grant, so rotating the billing authority does not orphan old grants.
