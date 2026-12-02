# Fiat orders live off-chain, and only an unused grant is reversed on-chain

The operating company is the merchant of record. An order service outside the IC owns the payment provider and the order database. Provision only ever sees idempotent `grant_credit` and `reverse_credit` calls keyed by `order_id`, and it stores no card data, customer identity or fiat amount. At launch, a refund reverses credit on-chain only when the whole grant is unused. A partly or fully consumed grant is refunded in fiat off-chain, the remaining credit stays on the deployment, and the order records the consumed amount and the reason. This keeps a debt or consumed-credit ledger out of Provision.

## Considered Options
- Partial on-chain reversal: deferred to a future decision about consumed credit. It must not be approximated by editing the grant row.
- Calling Provision inline from the payment webhook: rejected. The webhook durably records the state change and a grant or refund intent, and a worker drives Provision with the same `order_id`.

## Consequences
- The JPY-to-cycles rate and the credit amount are fixed when the order is created. Settlement never re-prices an order.
- The billing authority is a dedicated key-managed principal, separate from the operator's withdrawal identity.
- Fiat refunds and on-chain credit can differ by design, so reconciliation compares provider settlements, orders, grants and deployment credit.
