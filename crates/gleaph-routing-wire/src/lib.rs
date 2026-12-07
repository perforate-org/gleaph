//! Candid wire contract for the routing inference canister (ADR 0114).
//!
//! The canister executes the frozen schema/catalog-conditioned general router as a query. This
//! crate is the single source of truth for the context and general-route types. Changing a field
//! is a contract change: pre-launch it keeps [`WIRE_VERSION`] at 1 and requires a fresh install;
//! after launch it bumps the version. The canister serves `wire_version()` so a client can verify
//! compatibility.

#![expect(
    clippy::exhaustive_structs,
    reason = "Candid records: the fields are the wire contract, and both ends build them by literal"
)]
#![expect(
    clippy::expect_used,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use candid::{CandidType, Deserialize};
use serde::Serialize;

/// Wire version of the inference-canister contract.
///
/// The current contract is version 1. A pre-launch contract change keeps this at 1 with a fresh
/// install; only a post-launch change bumps it.
pub const WIRE_VERSION: u32 = 1;

// ---------------------------------------------------------------------------------------------
// General routing contract.
// ---------------------------------------------------------------------------------------------

/// Version of the general route surface.
pub const GENERAL_ROUTE_VERSION: u32 = 1;
/// Maximum operations accepted in one graph routing context.
pub const MAX_GENERAL_OPERATIONS: usize = 64;
/// Maximum serialized context bytes accepted by the canister.
pub const MAX_GENERAL_CONTEXT_BYTES: usize = 32 * 1024;
/// Maximum question text bytes accepted by the general route.
pub const MAX_GENERAL_TEXT_BYTES: usize = 16 * 1024;
/// Maximum parameters that may declare a value domain on one graph.
pub const MAX_DOMAIN_PARAMETERS: usize = 16;
/// Maximum canonical values in one parameter's domain.
pub const MAX_DOMAIN_VALUES: usize = 64;
/// Maximum UTF-8 bytes of one canonical domain value.
pub const MAX_DOMAIN_VALUE_BYTES: usize = 128;
/// Maximum aliases declared on one canonical domain value.
pub const MAX_DOMAIN_ALIASES: usize = 16;
/// Maximum UTF-8 bytes of one domain alias.
pub const MAX_DOMAIN_ALIAS_BYTES: usize = 128;
/// Maximum UTF-8 bytes of all canonical values and aliases on one graph.
pub const MAX_DOMAIN_TOTAL_BYTES: usize = 8 * 1024;
/// Maximum questions in one raw calibration batch.
pub const MAX_GENERAL_BATCH_QUESTIONS: usize = 8;
/// Maximum combined question text bytes in one raw calibration batch.
pub const MAX_GENERAL_BATCH_TEXT_BYTES: usize = 64 * 1024;

/// One accepted value in a domain parameter (ADR 0117).
///
/// `value` is the graph value that execution receives; aliases are alternate surfaces that the
/// extractor may match and canonicalize to it. Aliases never reach execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, CandidType, Deserialize)]
pub struct GeneralDomainValue {
    /// Canonical value that execution receives, at most [`MAX_DOMAIN_VALUE_BYTES`] bytes.
    pub value: String,
    /// Alternate surfaces the extractor matches and rewrites to `value`; empty when there are none.
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// One typed parameter in an operation card.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "whether the slot must be filled is a yes-or-no property of the parameter"
)]
pub struct GeneralParameter {
    /// Parameter name, which a returned [`GeneralSlot::name`] refers to.
    pub name: String,
    /// Semantic type name (for example `string`), sent on the wire as `type`.
    #[serde(rename = "type")]
    pub parameter_type: String,
    /// Whether the operation can only execute once this slot is filled.
    pub required: bool,
    /// Accepted values this parameter can execute (ADR 0117), sorted by `value` and bounded.
    /// Empty means the parameter has no declared domain and the extractor's rules are the only
    /// source of values.
    #[serde(default)]
    pub domain: Vec<GeneralDomainValue>,
}

