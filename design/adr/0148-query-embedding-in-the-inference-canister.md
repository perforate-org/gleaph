# A vector index names its embedding model, and the inference canister embeds query text with it

`CREATE VECTOR INDEX ... OPTIONS { model: 'bekko-embedding-v1-a8m', ... }` fixes the model an index's vectors come from, and `SEARCH ... FOR $q` with a string `$q` has the deployment's inference canister (ADR 0111) embed it with that model inside the same composite query; there is no `embed()` function. Documents are still embedded off-chain, by the SDK's `EmbeddingProvider` boundary running the same glev-infer INT8 implementation, because a 256-token document costs about 5B instructions and a 512-token one exceeds the 40B update limit. Two vectors are comparable only when they come from the same model, so the index, not each caller, is where the model is recorded.

The model is bekko-embedding-v1-a8m (MIT, ModernBERT, 4 layers, 384 dimensions, no prompts). A composite query has one 5B instruction budget for its whole call graph, which the embedding shares with the vector and graph reads. At about 11M instructions per token, a 32-token query costs about 0.36B and a short Japanese one about 0.12B. Query text is capped at 2 KiB and 128 tokens. On nine retrieval sets its dense nDCG@10 averages 0.572 (e5-small 0.562, bekko-a25m 0.596), and INT8 loses at most 0.0024 nDCG against FP32 on the four sets checked. The weights are not in the wasm: controllers upload a glev `GLEVEMB1` image (tokenizer and INT8 pack, about 140 MB) to the inference canister's stable memory, and the canister decodes it once in `post_upgrade` or after the upload.

## Considered Options
- Embeddings only as an optional SDK provider (the previous decision): every client needs its own model runtime, and nothing stops a query from being embedded with a different model than the index.
- bekko-a25m (13 layers): about 0.024 better nDCG on average, but about 3.3x the instructions, which leaves little of the 5B composite-query budget for the search itself.
- A GQL `embed(text)` function: callers could pair an index with the wrong model.

## Consequences
- Changing an index's model needs a new index and a full re-embedding.
- A text search fails with a typed error until an inference canister is bound and the model image is uploaded; vector-literal and anchor searches do not need it.
