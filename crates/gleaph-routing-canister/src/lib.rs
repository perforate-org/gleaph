//! Inference canister: the frozen schema/catalog-conditioned general router.
//!
//! The canister no longer stores or executes an INT8 routing pack (ADR 0114) and no longer owns a
//! tokenizer (ADR 0116). It executes the query-only general route over a Router-supplied graph
//! context; all routing state lives in the Router.

#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::indexing_slicing,
    clippy::needless_pass_by_value,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use candid::Encode;
use glev_general_router::{
    RoutingContext, SlotLiteral,
    context::{EdgeSpec, GraphSchema, LabelSpec, OperationCard, ParameterSpec, PropertySpec},
    extract_slots, rule_abstain,
};
use glev_student::frozen_hybrid;

mod domains;
mod embedding;

use gleaph_routing_wire::{
    EmbedTextError, EmbedTextLate, EmbedTextRequest, EmbeddingImages, EmbeddingUploadBegin,
    EmbeddingUploadChunk, LateScoreRequest, LoadedEmbeddingModel, WIRE_VERSION,
};
pub use gleaph_routing_wire::{
    GENERAL_ROUTE_VERSION, GeneralRouteBatchRequest, GeneralRouteDecision, GeneralRouteRequest,
    GeneralRouteResult, GeneralRoutingContext, GeneralSlot, GeneralSlotLiteral,
    MAX_GENERAL_BATCH_QUESTIONS, MAX_GENERAL_BATCH_TEXT_BYTES, MAX_GENERAL_CONTEXT_BYTES,
    MAX_GENERAL_OPERATIONS, MAX_GENERAL_TEXT_BYTES,
};

