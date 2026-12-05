# SDK Workspace

`sdk/` contains publishable SDK packages for Gleaph. The directory is split by consumer so that client, canister, and (future) admin surfaces do not leak into one another.

## Layout

```
sdk/
├── README.md
├── client/
│   ├── js/          # @gleaph/sdk — browser/Node client SDK
│   └── rust/        # gleaph-sdk — ic-agent-based application-client SDK
└── canister/
    └── rust/        # gleaph-cdk — ic-cdk-based helpers for canister internals
```

`sdk/admin/{js,rust}` is planned but not implemented yet. It will hold management surfaces such as prepared-registration, graph administration, and vector-index lifecycle. Those surfaces are intentionally kept out of `@gleaph/sdk`, `gleaph-sdk`, and `gleaph-cdk`.

## `@gleaph/sdk`

Location: `sdk/client/js`

JS/TS-facing client runtime with typed DTOs for the graph canister API, helpers for `USE GRAPH` pushdown capability and warning handling, and the IC transport / prepared-query runtime.

Package name remains `@gleaph/sdk` for now. The Router L1 operation surface is represented by the
breaking `gql_query`, `gql_mutate`, `prepared_query`, `prepared_mutate`, and atomic-insert
contracts; superseded operation names are not retained as aliases. Idempotent mutations run as
requests of a Router mutation session that the client opens lazily (`open_mutation_session`);
each result carries the `(session, seq)` request it ran under, and passing that request back
retries it.

## Embeddings are optional

The core clients (`@gleaph/sdk`, `gleaph-sdk`) never bundle, download, or initialise a text
embedding model. Loading a model is an explicit application choice, and the model assets are
separate from the SDK packages. This keeps client install size, cold start, and network use
independent of semantic search.

Both SDKs expose the same boundary:

- `EmbeddingContract` — model, revision, dimensions, query/passage prefixes, pooling,
  normalization, similarity and input limit;
- `EmbeddingProvider` — `embedQuery` / `embedPassage`, supplied by the application;
- little-endian f32 vector encoding for the Router's `Value::Bytes` parameter.

A provider can be an HTTP sidecar, a hosted embedding API, browser Transformers.js/ONNX, or a
native ONNX backend. The SDK validates the contract before sending bytes; vectors from different
contracts are never assumed comparable.

A vector index created with `OPTIONS { model: ... }` embeds query text in the inference
canister, so a provider is then needed only for documents, with the same model (ADR 0148). See
[`client/rust/src/embedding.rs`](client/rust/src/embedding.rs) / [`client/js/src/embedding.ts`](client/js/src/embedding.ts).

For such an index, the Rust SDK's opt-in `glev` feature is that provider: `fetch_model_image`
downloads the image the deployment's active release carries from Provision (cached by its
SHA-256), and `GlevEmbedder` runs it with glev-infer, the code the inference canister runs. The
CLI wraps it as `gleaph embed text --vertices v.jsonl --property body --out e.jsonl`, whose output
`gleaph embed ingest --model <model>` loads; the Router refuses vectors whose model is not the
index's.

Text longer than one 512-token window is cut by default. `--passages DIR` embeds it whole as
overlapping passages instead (`GlevEmbedder::passages`: 510 content tokens, 64 overlap): it writes
`DIR/vertices.jsonl` (the input vertices plus a `Passage` vertex per window, with its `text` and
`ordinal`) and `DIR/edges.jsonl` (the `--edges` input plus a `PASSAGE_OF` edge from each passage to
its vertex) for `gleaph load`, and the passages' vectors to `--out`. Index the passages and rank
each document by its best passage: on MLDR-ja (bekko-a8m) that scored nDCG@10 0.549, against 0.320
for the first 512 tokens and 0.450 for one vector over up to 8192 tokens.

## `gleaph-cdk`

Location: `sdk/canister/rust`

Rust canister SDK seeded with helpers used by application canisters that delegate fixed read scenarios to the Gleaph Router. The initial API is intentionally small:

