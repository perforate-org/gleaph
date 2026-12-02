# General routing is a composite query with no quota and no tokenizer

Interpreting a question (`interpret`, `ask`) only selects a prepared operation and extracts slots from the caller-visible catalog; it mutates nothing, and the prepared execution that follows is a separately authorized update. So the Router's general route is a composite query forwarding to the inference canister's `route_general` query, and the per-caller inference quota and the HuggingFace tokenizer that existed only to price it were removed; a 16 KiB text cap (`MAX_GENERAL_TEXT_BYTES`) bounds the work.

## Considered Options
- Keep the route as an update with a token-priced quota: pays replicated-call cost and a 34 MB tokenizer asset for a pure read.
- Offer both a query route and a quota-metered update route: the query route bypasses the quota, so the quota stops being an abuse control.

## Consequences
- Routing answers are single-replica and uncertified; nothing may treat them as proof, and execution re-authorizes.
- Abuse protection for routing is infrastructure-level (ingress and replica limits); a quota returns only with a paid or consensus-verified routing tier.
