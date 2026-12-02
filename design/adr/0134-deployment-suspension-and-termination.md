# Deployment shutdown is a reversible suspension, then a guarded deletion

Deleting canisters destroys owner data irreversibly, yet the operator needs to stop service for non-payment. Shutdown is therefore split in two. Suspension stops every canister but keeps them and their data, refuses new provisioning (`DeploymentSuspended`), and can be cancelled by the owner, the operator or governance. Deletion is a separate call that only the owner or governance can make: it requires the 30-day grace period to have passed (governance may force it), unused credit at zero, and the deployment id repeated as confirmation.

## Considered Options
- Let the operator delete for non-payment: the operator could then destroy owner data without the owner's consent.

## Consequences
- Because unused credit must be zero, prepaid value is reversed or consumed before deletion and never destroyed with the canisters.
- Suspension and deletion persist their state (`SuspensionPending`, `Deleting`) and a list of pending canisters before the first management call, so a failed stop or delete resumes on replay. Suspension is refused while any provisioning job is unfinished.
- The grace sweep (`expire_deployment_suspensions`) only marks suspensions `GraceExpired`. A person still makes the delete call.
- The termination record, billing grants and deployment record are kept as audit history.