- `GqlValue`, `GqlRecord`, `GqlParams`, and `GqlRow` — shared logical GQL value types for dynamic GQL and prepared operations.
- `GqlFloat256` — a Serde-compatible wrapper whose representation is exactly 32 little-endian bytes. `GqlFloat128` is available with the `nightly-f128` feature and uses 16 little-endian bytes.
- `encode_gql_params(params)` — compact-binary encoding for ordered logical GQL parameters.
- `call_gql_query::<R>(canister_id, query, params, read_mode)` — bounded-wait inter-canister call to the Router's dynamic `gql_query` endpoint with explicit read consistency.
- encode_prepared_query_args(name, params, read_mode) - Candid-encode the `(String, Vec<u8>, Option<Vec<PreparedSortSpec>>, ReadMode)` tuple used by Router `prepared_query`.
- call_prepared_query::<R>(canister_id, name, params, read_mode) - bounded-wait inter-canister call to `prepared_query` with structured reject/decode errors.
- `GleaphClient` — canister-id-bound wrapper for dynamic GQL and prepared operations.
- Idempotent mutations (`gql_mutate`, `prepared_mutate`, bulk-load `Start`) take a `MutationRequest` from `GleaphClient::mutation_request()`: one request of the canister's Router mutation session (RIFL-style; the Router keys sessions by caller, so all end users of the canister share it). The session id, sequence allocator, and outstanding requests live in the canister heap per Router canister id; retry a call whose outcome was lost by passing the same request again. Across an upgrade either persist `mutation_session()` and restore it with `resume_mutation_session()`, or let the first mutation open a fresh session (unfinished requests of the old one can still be retried under their old `(session, seq)`).

Admin/management operations are not included; they belong in `sdk/admin/rust` when that slice lands.

## `gleaph-sdk`

Location: `sdk/client/rust`. See [`client/rust/README.md`](client/rust/README.md) for usage.

Rust application-client SDK. The counterpart to `gleaph-cdk` for code that calls the Gleaph Router
from outside a canister, using `ic-agent` for transport. It mirrors the canister SDK's typed
surface:

- `GleaphClient<Prepared>` (default `NoPrepared`, `with_prepared::<Prepared>()`), dynamic GQL,
  prepared operations, bulk-load, `prepare`, `drop_prepared`, and `list_prepared`;
- a `GleaphTransport` trait plus a concrete `IcAgentTransport` built from `GleaphClientOptions`;
- caller identity injection through the `ic_agent::Identity` bound to the agent;
- `CallError` in the same `Reject` / `Decode` / `Router` shape as `gleaph-cdk`.

Both `gleaph-sdk` and `gleaph-cdk` depend on the shared `gleaph-router-wire` crate
(`crates/router-wire`), which owns the Router data-plane wire contract: `GqlQueryResult`,
`ReadMode`, `MutationToken`, `RouterError`, and the bulk-load command family. This avoids two
sources of truth for the Router wire contract.

Generated prepared-operation bindings (from `gleaph-codegen`, `--target rust`) compose with
`gleaph-sdk` through the same `PreparedExt` trait as the canister profile, so application clients
and canisters share one generated shape.

## Status

- Client SDK moved to `sdk/client/js` and workspace references updated.
- `gleaph-cdk` crate created at `sdk/canister/rust` and adopted by `gleaph-codegen` output and the
  `examples/rust-canister-app` example (the social-demo gateway, its former consumer, was removed in
  2026-08-06 with the SDK-direct frontend).
- `gleaph-sdk` crate created at `sdk/client/rust` (2026-08-20) with the shared
  `gleaph-router-wire` contract crate; the Rust codegen client profile was unified with the canister
  profile onto `PreparedExt`.
- Admin SDK boundary documented above but not implemented.

## Build-from-source expectation

`sdk/client/js/dist/` is a build artifact produced by `pnpm --filter @gleaph/sdk run build` (or `pnpm sdk:build`). It is intentionally not tracked in git.

For local workspace consumers, run the root `install:all` script after a fresh clone:

```sh
pnpm install:all
# equivalent to: vp install && pnpm sdk:build
```

Or, after a plain `pnpm install`, build the SDK explicitly:

```sh
pnpm sdk:build
```

The SDK package also declares a `prepare` script so that `dist/` is rebuilt before `pnpm publish` and for consumers that install `@gleaph/sdk` as a git dependency.

Do not commit `dist/` files; the root `.gitignore` and `sdk/client/js/.gitignore` block them.
