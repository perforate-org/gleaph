# Natural-language routing selects from each graph's own prepared-query catalog

A fixed-intent neural model could not route to a graph's own prepared queries without retraining for every new intent. Routing uses a schema- and catalog-conditioned feature model: it scores the graph's operation cards, extracts typed slot values, and returns one prepared operation with parameters, or abstains. The Router builds a `GeneralRoutingContext` for each request from its graph-type catalog and prepared-operation metadata. The context includes only operations the caller may execute, is never persisted, and is never supplied by the client. The routing canister runs the model, whose weights are embedded in its wasm. The Router re-validates the returned operation, and executing it is a separate, re-authorized update.

## Considered Options
- More intents in the fixed neural pack: every catalog change would still need a training and release cycle.
- Clients run the model and name the operation: a client-supplied operation is not an authorization boundary.
- Run the model inside the Router: kept in the inference canister so that one canister owns model execution and the Router owns catalog and authority.

## Consequences
- Each request carries its context (at most 64 operations, 32 KiB) instead of the canister keeping a per-graph cache that could go stale.
- Two callers with different grants can get different routes for the same text, by design.
- Abstention depends on catalog size, so each graph stores its own abstain threshold and policy version (`GraphRuntimeConfig.general_routing`).
- Updating the model means upgrading the canister; operation shapes outside the trained set still need new training data.
- Slot values are surface strings with spans; missing or ambiguous required parameters abstain and never execute.
