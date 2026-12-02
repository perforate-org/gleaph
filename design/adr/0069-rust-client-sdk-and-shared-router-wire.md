# Router wire types live in a neutral crate shared by the canister and client SDKs

The canister SDK (`gleaph-cdk`) owned the Router's wire types, and an application-side Rust client could not depend on it without pulling in the canister-only `ic-cdk`. The wire contract (the `GqlQueryResult` envelope, `ReadMode`, `MutationToken`, `RouterError`, the bulk-load family and row-decode helpers) lives in `gleaph-router-wire`, which depends on neither runtime. `gleaph-cdk` re-exports it, and the application client `gleaph-sdk` builds on it over `ic-agent` behind a small `GleaphTransport` trait, so the two SDKs cannot drift on the wire.

## Considered Options
- Have the client depend on `gleaph-cdk`: rejected, since it forces canister-runtime types into a process-side SDK.
- Duplicate the wire types in `gleaph-sdk`: rejected, since it creates two sources of truth that must change in lockstep.

## Consequences
- `CallError` is deliberately not shared: rejects from `ic-cdk` and errors from `ic-agent` differ, so each SDK defines its own.
- Rust codegen has one renderer parameterized by `RuntimeProfile`; the two profiles differ only in the runtime path and whether rows derive `CandidType`.
