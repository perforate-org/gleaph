# AI Agent Instructions

When a repository's documentation and its existing code disagree, follow the conventions used in the existing code, and in your final reply point out each inconsistency you found between the documentation and the code.

## Error Handling

When a failure recurs, stop speculative retries. Inspect diagnostics, owning code, and
dependency versions; choose the smallest evidence-backed fix that preserves the contract.
A failure that recurs inside the same layer means that layer's contract is wrong or duplicated:
unify before patching. "Smallest" means smallest at the owning layer, not smallest diff.
Research external sources only when relevant external facts cannot be established locally.
If blocked, report the missing evidence rather than keep guessing.

## Skills

Additional project-specific guidance is stored under:

`.agents/skills/`

When working on architecture, design documents, tests, benchmarks,
or major refactors, inspect relevant skills before proceeding.

Consult `.agents/skills/INDEX.md` before major changes.

One skill comes from outside this repository: `domain-modeling` from
[mattpocock/skills](https://github.com/mattpocock/skills), for ADRs and the glossary (see Design
Documents). Install or update it with the `skills` CLI before writing either.

## Repository Integrity

Preserve encapsulation, separation of concerns, invariants, consistency, and fitness for purpose.

## Pre-production Simplicity

Gleaph is pre-production: keep one canonical current layout and contract, require fresh state or
reinstall when that layout changes, and delete superseded paths. Do not add backward-compatibility
branches, migrations, legacy decoders, rebuild cursors, fallbacks, or obsolete pre-launch commentary
unless the user explicitly requires compatibility with deployed production data.

Prefer concrete boundary language such as data ownership, invariant enforcement, API surface, dependency direction, execution flow, and source of truth. Avoid vague umbrella terms when a more testable boundary can be named.

Before introducing a new module, abstraction, data structure, dependency, or boundary split, check whether an existing concept already owns the data, invariant, API surface, or execution flow.

Prefer a single source of truth over duplicated knowledge.

Do not place the same domain rule, schema, metadata definition, storage invariant, or boundary contract in multiple locations.

**DRY is a structural rule here, not a style preference.** Two implementations of one rule do not merely
duplicate code: they drift, and the drift is what produces the bugs this repository keeps fixing. When two
places encode the same fact, unify them before changing either, and say which places you found.

- **Derive, do not re-derive.** A number, length or address that one function computes and another recomputes
  will eventually disagree. Give it one owner (a derivation function, a type, a view method) and make every
  other site call it. A stored field that duplicates a derivable value must be replaced by the derivation, not
  read as a second opinion.
- **Model the difference, not the copies.** When two paths differ in exactly one dimension, put that dimension
  in a type (`enum Store { LeafSlots, Run, ValueBytes }`) and write the logic once against it, instead of
  writing the logic twice and keeping the two copies in step by review.
- **Ordering rules are rules.** "Write the payload before the pointer that names it", "publish the descriptor
  before retiring what it replaced", "reserve a set and return it if the operation does not commit" are each
  one rule: they belong to one function or one RAII value, never to a comment repeated at every call site.
- **Symmetry is a test.** If a structure is written one way and read another, the two must be the same
  implementation. A reader and a writer that merely "agree today" are a defect waiting for the next edit.
- **Repeated rollback is a type.** A LIFO release loop copied to each failure point is a rule with several
  homes; a reservation value that releases on drop (`OwnedValueRoot`, `LtbBlockReservation`) is the rule with
  one.

**Behaviour is specified by types.** A `bool` or a string that selects behaviour is a rule the compiler
cannot see; the same rule as a type is checked at every call site.

- **A choice is an enum.** Two or more behaviours selected by a `bool` flag, a string tag or a magic integer
  become an enum, and the code that branches on it matches exhaustively - no wildcard arm in a match that
  carries a contract. `bool` is for a value that is a truth value; `String`/`&str` is for text.
- **A constrained value is a newtype.** An identifier, index, offset, length, unit or validated string gets
  its own type whose constructor establishes the constraint; raw integers and strings do not travel past the
  point that checked them.
- **Parse once, at the boundary.** Wire, Candid and GQL-text input is converted to the domain type where it
  enters; inside the boundary, functions take the type, not the text it was parsed from.
- **A state-dependent operation takes the state as a type.** When an operation is legal only after another
  (reserved before committed, validated before published), encode the sequence as typestate or as a value
  only the earlier step can produce, instead of a run-time flag check.

