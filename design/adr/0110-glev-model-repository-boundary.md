# The routing model lives in the glev repository; its canister and wire contract stay in Gleaph

The natural-language routing model (training, experiments, kernels, the model runtime and its frozen artifact) lives in `github.com/perforate-org/glev`, because its toolchain, artifact sizes and release cadence would otherwise burden every database build and checkout. The inference canister (`gleaph-routing-canister`), its Candid wire contract (`gleaph-routing-wire`), the SDK routing client and the acceptance gates stay in Gleaph, because the canister is a Gleaph service deployed and upgraded beside its client. The dependency runs one way: the canister pins `glev-general-router` by git revision, and glev depends on nothing in Gleaph.

## Considered Options
- Move the canister and client to glev as well: rejected; it separates the service from its SDK consumer and acceptance gates, and Gleaph integration tests would have to fetch a wasm.
- Keep everything in the Gleaph repository: rejected; database CI would pay the model toolchain cost.

## Consequences
- A broken glev revision pin is a Gleaph build failure; the release and runtime revision are recorded together in `crates/gleaph-routing-canister/artifacts.toml`.
- The model is named Glev because Laya, the upstream Apache-2.0 project it derives from, is a different project.
