//! Router-owned inference control plane (ADR 0111).
//!
//! One inference canister per Router deployment. The deployment config keeps its principal
//! (`MemoryId` 48); each graph opts in through `GraphRuntimeConfig.inference_enabled` (`MemoryId` 5).
//! Provisioning goes through the existing Provision flow with the singleton
//! `LogicalResource::Inference`; the Router is the governance controller of the created canister.

use std::collections::BTreeSet;

use candid::{Encode, Principal};
use ic_cdk::api::msg_caller;
use ic_cdk_macros::update;

use crate::facade::stable::graph_catalog;
use crate::facade::stable::memory::GeneralRoutingProfile;
use crate::facade::stable::router_config;
use crate::general_routing;
use crate::prepared;
use crate::rbac::authorize_graph_routing_authority;
use crate::state::RouterError;
use crate::types;
use gleaph_gql_ic_wire::{GqlWireValue, decode_rows_blob};
use gleaph_router_wire::{
    Answer, AnswerRows, AskCandidate, AskFailure, AskFailureKind, AskParameter,
    AskParameterCandidates, AskParameterValue, AskStatus, DebugInterpretation, DebugSlot,
    Interpretation, InterpretationStatus,
};
#[cfg(target_family = "wasm")]
use gleaph_routing_wire::MAX_GENERAL_CONTEXT_BYTES;
use gleaph_routing_wire::{
    GeneralRouteBatchRequest, GeneralRouteDecision, GeneralRouteRequest, GeneralRouteResult,
    MAX_GENERAL_BATCH_QUESTIONS, MAX_GENERAL_BATCH_TEXT_BYTES, MAX_GENERAL_OPERATIONS,
};

/// Upper bound on question text forwarded to the inference canister. The canister enforces the same
/// wire cap; this keeps oversized questions out of the composite query before the hop.
const MAX_QUESTION_TEXT_BYTES: usize = gleaph_routing_wire::MAX_GENERAL_TEXT_BYTES;

/// Deployment-level inference changes are governance/controller-only in this slice.
fn require_controller() -> Result<Principal, RouterError> {
    let caller = msg_caller();
    if !ic_cdk::api::is_controller(&caller) {
        return Err(RouterError::NotAuthorized);
    }
    Ok(caller)
}

/// Bind or clear the deployment inference canister. A new binding is verified against the wire
/// contract before it is persisted.
#[update]
async fn admin_set_inference_canister(canister: Option<Principal>) -> Result<(), RouterError> {
    require_controller()?;
    if let Some(canister) = canister {
        if canister == Principal::anonymous() {
            return Err(RouterError::InvalidArgument(
                "inference canister cannot be anonymous".to_owned(),
            ));
        }
        verify_inference_canister(canister).await?;
    }
    router_config::update(|config| config.inference_canister = canister);
    Ok(())
}

/// Enable model routing for one graph. The first enable lazily provisions the deployment's
/// inference canister through the Provision flow; later enables reuse the binding.
#[update]
async fn enable_ask(graph_name: String) -> Result<Principal, RouterError> {
    let caller = require_controller()?;
    let graph_id = graph_catalog::lookup_graph_id(&graph_name)
        .ok_or_else(|| RouterError::NotFound(graph_name.clone()))?;

    let canister = if let Some(canister) = router_config::inference_canister() {
        // Finish an issuance whose ACK failed after the binding was recorded.
        crate::provisioning::graph::complete_pending_registration(
            gleaph_graph_kernel::provisioning::LogicalResource::Inference,
        )
        .await?;
        canister
    } else {
        let (canister, issuance) = provision_inference_canister(caller).await?;
        verify_inference_canister(canister).await?;
        router_config::update(|config| config.inference_canister = Some(canister));
        // The deployment binding now owns the canister: complete the issuance.
        issuance.complete().await?;
        canister
    };
    graph_catalog::set_graph_inference_enabled(graph_id, true)?;
    Ok(canister)
}

/// Disable model routing for one graph. The deployment binding is kept for other graphs.
#[update]
fn disable_ask(graph_name: String) -> Result<(), RouterError> {
    require_controller()?;
    let graph_id =
        graph_catalog::lookup_graph_id(&graph_name).ok_or(RouterError::NotFound(graph_name))?;
    graph_catalog::set_graph_inference_enabled(graph_id, false)
}

