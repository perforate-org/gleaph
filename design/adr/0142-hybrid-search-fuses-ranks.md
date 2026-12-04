# Hybrid SEARCH fuses the vector and TEXT rankings by reciprocal rank fusion

A query that wants documents both near an embedding and relevant to words needs one ranking from two indexes whose scores share no scale: a cosine similarity is bounded, a BM25 sum is not and moves with the corpus and the query length. `SEARCH` therefore takes a `TEXT INDEX` beside its `VECTOR INDEX` (`SEARCH d IN (VECTOR INDEX e FOR $vec, TEXT INDEX t FOR $q LIMIT k) SCORE AS s`), the Router asks each index for its best `n = max(k, 20)` documents, and fuses the two lists by reciprocal rank fusion: a document at rank `r` earns `w / (60 + r)` from each list that holds it, where `w` is that index's `WEIGHT` (default 1), and the fused list ranks by that sum, then by element key (`crates/router/src/rank_fusion.rs`). The fused candidates seed the plan exactly as vector hits do, so grants, policies and graph filters run as plan ops and the Router doubles `n` while fewer than `k` rows survive (ADR 0078); `SEARCH ... WHERE` candidates are ranked by both indexes (the vector allowlist and TEXT `search_candidates`). The output is the fused score, so a hybrid search binds `SCORE AS` whatever the vector metric.

## Considered Options
- A function in `ORDER BY` (`hybrid_score(d.body, $q, e, $vec)`), like `text_score`: retrieval of a top-k from two indexes is what `SEARCH` already means, and the function form has no place for `SEARCH ... WHERE` or the vector index's name.
- A weighted sum of normalized scores (min-max or z-score, as OpenSearch's normalization processor): it needs a weight that depends on the dataset and score distributions that shift between queries; it can be added later as an option if measurements show RRF losing.
- Fusing only each index's top `k`: a document ranked 1st by one index and 11th by the other is lost for `LIMIT 10`. Measured floors of 10, 20, 50 and 100 gave mean nDCG@10 0.463, 0.465, 0.464 and 0.465 on six English BEIR sets, so the floor is 20: a fifth of the work of 100 for the same quality.
- Unequal default weights: with e5-small as the dense model, equal RRF beat both indexes on five of six English BEIR sets (mean nDCG@10 0.465 against BM25 0.420 and dense 0.450), while on quora and MIRACL ja/ko/fi the dense index was far stronger and a BM25 weight of 0.3 recovered 0.04 to 0.09. No one weight wins everywhere, so the default is equal and `WEIGHT` is per query.
- Leaving fusion to the application: two round trips, and graph filters and grants could not deepen a fused list.

## Consequences
- The fused ranking is RRF over each index's window, so a deeper round can reorder documents whose second-list rank was outside the earlier window.
- TEXT keys are local vertex ids of the single live shard, so a hybrid search, like `text_score`, fails on a graph with more than one live shard.
- Quality measured with `concorde-eval --trec` and `crates/eval/scripts/hybrid_eval.py` in concorde.
