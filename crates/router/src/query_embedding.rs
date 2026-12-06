//! Where a `SEARCH ... FOR` query vector comes from when the source is not a vector literal.
//!
//! A vector index created with `OPTIONS { model: ... }` is searched with text: the Router has the
//! deployment's inference canister (ADR 0111) embed the string with the index's model, inside the
//! same composite query. A `$anchor.embedding` source reads the anchor's stored vector from the
//! index's vector canister instead. Both arrive here so every SEARCH entry point resolves them the
//! same way.

use candid::Principal;
use gleaph_graph_kernel::vector_index::VectorSubject;
use gleaph_routing_wire::{EmbedTextError, EmbeddingModelId};

use crate::state::RouterError;

/// A query vector the Router reads from another canister.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum QueryVectorSource {
    /// The stored embedding of an anchor vertex in the searched index.
    Anchor {
        /// The vector canister holding the index.
        target: Principal,
        /// The searched index.
        index_id: u32,
        /// The anchor vertex.
        subject: VectorSubject,
    },
    /// A text to embed with the index's model.
    Text {
        /// The model the index names.
        model: EmbeddingModelId,
        /// The image the index's vectors were embedded with; `None` uses the inference canister's
        /// default image (an index that has not ingested yet).
        image: Option<[u8; 32]>,
        /// The `FOR` string.
        text: String,
    },
}

/// Reads one query vector as canonical little-endian F32 bytes. `Ok(None)` means the anchor has
/// no live embedding in the index.
pub(crate) async fn query_vector(
    source: QueryVectorSource,
) -> Result<Option<Vec<u8>>, RouterError> {
    match source {
        QueryVectorSource::Anchor {
            target,
            index_id,
            subject,
        } => crate::vector_sync::vector_embedding(target, index_id, subject)
            .await
            .map_err(RouterError::Internal),
        QueryVectorSource::Text { model, image, text } => {
            let canister =
                crate::facade::stable::router_config::inference_canister().ok_or_else(|| {
                    RouterError::InvalidState(format!(
                        "SEARCH FOR a string needs the inference canister holding {}; bind one \
                         (enable_ask or admin_set_inference_canister) and upload the model",
                        model.name()
                    ))
                })?;
            let vector = embed_text(canister, model, image, text).await?;
            Ok(Some(f32_le_bytes(&vector)))
        }
    }
}

/// The wire form of a query vector (Model Y: always F32, whatever the stored encoding).
fn f32_le_bytes(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

fn embed_error(model: EmbeddingModelId, error: EmbedTextError) -> RouterError {
    match error {
        EmbedTextError::ModelNotLoaded => RouterError::InvalidState(format!(
            "the inference canister has no embedding model loaded; upload {}",
            model.name()
        )),
        EmbedTextError::ModelMismatch { loaded } => RouterError::InvalidState(format!(
            "the inference canister holds {}, but the index needs {}",
            loaded.name(),
            model.name()
        )),
        EmbedTextError::TextTooLong => RouterError::InvalidArgument(format!(
            "SEARCH FOR text is too long to embed (at most {} bytes and {} tokens)",
            gleaph_routing_wire::MAX_EMBED_TEXT_BYTES,
            gleaph_routing_wire::MAX_EMBED_TEXT_TOKENS
        )),
        EmbedTextError::ImageNotLoaded { image } => RouterError::InvalidState(format!(
            "the inference canister no longer holds the {} image {} this index was embedded with; \
             upload it again or move the index to a loaded image",
            model.name(),
            crate::facade::stable::vector_index_catalog::hex_sha(&image)
        )),
        other => RouterError::Internal(format!("embed_text failed: {other:?}")),
    }
}

#[cfg(target_family = "wasm")]
async fn embed_text(
    canister: Principal,
    model: EmbeddingModelId,
    image: Option<[u8; 32]>,
    text: String,
) -> Result<Vec<f32>, RouterError> {
    use gleaph_routing_wire::EmbedTextRequest;
    use ic_cdk::call::Call;

    if text.len() > gleaph_routing_wire::MAX_EMBED_TEXT_BYTES {
        return Err(embed_error(model, EmbedTextError::TextTooLong));
    }
    Call::bounded_wait(canister, "embed_text")
        .with_arg(&EmbedTextRequest { model, image, text })
        .await
        .map_err(|error| RouterError::Internal(format!("embed_text call failed: {error}")))?
        .candid::<Result<Vec<f32>, EmbedTextError>>()
        .map_err(|error| RouterError::Internal(format!("embed_text decode: {error}")))?
        .map_err(|error| embed_error(model, error))
}

#[cfg(not(target_family = "wasm"))]
async fn embed_text(
    _: Principal,
    model: EmbeddingModelId,
    _: Option<[u8; 32]>,
    text: String,
) -> Result<Vec<f32>, RouterError> {
    if text.len() > gleaph_routing_wire::MAX_EMBED_TEXT_BYTES {
        return Err(embed_error(model, EmbedTextError::TextTooLong));
    }
    Err(RouterError::NotImplemented(
        "text embedding requires a wasm runtime".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_vectors_travel_as_f32_le() {
        assert_eq!(
            f32_le_bytes(&[1.0, -0.5]),
            [1.0f32.to_le_bytes(), (-0.5f32).to_le_bytes()].concat()
        );
    }

    #[test]
    fn embed_errors_name_the_model() {
        let model = EmbeddingModelId::BekkoEmbeddingV1A8m;
        assert!(matches!(
            embed_error(model, EmbedTextError::TextTooLong),
            RouterError::InvalidArgument(_)
        ));
        let RouterError::InvalidState(message) = embed_error(model, EmbedTextError::ModelNotLoaded)
        else {
            panic!("model not loaded is a state error");
        };
        assert!(message.contains("bekko-embedding-v1-a8m"));
    }
}