/// Provision the singleton inference canister. Replay is safe: the intent key is
/// `(deployment_id, LogicalResource::Inference)`.
async fn provision_inference_canister(
    caller: Principal,
) -> Result<(Principal, crate::provisioning::graph::ResourceIssuance), RouterError> {
    use gleaph_graph_kernel::provisioning::LogicalResource;
    use gleaph_graph_kernel::provisioning::wire::ProvisionableResource;

    let args = types::ProvisionGraphArgs {
        // The inference resource is deployment-scoped; the envelope has no graph.
        graph_name: String::new(),
        requested_resources: vec![ProvisionableResource {
            logical_resource: LogicalResource::Inference,
        }],
        authorized_caller: caller,
        owner: caller,
        admins: BTreeSet::new(),
        text_analyzer_id: 0,
        text_kinds: Vec::new(),
        text_positions: Default::default(),
        text_language: Default::default(),
        text_stop_words: Default::default(),
        text_document_limit: Default::default(),
    };
    let issuance = crate::provisioning::graph::provision_resource_flow(caller, args).await?;
    let canister = match issuance.response() {
        types::ProvisionGraphResponse::Accepted {
            created_resources, ..
        }
        | types::ProvisionGraphResponse::Replay {
            created_resources, ..
        } => created_resources
            .iter()
            .find(|resource| resource.logical_resource == LogicalResource::Inference)
            .map(|resource| resource.canister_id)
            .ok_or_else(|| {
                RouterError::Internal(
                    "provisioned inference canister missing from created_resources".to_owned(),
                )
            })?,
        types::ProvisionGraphResponse::Completed => router_config::inference_canister()
            .ok_or_else(|| {
                RouterError::Internal(
                    "inference provisioning completed but no binding was recorded".to_owned(),
                )
            })?,
    };
    Ok((canister, issuance))
}

/// Verify the wire contract version before a binding is persisted.
#[cfg(target_family = "wasm")]
async fn verify_inference_canister(canister: Principal) -> Result<(), RouterError> {
    use ic_cdk::call::Call;

    let version: u32 = Call::unbounded_wait(canister, "wire_version")
        .await
        .map_err(|error| RouterError::Internal(format!("wire_version call failed: {error}")))?
        .candid()
        .map_err(|error| RouterError::Internal(format!("wire_version decode failed: {error}")))?;
    if version != gleaph_routing_wire::WIRE_VERSION {
        return Err(RouterError::InvalidArgument(format!(
            "inference canister wire version {version} does not match {}",
            gleaph_routing_wire::WIRE_VERSION
        )));
    }
    Ok(())
}

#[cfg(not(target_family = "wasm"))]
async fn verify_inference_canister(_canister: Principal) -> Result<(), RouterError> {
    // Native unit tests have no management/inter-canister runtime; the PocketIC gate covers this.
    Ok(())
}

/// Read the per-graph ask configuration as `(abstain_threshold_bps, policy_version)`.
#[ic_cdk_macros::query]
fn get_ask_config(graph_name: String) -> Result<(u32, u32), RouterError> {
    let graph_id =
        graph_catalog::lookup_graph_id(&graph_name).ok_or(RouterError::NotFound(graph_name))?;
    authorize_graph_routing_authority(&msg_caller(), graph_id)?;
    let profile = graph_catalog::general_routing_profile(graph_id)?;
    Ok((profile.abstain_threshold_bps, profile.policy_version))
}

/// Set the per-graph ask configuration. Authorized for a graph tenant or Router controller
/// (ADR 0115); thresholds are basis points in `0..=10_000`.
#[update]
fn set_ask_config(
    graph_name: String,
    abstain_threshold_bps: u32,
    policy_version: u32,
) -> Result<(), RouterError> {
    general_routing::validate_profile(abstain_threshold_bps, policy_version)?;
    let graph_id =
        graph_catalog::lookup_graph_id(&graph_name).ok_or(RouterError::NotFound(graph_name))?;
    authorize_graph_routing_authority(&msg_caller(), graph_id)?;
    graph_catalog::set_general_routing_profile(
        graph_id,
        GeneralRoutingProfile {
            abstain_threshold_bps,
            policy_version,
        },
    )
}

