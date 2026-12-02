# Provision deletes add-on canisters; the Router drives the retry

Dropping a text index (and other add-ons) must delete a canister, but the Router is not a controller of the canisters Provision issues and Provision never calls the Router (ADR 0035). The Router therefore calls Provision's `delete_resource` for one property-index, vector-index, text-index or inference canister and owns the retry: its own durable tombstone (for text, the `Dropping` catalog row) resumes an unfinished drop. Provision deletes only a canister its own issuance job recorded and installed for that exact `(deployment, logical_resource)`, records the deletion before its first management call so a retry resumes it, counts an absent canister as deleted, and replays `Deleted` thereafter, so it never needs to learn that the Router committed.

## Considered Options
- A Provision cleanup job that notifies the Router and waits for a `RouterDeleteAck`: needs Provision to call the Router and a second acknowledgement state machine; dropped for the reply-and-retry shape above.
- The Router controlling and deleting canisters itself: mixes topology with lifecycle execution.

## Consequences
- Graph shards and the Router cannot be deleted this way (`UnsupportedResource`); deleting a whole graph has no protocol yet.
- All vector indexes of a graph share one vector canister, so `DROP VECTOR INDEX` retires that index on the canister instead of deleting it, even for the last index.
