# @gleaph/sdk

JavaScript/TypeScript SDK for application canisters that delegate read scenarios to the Gleaph
Router. The SDK mirrors the Router wire format (`IcWireValue`): generated bindings reference real
JavaScript types directly, and the SDK converts them to and from the wire form — users never write
wire conversions by hand.

## Values

| GQL type                      | JS type                                                   |
| ----------------------------- | --------------------------------------------------------- |
| Int8/16/32, Uint8/16/32       | `number`                                                  |
| Int64/128/256, Uint64/128/256 | `bigint` (Int256/Uint256 carry 32-byte forms on the wire) |
| Float16                       | `GqlFloat16`                                              |
| Float32/64                    | `number`                                                  |
| Float128                      | `GqlFloat128`                                             |
| Float256                      | `GqlFloat256`                                             |
| Decimal                       | `GqlDecimal` (decimal.js, 38 digits)                      |
| Date                          | `Temporal.PlainDate`                                      |
| Time / LocalTime              | `Temporal.PlainTime`                                      |
| DateTime                      | `Temporal.Instant`                                        |
| LocalDateTime                 | `Temporal.PlainDateTime`                                  |
| ZonedDateTime                 | `Temporal.ZonedDateTime`                                  |
| ZonedTime                     | `GqlZonedTime`                                            |
| Duration                      | `Temporal.Duration`                                       |
| Bytes / Path                  | `Uint8Array`                                              |
| Principal                     | `Principal` (`@icp-sdk/core`)                             |

`GqlFloat128` / `GqlFloat256` hold the canonical little-endian wire bytes and convert to/from
decimal strings and JavaScript numbers in pure `BigInt` arithmetic, so they work in Node, browsers,
workers, and edge runtimes without any wasm or async initialization. `toString()` emits the
shortest decimal string that round-trips; `toNumber()` rounds to the nearest f64.

A decimal keeps no zeros at its end: `2.50` in a `DECIMAL(10, 2)` column is the value `2.5`. A result
names the digits that each such column is written with in `decimal_scales`, and `decimalText` puts the
zeros back: `decimalText(row.price, result.decimal_scales.price)` is `"2.50"`.

## Embeddings

The core SDK is model-free: importing `@gleaph/sdk` does not download a model, load ONNX, or make
network requests. Semantic search uses an application-provided provider:

```ts
import {
  EMBEDDING_CONTRACT_VERSION,
  encodeEmbeddingVector,
  type EmbeddingProvider,
} from "@gleaph/sdk";

const embedder: EmbeddingProvider = {
  contract: {
    contractVersion: EMBEDDING_CONTRACT_VERSION,
    model: "intfloat/multilingual-e5-small",
    dimensions: 384,
    queryPrefix: "query: ",
    passagePrefix: "passage: ",
    pooling: "mean",
    normalized: true,
    similarity: "cosine",
    maxInputTokens: 512,
  },
  embedQuery: (text) => myEmbeddingBackend(text),
  embedPassage: (text) => myEmbeddingBackend(text),
};

const vector = await embedder.embedQuery("films about time travel");
const bytes = encodeEmbeddingVector(embedder.contract, vector);
// pass `bytes` to the prepared operation that takes Value::Bytes
```

The provider owns model loading and download progress. Model assets are not part of this package.
An index that names a model embeds query strings itself; see ADR 0148.

## Usage

```ts
import { createGleaphClient, makeQueryRequest, makeMutationRequest } from "@gleaph/sdk";

const client = await createGleaphClient({
  canisterId: "rrkah-fqaaa-aaaaa-aaaaq-cai",
});

// Dynamic read; `makeQueryRequest` converts user values to the wire `ApiValue` form.
const result = await client.gqlQuery(
  makeQueryRequest("MATCH (n:Person {id: $id}) RETURN n.name", { id: "alice" }),
);

// Idempotent dynamic mutation. The client runs it as the next request of its Router mutation
// session and returns the request it used.
const mutated = await client.gqlMutate(
  makeMutationRequest("MATCH (n:Person {id: $id}) SET n.name = $name", {
    id: "alice",
    name: "alicia",
  }),
);
console.log(mutated.request); // { session, seq, ack_below }
```

## Idempotent mutations and retries

`gqlMutate`, `preparedMutate`, `atomicInsert`, and `startBulkLoad` run as requests of a Router
mutation session (RIFL-style exactly-once calls). The client opens the session lazily
(`open_mutation_session`), numbers its requests from 0, and sends with each request
`ack_below`: the lowest sequence number whose outcome it has not received yet, so the Router can
drop every completion record below it. Requests may be in flight concurrently.