/// One prepared operation exposed to the general router.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralOperation {
    /// Prepared operation name, which a returned [`GeneralRouteDecision`] names.
    pub id: String,
    /// Text the model reads to match a question to this operation.
    pub description: String,
    /// Typed parameters the router fills as slots.
    pub parameters: Vec<GeneralParameter>,
    /// Result column names.
    pub result: Vec<String>,
}

/// One property on a graph label.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralProperty {
    /// Property name.
    pub name: String,
    /// Property value type name, sent on the wire as `type`.
    #[serde(rename = "type")]
    pub property_type: String,
}

/// One graph label.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralLabel {
    /// Label name.
    pub name: String,
    /// Properties declared on the label.
    pub properties: Vec<GeneralProperty>,
}

/// One graph edge.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralEdge {
    /// Edge type name.
    pub name: String,
    /// Source label name, sent on the wire as `from`.
    #[serde(rename = "from")]
    pub from_label: String,
    /// Target label name, sent on the wire as `to`.
    #[serde(rename = "to")]
    pub to_label: String,
}

/// The graph-type summary sent with the operations.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralGraphSchema {
    /// Node labels of the graph type.
    pub labels: Vec<GeneralLabel>,
    /// Edge types of the graph type.
    pub edges: Vec<GeneralEdge>,
}

/// Per-graph routing context supplied by the Router. The canister verifies the fingerprint.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralRoutingContext {
    /// Layout version of this context; the Router sends 1.
    pub schema_version: u32,
    /// Graph-type summary that conditions the router.
    pub graph: GeneralGraphSchema,
    /// Candidate operations, at most [`MAX_GENERAL_OPERATIONS`]; result probabilities follow this
    /// order.
    pub operations: Vec<GeneralOperation>,
    /// Name of the "none of these" option the model scores beside the operations.
    pub abstain_option: String,
    /// Top probability at or below which the route abstains, in `0.0..=1.0`.
    pub abstain_threshold: f32,
    /// Version of the graph's routing policy (abstain threshold), set by the controller; never 0.
    pub policy_version: u32,
    /// SHA-256 of the Candid encoding of this value with an empty fingerprint field.
    pub context_fingerprint: Vec<u8>,
}

/// Request for the general route method.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralRouteRequest {
    /// Question text, at most [`MAX_GENERAL_TEXT_BYTES`] bytes.
    pub text: String,
    /// Routing context the question is routed against.
    pub context: GeneralRoutingContext,
}

/// Request for the raw calibration batch: one context, several question texts.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralRouteBatchRequest {
    /// Question texts: one to [`MAX_GENERAL_BATCH_QUESTIONS`], at most
    /// [`MAX_GENERAL_BATCH_TEXT_BYTES`] in all. Replies follow this order.
    pub texts: Vec<String>,
    /// Routing context shared by every question.
    pub context: GeneralRoutingContext,
}

/// Typed slot value returned by the general router.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub enum GeneralSlotLiteral {
    /// Integer value.
    Int(i64),
    /// Text value, canonicalized to a domain value when the parameter declares a domain.
    Text(String),
}

/// One typed slot value with its character span (not byte offsets).
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralSlot {
    /// Name of the parameter this slot fills.
    pub name: String,
    /// Typed value passed to execution.
    pub value: GeneralSlotLiteral,
    /// Text in the question the value was read from.
    pub surface: String,
    /// Character offset of the first character of `surface` in the question.
    pub start: u32,
    /// Character offset one past the last character of `surface`.
    pub end: u32,
    /// Name of the extraction rule that produced the slot.
    pub rule: String,
}

/// What a general route decided to do with the text.
#[derive(Debug, Clone, PartialEq, Eq, CandidType, Deserialize)]
pub enum GeneralRouteDecision {
    /// The model chose this operation and every required slot is filled.
    Execute(String),
    /// The model chose this operation, but a required slot is missing or ambiguous; callers must
    /// not execute it.
    NeedsInput(String),
    /// The model, threshold or strong OOS rule decided not to choose an operation.
    Abstain,
}

