# The Router's public surface is layered: client, control, federation

The Router's Candid surface is split into sibling modules by audience. `api/client.rs` is the data plane for applications and the SDK. `api/control.rs` is graph lifecycle, schema and maintenance for the CLI and admin UI. `api/federation.rs` serves the graph, index and vector canisters and operator deep tooling. The client layer treats the logical graph as its unit and exposes no shards, canister principals, backfill machinery or vector physical design. Candid cannot hide methods, so the federation layer stays in the `.did`. It is "client-invisible" by caller guards and by the SDK never calling it. The layers do not call each other, and orchestration goes through `facade`, `gql`, `prepared` and `provisioning`.

## Considered Options
- One flat admin surface: rejected. Clients, operators and peer canisters need different things, and one surface cannot be both minimal for clients and complete for federation.
- Deleting the federation layer: rejected. Peer canisters depend on it, and the vector canister is router-guarded, so these forwards are the only operator entry points to it.
- `_with_consistency` method variants: replaced by a `ReadMode` argument on `gql_query` and `prepared_query`.