/// Set or clear one ask parameter's declared values (ADR 0117).
///
/// Empty `values` clears the values. Values and aliases are trimmed, deduplicated and sorted so the
/// stored values (and therefore the routing-context fingerprint) are canonical. Authorized for a
/// graph tenant or Router controller, like the ask configuration (ADR 0115).
#[update]
fn set_ask_parameter_values(
    graph_name: String,
    parameter: String,
    values: Vec<gleaph_routing_wire::GeneralDomainValue>,
) -> Result<(), RouterError> {
    use gleaph_routing_wire::GeneralDomainValue;

    let graph_id = graph_catalog::lookup_graph_id(&graph_name)
        .ok_or_else(|| RouterError::NotFound(graph_name.clone()))?;
    authorize_graph_routing_authority(&msg_caller(), graph_id)?;
    let mut canonical: Vec<GeneralDomainValue> = values
        .into_iter()
        .map(|entry| {
            let mut aliases: Vec<String> = entry
                .aliases
                .iter()
                .map(|alias| alias.trim().to_owned())
                .filter(|alias| !alias.is_empty())
                .collect();
            aliases.sort();
            aliases.dedup();
            GeneralDomainValue {
                value: entry.value.trim().to_owned(),
                aliases,
            }
        })
        .filter(|entry| !entry.value.is_empty())
        .collect();
    canonical.sort_by(|left, right| left.value.cmp(&right.value));
    let mut domains = graph_catalog::routing_domains(graph_id)?;
    if canonical.is_empty() {
        domains.remove(&parameter);
        general_routing::validate_domains(&domains)?;
        return graph_catalog::clear_routing_domain(graph_id, &parameter);
    }
    domains.insert(parameter.clone(), canonical.clone());
    general_routing::validate_domains(&domains)?;
    graph_catalog::set_routing_domain(graph_id, parameter, canonical)
}

/// Read the graph's declared parameter domains, sorted by parameter name.
#[ic_cdk_macros::query]
fn get_ask_parameter_values(
    graph_name: String,
) -> Result<Vec<(String, Vec<gleaph_routing_wire::GeneralDomainValue>)>, RouterError> {
    let graph_id = graph_catalog::lookup_graph_id(&graph_name)
        .ok_or_else(|| RouterError::NotFound(graph_name.clone()))?;
    authorize_graph_routing_authority(&msg_caller(), graph_id)?;
    let domains = graph_catalog::routing_domains(graph_id)?;
    Ok(domains.into_iter().collect())
}

/// Interpret one natural-language question into a prepared operation and typed parameters.
///
/// This is a free composite query: it builds the caller-visible catalog context, asks the
/// inference canister for a choice, and returns only the public interpretation (no
/// probabilities, threshold, fingerprint or model version). It never executes a prepared query.
#[ic_cdk_macros::query(composite = true)]
async fn interpret(graph_name: String, text: String) -> Result<Interpretation, RouterError> {
    interpret_impl(&graph_name, text).await
}

/// Answer one natural-language question: interpret it, then execute the selected read-only
/// prepared query. `NeedsInput` and `Unsupported` answers do not execute anything. Execution is
/// re-authorized by the prepared-query path; the interpretation is never treated as authority.
#[ic_cdk_macros::query(composite = true)]
async fn ask(
    graph_name: String,
    text: String,
    read_mode: gleaph_graph_kernel::plan_exec::ReadMode,
) -> Result<Answer, RouterError> {
    let interpretation = interpret_impl(&graph_name, text).await?;
    match interpretation.status {
        InterpretationStatus::Answered => {}
        InterpretationStatus::NeedsInput | InterpretationStatus::Unsupported => {
            let status = match interpretation.status {
                InterpretationStatus::NeedsInput => AskStatus::NeedsInput,
                InterpretationStatus::Unsupported => AskStatus::Unsupported,
                InterpretationStatus::Answered => unreachable!(),
            };
            return Ok(finish_answer(Answer {
                status,
                interpretation,
                rows: None,
                failure: None,
                candidates: Vec::new(),
            }));
        }
    }
    let Some(operation) = interpretation.operation.clone() else {
        return Err(RouterError::Internal(
            "answered interpretation has no operation".to_owned(),
        ));
    };
    let mut interpretation = interpretation;
    if let Some(outcome) =
        resolve_interpretation_parameters(&mut interpretation, read_mode.clone()).await?
    {
        interpretation.status = InterpretationStatus::NeedsInput;
        interpretation.missing = outcome.unresolved;
        return Ok(finish_answer(Answer {
            status: AskStatus::NeedsInput,
            interpretation,
            rows: None,
            failure: None,
            candidates: outcome.candidates,
        }));
    }
    let params = ask_parameter_bytes(&interpretation)?;
    match prepared::prepared_query(operation, params, None, read_mode).await {
        Ok(rows) => Ok(finish_answer(Answer {
            status: AskStatus::Answered,
            rows: Some(AnswerRows {
                row_count: rows.row_count,
                rows_blob: rows.rows_blob,
                decimal_scales: rows.decimal_scales,
            }),
            interpretation,
            failure: None,
            candidates: Vec::new(),
        })),
        Err(error) => {
            let kind = match error {
                RouterError::NotAuthorized | RouterError::Forbidden => {
                    AskFailureKind::Authorization
                }
                RouterError::NotFound(_) | RouterError::InvalidArgument(_) => {
                    AskFailureKind::Catalog
                }
                _ => AskFailureKind::Execution,
            };
            Ok(Answer {
                status: AskStatus::Failed,
                failure: Some(AskFailure {
                    kind,
                    message: format!("{error:?}"),
                }),
                rows: None,
                interpretation,
                candidates: Vec::new(),
            })
        }
    }
}

