//! A release's embedding model image (ADR 0148): relayed into the Inference canister, and served
//! to clients that embed documents with the same model.
//!
//! The model image is an artifact of kind [`CanisterKind::EmbeddingModel`] in the release
//! manifest. After Provision installs an Inference canister (deploy or `release_install`), it asks
//! the canister which model it holds and, unless that is already the release's image, streams the
//! artifact's chunks through the canister's controller-only upload endpoints. Provision is a
//! controller of every canister it creates.

use candid::Principal;
use candid::utils::ArgumentEncoder;
use gleaph_routing_wire::{
    EmbeddingImages, EmbeddingModelId, EmbeddingUploadBegin, EmbeddingUploadChunk,
    LoadedEmbeddingModel, MAX_EMBEDDING_IMAGES,
};
use serde::de::DeserializeOwned;

use crate::stable::artifact::ProvisionArtifactStore;
use crate::stable::release::ProvisionReleaseStore;
use crate::types::{
    ArtifactChunkKey, ArtifactError, ArtifactId, CanisterKind, EmbeddingModelImage, ReleaseManifest,
};

/// The model an embedding-model artifact holds; `None` for another kind or an unknown name.
pub(crate) fn embedding_model_of(artifact: &ArtifactId) -> Option<EmbeddingModelId> {
    if artifact.canister_kind != CanisterKind::EmbeddingModel {
        return None;
    }
    EmbeddingModelId::from_artifact_version(&artifact.semantic_version)
}

/// A verified embedding-model artifact in the catalog: the one owner of how its bytes are
/// found, for the relay into the Inference canister and for clients that download it.
struct ModelImage {
    model: EmbeddingModelId,
    metadata: crate::types::ArtifactMetadata,
}

impl ModelImage {
    /// The image `artifact_id` names, if it is a verified artifact of a known model.
    fn open(artifact_id: &ArtifactId) -> Option<Self> {
        let model = embedding_model_of(artifact_id)?;
        let store = ProvisionArtifactStore::new();
        let metadata = store.get_metadata(artifact_id)?;
        store
            .is_verified(artifact_id)
            .then_some(Self { model, metadata })
    }

    /// The active release's image, if it carries one.
    fn active() -> Option<Self> {
        let releases = ProvisionReleaseStore::new();
        let manifest = releases.get_manifest(&releases.get_active()?)?;
        Self::open(manifest.embedding_model_artifact.as_ref()?)
    }

    fn chunk_count(&self) -> u32 {
        u32::try_from(self.metadata.chunk_hashes.len()).unwrap_or(u32::MAX)
    }

    fn chunk(&self, chunk_index: u32) -> Option<Vec<u8>> {
        ProvisionArtifactStore::new()
            .get_chunk(&ArtifactChunkKey {
                storage_id: self.metadata.storage_id,
                chunk_index,
            })
            .map(|chunk| chunk.bytes)
    }

    fn describe(&self) -> EmbeddingModelImage {
        EmbeddingModelImage {
            artifact_id: self.metadata.artifact_id.clone(),
            byte_length: self.metadata.byte_length,
            chunk_count: self.chunk_count(),
        }
    }
}

/// The active release's embedding model image (`embedding_model_image`); any caller, since the
/// image is the same public model every deployment runs.
pub(crate) fn active_image() -> Option<EmbeddingModelImage> {
    ModelImage::active().map(|image| image.describe())
}

/// Every verified embedding model image in the catalog (`embedding_model_images`): the active
/// release's and those of earlier releases, which indexes embedded with them still query with
/// until they move to the new image (ADR 0155).
pub(crate) fn images() -> Vec<EmbeddingModelImage> {
    ProvisionArtifactStore::new()
        .verified_ids_of_kind(CanisterKind::EmbeddingModel)
        .iter()
        .filter_map(ModelImage::open)
        .map(|image| image.describe())
        .collect()
}

/// One chunk of a published embedding model image (`embedding_model_image_chunk`). Only
/// verified `EmbeddingModel` artifacts are readable; code artifacts are not served here.
///
/// # Errors
///
/// `UnknownArtifact` when `artifact_id` is not a verified image of a known model, and
/// `ChunkOutOfRange` past its last chunk.
pub(crate) fn image_chunk(
    artifact_id: &ArtifactId,
    chunk_index: u32,
) -> Result<Vec<u8>, ArtifactError> {
    let image = ModelImage::open(artifact_id)
        .ok_or_else(|| ArtifactError::UnknownArtifact(Box::new(artifact_id.clone())))?;
    if chunk_index >= image.chunk_count() {
        return Err(ArtifactError::ChunkOutOfRange {
            artifact_id: Box::new(artifact_id.clone()),
            chunk_index,
            declared: image.chunk_count(),
        });
    }
    image
        .chunk(chunk_index)
        .ok_or_else(|| ArtifactError::UnknownArtifact(Box::new(artifact_id.clone())))
}

