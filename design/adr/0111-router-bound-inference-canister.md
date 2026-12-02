# One Router-bound inference canister per deployment

Natural-language routing runs on a single inference canister per Router deployment, which the Router provisions lazily through Provision as the singleton `LogicalResource::Inference` on the first `enable_ask`, records in `RouterRuntimeConfig`, and calls on behalf of clients; each graph opts in with `GraphRuntimeConfig.inference_enabled`. Routing thereby becomes a per-graph capability with access checks in one place, clients need only a graph name, and the model (about 328 MB of heap when loaded) is paid for once per deployment and not at all by deployments that never enable it.

## Considered Options

- Clients call the inference canister directly: no graph-level policy, and every client duplicates the principal and routing policy.
- Only an externally deployed canister whose principal the Router stores: stays outside the release and provisioning flow (`admin_set_inference_canister` still allows binding one).
- One inference canister per graph: multiplies the model's fixed cost with no isolation benefit.

## Consequences

- Provision adds the requesting Router as a controller of the inference canister.