Each mutation result carries the `request` it ran under. When the outcome is lost (timeout,
network failure, undecodable reply) the call throws `GleaphMutationOutcomeUnknownError`, whose
`request` you pass back to retry; the Router replays the recorded outcome instead of running the
mutation twice. You can also inspect it first:

```ts
import { GleaphMutationOutcomeUnknownError, makeMutationRequest } from "@gleaph/sdk";

const mutation = makeMutationRequest("INSERT (:Person {id: $id})", { id: "bob" });
try {
  await client.gqlMutate(mutation);
} catch (error) {
  if (!(error instanceof GleaphMutationOutcomeUnknownError)) throw error;
  console.log(await client.mutationStatus(null, error.request));
  await client.gqlMutate({ ...mutation, request: error.request }); // retry: replayed, not re-run
}
```

- `client.mutationRequest()` allocates a request up front (for example to persist it before
  sending); pass it as `request`.
- A request whose outcome never arrives holds the session's acknowledgement mark back, and the
  Router accepts requests only within 4096 past that mark: call
  `client.releaseMutationRequest(request)` for one you will not retry.
- A session lives 24 hours past its last request. After that new requests under it are refused
  with `Conflict`; call `client.resetMutationSession()` and the next mutation opens a new one.
- Bulk loads: `const { job } = await client.startBulkLoad("my_graph")` starts a job identified
  by the Start request's `(session, seq)`; Append/Finalize/Abort commands and `bulkLoadStatus`
  name that `job` and keep working after the Start request is acknowledged.

Generated prepared-operation bindings (from `gleaph-codegen`) wrap `preparedQuery`/`preparedMutate`
and expose typed `*Params` / `*Row` shapes backed by the value types above.

## Dynamic GQL parameters

`gqlQuery` / `gqlMutate` (and the `makeQueryRequest` / `makeMutationRequest` builders) accept
plain JavaScript values or explicit `ApiValue` wire values per parameter. Plain values are
converted through the SDK's inference rules:

| JS value                                 | Inferred wire type                     |
| ---------------------------------------- | -------------------------------------- |
| `string`                                 | `Text`                                 |
| `boolean`                                | `Bool`                                 |
| `number` (integer)                       | `Int64`                                |
| `number` (non-integer)                   | `Float64`                              |
| `bigint`                                 | `Int64`                                |
| `Uint8Array`                             | `Bytes`                                |
| `null` / `undefined`                     | `Null`                                 |
| `Array`                                  | `List` (elements inferred recursively) |
| plain object                             | `Record` (values inferred recursively) |
| `Date` / `Temporal.*`                    | their respective date/time wire type   |
| `GqlDecimal` / `GqlFloat*` / `Principal` | their respective wire type             |

Inference only sees the JavaScript type, not the GQL parameter's declared type. When the
inferred wire type would differ from what the query expects — most notably `bigint` always
infers `Int64`, so `Uint64` / `Int128` / `Decimal` parameters need an explicit tag — pass an
`ApiValue` literal (or `toApiValue(value, hint)`):

```ts
await client.gqlQuery({
  query: "MATCH (n:Person {user_id: $user_id}) RETURN n.name AS user_name",
  params: {
    user_id: { Uint64: 42n }, // bigint would infer Int64; pin the wire type
    name: "grace", // string infers Text — no tag needed
  },
});
```

Values that cannot be converted throw a `GleaphSdkError` at runtime instead of silently
corrupting the wire form. Generated prepared-operation bindings never need this: they know
each parameter's type from the manifest and encode it exactly.

## Natural-language answers

The Router's public `interpret` and `ask` methods are exposed directly:

```ts
const interpretation = await client.interpret("movies", "1990年代のSF映画を教えて");
const answer = await client.ask("movies", "1990年代のSF映画を教えて");

console.log(interpretation.operation, interpretation.parameters);
console.log(answer.status, answer.rows?.rows);
```

`Answer` rows use the same decoded `ApiValue` row shape as prepared queries. `ask` is read-only and
executes only the prepared operation selected by the Router; it never dispatches a mutation.

## Development

- `pnpm check` — format, lint, and type checks
- `pnpm test` — conformance tests against the shared GQL value vectors
- `pnpm build` — build the library with `vp pack`
