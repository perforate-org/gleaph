# An inference canister holds two model images, and each vector index embeds with the one it recorded

A deployment changes its embedding model image without a moment when text search breaks. The inference canister holds up to two images side by side (`MAX_EMBEDDING_IMAGES`), each in its own 512 MiB stable-memory slot; the newest committed image is the default. A vector index that names a model records the SHA-256 of the image its vectors came from (`model_image`): the first `ingest_vertex_embeddings` that names an image records it, later ones must name the same image, and a text `FOR` on the index asks the inference canister for that image (`EmbedTextRequest.image`). An index with no recorded image yet uses the default. A vector index keeps one image for its lifetime, because vectors from two images are not comparable with one query vector; to move to a new image, create a new index on a new embedding name, embed the documents again with the new image, switch queries to it, and drop the old index.

Provision supplies the images. A release carries one image (ADR 0148); `release_install` now takes `mode` (`Install`, the default, or `Upgrade`, which keeps the canister's stable memory). After installing or upgrading an inference canister, Provision reads `embedding_images` and makes the release's image the default: nothing if it already is, `admin_embedding_promote` if the canister holds it behind another, an upload into a free slot otherwise, and a clear failure when both slots are taken. `embedding_model_images` lists every verified image Provision holds, so `gleaph embed text --image <sha>` can embed with an older image than the active release's, and `embed text` prints the image it used for `embed ingest --model-image`. An image is dropped with Provision's governance-only `embedding_model_retire` (`gleaph-operator canister retire-embedding-image`), which first asks the Router (`embedding_images_in_use`) and refuses an image an index still uses; the inference canister also refuses to drop its default image.

The image SHA-256 pins the weights and tokenizer. The arithmetic that runs them is glev's `EMBEDDING_NUMERICS` revision (2 since glev's f32 erf), which `embedding_images` reports and a test in glev ties to the layer's output bits. It is recorded, not enforced: the CLI and the canister run the same glev pin, so a mismatch only arises across glev upgrades, and then an old index still searches, slightly off, until it is embedded again.

## Considered Options
- Replace the image in place and re-embed every index: text search on the old indexes returns wrong neighbours from the upload until the re-embedding finishes.
- One inference canister per image: a second canister, its cycles and its binding, to serve what is a second slot in stable memory.
- Bind the model per Router call (the Router sends the image bytes or a URL): the image is 140 MB, far past a call's payload.
- More than two slots: a migration needs the old and the new image only; a third would be another 512 MiB reserved for nothing.

## Consequences
- Stable memory of the inference canister changed to FORMAT 3 (two slots); a FORMAT 2 record reads as empty, so the first install after the upgrade uploads the image again.
- `VectorIndexDefRecord`, `VectorIndexInfo` and `AdminIngestVertexEmbeddingBatchArgs` gained `model_image`; an ingestion into an index with a model must name its image.
- Provision can now upgrade any canister kind through `release_install`, not only the inference canister.
- The old index's documents must be embedded again with the new image; nothing converts vectors between images.