fn wire_to_router_context(context: &GeneralRoutingContext) -> Result<RoutingContext, String> {
    let graph = GraphSchema {
        labels: context
            .graph
            .labels
            .iter()
            .map(|label| {
                Ok(LabelSpec {
                    name: label.name.clone(),
                    properties: label
                        .properties
                        .iter()
                        .map(|property| {
                            Ok(PropertySpec {
                                name: property.name.clone(),
                                property_type: property.property_type.clone(),
                            })
                        })
                        .collect::<Result<Vec<_>, String>>()?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?,
        edges: context
            .graph
            .edges
            .iter()
            .map(|edge| EdgeSpec {
                name: edge.name.clone(),
                from_label: edge.from_label.clone(),
                to_label: edge.to_label.clone(),
            })
            .collect(),
    };
    let operations = context
        .operations
        .iter()
        .map(|operation| OperationCard {
            id: operation.id.clone(),
            description: operation.description.clone(),
            parameters: operation
                .parameters
                .iter()
                .map(|parameter| ParameterSpec {
                    name: parameter.name.clone(),
                    parameter_type: parameter.parameter_type.clone(),
                    required: parameter.required,
                })
                .collect(),
            result: operation.result.clone(),
        })
        .collect();
    let context = RoutingContext {
        schema_version: 1,
        graph,
        operations,
        abstain_option: context.abstain_option.clone(),
    };
    context.validate().map_err(|error| error.to_string())?;
    Ok(context)
}

fn validate_route_context(
    context: &GeneralRoutingContext,
) -> Result<(Vec<u8>, RoutingContext), String> {
    if context.operations.len() > MAX_GENERAL_OPERATIONS {
        return Err(format!(
            "context has {} operations, limit {MAX_GENERAL_OPERATIONS}",
            context.operations.len()
        ));
    }
    let encoded = Encode!(context).map_err(|error| error.to_string())?;
    if encoded.len() > MAX_GENERAL_CONTEXT_BYTES {
        return Err(format!(
            "context is {} bytes, limit {MAX_GENERAL_CONTEXT_BYTES}",
            encoded.len()
        ));
    }
    let fingerprint = gleaph_routing_wire::general_context_fingerprint(context);
    if !context.context_fingerprint.is_empty() && context.context_fingerprint != fingerprint {
        return Err("context fingerprint mismatch".into());
    }
    let router_context = wire_to_router_context(context)?;
    Ok((fingerprint, router_context))
}

fn route_text(
    text: &str,
    context: &GeneralRoutingContext,
    router_context: &RoutingContext,
    fingerprint: &[u8],
) -> Result<GeneralRouteResult, String> {
    if text.len() > MAX_GENERAL_TEXT_BYTES {
        return Err(format!("text exceeds {MAX_GENERAL_TEXT_BYTES} bytes"));
    }
    // The student orders the cards; the frozen router's probabilities, sorted, give the
    // confidence, so the top probability (what the per-graph threshold and its calibration read)
    // is exactly the frozen router's.
    let hybrid = frozen_hybrid().map_err(|error| error.to_string())?;
    // The hybrid also abstains on its own when the question is nearer its "none of these" card
    // than every operation card.
    let (probabilities, abstain_model) = hybrid.route(text, router_context);
    let (top, maximum) = probabilities
        .iter()
        .max_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| right.0.cmp(&left.0))
        })
        .map_or((None, 0.0), |(id, probability)| {
            (Some(id.clone()), *probability)
        });
    let probabilities = probabilities
        .into_iter()
        .map(|(_, probability)| probability as f32)
        .collect::<Vec<_>>();
    let abstain_rule = rule_abstain(text);
    let abstain_threshold = f64::from(context.abstain_threshold);
    let abstain_by_threshold = maximum <= abstain_threshold;
    let selected = if abstain_rule || abstain_model || abstain_by_threshold {
        None
    } else {
        top
    };
    let mut slots = Vec::new();
    let mut incomplete = false;
    if let Some(operation_id) = &selected
        && let Some(card) = router_context
            .operations
            .iter()
            .find(|card| &card.id == operation_id)
    {
        let extraction = extract_slots(text, card);
        incomplete = !extraction.complete();
        slots = extraction
            .values
            .into_values()
            .map(|value| GeneralSlot {
                name: value.name,
                value: match value.value {
                    SlotLiteral::Int(value) => GeneralSlotLiteral::Int(value),
                    SlotLiteral::Text(value) => GeneralSlotLiteral::Text(value),
                },
                surface: value.surface,
                start: value.start as u32,
                end: value.end as u32,
                rule: value.rule,
            })
            .collect();
        // ADR 0117: a declared domain completes and canonicalizes slots after rule extraction. The
        // completeness rule then follows the model's required-slot contract, so a completed slot
        // can rescue an operation and an ambiguous one still abstains.
        if let Some(wire_card) = context
            .operations
            .iter()
            .find(|operation| &operation.id == operation_id)
        {
            domains::complete(text, &wire_card.parameters, &mut slots);
            if domains::has_domain(&wire_card.parameters) {
                incomplete = wire_card.parameters.iter().any(|parameter| {
                    parameter.required && !slots.iter().any(|slot| slot.name == parameter.name)
                });
            }
        }
    }
    let decision = match selected {
        None => GeneralRouteDecision::Abstain,
        Some(operation) if incomplete => GeneralRouteDecision::NeedsInput(operation),
        Some(operation) => GeneralRouteDecision::Execute(operation),
    };
    Ok(GeneralRouteResult {
        decision,
        probabilities,
        slots,
        context_fingerprint: fingerprint.to_vec(),
        model_version: hybrid.version(),
    })
}

fn general_route_impl(request: GeneralRouteRequest) -> Result<GeneralRouteResult, String> {
    let (fingerprint, router_context) = validate_route_context(&request.context)?;
    route_text(
        &request.text,
        &request.context,
        &router_context,
        &fingerprint,
    )
}

/// Raw calibration batch: validate the shared context once, then score each text in order. This
/// is the threshold-zero diagnostic used by the calibration tool; it is not a production route.
#[ic_cdk::query]
fn route_general_batch(
    request: GeneralRouteBatchRequest,
) -> Result<Vec<GeneralRouteResult>, String> {
    if request.texts.is_empty() || request.texts.len() > MAX_GENERAL_BATCH_QUESTIONS {
        return Err(format!(
            "batch must contain 1..={MAX_GENERAL_BATCH_QUESTIONS} questions"
        ));
    }
    let total_bytes: usize = request.texts.iter().map(String::len).sum();
    if total_bytes > MAX_GENERAL_BATCH_TEXT_BYTES {
        return Err(format!(
            "batch texts are {total_bytes} bytes, limit {MAX_GENERAL_BATCH_TEXT_BYTES}"
        ));
    }
    let (fingerprint, router_context) = validate_route_context(&request.context)?;
    request
        .texts
        .iter()
        .map(|text| route_text(text, &request.context, &router_context, &fingerprint))
        .collect()
}

/// Loads and verifies the embedded models once, at install and upgrade. A query's heap changes are
/// discarded, so without this every query would re-verify and decode the 1 MiB student artifact.
fn warm_models() {
    if let Err(error) = frozen_hybrid() {
        ic_cdk::trap(format!("routing models failed to load: {error}"));
    }
}

#[ic_cdk::init]
fn init() {
    warm_models();
}

#[ic_cdk::post_upgrade]
fn post_upgrade() {
    warm_models();
    // Committed embedding images are reloaded here (about 10.7B instructions each, inside the
    // upgrade budget) so that queries find them in the heap.
    if let Err(error) = embedding::restore() {
        ic_cdk::trap(format!("embedding model failed to load: {error}"));
    }
}

/// Embeds a search text with the model a vector index names. Query-only: the Router calls it
/// inside its composite `gql_query`, whose whole call graph shares one 5B-instruction budget.
#[ic_cdk::query]
fn embed_text(request: EmbedTextRequest) -> Result<Vec<f32>, EmbedTextError> {
    embedding::embed(&request)
}

/// Embeds a search text and projects its tokens with the image's late-interaction head, in one
/// forward pass: the vector to search with and the query side of `RERANK`'s `MaxSim`.
#[ic_cdk::query]
fn embed_text_late(request: EmbedTextRequest) -> Result<EmbedTextLate, EmbedTextError> {
    embedding::embed_late(&request)
}

/// `RERANK`'s `MaxSim` of stored passages' token vectors against a query's.
#[ic_cdk::query]
fn late_scores(request: LateScoreRequest) -> Result<Vec<f32>, EmbedTextError> {
    embedding::late_scores(&request)
}

/// The default embedding image (the newest), if one is loaded.
#[ic_cdk::query]
fn embedding_model() -> Option<LoadedEmbeddingModel> {
    embedding::loaded_model()
}

/// Every loaded embedding image, newest first, and the runtime's numerics revision.
#[ic_cdk::query]
fn embedding_images() -> EmbeddingImages {
    embedding::images()
}

/// Makes a loaded image the default (controllers only).
#[ic_cdk::update]
fn admin_embedding_promote(sha256: [u8; 32]) -> Result<(), String> {
    embedding::promote(sha256)
}

/// Drops a loaded image and frees its slot (controllers only); check first that no index uses it.
#[ic_cdk::update]
fn admin_embedding_retire(sha256: [u8; 32]) -> Result<(), String> {
    embedding::retire(sha256)
}

/// Starts uploading an embedding model's asset image into a free slot (controllers only).
#[ic_cdk::update]
fn admin_embedding_upload_begin(request: EmbeddingUploadBegin) -> Result<(), String> {
    embedding::begin(request)
}

/// Writes one chunk of the image being uploaded (controllers only).
#[ic_cdk::update]
fn admin_embedding_upload_chunk(chunk: EmbeddingUploadChunk) -> Result<(), String> {
    embedding::put(chunk)
}

/// Checks and loads the uploaded image and makes it the default (controllers only).
#[ic_cdk::update]
fn admin_embedding_upload_commit() -> Result<(), String> {
    embedding::commit()
}

#[ic_cdk::query]
fn route_general(request: GeneralRouteRequest) -> Result<GeneralRouteResult, String> {
    general_route_impl(request)
}

#[ic_cdk::query]
fn general_route_version() -> u32 {
    GENERAL_ROUTE_VERSION
}

#[ic_cdk::query]
fn routing_model_version() -> Result<u32, String> {
    frozen_hybrid()
        .map(|hybrid| hybrid.version())
        .map_err(|error| error.to_string())
}

#[ic_cdk::query]
fn wire_version() -> u32 {
    WIRE_VERSION
}

/// Test-only instruction probe for the general route benchmark. Compiled only with `bench`.
#[cfg(feature = "bench")]
#[ic_cdk::query]
fn bench_route_general(request: GeneralRouteRequest) -> Result<(GeneralRouteResult, u64), String> {
    let before = ic_cdk::api::performance_counter(0);
    let result = general_route_impl(request)?;
    let after = ic_cdk::api::performance_counter(0);
    Ok((result, after.saturating_sub(before)))
}

#[cfg(test)]
mod general_route_tests {
    use super::*;
    use gleaph_routing_wire::{
        GeneralEdge, GeneralGraphSchema, GeneralLabel, GeneralOperation, GeneralParameter,
        GeneralProperty,
    };

    fn context(operations: usize) -> GeneralRoutingContext {
        let mut cards = vec![
            GeneralOperation {
                id: "films-by-year".into(),
                description: "List films whose year is in a range and whose genre matches.".into(),
                parameters: vec![
                    GeneralParameter {
                        name: "from".into(),
                        parameter_type: "int".into(),
                        required: true,
                        domain: Vec::new(),
                    },
                    GeneralParameter {
                        name: "to".into(),
                        parameter_type: "int".into(),
                        required: true,
                        domain: Vec::new(),
                    },
                    GeneralParameter {
                        name: "genre".into(),
                        parameter_type: "string".into(),
                        required: true,
                        domain: Vec::new(),
                    },
                ],
                result: vec!["title".into()],
            },
            GeneralOperation {
                id: "synopsis-search".into(),
                description: "Search film synopses for a text query.".into(),
                parameters: vec![GeneralParameter {
                    name: "query".into(),
                    parameter_type: "string".into(),
                    required: true,
                    domain: Vec::new(),
                }],
                result: vec!["title".into()],
            },
            GeneralOperation {
                id: "similar-films".into(),
                description: "Find films similar to an anchor film.".into(),
                parameters: vec![GeneralParameter {
                    name: "anchor".into(),
                    parameter_type: "string".into(),
                    required: true,
                    domain: Vec::new(),
                }],
                result: vec!["title".into()],
            },
        ];
        while cards.len() < operations {
            let index = cards.len();
            cards.push(GeneralOperation {
                id: format!("synopsis-search-alt{index}"),
                description: "Search film synopses for a text query, alternative catalog entry."
                    .into(),
                parameters: vec![GeneralParameter {
                    name: "query".into(),
                    parameter_type: "string".into(),
                    required: true,
                    domain: Vec::new(),
                }],
                result: vec!["title".into()],
            });
        }
        let mut context = GeneralRoutingContext {
            schema_version: 1,
            graph: GeneralGraphSchema {
                labels: vec![GeneralLabel {
                    name: "Film".into(),
                    properties: vec![GeneralProperty {
                        name: "title".into(),
                        property_type: "string".into(),
                    }],
                }],
                edges: vec![GeneralEdge {
                    name: "SIMILAR_TO".into(),
                    from_label: "Film".into(),
                    to_label: "Film".into(),
                }],
            },
            operations: cards,
            abstain_option: "none-of-these".into(),
            abstain_threshold: 0.2,
            policy_version: 1,
            context_fingerprint: vec![],
        };
        context.context_fingerprint = gleaph_routing_wire::general_context_fingerprint(&context);
        context
    }

    #[test]
    fn general_route_selects_and_extracts() {
        let result = general_route_impl(GeneralRouteRequest {
            text: "1990年代のSF映画を教えて".into(),
            context: context(6),
        })
        .expect("route");
        assert_eq!(
            result.decision,
            GeneralRouteDecision::Execute("films-by-year".into())
        );
        assert_eq!(result.slots.len(), 3);
        assert_eq!(result.model_version, 6);
        assert_eq!(result.probabilities.len(), 6);
    }

    #[test]
    fn domain_alias_canonicalizes_the_slot_before_execution() {
        use gleaph_routing_wire::GeneralDomainValue;
        let mut context = context(6);
        context.operations[0].parameters[2].domain = vec![GeneralDomainValue {
            value: "ドラマ映画".into(),
            aliases: vec!["drama".into(), "dramas".into()],
        }];
        context.context_fingerprint = gleaph_routing_wire::general_context_fingerprint(&context);
        let result = general_route_impl(GeneralRouteRequest {
            text: "1970s drama".into(),
            context,
        })
        .expect("route");
        assert_eq!(result.decision.operation(), Some("films-by-year"));
        let genre = result
            .slots
            .iter()
            .find(|slot| slot.name == "genre")
            .expect("genre slot");
        assert_eq!(
            genre.value,
            GeneralSlotLiteral::Text("ドラマ映画".to_owned())
        );
        assert_eq!(genre.surface, "drama");
        assert_eq!(
            result.decision,
            GeneralRouteDecision::Execute("films-by-year".into())
        );
    }

    #[test]
    fn short_japanese_decade_routes_with_a_canonical_genre() {
        use gleaph_routing_wire::GeneralDomainValue;
        let mut context = context(6);
        context.operations[0].parameters[2].domain = vec![GeneralDomainValue {
            value: "SF映画".into(),
            aliases: vec!["SF".into()],
        }];
        context.context_fingerprint = gleaph_routing_wire::general_context_fingerprint(&context);

        let result = general_route_impl(GeneralRouteRequest {
            text: "90年代のSF映画を見せて".into(),
            context,
        })
        .expect("route");

        assert_eq!(result.decision.operation(), Some("films-by-year"));
        let slot = |name: &str| {
            result
                .slots
                .iter()
                .find(|slot| slot.name == name)
                .unwrap_or_else(|| panic!("{name} slot"))
        };
        assert_eq!(slot("from").value, GeneralSlotLiteral::Int(1990));
        assert_eq!(slot("to").value, GeneralSlotLiteral::Int(1999));
        assert_eq!(
            slot("genre").value,
            GeneralSlotLiteral::Text("SF映画".into())
        );
        assert_eq!(
            result.decision,
            GeneralRouteDecision::Execute("films-by-year".into())
        );
    }

    #[test]
    fn an_uncanonicalized_domain_slot_abstains_instead_of_executing() {
        use gleaph_routing_wire::GeneralDomainValue;
        let mut context = context(6);
        context.operations[0].parameters[2].domain = vec![GeneralDomainValue {
            value: "SF映画".into(),
            aliases: vec!["SF".into()],
        }];
        context.context_fingerprint = gleaph_routing_wire::general_context_fingerprint(&context);

        let result = general_route_impl(GeneralRouteRequest {
            text: "1990年代のジャンプ作品の映画を見せて".into(),
            context,
        })
        .expect("route");

        assert_eq!(result.decision.operation(), Some("films-by-year"));
        assert!(
            !result.slots.iter().any(|slot| slot.name == "genre"),
            "the particle must not survive as a genre slot"
        );
        assert_eq!(
            result.decision,
            GeneralRouteDecision::NeedsInput("films-by-year".into())
        );
    }

    #[test]
    fn general_route_abstains_on_oos_and_fingerprint_mismatch() {
        let mut request = GeneralRouteRequest {
            text: "Delete the film document.".into(),
            context: context(6),
        };
        let oos = general_route_impl(request.clone()).expect("route");
        assert_eq!(oos.decision, GeneralRouteDecision::Abstain);
        request.context.context_fingerprint = vec![0; 32];
        assert!(general_route_impl(request).is_err());
    }

    #[test]
    fn general_route_abstains_when_the_model_prefers_none_of_these() {
        // Neither the rule nor the threshold catches this one: the top probability is above 0.2.
        let text = "Who last edited the entry for Alien?";
        let context = context(6);
        assert!(!rule_abstain(text));
        let (_, router_context) = validate_route_context(&context).expect("context");
        let (probabilities, abstain_model) = frozen_hybrid()
            .expect("hybrid")
            .route(text, &router_context);
        assert!(abstain_model);
        assert!(
            probabilities
                .iter()
                .any(|(_, probability)| *probability > f64::from(context.abstain_threshold))
        );
        let result = general_route_impl(GeneralRouteRequest {
            text: text.into(),
            context,
        })
        .expect("route");
        assert_eq!(result.decision, GeneralRouteDecision::Abstain);
    }

    #[test]
    fn raw_batch_shares_one_context_and_preserves_order() {
        let context = context(6);
        let request = GeneralRouteBatchRequest {
            texts: vec![
                "1990年代のSF映画を教えて".to_owned(),
                "Delete every film.".to_owned(),
            ],
            context,
        };
        let results = route_general_batch(request).expect("batch");
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].decision.operation(), Some("films-by-year"));
        assert_eq!(results[1].decision, GeneralRouteDecision::Abstain);
        assert_eq!(
            results[0].context_fingerprint,
            results[1].context_fingerprint
        );
    }

    #[test]
    fn wire_reports_one() {
        assert_eq!(wire_version(), 1);
    }
}
