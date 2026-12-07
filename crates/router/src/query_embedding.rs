//! Where a `SEARCH ... FOR` query vector comes from when the source is not a vector literal.
//!
//! A vector index created with `OPTIONS { model: ... }` is searched with text: the Router has the
//! deployment's inference canister (ADR 0111) embed the string with the index's model, inside the
//! same composite query. A `$anchor.embedding` source reads the anchor's stored vector from the
//! index's vector canister instead. Both arrive here so every SEARCH entry point resolves them the
//! same way.

use candid::Principal;
use gleaph_graph_kernel::vector_index::VectorSubject;
use gleaph_routing_wire::{EmbedTextError, EmbedTextLate, EmbeddingModelId};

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
        /// Whether the same forward pass also projects the text's tokens, for a `RERANK FOR` the
        /// same text.
        tokens: QueryTokens,
    },
}

/// Whether embedding a search text also keeps its late-interaction token vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueryTokens {
    Skip,
    Keep,
}

/// A query vector as canonical little-endian F32 bytes, and the text's projected tokens when
/// [`QueryTokens::Keep`] asked for them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct QueryVector {
    pub(crate) bytes: Vec<u8>,
    pub(crate) tokens: Option<Vec<f32>>,
}

/// What `RERANK` compares the hits with.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RerankQuery {
    /// A text to embed and project.
    Text(String),
    /// Tokens already projected by the search's own embedding of the same text.
    Tokens(Vec<f32>),
}

/// Reads one query vector. `Ok(None)` means the anchor has no live embedding in the index.
pub(crate) async fn query_vector(
    source: QueryVectorSource,
) -> Result<Option<QueryVector>, RouterError> {
    match source {
        QueryVectorSource::Anchor {
            target,
            index_id,
            subject,
        } => Ok(
            crate::vector_sync::vector_embedding(target, index_id, subject)
                .await
                .map_err(RouterError::Internal)?
                .map(|bytes| QueryVector {
                    bytes,
                    tokens: None,
                }),
        ),
        QueryVectorSource::Text {
            model,
            image,
            text,
            tokens,
        } => {
            let canister = inference_canister(model, "SEARCH FOR a string")?;
            let vector = match tokens {
                QueryTokens::Skip => QueryVector {
                    bytes: f32_le_bytes(&embed_text(canister, model, image, text).await?),
                    tokens: None,
                },
                QueryTokens::Keep => {
                    let late = embed_text_late(canister, model, image, text).await?;
                    QueryVector {
                        bytes: f32_le_bytes(&late.vector),
                        tokens: Some(late.tokens),
                    }
                }
            };
            Ok(Some(vector))
        }
    }
}

