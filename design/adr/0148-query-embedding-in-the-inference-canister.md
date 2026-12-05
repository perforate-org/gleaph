# A vector index names its embedding model, and the inference canister embeds query text with it

`CREATE VECTOR INDEX ... OPTIONS { model: 'bekko-embedding-v1-a8m', ... }` fixes the model an index's vectors come from, and `SEARCH ... FOR $q` with a string `$q` has the deployment's inference canister (ADR 0111) embed it with that model inside the same composite query; there is no `embed()` function. Documents are still embedded off-chain, by the SDK's `EmbeddingProvider` boundary running the same glev-infer INT8 implementation, because a 256-token document costs about 5B instructions and a 512-token one about 12.8B: within the 40B update limit, but paying for that per stored document is far more than embedding it once outside. Two vectors are comparable only when they come from the same model, so the index, not each caller, is where the model is recorded.

The model is bekko-embedding-v1-a8m (MIT, ModernBERT, 4 layers, 384 dimensions, no prompts). A composite query has one 5B instruction budget for its whole call graph, which the embedding shares with the vector and graph reads. At about 11M instructions per token, a 32-token query costs about 0.36B and a short Japanese one about 0.12B. Query text is capped at 2 KiB and 128 tokens. On nine retrieval sets its dense nDCG@10 averages 0.572 (e5-small 0.562, bekko-a25m 0.596), and INT8 loses at most 0.0024 nDCG against FP32 on the four sets checked. The weights are not in the wasm. The model is a glev `GLEVEMB1` image (tokenizer and INT8 pack, about 140 MB), published once to Provision's artifact catalog as an `EmbeddingModel` artifact whose version names the model, and carried by the release like the canister wasm. After Provision installs an inference canister it asks which image the canister holds and, unless that is the release's (same model and SHA-256), streams the artifact into the canister's stable memory through controller-only upload endpoints; a relay failure fails the issuance job. The canister decodes the image once, after the upload or in `post_upgrade`.

## Considered Options
- Embeddings only as an optional SDK provider (the previous decision): every client needs its own model runtime, and nothing stops a query from being embedded with a different model than the index.
- bekko-a25m (13 layers): about 0.024 better nDCG on average, but about 3.3x the instructions, which leaves little of the 5B composite-query budget for the search itself.
- A GQL `embed(text)` function: callers could pair an index with the wrong model.
- Operators upload the image to each inference canister, or the Router forwards an upload: every deployment would need its own 140 MB upload, and a deployment could run a model the release does not name. Provision already owns the code each deployment runs, so the model goes with it, as the text canister's dictionaries do.

## Consequences
- Changing an index's model needs a new index and a full re-embedding.
- A text search fails with a typed error until an inference canister is bound and holds the model; vector-literal and anchor searches do not need it.
- A release without an `EmbeddingModel` artifact installs inference canisters without a model.
