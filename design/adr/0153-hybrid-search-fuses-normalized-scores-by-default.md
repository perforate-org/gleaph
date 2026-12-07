# Hybrid SEARCH fuses normalized scores by default, 0.7 vector to 0.3 TEXT

A query that wants documents both near an embedding and relevant to words needs one ranking from two indexes whose scores share no scale: a vector distance depends on the metric, a BM25 sum is unbounded and moves with the corpus and the query length. `SEARCH` therefore takes a `TEXT INDEX` beside its `VECTOR INDEX` (`SEARCH d IN (VECTOR INDEX e FOR $vec, TEXT INDEX t FOR $q [WEIGHT w] [FUSE BY (SCORE | RANK)] LIMIT k) SCORE AS s`), the Router asks each index for its best `n = max(k, 20)` documents, and fuses the two lists (`crates/router/src/rank_fusion.rs`). By default each list's scores are min-max normalized over its window (best 1, worst 0; a vector hit scores its negated distance, so every metric works) and the fused score is `0.7 × vector + 0.3 × TEXT`, a document missing from one window earning 0 there. `FUSE BY RANK` fuses positions instead by reciprocal rank fusion (`w / (60 + r)` per list, equal weights by default). A `WEIGHT` replaces its index's default under either fusion. The fused candidates seed the plan exactly as vector hits do, so grants, policies and graph filters run as plan ops and the Router doubles `n` while fewer than `k` rows survive (ADR 0078); `SEARCH ... WHERE` candidates are ranked by both indexes (the vector allowlist and TEXT `search_candidates`). A hybrid search binds `SCORE AS`, the fused score, whatever the vector metric.

With bekko-embedding-v1-a8m (ADR 0148) the dense index is much stronger than BM25 on the sets we measured, and equal-weight RRF fell below dense alone. Tuned on the judged queries not used for testing and scored on 100 held-out ones (glev `experiments/decision_rag/fusion.py` and `results-2026-12-06.md`), nDCG@10:

| | BM25 | dense | equal RRF | best weighted RRF | best score sum (dense share) | score sum 0.7 |
|---|---:|---:|---:|---:|---:|---:|
| MIRACL-ja | 0.338 | 0.597 | 0.523 | 0.597 (BM25 0) | 0.604 (0.8) | 0.594 |
| MIRACL-fr | 0.246 | 0.494 | 0.427 | 0.504 (BM25 0.1) | 0.505 (0.8) | 0.504 |
| MLDR-en | 0.758 | 0.802 | 0.809 | 0.812 (BM25 0.5) | 0.828 (0.65) | 0.830 |

A dense share of 0.65 to 0.8 was best on every set and 0.7 is within 0.01 of the best on each; equal RRF was never best (0.07 to 0.08 below on MIRACL). This matches the literature: a convex combination of normalized scores beats RRF in and out of domain and needs few labels to tune (Bruch, Gai and Ingber, TOIS 2023).

## Considered Options
- Equal-weight RRF as the default (the previous decision): with e5-small it beat both indexes on five of six English BEIR sets (mean nDCG@10 0.465 against BM25 0.420 and dense 0.450), but with a strong dense model it sits 0.07 to 0.08 below dense alone on MIRACL. It stays available as `FUSE BY RANK`.
- Weighted RRF with a BM25 weight of 0.3 as the default: the best BM25 weight ranged from 0 to 0.5 across the sets and its best was at or below the score sum's on each; rank fusion also discards how far apart two hits are.
- z-score normalization: needs a mean and spread over a window of 20 to a few hundred hits, which a few outliers move; min-max needs only the ends and is what we measured.
- A default weight per language fixed in the engine: the measured optimum moved by 0.15 between sets with one model, too little data to fix per-language defaults. The vector index carries its own TEXT share instead, tuned on the application's questions (ADR 0159).
- A function in `ORDER BY` (`hybrid_score(d.body, $q, e, $vec)`), like `text_score`: retrieval of a top-k from two indexes is what `SEARCH` already means, and the function form has no place for `SEARCH ... WHERE` or the vector index's name.
- Fusing only each index's top `k`: a document ranked 1st by one index and 11th by the other is lost for `LIMIT 10`. Floors of 10, 20, 50 and 100 gave mean nDCG@10 0.463, 0.465, 0.464 and 0.465 on six English BEIR sets, so the floor is 20: a fifth of the work of 100 for the same quality.
- Leaving fusion to the application: two round trips, and graph filters and grants could not deepen a fused list.

## Consequences
- The fused ranking is over each index's window, so a deeper round can reorder documents: a document's second-list rank or score may have been outside the earlier window, and min-max normalization moves with the window's ends.
- The default weight 0.7 was measured with bekko-embedding-v1-a8m; another embedding model may want another weight, which the index's `hybrid_text_weight` or a query's `WEIGHT` sets (ADR 0159).
- TEXT keys are local vertex ids of the single live shard, so a hybrid search, like `text_score`, fails on a graph with more than one live shard.
- Fusion quality is measured with `concorde-eval --trec` and `crates/eval/scripts/hybrid_eval.py` in concorde and with `fusion.py` in glev.