impl GeneralRouteDecision {
    /// The chosen operation, executable or not; `None` when the route abstained.
    #[must_use]
    pub fn operation(&self) -> Option<&str> {
        match self {
            Self::Execute(operation) | Self::NeedsInput(operation) => Some(operation),
            Self::Abstain => None,
        }
    }
}

/// Reply from the general route method.
#[derive(Debug, Clone, PartialEq, CandidType, Deserialize)]
pub struct GeneralRouteResult {
    /// Whether to execute, which operation, or why not.
    pub decision: GeneralRouteDecision,
    /// Probabilities in context operation order.
    pub probabilities: Vec<f32>,
    /// Slots extracted for the chosen operation; empty when the route abstained.
    pub slots: Vec<GeneralSlot>,
    /// Fingerprint the canister computed for the context, as by [`general_context_fingerprint`].
    pub context_fingerprint: Vec<u8>,
    /// Version of the frozen routing model that answered.
    pub model_version: u32,
}

/// SHA-256 of the Candid-encoded context with the fingerprint field cleared. The Router computes
/// this before sending; the canister recomputes it and rejects a mismatch.
#[must_use]
pub fn general_context_fingerprint(context: &GeneralRoutingContext) -> Vec<u8> {
    use candid::Encode;
    use sha2::{Digest, Sha256};
    let mut cleared = context.clone();
    cleared.context_fingerprint.clear();
    let bytes = Encode!(&cleared).expect("general context Candid encoding");
    Sha256::digest(bytes).to_vec()
}

// ---------------------------------------------------------------------------------------------
// Text embedding contract.
// ---------------------------------------------------------------------------------------------

/// An embedding model the inference canister can run for vector indexes that name it.
///
/// A vector index that names a model is searched with text: the Router has the inference canister
/// embed the `FOR` string with this model. Documents must be embedded with the same model, so the
/// index fixes it at creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, CandidType, Deserialize)]
pub enum EmbeddingModelId {
    /// `hotchpotch/bekko-embedding-v1-a8m` (MIT): a `ModernBERT` encoder, 4 layers, mean pooling, L2
    /// normalized, 384 dimensions, no prompts. Run as glev's INT8 pack.
    BekkoEmbeddingV1A8m,
}

impl EmbeddingModelId {
    /// Every model, for listing and parsing.
    pub const ALL: [Self; 1] = [Self::BekkoEmbeddingV1A8m];

    /// The name DDL uses (`OPTIONS { model: '...' }`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::BekkoEmbeddingV1A8m => "bekko-embedding-v1-a8m",
        }
    }

    /// The model a DDL name denotes.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|model| model.name() == name)
    }

    /// The model a release artifact's `semantic_version` names: the model's name, optionally
    /// followed by `@` and a revision (`bekko-embedding-v1-a8m@1`).
    #[must_use]
    pub fn from_artifact_version(version: &str) -> Option<Self> {
        Self::from_name(version.split_once('@').map_or(version, |(name, _)| name))
    }

    /// Output dimensions; an index naming the model must declare exactly these.
    #[must_use]
    pub const fn dims(self) -> u16 {
        match self {
            Self::BekkoEmbeddingV1A8m => 384,
        }
    }
}

/// Maximum UTF-8 bytes of one text to embed.
pub const MAX_EMBED_TEXT_BYTES: usize = 2 * 1024;
/// Maximum tokens of one text to embed, special tokens included. A token costs about 11M
/// instructions in bekko-a8m, and a search shares one 5B composite-query budget with the vector
/// and graph reads, so a query text stays far below the model's own limit.
pub const MAX_EMBED_TEXT_TOKENS: usize = 128;

/// One text to embed with `model`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, CandidType, Deserialize)]
pub struct EmbedTextRequest {
    /// The model the caller's index names.
    pub model: EmbeddingModelId,
    /// SHA-256 of the image the index's vectors were embedded with, so the text is embedded by the
    /// same image while a newer one is installed beside it (ADR 0155). `None` (an index that has
    /// no vectors yet) takes the canister's default image.
    pub image: Option<[u8; 32]>,
    /// The text, at most [`MAX_EMBED_TEXT_BYTES`].
    pub text: String,
}

