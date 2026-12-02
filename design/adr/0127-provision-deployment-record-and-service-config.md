# Deployment-scoped controller mode, owner and credit in Provision

Who owns a deployment, whether it is managed, who operates it and its cycles credit are deployment facts that a replacement Router, a second resource or a retry must all see the same way, so Provision keeps one `DeploymentRecord` per deployment, created by the first accepted issuance, rather than copying them onto each job. Controllers are `[Provision, operator]` for a `Managed` deployment and `[Provision, owner]` for `SelfCustody`; the operator is service policy taken from a versioned, governance-written `ServiceConfig` and snapshotted at first issuance, never chosen by the request, and the SNS is never a controller of an individual deployment.

## Considered Options
- Owner, mode, operator and credit on `ProvisionJobRecord`: each job would carry its own copy, and the copies could disagree.
- An `operator` field on the request: would let a caller choose who controls a managed deployment.

## Consequences
- A later `ServiceConfig` change rewrites no existing deployment's controllers; each job records the `service_config_version` it was admitted under, and fee and reserve splits follow that version.
- A missing record means "not configured", never zero credit.
- Leaving `Managed` is the owner's `take_ownership`, which moves every recorded canister before changing the record and rolls them back on failure; the reverse is not offered implicitly.
