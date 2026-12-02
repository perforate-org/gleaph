# Parameter value domains are graph-scoped routing data

The general router's rule extractor cannot know a graph's own values (for example Japanese genre labels such as `ホラー映画`), and teaching it any one graph's vocabulary would put that graph's data into a shared model. So a prepared-operation parameter may declare a value domain per graph: a bounded list of canonical graph values with alias surfaces, owned by the graph tenant, stored by the Router, attached to the routing context and covered by its fingerprint. After rule extraction, the inference canister canonicalizes matched slots and fills a missing slot by the longest exact or prefix match of a value or alias, refusing ambiguous matches; only canonical values reach execution.

## Considered Options
- Add per-language or per-domain rules to the extractor: every new graph (cities, genes, products) becomes another rule.
- A Router-side entity lexicon of all values: thousands of values would exceed the routing context payload.

## Consequences
- Domains are hard-bounded (16 parameters, 64 values, 16 aliases, 128 bytes each, 8 KiB per graph); a parameter with a larger value set must not declare a domain and relies on a client-side picker, because a silently truncated domain would make extraction worse.
- Values are materialized from one shard's `DISTINCT` query, so a graph whose values differ per shard must declare its domain explicitly.