**Encapsulation is enforced, not assumed.** A type that carries an invariant keeps its fields private and is
built only through functions that establish the invariant; nothing outside the owning module can put it in a
state the owner did not choose.

- Default to private, then `pub(crate)`; `pub` is for what another crate actually calls.
- Plain-data wire types (the `*-api` and `*-wire` crates) have public fields by design: they carry no
  invariant, and the domain type they convert into does.
- Dependency direction is part of the boundary. A crate that must stay free of a dependency states that in
  [scripts/check-dependency-direction.sh](scripts/check-dependency-direction.sh), not only in prose.

**Paired operations are scoped by a value.** Anything acquired and released - a reservation, a lock, a
thread-local injection, an in-flight marker - is a guard that releases on drop, or a function that takes a
closure and releases when it returns. Guard types are `#[must_use]`, are never passed to `mem::forget`, and
are not held across an `await` unless the type is designed for it.

### Mechanical enforcement

The lint levels in `[workspace.lints]` ([Cargo.toml](Cargo.toml)) and the thresholds in
[clippy.toml](clippy.toml) are the single definition of what is machine-enforced; do not restate lint names
here or in skills. Every workspace member inherits them with `[lints] workspace = true`.

- Silence a lint at the narrowest item, with `#[expect(<lint>, reason = "...")]`, never `#[allow]`.
  `expect` reports when the suppression is no longer needed, so a fixed site drops its own exemption.
- A crate not yet clean of a lint names it in the `#![expect(..., reason = "existing violations; ...")]`
  ratchet at its root (under `cfg_attr(test)`, `cfg_attr(not(test))` or `cfg_attr(target_family = "wasm")`
  when only that build raises it). Remove a lint from the ratchet as soon as the crate is clean of it (the
  expectation then reports itself unfulfilled), and never add one: new code meets every rule.
- Lints do not see duplicated knowledge, a string that should be an enum, or a public field that should be
  private on a type with an invariant. Those stay review items under the rules above.

When a failure traces into a shared layer, fix the layer's contract rather than the site:

- Name the invariant the layer violates and the function that owns it.
- Search for the same logic at other sites (symmetric paths, fast paths, commit/publish pairs). If more
  than one path owns the behavior, unify them first — delete the duplicates, then fix the surviving
  path — and report the sites found.
- A repeated symptom inside the same layer is the signal to unify before patching. A fix that copies
  an invariant into a second place is a defect even when it makes the failing test pass.

Use the `architecture-integrity` skill for structural changes, boundary changes, new dependencies, new modules, or large refactors.

Use the `gleaph-architecture` skill for changes that affect Gleaph-specific boundaries, including Router, Graph, Property Index, Vector Index, Edge Value, Property Store, GQL extensions, or ICP integration.

Use the `code-quality` skill during both implementation and review when a change grows functions,
APIs, modules, helpers, flags, parameters, or abstractions. Keep responsibilities cohesive, avoid
invalid public states and excessive argument lists, remove superseded paths, and reject accidental
complexity or code growth that is disproportionate to the behavior delivered.

