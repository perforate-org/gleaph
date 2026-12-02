# A separate Account canister owns developers and issues each one's first Router

Each developer or organization owns its own Router (and through it, its graphs). Before any Router exists, something has to own identity and authorize the first issuance. A dedicated Account canister does this. It owns accounts (`Personal`, keyed by the owner principal, or `Org`, with a generated id and owner/admin/member roles), the account-to-Router mapping (1:N, though one Router is issued today), and approval of the first Router. It never owns graph topology, tenancy or routing. Provision trusts Account through a `Relay` grant to name the account's deployment. After the first issuance, the Router issues everything else under its own `OwnDeployment` grant.

## Considered Options
- Using the owner principal as every account's id: rejected. Org accounts have several members and their owners change.
- Letting Account own graph topology, or remain the permanent issuer: rejected. Either would make Account a second topology registry next to the Router.
- A separate `AccountKind` field: rejected. The enum variant is the discriminator, and a separate field would force `Option` fields onto each variant.

## Consequences
- `gleaph.toml` carries no account. The CLI resolves accounts from the caller principal, and the first command that needs a Router issues it. There is no deploy step.
- Account roles are separate from Router RBAC: account roles govern membership and issuance, Router RBAC governs the data plane.
- Provision cannot verify an Org id or whether a Router already exists, so the `Relay` grant is a trusted boundary. Nothing yet rejects a second Router.
