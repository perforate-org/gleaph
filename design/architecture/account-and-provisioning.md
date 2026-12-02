# Accounts, the CLI and Router issuance

The account model and first-Router issuance are decided in
[ADR 0068](../adr/0068-account-canister-and-per-developer-router-issuance.md); issuance itself is
Provision's ([ADR 0035](../adr/0035-provision-canister-and-issuance-protocol.md)). This page keeps the
product rules around them that the code does not explain.

## Platform and user layers

An end user never touches `icp.yaml` or an IC subnet.

| Layer    | Who                         | Uses                   | Deploys                                       |
| -------- | --------------------------- | ---------------------- | --------------------------------------------- |
| Platform | Gleaph operator             | `icp.yaml` + `icp-cli` | Provision, Account, reference Router/Graph code |
| User     | Gleaph developer (end user) | `gleaph` CLI only      | their own Router / Graph / derived-index canisters |

User canisters are issued by Provision from the artifact catalog
([ADR 0036](../adr/0036-versioned-wasm-artifact-catalog.md)); the user does not build wasm or run
`icp deploy`. Catalog ingestion is an operator concern
([ADR 0087](../adr/0087-wasm-ingestion-operations-model.md)), never the developer CLI.

## Network resolution is delegated to icp-cli

The CLI reuses an `icp.yaml`'s networks and asks `icp network status` for the endpoints, but never
parses `icp.yaml`'s schema, so it does not break when icp-cli changes that schema. `icp.yaml`
environments are not adopted: a Gleaph environment belongs to `gleaph.toml`.

## Identity

Account access is keyed by the caller's principal and does not care how it was obtained.

- The web UI at `gleaph.com` and `gleaph login` (which delegates the browser flow to icp-cli) use the
  same Internet Identity app principal, derived from the bare domain, so every page under
  `gleaph.com` and the CLI reach the same Account.
- A local PEM or keyring identity is a different principal and so a different Account (or a member of
  an Org).
- `gleaph login` only resolves and stores the principal; `gleaph signup` also creates the Personal
  account. The first command that needs a Router issues it; there is no deploy step.