/// Makes `inference` hold `manifest`'s embedding model, if the release carries one. Fails closed:
/// the caller records the failure; nothing is retried here.
pub(crate) async fn relay_embedding_model(
    manifest: &ReleaseManifest,
    inference: Principal,
) -> Result<(), String> {
    let Some(artifact_id) = &manifest.embedding_model_artifact else {
        return Ok(());
    };
    let image = ModelImage::open(artifact_id).ok_or_else(|| {
        format!("embedding model artifact {artifact_id:?} is not a verified image of a known model")
    })?;

    let wanted = LoadedEmbeddingModel {
        model: image.model,
        sha256: artifact_id.sha256,
    };
    // The inference canister keeps up to two images side by side (ADR 0155): the release's image
    // becomes the default, and the other one stays for the indexes still embedded with it.
    let held: EmbeddingImages = call(inference, "embedding_images", ()).await?;
    match held.images.iter().position(|loaded| *loaded == wanted) {
        Some(0) => return Ok(()),
        Some(_) => {
            return reply(call(inference, "admin_embedding_promote", (artifact_id.sha256,)).await?);
        }
        None if held.images.len() >= MAX_EMBEDDING_IMAGES => {
            return Err(format!(
                "the inference canister already holds {MAX_EMBEDDING_IMAGES} embedding images; \
                 retire one that no index uses (embedding_model_retire) and install again"
            ));
        }
        None => {}
    }

    reply(
        call(
            inference,
            "admin_embedding_upload_begin",
            (EmbeddingUploadBegin {
                model: image.model,
                image_len: image.metadata.byte_length,
                sha256: artifact_id.sha256,
            },),
        )
        .await?,
    )?;
    let mut offset = 0u64;
    for chunk_index in 0..image.chunk_count() {
        let bytes = image
            .chunk(chunk_index)
            .ok_or_else(|| format!("embedding model chunk {chunk_index} is missing"))?;
        let len = u64::try_from(bytes.len())
            .map_err(|_| "embedding model chunk length overflows".to_owned())?;
        reply(
            call(
                inference,
                "admin_embedding_upload_chunk",
                (EmbeddingUploadChunk { offset, bytes },),
            )
            .await?,
        )?;
        offset = offset
            .checked_add(len)
            .ok_or_else(|| "embedding model offset overflows".to_owned())?;
    }
    reply(call(inference, "admin_embedding_upload_commit", ()).await?)
}

/// The images the vector indexes behind `router` embed their text queries with.
pub(crate) async fn images_in_use(router: Principal) -> Result<Vec<[u8; 32]>, String> {
    call(router, "embedding_images_in_use", ()).await
}

/// Drops the image `sha256` from `inference` (`embedding_model_retire`). The inference canister
/// refuses its default image; the caller checks with the Router that no index embeds with it.
pub(crate) async fn retire_embedding_model(
    inference: Principal,
    sha256: [u8; 32],
) -> Result<(), String> {
    reply(call(inference, "admin_embedding_retire", (sha256,)).await?)
}

/// Unwraps an upload endpoint's own `Result`.
fn reply(result: Result<(), String>) -> Result<(), String> {
    result.map_err(|error| format!("inference canister refused the embedding model: {error}"))
}

/// One call to the Inference canister.
#[cfg(target_family = "wasm")]
async fn call<A, R>(target: Principal, method: &'static str, args: A) -> Result<R, String>
where
    A: ArgumentEncoder,
    R: candid::CandidType + DeserializeOwned,
{
    use ic_cdk::call::Call;
    Call::unbounded_wait(target, method)
        .with_args(&args)
        .await
        .map_err(|e| format!("{method} call failed: {e:?}"))?
        .candid::<R>()
        .map_err(|e| format!("{method} decode failed: {e}"))
}

#[cfg(not(target_family = "wasm"))]
async fn call<A, R>(target: Principal, method: &'static str, args: A) -> Result<R, String>
where
    A: ArgumentEncoder,
    R: candid::CandidType + DeserializeOwned,
{
    seam::call(target, method, args)
}

/// Native builds: unit tests script each reply and read back the calls made.
#[cfg(not(target_family = "wasm"))]
pub(crate) mod seam {
    use super::{ArgumentEncoder, DeserializeOwned, Principal};
    use std::cell::RefCell;

    /// One call the relay made.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct RelayCall {
        /// The callee.
        pub(crate) target: Principal,
        /// The method.
        pub(crate) method: &'static str,
        /// Candid-encoded arguments.
        pub(crate) args: Vec<u8>,
    }

    thread_local! {
        /// Replies in call order; `None` fails the call as a transport error.
        static SCRIPT: RefCell<Vec<Option<Vec<u8>>>> = const { RefCell::new(Vec::new()) };
        static LOG: RefCell<Vec<RelayCall>> = const { RefCell::new(Vec::new()) };
    }

    /// Queues the next call's Candid-encoded reply; `None` makes it fail.
    #[cfg(test)]
    pub(crate) fn script(reply: Option<Vec<u8>>) {
        SCRIPT.with_borrow_mut(|script| script.push(reply));
    }

    /// The calls made so far, oldest first.
    #[cfg(test)]
    pub(crate) fn calls() -> Vec<RelayCall> {
        LOG.with_borrow(Clone::clone)
    }

    /// Clears the script and the log.
    #[cfg(test)]
    pub(crate) fn reset() {
        SCRIPT.with_borrow_mut(Vec::clear);
        LOG.with_borrow_mut(Vec::clear);
    }

    pub(super) fn call<A, R>(target: Principal, method: &'static str, args: A) -> Result<R, String>
    where
        A: ArgumentEncoder,
        R: candid::CandidType + DeserializeOwned,
    {
        let args = candid::encode_args(args).map_err(|e| format!("{method} encode failed: {e}"))?;
        LOG.with_borrow_mut(|log| {
            log.push(RelayCall {
                target,
                method,
                args,
            });
        });
        let reply = SCRIPT.with_borrow_mut(|script| {
            if script.is_empty() {
                None
            } else {
                script.remove(0)
            }
        });
        let bytes = reply.ok_or_else(|| format!("{method} call failed (no scripted reply)"))?;
        candid::decode_one(&bytes).map_err(|e| format!("{method} decode failed: {e}"))
    }
}
