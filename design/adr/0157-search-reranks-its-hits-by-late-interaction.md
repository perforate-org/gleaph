# SEARCH reranks its hits by late interaction over stored token vectors

A dense vector compresses a passage into one point, so the hits of `SEARCH` are ordered by how close two summaries are, not by which passage answers the question's words. A model that reads the question and each candidate together orders them much better (a 9B judge raised MIRACL-ja nDCG@10 from 0.597 to 0.722), but one forward pass per candidate does not fit a query call's 5 billion instructions. Late interaction keeps the part of that benefit that fits: each passage's token vectors are computed once, at ingestion, and a query only compares its own token vectors with them (MaxSim, Khattab and Zaharia 2020). `SEARCH` therefore takes a `RERANK` stage after its provider:

```gql
MATCH (d:Document)
SEARCH d IN (VECTOR INDEX e FOR $q [, TEXT INDEX t FOR $q ...] LIMIT 50)
  RERANK FOR $q ON d.body [WEIGHT 0.5]
  [EXPAND TO (p:Paper) ...]
  SCORE AS s
RETURN d, s
```

The rows are the `LIMIT` hits, reordered by `s = (1 − β)·minmax(search score) + β·minmax(MaxSim)` over the window, ties keeping the search's order. `β` is `WEIGHT` (default 0.5). With `EXPAND TO`, the reordered hits seed the walk (ADR 0156). Oleaph accepts the same syntax and re-scores with its judge model; only the scorer differs.

## Storage

A vector index opts in at creation: `OPTIONS { model: 'bekko-embedding-v1-a8m', late_interaction: 'residual2_d64_c128', source: 'body' }` (a model is required, since its image produces the token vectors, and so is `source`, the text property the vectors are embedded from). Each passage row then carries a fixed-width tail after its vector in the vector canister (`LateFormat::tail_words`, 577 words): the passage's tokens projected by a trained 384 × 64 head and normalized, reduced to at most 128 vectors by Ward clustering, and stored ColBERTv2-style as one of 1,024 centroids plus a 2-bit residual per dimension (2.3 KB per passage). The verified vector core treats the tail as opaque payload, so clocks, conflicts, garbage collection and partition splits carry it unchanged; search reads only the vector prefix. The head, centroids and residual buckets ship in the embedding model image, so `gleaph embed text --late-interaction` (native glev-infer) and the inference canister encode and score with the same numbers. The vector sync wire changed (`VECTOR_WIRE_VERSION` 2).

## How it runs

1. The Router ranks one window of the provider, as `EXPAND TO` does (vector, or hybrid fused per ADR 0153), and keeps its best `LIMIT` hits.
2. The inference canister embeds the `RERANK FOR` text with the index's image and projects its tokens (`embed_text_late`, one forward pass).
3. The vector canister returns, for each hit, the tails of its 2 passages nearest to the search's query vector (`vector_late_tails`).
4. The inference canister scores each tail by MaxSim (`late_scores`); a hit takes its best passage, and a hit without tails the window's lowest score.
5. The Router mixes and reorders, then seeds the rest of the plan with the hits, best first.

Scoring is the inference canister's part of the cost: about 98M instructions for 100 passages (a `LIMIT 50` window) and 0.39B for the 400-passage cap, with 16 query tokens (glev canbench `bench_late_*`), plus the `RERANK FOR` text's forward pass (about 120M).

`RERANK` must lead the query. It runs one round, so when authorization drops hits the rows can fall short of `LIMIT` (the result is then marked truncated). At most 400 passages are read per query (`LIMIT` ≤ 200 with 2 passages), which keeps each reply under 1 MB.

## Evidence

Offline, on held-out MIRACL-ja, MIRACL-fr and MLDR-en pages, with the hybrid fusion of ADR 0153 as the first stage (glev `experiments/decision_rag/results-2026-12-06.md`):

| nDCG@10 | ja | fr | MLDR-en |
|---|---:|---:|---:|
| fused first stage | 0.594 | 0.504 | 0.830 |
| RERANK, β 0.5, 2 nearest passages, 2-bit, 128 vectors | ≈0.66 | ≈0.55 | 0.862 |
| 9B judge over the same 50 (Oleaph's scorer) | 0.722 | 0.508 | 0.782 |

- The head was trained on MIRACL train in 16 languages; it also helped languages left out of training (ja 0.676 and fr 0.543 when trained without them).
- Scoring every passage of a long page lost to the first stage on MLDR (β 0.5: −0.056); its 2 dense-nearest passages gained +0.033.
- 2-bit residuals matched int8 within 0.003; 1-bit lost 0.015 on fr; capping at 128 vectors cost 0.012 on ja and at 64 cost 0.035.
- The Rust codec matches the Python run exactly (glev `late_fixture` test: every centroid id and bucket, MaxSim within 1e-4).

## Considered Options
- A small model over the hits' vectors only (set transformer, 27M instructions): it learned the fusion back and stayed at the dense score (ja 0.615).
- A cross-encoder over each hit: 2.7 to 5.3B instructions for 8 to 10 hits even for a tiny one.
- Token vectors in the graph canister as a vertex property: they would be read per row by the executor and travel with every vertex move; beside the passage vectors they are read only by `RERANK`.
- Uncompressed int8 tails (9.6 KB per passage at 154 tokens) or no cap: four times the storage for at most 0.003.

## Consequences
- `ON d.body` must name the index's `source`; another property is an error, since the token vectors could only score the text they were encoded from. The source is declared, not observed: `gleaph embed text` reads whatever field it is given.
- The weight default and the 2 passages are engine constants for now; a query's `WEIGHT` overrides the weight. Per-index defaults (like `expand_pagerank`) can follow once a graph needs another.
- When the `RERANK FOR` text equals the `SEARCH FOR` text, one `embed_text_late` call returns both the search vector and the projected tokens, so the query is embedded once; a different `RERANK FOR` text costs a second pass (about 120M instructions).
- Ingestion of a late-interaction index requires the tails (`late`), and an index without the option refuses them.
