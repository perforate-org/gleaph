# Provision canister owns canister issuance; Router owns topology

Creating and installing a canister are irreversible effects that can succeed before a later callback or registration fails, and `GraphRegistryEntry` cannot exist before its canister does. A separate Provision canister therefore executes issuance as a durable job (`JobState`: persist the next state before each management call, the observed result after it, never create twice once a create succeeded, clean up created canisters through `CleanupPending`), while Router stays the only owner of graph identity, tenancy and routing and records its own pre-creation request separately from the registry. A job is `Completed` only after Router has written the issued canisters into its catalog and acknowledged the registration.

## Considered Options
- Router calls the management canister itself: rejected, it would mix topology ownership with lifecycle execution, cycle and artifact policy.
- Off-chain deployment only: kept for local bootstrap, rejected as the managed path because it gives no durable idempotency or reconciliation.
- Provision owns graph topology: rejected, it would duplicate Router state.

## Consequences
- Provision trusts issuers through a governance-written grant map (`DeploymentGrantScope`): a Router (`OwnDeployment`) may only issue for and read its own deployment; the Account canister (`Relay`) may name any deployment, a trust boundary accepted because Provision cannot verify who owns an Org account id.
- Each add-on owner (text, vector, property index, inference) sends the registration acknowledgement only after committing the canister to its own catalog, so a crash in between is finished by a replay that returns the same canister ids.
- Provision enforces one lifetime Router per deployment through the singleton issuance ledger.
