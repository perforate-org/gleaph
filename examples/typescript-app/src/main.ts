//! Browser-style entrypoint: authenticate with `@icp-sdk/auth` and run typed prepared
//! operations against the Gleaph Router. Type-checked by `pnpm typecheck`; the smoke test
//! (`scripts/smoke.mjs`) runs the same adapter against a mock client without a Router or a
//! browser.

import { Temporal } from "@js-temporal/polyfill";
import { AuthClient } from "@icp-sdk/auth/client";
import {
  GleaphMutationOutcomeUnknownError,
  GqlDecimal,
  GqlFloat128,
  formatMutationRequest,
} from "@gleaph/sdk";
import { createPreparedGleaphClient } from "../generated.ts";

// `AuthClient` persists a delegation in IndexedDB; the caller principal seen by the Router is
// `identity.getPrincipal()`. `signIn` opens the identity provider (Internet Identity / OpenID)
// in a popup; with a prior session it restores the stored delegation instead.
const authClient = new AuthClient();
const identity = authClient.isAuthenticated()
  ? await authClient.getIdentity()
  : await authClient.signIn();
console.log(identity.getPrincipal().toText());

// One generated factory: the returned `PreparedGleaphClient` carries the typed prepared
// operations and the full dynamic GQL surface on the same value.
const client = await createPreparedGleaphClient({
  canisterId: "rrkah-fqaaa-aaaaa-aaaaq-cai",
  host: "http://localhost:8000",
  identity,
  fetchRootKey: true,
});

// Prepared read with a caller-selected sort key. Rows carry real values: `user_id` is a bigint,
// `joined_on` a `Temporal.PlainDate`, and `rating` a `GqlFloat16` (or null).
const users = await client.findUsers({ term: "al" }, [{ key: "user_name", direction: "asc" }]);
for (const row of users.rows) {
  console.log(row.user_name, row.user_id, row.joined_on.toString(), row.rating?.toNumber());
}

// Prepared read returning exotic scalars: Int256, Decimal, Float128, and temporal values decode
// into their real JavaScript types without hand-written wire conversion.
const account = await client.userAccount({ user_id: 42n });
const profile = account.rows[0];
if (profile !== undefined) {
  console.log(profile.balance.toString());
  console.log(profile.amount.toFixed(2));
  console.log(profile.score?.toNumber());
  console.log(profile.joined_at.epochMilliseconds);
  console.log(profile.zoned_at.epochNanoseconds);
  console.log(profile.elapsed.total("minutes"));
  console.log(profile.owner.toText());
  console.log(profile.tags);
}

// Dynamic GQL for ad-hoc reads that are not prepared. Dynamic params auto-encode plain values
// through the SDK's inference (string → Text, bigint → Int64, ...), matching the prepared
// adapters; pass an explicit `ApiValue` literal only when inference would pick a different wire
// type — `user_id` is Uint64 in this graph, hence the `{ Uint64: 42n }` tag.
const dynamic = await client.gqlQuery({
  query: "MATCH (n:Person {user_id: $user_id}) RETURN n.name AS user_name",
  params: { user_id: { Uint64: 42n } },
});

// Idempotent mutation. The client runs it as the next request of its Router mutation session
// and returns that request; if the outcome is lost the call throws
// `GleaphMutationOutcomeUnknownError`, and passing its `request` back retries without running
// the mutation twice.
const newUser = {
  user_id: 43n,
  user_name: "ada",
  joined_on: new Temporal.PlainDate(2024, 1, 15),
  signup_fee: new GqlDecimal("12.50"),
  score: GqlFloat128.fromString("1.5"),
};
let created;
try {
  created = await client.createUser(newUser);
} catch (error) {
  if (!(error instanceof GleaphMutationOutcomeUnknownError)) throw error;
  created = await client.createUser(newUser, error.request);
}

// Dynamic mutation for ad-hoc writes that are not prepared; it runs under the same session.
const dynamicCreated = await client.gqlMutate({
  query: "MATCH (n:Person {user_id: $user_id}) SET n.name = $name",
  params: {
    user_id: { Uint64: 43n },
    name: "grace",
  },
});
console.log(`renamed under request ${formatMutationRequest(dynamicCreated.request)}`);
console.log(created.row_count, dynamic.rows.length, dynamicCreated.row_count);
