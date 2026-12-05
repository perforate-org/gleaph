//! Relay of a release's embedding model into the Inference canister (ADR 0148).
//!
//! The model image is an artifact of kind [`CanisterKind::EmbeddingModel`] in the release
//! manifest. After Provision installs an Inference canister (deploy or `release_install`), it asks
//! the canister which model it holds and, unless that is already the release's image, streams the
//! artifact's chunks through the canister's controller-only upload endpoints. Provision is a
//! controller of every canister it creates.

use candid::Principal;
use candid::utils::ArgumentEncoder;
use gleaph_routing_wire::{
    EmbeddingModelId, EmbeddingUploadBegin, EmbeddingUploadChunk, LoadedEmbeddingModel,
};
use serde::de::DeserializeOwned;

use crate::stable::artifact::ProvisionArtifactStore;
use crate::types::{ArtifactChunkKey, ArtifactId, CanisterKind, ReleaseManifest};

/// The model an embedding-model artifact holds: its `semantic_version` is the model's name,
/// optionally followed by `@` and a revision. `None` for another kind or an unknown name.
pub(crate) fn embedding_model_of(artifact: &ArtifactId) -> Option<EmbeddingModelId> {
    if artifact.canister_kind != CanisterKind::EmbeddingModel {
        return None;
    }
    let version = artifact.semantic_version.as_str();
    let name = version.split_once('@').map_or(version, |(name, _)| name);
    EmbeddingModelId::from_name(name)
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
    let model = embedding_model_of(artifact_id)
        .ok_or_else(|| format!("embedding model artifact {artifact_id:?} names no known model"))?;
    let store = ProvisionArtifactStore::new();
    let metadata = store
        .get_metadata(artifact_id)
        .ok_or_else(|| format!("embedding model artifact {artifact_id:?} not found"))?;
    if !store.is_verified(artifact_id) {
        return Err(format!(
            "embedding model artifact {artifact_id:?} is not verified"
        ));
    }

    let wanted = LoadedEmbeddingModel {
        model,
        sha256: artifact_id.sha256,
    };
    let loaded: Option<LoadedEmbeddingModel> = call(inference, "embedding_model", ()).await?;
    if loaded == Some(wanted) {
        return Ok(());
    }

    reply(
        call(
            inference,
            "admin_embedding_upload_begin",
            (EmbeddingUploadBegin {
                model,
                image_len: metadata.byte_length,
                sha256: artifact_id.sha256,
            },),
        )
        .await?,
    )?;
    let mut offset = 0u64;
    for chunk_index in 0..metadata.chunk_hashes.len() {
        let chunk_index = u32::try_from(chunk_index)
            .map_err(|_| "embedding model artifact has too many chunks".to_owned())?;
        let chunk = store
            .get_chunk(&ArtifactChunkKey {
                storage_id: metadata.storage_id,
                chunk_index,
            })
            .ok_or_else(|| format!("embedding model chunk {chunk_index} is missing"))?;
        let len = u64::try_from(chunk.bytes.len())
            .map_err(|_| "embedding model chunk length overflows".to_owned())?;
        reply(
            call(
                inference,
                "admin_embedding_upload_chunk",
                (EmbeddingUploadChunk {
                    offset,
                    bytes: chunk.bytes,
                },),
            )
            .await?,
        )?;
        offset = offset
            .checked_add(len)
            .ok_or_else(|| "embedding model offset overflows".to_owned())?;
    }
    reply(call(inference, "admin_embedding_upload_commit", ()).await?)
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