/// Shared interpretation body used by `interpret` and `ask`.
async fn interpret_impl(graph_name: &str, text: String) -> Result<Interpretation, RouterError> {
    let graph_id = require_routing_graph(graph_name)?;
    if text.len() > MAX_QUESTION_TEXT_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "question text is {} bytes; max {}",
            text.len(),
            MAX_QUESTION_TEXT_BYTES
        )));
    }
    let caller = msg_caller();
    let context = general_routing::context_for_graph(graph_id, caller)?;
    if context.operations.len() > MAX_GENERAL_OPERATIONS {
        return Err(RouterError::InvalidArgument(format!(
            "routing context has {} operations; max {MAX_GENERAL_OPERATIONS}",
            context.operations.len()
        )));
    }
    let canister = router_config::inference_canister().ok_or_else(|| {
        RouterError::NotImplemented("inference canister is not provisioned".to_owned())
    })?;
    let expected_fingerprint = general_routing::context_fingerprint(&context);
    let context_operation_ids: BTreeSet<String> = context
        .operations
        .iter()
        .map(|operation| operation.id.clone())
        .collect();
    let request = GeneralRouteRequest {
        text,
        context: context.clone(),
    };
    let result = forward_route_general(canister, request).await?;
    if result.context_fingerprint.is_empty() {
        return Err(RouterError::Internal(
            "general route returned an empty context fingerprint".to_owned(),
        ));
    }
    let (operation, incomplete) = match &result.decision {
        GeneralRouteDecision::Execute(operation) => (operation, false),
        GeneralRouteDecision::NeedsInput(operation) => (operation, true),
        GeneralRouteDecision::Abstain => {
            return Ok(Interpretation {
                status: InterpretationStatus::Unsupported,
                operation: None,
                parameters: Vec::new(),
                missing: Vec::new(),
            });
        }
    };
    if !result
        .context_fingerprint
        .iter()
        .eq(expected_fingerprint.iter())
    {
        return Err(RouterError::Internal(
            "general route context fingerprint mismatch".to_owned(),
        ));
    }
    if !context_operation_ids.contains(operation) {
        return Err(RouterError::Internal(
            "general route returned an operation outside the caller-visible context".to_owned(),
        ));
    }
    let card = context
        .operations
        .iter()
        .find(|card| &card.id == operation)
        .ok_or_else(|| RouterError::Internal("selected operation vanished".to_owned()))?;
    let parameters: Vec<AskParameter> = result
        .slots
        .iter()
        .map(|slot| AskParameter {
            name: slot.name.clone(),
            value: match &slot.value {
                gleaph_routing_wire::GeneralSlotLiteral::Text(value) => {
                    AskParameterValue::Text(value.clone())
                }
                gleaph_routing_wire::GeneralSlotLiteral::Int(value) => {
                    AskParameterValue::Int(*value)
                }
            },
        })
        .collect();
    let missing: Vec<String> = card
        .parameters
        .iter()
        .filter(|parameter| {
            parameter.required
                && !parameters
                    .iter()
                    .any(|candidate| candidate.name == parameter.name)
        })
        .map(|parameter| parameter.name.clone())
        .collect();
    let status = if incomplete {
        InterpretationStatus::NeedsInput
    } else {
        InterpretationStatus::Answered
    };
    Ok(Interpretation {
        status,
        operation: Some(operation.clone()),
        parameters,
        missing,
    })
}

/// Resolve parameters that declare a prepared-query resolver.
///
/// A resolver is a read-only prepared query whose one `$text` parameter is the caller's raw slot
/// and whose `canonical` result is the value to execute. Zero candidates, or several with none
/// equal to the requested text, are not guessed: they make the answer `NeedsInput`, preserving the
/// fail-closed interpretation contract ([`choose_resolved`] owns the rule).
struct ResolveOutcome {
    unresolved: Vec<String>,
    candidates: Vec<AskParameterCandidates>,
}

