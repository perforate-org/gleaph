# A vector index keeps its search weights, and ALTER VECTOR INDEX changes them

Every weight a search over a vector index uses without a query `WEIGHT` lives on that index: the TEXT share of a hybrid search's score fusion (`hybrid_text_weight`, default 0.3, ADR 0153), `RERANK`'s weight and passages per hit (`rerank_weight` 0.5, `rerank_passages` 1 to 4, default 2, ADR 0157), and `EXPAND`'s page rank and adjacency weights (`expand_pagerank` 1.0, `expand_adjacent` 0.3, ADR 0156). `CREATE VECTOR INDEX … OPTIONS` may set them, and `ALTER VECTOR INDEX <name> SET OPTIONS { … }` changes them later; ALTER refuses every other option, since those fix what the index stores. A query's `WEIGHT` / `WEIGHTS` still overrides the index's values, and `FUSE BY RANK` keeps equal weights.

The best values depend on what the engine cannot see: the embedding model (the best dense share moved by 0.15 across three sets with one model) and the graph (the best `γ` was 0.2 on STaRK Prime and 5 on MAG). They are measured with the application's own questions by `gleaph search tune`, which writes them with ALTER, so they belong to the index those questions searched, and they change without re-ingesting anything.

`gleaph search tune` does not search once per candidate weight. The Router's `search_score_parts` runs a query's `SEARCH` once and returns what it sees before weighing anything: the vector window's distances, the TEXT window's BM25 scores, the `MaxSim` of up to four nearest passages of every vertex in either window, and, for `EXPAND TO`, each reached vertex's hit score, page rank and adjacency. The CLI ranks those parts with the functions the Router ranks queries with (`search_scoring` in the graph kernel), so every weight is tried offline and ranks as it would online, at one or two query calls per question. The parts name vertices the caller's grants may hide, so the call needs `MANAGE_CATALOG`, as ALTER does.

`gleaph search tune --file search.gql --labels labels.jsonl --id Doc.doc_id` takes the application's own statement (the question as `$q`, no `WEIGHT` / `WEIGHTS`, which `search_score_parts` refuses) and JSONL labels (`{"q": …, "relevant": [ids] | {id: grade}}`). It tunes in search order: the hybrid TEXT share (0.05 to 0.95), then `RERANK`'s weight (0 to 1) and passages; a statement with `EXPAND TO` tunes only `EXPAND`'s weights, since its parts come from a walk seeded with the current upstream weights. A stage adopts its best value only with at least 100 questions and when the mean held-out gain of 5-fold cross-validation has a 95% bootstrap interval (2,000 resamples) above zero; values within 0.002 of the best count as tied and the one nearest the current value wins. On `STaRK`, weights tuned on 5 to 20 questions lost to the defaults in 8 to 14% of draws. Without `--apply` the command reports; with it, it runs the `ALTER` with `tuned_questions` and `tuned_metric`, which only `ALTER` takes. The index records them with the time and its model image then; a hand-written `ALTER` clears the record, since its weights are no longer the tuned ones. `search_score_parts` and the vector index listing return the record, and `search tune` warns when the index's model image has changed since. The command reads the questions on `--jobs` connections at once (8 by default).

All five sit on the vector index, including the hybrid share: the vector index holds the model that decides it, and `RERANK` and `EXPAND` read their weights from it already, so one definition shows how its searches rank.

## Considered Options

- Engine constants with per-query `WEIGHT` only (the earlier choice for fusion and `RERANK`): every application would repeat its tuned values in every query, and a model change would not move them.
- The hybrid share on the TEXT index: a TEXT index can fuse with indexes of different models, and the share follows the model.
- Re-running the query once per weight combination: about forty calls per question for a coarse grid, and `rerank_passages` has no query syntax to vary.

## Consequences

- Re-declaring an index with the same shape converges whatever weights the statement gives, so replaying a migration after an ALTER neither conflicts nor resets the weights.
- Weights tuned for one model image go stale when the index's model changes; the tuning record names the image, so `search tune` says when to re-run it.
