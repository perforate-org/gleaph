# Release manifests pin one compatible artifact set

Provision must install Router, Graph, index, vector, text and inference code that were tested together, and wasm is larger than an ingress payload. Provision keeps an immutable, content-addressed artifact catalog (`ArtifactId` = kind, version, SHA-256; chunks hash-checked, then one streaming full SHA-256 recorded as a durable `verified` flag) and immutable `ReleaseManifest`s naming one artifact per kind, and a single atomic `active_release_id` selects what new jobs install. Jobs and receipts pin the release and artifact hashes they were accepted with, and installs stream chunk by chunk from stable memory through `upload_chunk` and `install_chunked_code` instead of reassembling the wasm on the heap.

## Considered Options
- An active-version pointer per canister kind: rejected, it can assemble an untested mixed deployment.
- One mutable artifact record carrying upload and verification state: rejected, content identity and upload progress have different lifecycles (progress lives in `ArtifactUpload`).
- Embedding the wasm in Provision: rejected, every data-plane upgrade would reinstall the executor.
- An external archive (IPFS, Arweave) as the primary source: deferred; a release cannot activate from an external reference alone.

## Consequences
- Provision's own wasm is not in any release: it cannot replace itself through normal issuance and is installed or upgraded by a separate bootstrap procedure.