async fn resolve_interpretation_parameters(
    interpretation: &mut Interpretation,
    read_mode: gleaph_graph_kernel::plan_exec::ReadMode,
) -> Result<Option<ResolveOutcome>, RouterError> {
    let Some(operation) = interpretation.operation.as_deref() else {
        return Ok(None);
    };
    let record = prepared::get_prepared_core(operation, msg_caller())?;
    let Some(metadata) = record.metadata.as_ref() else {
        return Ok(None);
    };
    let mut unresolved = Vec::new();
    let mut candidate_sets = Vec::new();
    for parameter in &metadata.parameters {
        let Some(resolver) = parameter.resolver.as_deref() else {
            continue;
        };
        let Some(slot) = interpretation
            .parameters
            .iter_mut()
            .find(|candidate| candidate.name == parameter.name)
        else {
            continue;
        };
        let AskParameterValue::Text(raw) = &slot.value else {
            unresolved.push(parameter.name.clone());
            continue;
        };
        let requested = raw.clone();
        let resolver_record = prepared::get_prepared_core(resolver, msg_caller())?;
        let Some(resolver_metadata) = resolver_record.metadata.as_ref() else {
            return Err(RouterError::Internal(format!(
                "resolver {resolver:?} has no metadata"
            )));
        };
        if resolver_metadata
            .parameters
            .iter()
            .any(|parameter| parameter.resolver.is_some())
        {
            return Err(RouterError::Internal(format!(
                "resolver {resolver:?} declares another resolver"
            )));
        }
        let fields = vec![(
            "text".to_owned(),
            gleaph_router_wire::GqlValue::Text(requested.clone()),
        )];
        let params = gleaph_gql_ic::encode_gql_params_blob(fields)
            .map_err(|error| RouterError::Internal(format!("encode resolver params: {error}")))?;
        let result =
            prepared::prepared_query(resolver.to_owned(), params, None, read_mode.clone()).await?;
        let Some(blob) = result.rows_blob else {
            unresolved.push(parameter.name.clone());
            continue;
        };
        let rows = decode_rows_blob(&blob).map_err(|error| {
            RouterError::Internal(format!("decode resolver {resolver:?} rows: {error}"))
        })?;
        let mut candidates = Vec::new();
        for row in &rows.rows {
            let Some(GqlWireValue::Text(canonical)) = row
                .columns
                .iter()
                .find(|(name, _)| name == "canonical")
                .map(|(_, value)| value)
            else {
                continue;
            };
            if !candidates.contains(canonical) {
                candidates.push(canonical.clone());
            }
        }
        match choose_resolved(&requested, candidates) {
            ResolverChoice::Missing => unresolved.push(parameter.name.clone()),
            ResolverChoice::Resolved(canonical) => slot.value = AskParameterValue::Text(canonical),
            ResolverChoice::Ambiguous(candidates) => {
                unresolved.push(parameter.name.clone());
                candidate_sets.push(AskParameterCandidates {
                    parameter: parameter.name.clone(),
                    requested,
                    candidates: candidates
                        .into_iter()
                        .map(|canonical| AskCandidate {
                            canonical,
                            label: None,
                        })
                        .collect(),
                });
            }
        }
    }
    Ok((!unresolved.is_empty()).then_some(ResolveOutcome {
        unresolved,
        candidates: candidate_sets,
    }))
}

/// What a resolver's distinct `canonical` values decide for one parameter.
#[derive(Debug, PartialEq, Eq)]
enum ResolverChoice {
    Missing,
    Resolved(String),
    Ambiguous(Vec<String>),
}

/// Pick the value to execute from a resolver's distinct candidates. A candidate equal to the
/// requested text is the caller naming that value, not a guess, so it wins over the other
/// partial matches; this is what lets a caller answer `NeedsInput` by choosing a candidate whose
/// text is contained in another candidate (`Alien` beside `Aliens`).
fn choose_resolved(requested: &str, mut candidates: Vec<String>) -> ResolverChoice {
    if let Some(at) = candidates
        .iter()
        .position(|candidate| candidate == requested)
    {
        return ResolverChoice::Resolved(candidates.swap_remove(at));
    }
    match candidates.len() {
        0 => ResolverChoice::Missing,
        1 => ResolverChoice::Resolved(candidates.remove(0)),
        _ => ResolverChoice::Ambiguous(candidates),
    }
}

/// Encode interpreted parameters as the compact prepared-query parameter blob.
fn ask_parameter_bytes(interpretation: &Interpretation) -> Result<Vec<u8>, RouterError> {
    let fields: Vec<(String, gleaph_router_wire::GqlValue)> = interpretation
        .parameters
        .iter()
        .map(|parameter| {
            (
                parameter.name.clone(),
                match &parameter.value {
                    AskParameterValue::Text(value) => {
                        gleaph_router_wire::GqlValue::Text(value.clone())
                    }
                    AskParameterValue::Int(value) => gleaph_router_wire::GqlValue::Int64(*value),
                },
            )
        })
        .collect();
    gleaph_gql_ic::encode_gql_params_blob(fields)
        .map_err(|error| RouterError::Internal(format!("encode interpreted parameters: {error}")))
}

