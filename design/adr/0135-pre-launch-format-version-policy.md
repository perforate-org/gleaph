# Before launch, every format and contract has one version: 1

Gleaph has no deployment and no production data, so durable formats and cross-canister contracts (stable headers, record schema bytes, Candid envelopes, `WIRE_VERSION`, codec versions) all stay at version 1: a pre-launch change replaces the current shape and requires a fresh install, with no reader, migration, optional field or fallback for superseded bytes. The version fields and single-variant envelopes are kept so that, after launch, a change can bump the version and ship the migration the release claims. So that the post-launch bump knows what it must carry, every stable region records in the typed stable-layout registry (`StableMemoryRegion::compat`, `ProductionCompat`) whether its bytes must decode across a production upgrade (`VersionedSurvivor`), are rebuilt from other stable state (`Rebuildable`), are replaced by a documented regeneration procedure (`RegenerateByContract`), or back nothing (`Reserved`); this is separate from whether the region is canonical or derived, because some canonical regions, such as retention-bounded journals, need not survive. Upgrade arguments are a separate type from init arguments (`RouterUpgradeArgs`): an empty upgrade argument keeps the durable configuration, and init-only authority such as bootstrap principals is never replayed on upgrade. A full production migration protocol (a fixed per-canister core header recording the layout epoch, bounded resumable migrations, upgrade preflight and N-1 upgrade fixtures in CI) was designed and not built; it belongs to the launch work.

## Considered Options
- Keep the accumulated pre-launch numbers and add migrations: readers for state that never existed in any deployment.
- Remove version fields entirely: no room to evolve formats after launch.

## Consequences
- Monotone revision counters and data-model discriminants (`ServiceConfig.version`, `index_version`, `registry_version`, `model_version`, `policy_version`, mutation stamps) are not format versions and are never reset.
- User-facing schema migrations (`migration-api`, Router schema migration) are product features, not format compatibility.
