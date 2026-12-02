# Verus owns implementation proofs; Lean keeps models; Creusot is not adopted

Hand-transcribed Lean models drifted silently from the Rust they described, and the repository's risk sits in `unsafe` stable-memory code and async canister handlers, so implementation-level proofs are written in Verus on the shipped code (preferably as a verified leaf crate that production calls), Lean keeps abstract models and hard inductive proofs, and Quint keeps bounded, non-normative protocol models. Each property has one owner: a property proved in one tool is not proved again in another.

## Considered Options
- Lean fixtures only: keeps the drift and leaves unsafe code and handlers unverified.
- Creusot: rejects unsafe and async code, which is exactly the risk surface, and adds a second heavy toolchain.
- Creusot and Verus together: two toolchains and two specification languages for one layer.
- Verus alone, retiring Lean: loses kernel-checked, solver-independent evidence and forces induction-heavy proofs into Z3.

## Consequences
- The shared IC proof asset, `verus-ic`, is an independent project with no Gleaph types, consumed as a git dependency pinned to an immutable tag; the registry's 14-day publish-age rule cannot apply to a git revision until it is published.
- A proof result states its scope (proved, trusted and tested, or assumed), and a proved clause comes with a mutant the verifier rejects, so a vacuous spec shows up.
- If Verus cannot discharge a required boundary after a documented attempt, that one property may be retried in Creusot; adopting Creusot generally needs a new decision.
