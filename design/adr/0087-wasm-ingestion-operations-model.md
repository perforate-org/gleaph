# Artifacts are pushed by an operator tool and approved by hash

The artifact catalog needs a production upload path, and moving hundreds of chunk calls per artifact cannot ride on governance votes. Bytes are pushed by a dedicated platform binary, `gleaph-operator`, through the shared ingestion library `gleaph-artifact-api` (chunking, hashing, publish, upload, status, activate, idempotent resume), and governance approves only the trust-critical acts: declaring hashes in a release and activating it. Catalog integrity does not depend on who uploaded the bytes, so governance can move from one principal to a committee to an SNS by swapping the durable authority record and, for the SNS stage, widening the single upload check to "authority or registered publisher".

## Considered Options
- Admin commands in the developer `gleaph` CLI: rejected, consumer tooling would carry governance key material; the CLI only seeds a local network through the same library.
- Dedicated chunk-store canisters: rejected until stable-memory growth or parallel uploads demand them.
- Pulling from an external archive over HTTPS outcalls: deferred; it adds install-time failure modes and trust roots without removing the push.
- Native SNS `UpgradeSnsControlledCanister` proposals: rejected, they upgrade one canister at a time and allow mixed releases.
