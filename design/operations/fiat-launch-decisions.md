# Fiat launch decisions

What must be settled outside the code before Gleaph takes real money for credit. The protocol is
decided in ADR [0126](../adr/0126-operating-entity-managed-hosting-and-fiat-billing.md),
[0128](../adr/0128-billing-credit-grants.md), [0132](../adr/0132-provision-fee-and-reserve-withdrawal.md)
and [0133](../adr/0133-fiat-order-service-and-refund-policy.md); the order state machine is
`crates/fiat-orders`. The billing authority is a dedicated principal whose key is held in a KMS/HSM,
separate from the operator withdrawal identity.

## Open: decide before taking real money

| Area | Decision | Owner / note |
| --- | --- | --- |
| Payment provider | Stripe, a Japanese PSP, bank transfer/invoice, or a combination | Provider choice determines webhook signatures and settlement files |
| Merchant account | Legal entity, bank account, card-network descriptor | Entity must match ADR 0126 |
| Pricing | JPY per cycle, rounding rule, minimum/maximum order, rate refresh source | Store the exact integer snapshot; never recompute at settlement |
| Tax / invoice | Consumption-tax treatment, invoice format, qualified-invoice registration | Accounting/legal signoff |
| KYC / AML | When identity verification is required and who performs it | Depends on provider and Japanese regulation |
| Chargebacks | Who bears the loss, how credit is frozen/reclaimed, whether a chargeback can create negative credit | Do not silently edit a grant row |
| Partial refunds | Launch stays fiat-only; a later partial on-chain reversal needs a separate debt model ADR | Do not approximate by editing the grant |
| Refund approval | Who can approve, limits, dual control, customer communication | Operator runbook |
| Key custody | KMS/HSM choice, rotation, break-glass, who can call `grant_credit` | Separate principal from treasury withdrawal |
| Service hosting | Postgres, worker runtime, region, backups, secrets, outbound access to IC | IC boundary stays outside the canister |
| Reconciliation | Daily provider settlement ↔ orders ↔ grants ↔ deployment credit; alert thresholds | Define Paid-but-not-Granted and Granted-but-not-Settled SLAs |
| Pause / kill switch | How to stop new grants, stop refunds, and drain the worker safely | Must not corrupt in-flight intents |
| Data retention | Order, webhook, and customer-data retention; deletion requests | Keep PII outside the canister |
| Support / SLA | Refund turnaround, incident communication, platform-fault compensation path | Link to the reserve policy |
| Launch gate | Sandbox provider E2E, legal/accounting signoff, runbook, on-call | No production keys before this |

## Open: acceptance for the external order service

1. Signed webhook verification with raw-body preservation and provider-event dedupe.
2. Durable order and grant/refund intents before acknowledging the provider.
3. `CreditGateway` maps `order_id` to `grant_credit`; retries reuse the same key.
4. Unused full refund maps to `reverse_credit`; consumed refunds never call the canister.
5. Reconciliation job reports mismatches and stale `CreditGrantPending` rows.
6. Operator runbook covers manual grant, reverse, ledger inspection, and withdrawal.
7. Sandbox E2E covers payment success, duplicate webhook, grant retry, unused refund, consumed
   refund, and provider failure.

## Not in scope at launch

- Partial on-chain reversal / debt accounting.
- Storing card data or customer PII in a canister.
- SNS/DAO custody of fiat or deployment canisters.
- Automatic compensation payouts without an operator-approved incident record.
