# SEARCH expands its hits to their neighbours by a bounded page rank walk

Retrieval over a graph often wants vertices the text does not describe: the papers a matching abstract cites, the people who own the documents a query finds. An ordinary `MATCH` after `SEARCH` reaches them, but it ranks nothing: every neighbour of every hit is a row, and a hub neighbour joined to many hits is no better than a stray one. `SEARCH` therefore takes an `EXPAND TO` stage after its provider:

```gql
MATCH (d:Document)
SEARCH d IN (VECTOR INDEX e FOR $q [, TEXT INDEX t FOR $text ...] LIMIT 20)
  EXPAND TO (p:Paper) HOPS 2 LIMIT 10 [WEIGHTS { pagerank: 1.0, adjacent: 0.3 }]
  SCORE AS s
RETURN p, s
```

The searched binding `d` leaves scope; `p` binds each reached vertex of label `Paper` and `s` its expansion score. The rows are the best `LIMIT` reached vertices.

How it runs (`crates/router/src/gql_search.rs`, `crates/graph-kernel/src/search_expand.rs`, `crates/graph/src/facade/store/search_expand.rs`):

1. The Router ranks one window of the provider (vector, or hybrid fused per ADR 0153) and keeps its best `k` hits. Their scores are min-max scaled over those hits into `[0.05, 1]` (a distance is negated first), so every hit seeds.
2. Each live shard receives the hits it owns, best first (`search_expand_query`, Router-only). It seeds a personalized page rank with the first 20 hits weighted by score, reads the seeds' neighbours over every edge label and direction, and for `HOPS 2` the first hop's vertices in order of the mass the seeds send them. A vertex contributes at most 256 neighbours, and one walk reads at most 32,768 edges; vertices it reached but did not expand are read only for their degree. Five iterations with restart 0.15 run over the walked edges. The shard returns at most 1,000 reached vertices of the target label (and its hits of that label), each with its hit score, page rank mass and whether it shares an edge with a seed, and whether a bound cut the walk.
3. The Router scores each reached vertex `hit score + γ·minmax(page rank) + β·[adjacent to a seed]`, ties by shard and id, keeps the best `LIMIT`, and seeds the rest of the plan with them as it seeds search hits. The result is marked truncated when a shard's walk hit its edge budget or candidate cap.

`γ` and `β` are stored on the vector index (`OPTIONS { expand_pagerank: γ, expand_adjacent: β }`, defaults 1.0 and 0.3) and a query's `WEIGHTS` record overrides either.

The design follows an offline check on STaRK Prime and MAG (glev `experiments/graph_rag/stark-bounded.md`, test MRR, BM25 + bekko-a8m fused at 0.7 as the first stage, 20 seeds):

| | Prime | MAG |
|---|---:|---:|
| first stage alone | 21.29 | 38.39 |
| whole-graph page rank (20 iterations), score + γ·PR + β·adjacent | 22.44 (γ 0.2, β 0.3) | 44.81 (γ 5, β 0.5) |
| 2-hop page rank, 5 iterations, same formula | 22.42 | 44.90 |
| the same, with weights learned on the other graph | 18.86 | 44.73 |

Restricting the walk to two hops and five iterations lost nothing measurable (within 0.1 MRR), and the fixed formula beat the first stage on both graphs (+1.1 and +6.5, both significant). The best `γ` differed 25 times between the graphs, and weights learned on one graph hurt the other, so the weights belong to the index (its graph) rather than to the engine, with no learned model shipped. Two hops through hubs still touched 62% (Prime) to about 80% (MAG) of all edges, which no query call can read; hence the per-vertex cap and the edge budget.

## Considered Options
- An ordinary `MATCH` after `SEARCH` with a scoring function in `ORDER BY` (`graph_score(p)`): this is how Neo4j composes its `SEARCH` (Cypher 25) with traversal, but a function per row cannot see the other hits, and page rank is a property of the whole seed set. `EXPAND TO` keeps the walk next to the hits it starts from.
- Whole-graph personalized page rank: matched the bounded walk offline and needs every edge of the graph per query.
- A learned scorer over schema-free features (page rank, seed, hop counts, degree): +2.2 and +8.1 MRR on the graph it was trained on, but −1.6 to −2.4 on the other graph; a per-graph tuning command (`gleaph search tune`) is left for later.
- Always expanding (no clause): on Prime the walk lowered Hit@1 for some weights; the stage is opt-in.
- Global seeds and one normalization across shards: each shard would need the others' seeds and edges. For now each shard seeds its own best 20 hits and normalizes its own seed mass, and edges between shards are not walked.

## Consequences
- The walk reads edges the caller may not be granted, so `EXPAND TO` requires whole-graph read access (authz fails closed for a scoped caller), like an unattributed read.
- The per-vertex cap and the edge budget were not part of the offline check; on a graph whose hubs exceed 256 neighbours the walk sees part of them, and the result says so through `truncated` only when the budget, not the cap, cut it.
- Edges between two vertices that were reached but not expanded are not known to the walk, so mass on them is lost; with `HOPS 2` that is the third hop.
- `EXPAND TO` must lead the query (`MATCH (d:L) SEARCH ...`); after other operators it is rejected.
- One shard's walk costs about 3.9 million instructions for one hop and 45 million for two hops that use the whole edge budget (canbench `bench_search_expand_*`), within a query call's 5 billion.
