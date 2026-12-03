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

#[cfg(test)]
mod tests {
    use super::*;
    use candid::{Decode, Encode};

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