/// Return the answer unless its Candid encoding exceeds the reply ceiling of `ask`, a composite
/// query (non-replicated execution).
///
/// The prepared-query path already enforces this on the inner result; `ask` adds the public
/// `Answer` envelope, so the composed reply needs the same check. A failure keeps the
/// interpretation and reports `ResponseTooLarge` rather than trapping the query or truncating rows.
fn finish_answer(answer: Answer) -> Answer {
    let encoded = match candid::Encode!(&answer) {
        Ok(encoded) => encoded,
        Err(error) => {
            return answer_payload_failure(answer, format!("ask response encode failed: {error}"));
        }
    };
    let limit = gleaph_message_sizing::ReplyExecution::NonReplicated.max_reply_bytes();
    if encoded.len() > limit {
        return answer_payload_failure(
            answer,
            format!(
                "ask response is {} bytes; safe limit is {limit} bytes",
                encoded.len()
            ),
        );
    }
    answer
}

/// Build a small failed answer while preserving the interpretation.
fn answer_payload_failure(answer: Answer, message: String) -> Answer {
    Answer {
        status: AskStatus::Failed,
        failure: Some(AskFailure {
            kind: AskFailureKind::ResponseTooLarge,
            message,
        }),
        rows: None,
        interpretation: answer.interpretation,
        candidates: Vec::new(),
    }
}

/// Controller/tenant diagnostic: interpret with the abstain threshold forced to zero and return
/// the raw probabilities, slots and fingerprint. Calibration uses this composite query to sweep
/// thresholds without changing the stored graph profile; it never executes a prepared query.
#[ic_cdk_macros::query(composite = true)]
async fn debug_interpret(
    graph_name: String,
    text: String,
) -> Result<DebugInterpretation, RouterError> {
    if text.len() > MAX_QUESTION_TEXT_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "question text is {} bytes; max {}",
            text.len(),
            MAX_QUESTION_TEXT_BYTES
        )));
    }
    let graph_id =
        graph_catalog::lookup_graph_id(&graph_name).ok_or(RouterError::NotFound(graph_name))?;
    let caller = msg_caller();
    authorize_graph_routing_authority(&caller, graph_id)?;
    if !graph_catalog::graph_inference_enabled(graph_id)? {
        return Err(RouterError::Forbidden);
    }
    let mut context = general_routing::context_for_graph(graph_id, caller)?;
    context.abstain_threshold = 0.0;
    context.context_fingerprint = general_routing::context_fingerprint(&context);
    let canister = router_config::inference_canister().ok_or_else(|| {
        RouterError::NotImplemented("inference canister is not provisioned".to_owned())
    })?;
    let request = GeneralRouteRequest { text, context };
    let result = forward_route_general(canister, request).await?;
    if result.context_fingerprint.len() != 32 {
        return Err(RouterError::Internal(
            "general raw route returned an invalid context fingerprint".to_owned(),
        ));
    }
    Ok(debug_from_route(result))
}

/// Map the inference-wire debug result to the public diagnostic type.
fn debug_from_route(result: GeneralRouteResult) -> DebugInterpretation {
    let (status, operation) = match result.decision {
        GeneralRouteDecision::Execute(operation) => {
            (InterpretationStatus::Answered, Some(operation))
        }
        GeneralRouteDecision::NeedsInput(operation) => {
            (InterpretationStatus::NeedsInput, Some(operation))
        }
        GeneralRouteDecision::Abstain => (InterpretationStatus::Unsupported, None),
    };
    DebugInterpretation {
        status,
        operation,
        probabilities: result.probabilities,
        slots: result
            .slots
            .into_iter()
            .map(|slot| DebugSlot {
                name: slot.name,
                value: match slot.value {
                    gleaph_routing_wire::GeneralSlotLiteral::Text(value) => {
                        AskParameterValue::Text(value)
                    }
                    gleaph_routing_wire::GeneralSlotLiteral::Int(value) => {
                        AskParameterValue::Int(value)
                    }
                },
                surface: slot.surface,
                start: slot.start,
                end: slot.end,
                rule: slot.rule,
            })
            .collect(),
        context_fingerprint: result.context_fingerprint,
        model_version: result.model_version,
    }
}