/// The bound inference canister, or why `what` cannot run without it.
fn inference_canister(model: EmbeddingModelId, what: &str) -> Result<Principal, RouterError> {
    crate::facade::stable::router_config::inference_canister().ok_or_else(|| {
        RouterError::InvalidState(format!(
            "{what} needs the inference canister holding {}; bind one (enable_ask or \
             admin_set_inference_canister) and upload the model",
            model.name()
        ))
    })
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
        EmbedTextError::LateInteractionMissing => RouterError::InvalidState(format!(
            "the inference canister's {} image has no late-interaction head; RERANK needs an \
             image built with one",
            model.name()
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

/// What `RERANK` needs to score a window of hits by late interaction (ADR 0157): the query text
/// to embed with the index's image, the dense query that picks each hit's nearest passages, and
/// the hits.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LateRerankRequest {
    /// The vector canister holding the index.
    pub(crate) target: Principal,
    /// The searched index.
    pub(crate) index_id: u32,
    /// The model the index names.
    pub(crate) model: EmbeddingModelId,
    /// The image the index's token vectors were encoded with.
    pub(crate) image: Option<[u8; 32]>,
    /// The `RERANK FOR` text, or its tokens when the search already projected them.
    pub(crate) query_tokens: RerankQuery,
    /// The search's query vector (little-endian `f32`), which picks each hit's passages.
    pub(crate) query: Vec<u8>,
    /// The hits to score, in window order.
    pub(crate) subjects: Vec<VectorSubject>,
    /// How many of each hit's nearest passages are scored; a hit scores its best.
    pub(crate) passages: u32,
}

/// Each hit's `MaxSim` per scored passage, nearest to the query first, in request order; empty
/// for a hit with no stored token vectors.
pub(crate) async fn late_rerank(request: LateRerankRequest) -> Result<Vec<Vec<f32>>, RouterError> {
    let canister = inference_canister(request.model, "RERANK")?;
    let tokens = match request.query_tokens {
        RerankQuery::Tokens(tokens) => tokens,
        RerankQuery::Text(text) => {
            embed_text_late(canister, request.model, request.image, text)
                .await?
                .tokens
        }
    };
    let tails = crate::vector_sync::vector_late_tails(
        request.target,
        gleaph_graph_kernel::vector_index::VectorLateRequest {
            index_id: request.index_id,
            query: request.query,
            subjects: request.subjects.clone(),
            passages: request.passages,
        },
    )
    .await
    .map_err(RouterError::Internal)?;
    if tails.passages.is_empty() {
        return Ok(vec![Vec::new(); request.subjects.len()]);
    }
    let owners: Vec<VectorSubject> = tails.passages.iter().map(|p| p.subject).collect();
    let scores = late_scores(
        canister,
        gleaph_routing_wire::LateScoreRequest {
            model: request.model,
            image: request.image,
            query: tokens,
            tails: tails.passages.into_iter().map(|p| p.tail).collect(),
        },
    )
    .await?;
    Ok(scores_per_subject(&request.subjects, &owners, &scores))
}

/// Each subject's passage scores, in `subjects` order; the vector canister returns a subject's
/// passages nearest first, and this keeps that order.
fn scores_per_subject(
    subjects: &[VectorSubject],
    owners: &[VectorSubject],
    scores: &[f32],
) -> Vec<Vec<f32>> {
    subjects
        .iter()
        .map(|subject| {
            owners
                .iter()
                .zip(scores)
                .filter(|(owner, _)| *owner == subject)
                .map(|(_, score)| *score)
                .collect()
        })
        .collect()
}

#[cfg(target_family = "wasm")]
async fn embed_text_late(
    canister: Principal,
    model: EmbeddingModelId,
    image: Option<[u8; 32]>,
    text: String,
) -> Result<EmbedTextLate, RouterError> {
    use gleaph_routing_wire::EmbedTextRequest;
    use ic_cdk::call::Call;

    if text.len() > gleaph_routing_wire::MAX_EMBED_TEXT_BYTES {
        return Err(embed_error(model, EmbedTextError::TextTooLong));
    }
    Call::bounded_wait(canister, "embed_text_late")
        .with_arg(&EmbedTextRequest { model, image, text })
        .await
        .map_err(|error| RouterError::Internal(format!("embed_text_late call failed: {error}")))?
        .candid::<Result<EmbedTextLate, EmbedTextError>>()
        .map_err(|error| RouterError::Internal(format!("embed_text_late decode: {error}")))?
        .map_err(|error| embed_error(model, error))
}

#[cfg(not(target_family = "wasm"))]
async fn embed_text_late(
    _: Principal,
    _: EmbeddingModelId,
    _: Option<[u8; 32]>,
    _: String,
) -> Result<EmbedTextLate, RouterError> {
    Err(RouterError::NotImplemented(
        "late interaction requires a wasm runtime".to_owned(),
    ))
}

#[cfg(target_family = "wasm")]
async fn late_scores(
    canister: Principal,
    request: gleaph_routing_wire::LateScoreRequest,
) -> Result<Vec<f32>, RouterError> {
    use ic_cdk::call::Call;

    let model = request.model;
    Call::bounded_wait(canister, "late_scores")
        .with_arg(&request)
        .await
        .map_err(|error| RouterError::Internal(format!("late_scores call failed: {error}")))?
        .candid::<Result<Vec<f32>, EmbedTextError>>()
        .map_err(|error| RouterError::Internal(format!("late_scores decode: {error}")))?
        .map_err(|error| embed_error(model, error))
}

#[cfg(not(target_family = "wasm"))]
async fn late_scores(
    _: Principal,
    _: gleaph_routing_wire::LateScoreRequest,
) -> Result<Vec<f32>, RouterError> {
    Err(RouterError::NotImplemented(
        "late interaction requires a wasm runtime".to_owned(),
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
    fn each_hit_keeps_its_passage_scores_in_order() {
        let hit = |vertex_id| VectorSubject::Vertex {
            shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
            vertex_id,
        };
        assert_eq!(
            scores_per_subject(
                &[hit(1), hit(2), hit(3)],
                &[hit(1), hit(1), hit(3)],
                &[0.5, 0.75, 0.25]
            ),
            vec![vec![0.5, 0.75], vec![], vec![0.25]]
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
