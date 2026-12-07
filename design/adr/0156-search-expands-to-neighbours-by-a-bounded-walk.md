# SEARCH expands its hits to their neighbours by a page rank push with a budget

Retrieval over a graph often wants vertices the text does not describe: the papers a matching abstract cites, the people who own the documents a query finds. An ordinary `MATCH` after `SEARCH` reaches them, but it ranks nothing: every neighbour of every hit is a row, and a hub neighbour joined to many hits is no better than a stray one. `SEARCH` therefore takes an `EXPAND TO` stage after its provider:

```gql
MATCH (d:Document)
SEARCH d IN (VECTOR INDEX e FOR $q [, TEXT INDEX t FOR $text ...] LIMIT 20)
  EXPAND TO (p:Paper) [HOPS 1 | HOPS 2] LIMIT 10 [WEIGHTS { pagerank: 1.0, adjacent: 0.3 }]
  SCORE AS s
RETURN p, s
```

The searched binding `d` leaves scope; `p` binds each reached vertex of label `Paper` and `s` its expansion score. The rows are the best `LIMIT` reached vertices.

How it runs:

1. The Router ranks one window of the provider (vector, or hybrid fused per ADR 0153) and keeps its best `k` hits. Their scores are min-max scaled over those hits into `[0.05, 1]` (a distance is negated first), so every hit seeds.
2. Each live shard receives the hits it owns, best first. It seeds a personalized page rank (restart 0.15) with the first 20 hits weighted by score and approximates it by forward push (Andersen, Chung and Lang 2006): a vertex passes its residual mass to its neighbours, over every edge label and direction, while that residual exceeds `ε = 1e-5` times its degree. The edges one push reads are bounded by about `1 / (0.15 ε)` whatever the graph's size; a hard budget of 65,536 edges and a cap of 256 neighbours per vertex bound the rest. `HOPS n` stops vertices `n` edges from a seed from pushing; without it the threshold and the budget decide the reach. The shard returns at most 1,000 reached vertices of the target label (and its hits of that label), each with its hit score, its page rank estimate (settled mass plus the share one more push would settle) and whether it shares an edge with a seed, and whether the budget or the candidate cap cut the push.
3. The Router scores each reached vertex `hit score + γ·minmax(page rank) + β·[adjacent to a seed]`, ties by shard and id, keeps the best `LIMIT`, and seeds the rest of the plan with them as it seeds search hits. The result is marked truncated when a shard's push hit its budget or candidate cap.

`γ` and `β` are stored on the vector index (`OPTIONS { expand_pagerank: γ, expand_adjacent: β }`, defaults 1.0 and 0.3) and a query's `WEIGHTS` record overrides either.

The design follows an offline check on STaRK Prime (biomedical, 129 thousand nodes) and MAG (citations, 1.9 million nodes) (glev `experiments/graph_rag/stark-bounded.md`, test MRR, BM25 + bekko-a8m fused at 0.7 as the first stage, 20 seeds, fixed formula with the best γ and β per graph):

| | Prime | MAG | edges read per query (median, Prime / MAG) |
|---|---:|---:|---:|
| first stage alone | 21.29 | 38.39 | 0 |
| whole-graph page rank (20 iterations) | 22.44 | 44.81 | every edge, 20 times |
| push, ε 1e-5 | 22.52 | 44.73 | 24,435 / 25,032 |
| push, ε 1e-4 | 22.61 | 43.99 | 3,328 / 2,320 |

Push at `1e-5` matched whole-graph page rank on both graphs (and on Prime beat it with trained scorers), reading about the same number of edges on a graph fourteen times larger; `1e-4` was ten times cheaper but lost 0.8 to 2.8 MRR on MAG. The best `γ` was 0.2 on Prime and 5 on MAG, and weights learned on one graph hurt the other, so the weights belong to the index (its graph) rather than to the engine, with no learned model shipped.

## Considered Options
- An ordinary `MATCH` after `SEARCH` with a scoring function in `ORDER BY` (`graph_score(p)`): this is how Neo4j composes its `SEARCH` (Cypher 25) with traversal, but a function per row cannot see the other hits, and page rank is a property of the whole seed set. `EXPAND TO` keeps the walk next to the hits it starts from.
- Page rank iterated over the seeds' two-hop neighbourhood (the first implementation): as accurate as the whole graph, but two hops through hubs reached 62% of Prime's edges and about 40% of MAG's, so only an arbitrary edge budget kept it inside a query call. Push bounds the work by the threshold instead and spends it near the seeds.
- Whole-graph personalized page rank: needs every edge of the graph per query.
- A learned scorer over schema-free features (page rank, seed, hop counts, degree): +2.2 and +8.1 MRR on the graph it was trained on, but −1.6 to −2.4 on the other graph; a per-graph tuning command (`gleaph search tune`) is left for later.
- Always expanding (no clause): on Prime the walk lowered Hit@1 for some weights; the stage is opt-in.
- Global seeds and one normalization across shards: each shard would need the others' seeds and edges. For now each shard seeds its own best 20 hits and normalizes its own seed mass, and edges between shards are not walked.

## Consequences
- The push reads edges the caller may not be granted, so `EXPAND TO` requires whole-graph read access (authz fails closed for a scoped caller), like an unattributed read.
- The push here is sequential (first in, first out); the offline runs pushed every active vertex in synchronous rounds (at most 20 or 30). Both stop at the same threshold, so their estimates differ by less than the residual they leave.
- A hub's neighbours past the cap of 256 receive no mass; its degree still divides what it sends.
- `EXPAND TO` must lead the query (`MATCH (d:L) SEARCH ...`); after other operators it is rejected.
- One shard's push costs about 3.9 million instructions with `HOPS 1` and 69 million when it spends the whole edge budget (canbench `bench_search_expand_*`), within a query call's 5 billion.