/// Controller/tenant diagnostic batch: score up to `MAX_GENERAL_BATCH_QUESTIONS` questions against
/// one shared threshold-zero context in a single composite query. Used by `gleaph ask --calibrate`;
/// it never executes and has no production quota.
#[ic_cdk_macros::query(composite = true)]
async fn debug_interpret_batch(
    graph_name: String,
    texts: Vec<String>,
) -> Result<Vec<DebugInterpretation>, RouterError> {
    if texts.is_empty() || texts.len() > MAX_GENERAL_BATCH_QUESTIONS {
        return Err(RouterError::InvalidArgument(format!(
            "batch must contain 1..={MAX_GENERAL_BATCH_QUESTIONS} questions"
        )));
    }
    let total_bytes: usize = texts.iter().map(String::len).sum();
    if total_bytes > MAX_GENERAL_BATCH_TEXT_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "batch texts are {total_bytes} bytes; max {MAX_GENERAL_BATCH_TEXT_BYTES}"
        )));
    }
    if texts
        .iter()
        .any(|text| text.len() > MAX_QUESTION_TEXT_BYTES)
    {
        return Err(RouterError::InvalidArgument(format!(
            "a question exceeds {MAX_QUESTION_TEXT_BYTES} bytes"
        )));
    }
    let graph_id =
        graph_catalog::lookup_graph_id(&graph_name).ok_or(RouterError::NotFound(graph_name))?;
    let caller = msg_caller();
    authorize_graph_routing_authority(&caller, graph_id)?;
    if !graph_catalog::graph_inference_enabled(graph_id)? {
        return Err(RouterError::Forbidden);
    }
    let mut context = general_routing::context_for_graph(graph_id, caller)?;
    context.abstain_threshold = 0.0;
    context.context_fingerprint = general_routing::context_fingerprint(&context);
    let canister = router_config::inference_canister().ok_or_else(|| {
        RouterError::NotImplemented("inference canister is not provisioned".to_owned())
    })?;
    let expected_fingerprint = general_routing::context_fingerprint(&context);
    let context_operation_ids: BTreeSet<String> = context
        .operations
        .iter()
        .map(|operation| operation.id.clone())
        .collect();
    let question_count = texts.len();
    let request = GeneralRouteBatchRequest { texts, context };
    let results = forward_route_general_batch(canister, request).await?;
    if results.len() != question_count {
        return Err(RouterError::Internal(
            "general raw batch reply length does not match the request".to_owned(),
        ));
    }
    for result in &results {
        if result.context_fingerprint.len() != 32 {
            return Err(RouterError::Internal(
                "general raw batch returned an invalid context fingerprint".to_owned(),
            ));
        }
        if !result
            .context_fingerprint
            .iter()
            .eq(expected_fingerprint.iter())
        {
            return Err(RouterError::Internal(
                "general raw batch context fingerprint mismatch".to_owned(),
            ));
        }
        if let Some(operation) = result.decision.operation()
            && !context_operation_ids.contains(operation)
        {
            return Err(RouterError::Internal(
                "general raw batch returned an operation outside the caller-visible context"
                    .to_owned(),
            ));
        }
    }
    Ok(results.into_iter().map(debug_from_route).collect())
}

/// Resolve a graph and enforce both access and the per-graph inference opt-in.
///
/// Access is the shared graph visibility gate (`RouterStore::resolve_graph_id_authorized`, the
/// same one `list_prepared` and `get_prepared` apply): a graph the caller may not see is
/// `NotFound`, and a visible graph whose provisioning is incomplete is `GraphUnavailable`.
fn require_routing_graph(
    graph_name: &str,
) -> Result<gleaph_graph_kernel::entry::GraphId, RouterError> {
    let graph_id = crate::facade::store::RouterStore::new()
        .resolve_graph_id_authorized(graph_name, msg_caller())?;
    if !graph_catalog::graph_inference_enabled(graph_id)? {
        return Err(RouterError::Forbidden);
    }
    Ok(graph_id)
}

#[cfg(target_family = "wasm")]
async fn forward_route_general_batch(
    canister: Principal,
    request: GeneralRouteBatchRequest,
) -> Result<Vec<GeneralRouteResult>, RouterError> {
    use candid::Encode;
    use ic_cdk::call::Call;
    let args = Encode!(&request)
        .map_err(|error| RouterError::Internal(format!("general batch encode: {error}")))?;
    if args.len() > MAX_GENERAL_CONTEXT_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "general batch request is {} bytes; max {}",
            args.len(),
            MAX_GENERAL_CONTEXT_BYTES
        )));
    }
    Call::bounded_wait(canister, "route_general_batch")
        .with_raw_args(&args)
        .await
        .map_err(|error| RouterError::Internal(format!("general batch call failed: {error}")))?
        .candid::<Result<Vec<GeneralRouteResult>, String>>()
        .map_err(|error| RouterError::Internal(format!("general batch decode: {error}")))?
        .map_err(RouterError::Internal)
}

#[cfg(not(target_family = "wasm"))]
async fn forward_route_general_batch(
    _: Principal,
    _: GeneralRouteBatchRequest,
) -> Result<Vec<GeneralRouteResult>, RouterError> {
    Err(RouterError::NotImplemented(
        "general batch routing requires a wasm runtime".to_owned(),
    ))
}

