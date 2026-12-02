# Embeddings are an optional SDK provider, never bundled

The core SDK bundles, downloads and initialises no embedding model, because model assets are large, their choice is a product decision (size, license, privacy, offline use), and their lifecycle differs from the canisters'; embedding is an explicit `EmbeddingProvider` boundary implemented outside the core (a sidecar, hosted API, browser ONNX or native runtime) with a separate, visible `load()` step. Every provider must return an `EmbeddingContract` (model, revision, dimensions, query and passage prefixes, pooling, normalization, similarity, input limit), and the SDK checks vectors against it, because equal dimensions do not make two embedding spaces comparable.

## Consequences
- `ask` and `interpret` stay model-free; semantic search is the client's explicit composition of `provider.embed(text)` with a bytes-level prepared operation.
- A missing provider is a normal state: only embedding-dependent calls fail, with a typed error.
- Changing the model or its contract needs a new index or a full re-embedding.