/// Why a text was not embedded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, CandidType, Deserialize)]
#[non_exhaustive]
pub enum EmbedTextError {
    /// No model is loaded yet: its assets were never uploaded or the upload is unfinished.
    ModelNotLoaded,
    /// The canister holds another model.
    ModelMismatch {
        /// The model the canister holds.
        loaded: EmbeddingModelId,
    },
    /// The canister holds no image with the requested SHA-256 (it was retired, or never
    /// installed).
    ImageNotLoaded {
        /// The requested image.
        image: [u8; 32],
    },
    /// The text is longer than [`MAX_EMBED_TEXT_BYTES`] or [`MAX_EMBED_TEXT_TOKENS`].
    TextTooLong,
    /// Tokenization or the forward pass failed.
    Inference(String),
    /// The image carries no late-interaction head, so it cannot serve `RERANK`.
    LateInteractionMissing,
}

/// A text's embedding and its token vectors for `RERANK`, from one forward pass.
#[derive(Debug, Clone, PartialEq, Serialize, CandidType, Deserialize)]
pub struct EmbedTextLate {
    /// The pooled, L2-normalized embedding, as `embed_text` returns it.
    pub vector: Vec<f32>,
    /// The text's tokens projected by the image's late-interaction head: row-major, the head's
    /// dimensions per token, each row unit length.
    pub tokens: Vec<f32>,
}

/// Most stored passages one [`LateScoreRequest`] scores: a `RERANK` window of `LIMIT` rows, at
/// most 8 passages each, stays below it for the windows `SEARCH` accepts.
pub const MAX_LATE_SCORE_PASSAGES: usize = 1024;

/// `MaxSim` scores of stored passages against a query's token vectors, with the image that encoded
/// both.
#[derive(Debug, Clone, PartialEq, Serialize, CandidType, Deserialize)]
pub struct LateScoreRequest {
    /// The model the caller's index names.
    pub model: EmbeddingModelId,
    /// The image the index's token vectors were encoded with (`None`: the default image).
    pub image: Option<[u8; 32]>,
    /// [`EmbedTextLate::tokens`] of the query.
    pub query: Vec<f32>,
    /// Each passage's stored tail, in the image's late-interaction format; at most
    /// [`MAX_LATE_SCORE_PASSAGES`].
    pub tails: Vec<Vec<u32>>,
}

/// The embedding model a canister has loaded, and the image it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, CandidType, Deserialize)]
pub struct LoadedEmbeddingModel {
    /// The model.
    pub model: EmbeddingModelId,
    /// SHA-256 of the uploaded image; whoever supplies the model compares it before uploading
    /// again.
    pub sha256: [u8; 32],
}

/// Most images an inference canister holds at once: the one new indexes use and the one existing
/// indexes still need while they are embedded again (ADR 0155).
pub const MAX_EMBEDDING_IMAGES: usize = 2;

/// Every image an inference canister holds, and the numerics of its runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, CandidType, Deserialize)]
pub struct EmbeddingImages {
    /// The loaded images, newest first; the first is the default, which a text is embedded with
    /// when its index has no vectors yet.
    pub images: Vec<LoadedEmbeddingModel>,
    /// glev's `EMBEDDING_NUMERICS` revision of the canister's runtime: the same image embeds
    /// bit-identically wherever this revision matches.
    pub numerics: u32,
}

/// Starts adding an asset image (glev's `GLEVEMB1` image: tokenizer JSON and INT8 pack) of
/// `image_len` bytes whose SHA-256 is `sha256`, in a free image slot. Committing it makes it the
/// default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, CandidType, Deserialize)]
pub struct EmbeddingUploadBegin {
    /// The model the image holds.
    pub model: EmbeddingModelId,
    /// The image's length in bytes.
    pub image_len: u64,
    /// SHA-256 of the whole image.
    pub sha256: [u8; 32],
}

