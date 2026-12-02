# An operating company, not the DAO, is the customer counterparty

Developers who do not know ICP pay by card, while the platform is expected to come under an SNS, which has no legal personality and cannot sign contracts, hold a payment-processor account or issue refunds. An operating company is therefore the merchant of record. It contracts with customers, holds fiat and prepaid credits, handles refunds, chargebacks and tax, and buys cycles. On chain, Provision records only a per-deployment cycles credit that only the configured billing authority can grant, idempotently. Customer fiat data and money never enter a canister or the DAO treasury.

## Considered Options
- The DAO as merchant: customer money becomes treasury, and refunds become governance proposals.
- A foundation plus a company from the start: right before a token launch, premature without one.
- A DAO LLC as the contracting entity: uncertain recognition under Japanese law, and an operating company is still needed.
- One Provision canister per account: clean cost isolation, but many more canisters to upgrade and operate. A shared Provision with a per-deployment credit gives the same owner-pays economics.

## Consequences
- Each deployment has a `ControllerMode`. `Managed` canisters are controlled by Provision and an operator principal held by the company, and `SelfCustody` canisters by Provision and the owner. Moving from Managed to SelfCustody is an explicit handover. The DAO never controls an individual deployment's canisters, only the platform canisters.
- Fees and compensation policy are versioned service configuration. A job keeps the `service_config_version` it was accepted under, so policy changes apply only to later jobs.
