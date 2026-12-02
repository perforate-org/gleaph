# Prepared-query codegen emits typed wrappers over the SDK runtimes

`gleaph-codegen` (in `crates/codegen`, with `gleaph codegen` as a thin wrapper) generates typed prepared-query APIs for TypeScript/JavaScript, Rust clients, Rust canisters and Motoko. Its input is a graph-scoped manifest (`gleaph-prepared-api`, served by the Router's `list_prepared`), never Router stable memory, plans or re-parsed GQL. Generated code owns only per-query types, encoding and named wrappers. Transport, Candid calls and errors stay in `@gleaph/sdk`, `gleaph-sdk` and `gleaph-cdk`, so a runtime fix reaches code that was already generated. Generated operations compose with the base client (`PreparedGleaphClient extends GleaphClientWrapper`; in Rust, `PreparedExt` on `GleaphClient<Prepared>`), so dynamic GQL and prepared calls go through one client value.

## Considered Options
- Self-contained generated clients with their own transport: duplicates runtime behaviour in every language and leaves generated code without runtime fixes.
- Only a generic `preparedQuery(name, params)`: no typed boundary, which is the reason for codegen.
- The generator inside `crates/cli`: makes a command the accidental owner of the cross-language contract.
- The generated file owns `createGleaphClient`: duplicates the SDK client and ties generated code to one SDK version.

## Consequences
- Reads call `prepared_query` and mutations call `prepared_mutate`. Generated APIs never hide a mutation behind a query or infer idempotency.
- The Router's stable record keeps only query source and metadata. ASTs and plans are heap caches rebuilt after an upgrade, so the manifest is the only client contract.