#[cfg(target_family = "wasm")]
async fn forward_route_general(
    canister: Principal,
    request: GeneralRouteRequest,
) -> Result<GeneralRouteResult, RouterError> {
    use candid::Encode;
    use ic_cdk::call::Call;
    let args = Encode!(&request)
        .map_err(|error| RouterError::Internal(format!("general route encode: {error}")))?;
    if args.len() > MAX_GENERAL_CONTEXT_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "general route request is {} bytes; max {}",
            args.len(),
            MAX_GENERAL_CONTEXT_BYTES
        )));
    }
    Call::bounded_wait(canister, "route_general")
        .with_raw_args(&args)
        .await
        .map_err(|error| RouterError::Internal(format!("general route call failed: {error}")))?
        .candid::<Result<GeneralRouteResult, String>>()
        .map_err(|error| RouterError::Internal(format!("general route decode: {error}")))?
        .map_err(RouterError::Internal)
}

#[cfg(not(target_family = "wasm"))]
async fn forward_route_general(
    _: Principal,
    _: GeneralRouteRequest,
) -> Result<GeneralRouteResult, RouterError> {
    Err(RouterError::NotImplemented(
        "general routing requires a wasm runtime".to_owned(),
    ))
}

#[cfg(test)]
mod resolver_choice_tests {
    use super::{ResolverChoice, choose_resolved};

    fn texts(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn no_candidate_is_missing() {
        assert_eq!(choose_resolved("x", Vec::new()), ResolverChoice::Missing);
    }

    #[test]
    fn single_partial_match_resolves() {
        assert_eq!(
            choose_resolved("千と千尋", texts(&["千と千尋の神隠し"])),
            ResolverChoice::Resolved("千と千尋の神隠し".to_owned())
        );
    }

    #[test]
    fn several_partial_matches_stay_ambiguous() {
        assert_eq!(
            choose_resolved("エイリアン", texts(&["エイリアン2", "エイリアン3"])),
            ResolverChoice::Ambiguous(texts(&["エイリアン2", "エイリアン3"]))
        );
    }

    #[test]
    fn exact_match_wins_over_longer_titles_that_contain_it() {
        assert_eq!(
            choose_resolved(
                "エイリアン",
                texts(&["エイリアン", "エイリアン2", "エイリアン3"])
            ),
            ResolverChoice::Resolved("エイリアン".to_owned())
        );
        assert_eq!(
            choose_resolved("エイリアン", texts(&["エイリアン2", "エイリアン"])),
            ResolverChoice::Resolved("エイリアン".to_owned())
        );
    }
}

#[cfg(test)]
mod answer_payload_tests {
    use super::*;
    use gleaph_router_wire::InterpretationStatus;

    fn interpretation() -> Interpretation {
        Interpretation {
            status: InterpretationStatus::Answered,
            operation: Some("find-films".to_owned()),
            parameters: Vec::new(),
            missing: Vec::new(),
        }
    }

    #[test]
    fn small_answer_is_unchanged() {
        let answer = Answer {
            status: AskStatus::Answered,
            interpretation: interpretation(),
            rows: Some(AnswerRows {
                row_count: 0,
                rows_blob: None,
                decimal_scales: None,
            }),
            failure: None,
            candidates: Vec::new(),
        };
        assert_eq!(finish_answer(answer.clone()), answer);
    }

    #[test]
    fn answer_between_the_update_and_query_ceilings_is_returned() {
        let answer = Answer {
            status: AskStatus::Answered,
            interpretation: interpretation(),
            rows: Some(AnswerRows {
                row_count: 1,
                rows_blob: Some(vec![
                    0;
                    gleaph_message_sizing::MAX_REPLICATED_REPLY_BYTES
                        + 64 * 1024
                ]),
                decimal_scales: None,
            }),
            failure: None,
            candidates: Vec::new(),
        };
        assert_eq!(finish_answer(answer.clone()), answer);
    }

    #[test]
    fn oversized_answer_reports_response_too_large() {
        let answer = Answer {
            status: AskStatus::Answered,
            interpretation: interpretation(),
            rows: Some(AnswerRows {
                row_count: 1,
                rows_blob: Some(vec![
                    0;
                    gleaph_message_sizing::MAX_NON_REPLICATED_REPLY_BYTES
                ]),
                decimal_scales: None,
            }),
            failure: None,
            candidates: Vec::new(),
        };
        let failed = finish_answer(answer);
        assert_eq!(failed.status, AskStatus::Failed);
        assert_eq!(
            failed.failure.as_ref().map(|failure| failure.kind),
            Some(AskFailureKind::ResponseTooLarge)
        );
        assert!(failed.rows.is_none());
    }
}