Use [implementation-integrity](.agents/skills/implementation-integrity/SKILL.md#when-to-use) when
implementing persisted-state, write-atomicity, schema/enum-variant, or ownership/API-boundary
changes, or fixing concrete implementation review findings.

## Design Documents

The code is the single source of truth for what Gleaph does. `design/` holds only what the code cannot
say: why a decision was made, the language we use, and dated records.

Use the [`domain-modeling`](https://github.com/mattpocock/skills/tree/main/skills/engineering/domain-modeling)
skill (mattpocock/skills) whenever you write or change an ADR or the glossary. In this repository ADRs
live in `design/adr/` and the glossary is `design/glossary.md`.

- An ADR records why one decision was made: hard to reverse, surprising without context, and chosen over
  real alternatives. It is a title and a few sentences, with Considered Options or Consequences only when
  they help. It carries no status, dates, progress or implementation detail; the code and git history
  hold those.
- When the code moves on from an ADR, write a new ADR for the new decision (its Considered Options name
  the dropped approach) and delete the old one. Delete an ADR that no longer meets the bar. Git keeps
  both.
- Cite an ADR from code only where the comment relies on its reason. When an ADR is deleted, remove its
  citations and keep, as a one-line comment, any reason the code still needs.
- The other documents (`architecture/`, `gql/`, `execution/`, `storage/`, `index/`, `security/` and the
  rest) keep only what a reader cannot get from the code: the why, constraints from outside the code,
  invariants that span components, and user-facing semantics. No type or field lists, layouts, API
  inventories, status or progress. Where one disagrees with the code, the code wins: fix or delete the
  wrong part in the same patch that makes it wrong, and delete a document once nothing is left in it.
- Records (`investigations/`, `implementation-gaps.md`) are dated accounts of what was measured, tried or
  found missing. Keep one only while it bears on the current code: delete a gap once it is resolved and a
  record once the code it describes is gone. Do not rewrite a kept record to match later code; add a new
  one instead. Measurements and reproductions that have to run belong beside the code they measure.
- Code must not read from `design/` at build or test time.

Use the `adr-review` skill to vet a major architectural change before making it, especially storage
layout, persistence format, query semantics, canister boundaries, indexing strategy, migration strategy,
or public API changes.

## Date Accuracy in Documents

Use [document-date-accuracy](.agents/skills/document-date-accuracy/SKILL.md#when-to-use) when adding,
changing, or verifying calendar dates, deadlines, or time-dependent release/update claims.
A document's type or incidental words such as `current` and `next` are not triggers.

## Views and Their Tests

A view (a borrowed struct that owns one operation family) carries the contract for everything
it exposes, so it needs tests for each entry, not only indirect coverage through the graph:

- **Growth and shrink**: make room, release, fold, rebuild, compact.
- **Promotion and demotion**: the transitions between storage classes, including the descriptor a transition
  publishes and the state it leaves behind.
- **Coexistence**: more than one bucket on a vertex, more than one vertex in a leaf, mixed residencies
  (tree beside slab, tiny beside slab) - the neighbour cases are where measurement errors hide.
- **Contract edges**: an entry that hands back a refreshed descriptor, an entry that answers `None` for a
  vertex without a leaf, an entry that is a no-op for a residency it does not own.

When a view entry has no direct test, say so in the change that adds the entry, and say what covers the
behaviour instead. A view that grows an entry without a test is the same defect as a duplicated invariant.

## Test-First Contract

Tests are first-class architectural boundaries.

They must preserve the intended domain behavior and cover high-risk areas with sufficient precision.

When behavior changes intentionally, tests may be updated to reflect the new contract. When coverage is insufficient, add tests proactively.

Do not weaken tests merely to make an implementation pass.

Use the `test-contract` skill before modifying domain behavior, storage behavior, query planning, parser behavior, serialization, indexing, or public APIs.

## Benchmark Discipline

For performance-sensitive code, consider adding or updating benchmarks.

Benchmark regressions should be investigated and fixed unless they are justified by a necessary semantic, safety, or architectural change.

Use the `benchmark` skill when modifying traversal, storage layout, indexing, parsing, planning, serialization, or canister-facing execution paths.

## Validation

After meaningful code changes, run formatting, affected tests, and relevant benchmarks.
Before Rust implementation checks or assigned Rust/PocketIC/canbench validation, read
[rust-workflow](.agents/skills/rust-workflow/SKILL.md). It is the source of truth for command
selection, execution budgets, direct-command fallbacks, independent-validation restrictions,
and completion evidence.

For test placement and fixture cost, use
[cost-aware-validation](.agents/skills/cost-aware-validation/SKILL.md); it does not define a
separate execution sequence.

## GQL front end (perforate-org/leaph)

The GQL parser, values, planner, keywords and extension macros (`leaph-gql`, `leaph-gql-value`,
`leaph-gql-planner`, `leaph-gql-keywords`, `leaph-gql-macros`) live in
[perforate-org/leaph](https://github.com/perforate-org/leaph), shared with Oleaph, and are pinned by
git revision in `Cargo.toml`. Change them there first, then move the pin here. They stay free of
ICP-, canister- and storage-specific implementation; project-specific behaviour belongs in the
planning, execution, integration or extension layers Gleaph owns (`gleaph-gql-ic`,
`gleaph-gql-integration`, `gleaph-gql-params`, the Graph executor).

## Internet Computer

When a change depends on ICP-specific APIs, configuration, lifecycle, or persistence behavior,
consult the relevant official ICP skill. Use the index only when needed to find that skill:
https://skills.internetcomputer.org/.well-known/skills/index.json

Fetch only the task-relevant skill content:
https://skills.internetcomputer.org/.well-known/skills/{name}/SKILL.md

Check guidance against the repository's dependency versions. Resolve missing or conflicting
guidance using the official specification or API documentation for the relevant version.