/// Bytes of the image being uploaded, at `offset` from its start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, CandidType, Deserialize)]
pub struct EmbeddingUploadChunk {
    /// Offset of `bytes` in the image.
    pub offset: u64,
    /// At most [`MAX_EMBEDDING_UPLOAD_CHUNK_BYTES`].
    pub bytes: Vec<u8>,
}

/// Largest upload chunk, below the 2 MiB ingress message limit.
pub const MAX_EMBEDDING_UPLOAD_CHUNK_BYTES: usize = 1900 * 1024;

#[cfg(test)]
mod tests {
    use super::*;
    use candid::{Decode, Encode};

    #[test]
    fn an_artifact_version_names_its_model_with_an_optional_revision() {
        let model = EmbeddingModelId::BekkoEmbeddingV1A8m;
        assert_eq!(
            EmbeddingModelId::from_artifact_version(model.name()),
            Some(model)
        );
        assert_eq!(
            EmbeddingModelId::from_artifact_version(&format!("{}@2", model.name())),
            Some(model)
        );
        assert_eq!(EmbeddingModelId::from_artifact_version("0.1.0"), None);
        assert_eq!(EmbeddingModelId::from_artifact_version("@bekko"), None);
    }

    fn context() -> GeneralRoutingContext {
        GeneralRoutingContext {
            schema_version: 1,
            graph: GeneralGraphSchema {
                labels: vec![GeneralLabel {
                    name: "Film".into(),
                    properties: vec![GeneralProperty {
                        name: "title".into(),
                        property_type: "string".into(),
                    }],
                }],
                edges: vec![],
            },
            operations: vec![GeneralOperation {
                id: "film-search".into(),
                description: "Search films.".into(),
                parameters: vec![GeneralParameter {
                    name: "query".into(),
                    parameter_type: "string".into(),
                    required: true,
                    domain: Vec::new(),
                }],
                result: vec!["title".into()],
            }],
            abstain_option: "none-of-these".into(),
            abstain_threshold: 0.4,
            policy_version: 1,
            context_fingerprint: vec![],
        }
    }

    #[test]
    fn wire_version_is_one() {
        assert_eq!(WIRE_VERSION, 1);
    }

    #[test]
    fn domain_aliases_round_trip_and_change_the_fingerprint() {
        let mut value = context();
        let before = general_context_fingerprint(&value);
        value.operations[0].parameters[0].domain = vec![GeneralDomainValue {
            value: "SF映画".into(),
            aliases: vec!["SF".into(), "science fiction".into()],
        }];
        let bytes = Encode!(&value).expect("encode");
        let decoded: GeneralRoutingContext =
            Decode!(&bytes, GeneralRoutingContext).expect("decode");
        assert_eq!(decoded, value);
        assert_ne!(general_context_fingerprint(&decoded), before);
    }

    #[test]
    fn general_context_fingerprint_ignores_the_fingerprint_field() {
        let mut value = context();
        let expected = general_context_fingerprint(&value);
        value.context_fingerprint = vec![1, 2, 3];
        assert_eq!(general_context_fingerprint(&value), expected);
        assert_eq!(expected.len(), 32);
    }

    #[test]
    fn general_route_types_round_trip_through_candid() {
        let request = GeneralRouteRequest {
            text: "find films".into(),
            context: context(),
        };
        let bytes = Encode!(&request).expect("encode");
        let decoded: GeneralRouteRequest = Decode!(&bytes, GeneralRouteRequest).expect("decode");
        assert_eq!(decoded, request);
        let result = GeneralRouteResult {
            decision: GeneralRouteDecision::Execute("film-search".into()),
            probabilities: vec![1.0],
            slots: vec![GeneralSlot {
                name: "query".into(),
                value: GeneralSlotLiteral::Text("films".into()),
                surface: "films".into(),
                start: 5,
                end: 10,
                rule: "query".into(),
            }],
            context_fingerprint: vec![0; 32],
            model_version: 1,
        };
        let bytes = Encode!(&result).expect("encode");
        let decoded: GeneralRouteResult = Decode!(&bytes, GeneralRouteResult).expect("decode");
        assert_eq!(decoded, result);
    }
}
