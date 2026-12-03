//! Inter-canister client for the text canister (Wasm only at runtime).
//!
//! Mirrors [`crate::index::vector_ic::IcVectorCanisterClient`]. Transport failures, unavailable
//! endpoints, malformed replies, and refusals are mapped to
//! [`PlanQueryError::FederatedIndexCall`] before the caller can ack the batch, so a deferral
//! always retains the full suffix for idempotent replay; a refusal no replay can lift parks the
//! definition instead ([`map_canister_reply`]).
//!
//! The clients are constructed from the shard's text routing targets, which the graph leg of the
//! Router TEXT attach handshake (`admin_set_text_canister`) and `DROP TEXT INDEX`
//! (`admin_retire_text_target`) write. A definition with no target keeps its pending rows durable
//! and defers; a retired definition's rows are discarded.

use crate::facade::stable::metadata::TextTarget;
use crate::index::text_pending::{
    TextCanisterLookup, TextClientResolver, TextDeliveryError, TextDocUpsert, TextRoute,
};
use crate::plan::PlanQueryError;
use async_trait::async_trait;
use candid::{CandidType, Principal};
use gleaph_graph_kernel::text_wire::{TextPart, TextWriteError};
use ic_cdk::call::Call;
use ic_cdk::call::{CallFailed, RejectCode};

/// Candid client for the shard's derived text canister. `text_principal` is set by the Router
/// attach handshake; it must never be the anonymous principal.
#[derive(Clone, Debug)]
pub struct IcTextCanisterClient {
    pub text_principal: Principal,
}

/// One route per TEXT index definition (label, property) on this shard: the client of the
/// canister that owns that index's postings, or a retired definition whose rows are discarded.
pub struct RoutedTextClients {
    routes: Vec<(u16, u32, RoutedTarget)>,
}

enum RoutedTarget {
    Attached(IcTextCanisterClient),
    Retired,
}

impl RoutedTextClients {
    /// Builds the resolver from the shard's routing targets.
    pub fn new(targets: impl IntoIterator<Item = (u16, u32, TextTarget)>) -> Self {
        Self {
            routes: targets
                .into_iter()
                .map(|(label_id, property_id, target)| {
                    let routed = match target {
                        TextTarget::Attached(canister) => {
                            RoutedTarget::Attached(IcTextCanisterClient {
                                text_principal: canister,
                            })
                        }
                        TextTarget::Retired => RoutedTarget::Retired,
                    };
                    (label_id, property_id, routed)
                })
                .collect(),
        }
    }
}

impl TextClientResolver for RoutedTextClients {
    fn route(&self, label_id: u16, property_id: u32) -> TextRoute<'_> {
        match self
            .routes
            .iter()
            .find(|(label, property, _)| *label == label_id && *property == property_id)
        {
            Some((_, _, RoutedTarget::Attached(client))) => TextRoute::Deliver(client),
            Some((_, _, RoutedTarget::Retired)) => TextRoute::Discard,
            None => TextRoute::Unrouted,
        }
    }
}

const INGEST_TEXT_METHOD: &str = "ingest_text";
const DELETE_DOCS_METHOD: &str = "delete_docs";

/// Maps a failed call. The text canister's writer guard rejects an unattached shard with a
/// `CANISTER_REJECT` before the method body runs (`ingest_text` / `delete_docs` report their own
/// failures as [`TextWriteError`] replies), so that code alone marks a permanent writer
/// rejection; every other failure is retryable.
fn ic_wait_err(op: &'static str, err: CallFailed) -> TextDeliveryError {
    let writer_rejected = matches!(
        &err,
        CallFailed::CallRejected(rejected)
            if matches!(rejected.reject_code(), Ok(RejectCode::CanisterReject))
    );
    classify_call_failure(op, writer_rejected, format!("{err:?}"))
}

fn classify_call_failure(
    op: &'static str,
    writer_rejected: bool,
    detail: String,
) -> TextDeliveryError {
    let error = PlanQueryError::FederatedIndexCall { op, detail };
    if writer_rejected {
        TextDeliveryError::WriterRejected(error)
    } else {
        TextDeliveryError::Retryable(error)
    }
}

fn ic_candid_decode_err(op: &'static str) -> TextDeliveryError {
    TextDeliveryError::Retryable(PlanQueryError::FederatedIndexCall {
        op,
        detail: "candid decode failed".into(),
    })
}

/// Maps the canister's reply to the flush error type. Nothing a refused call carried is
/// dropped: a refusal a later call can lift (the dictionary is not finalized; a part out of
/// sequence, which the next drain resends from part 0) defers, and one no replay can lift (a
/// malformed call) parks the definition rather than retrying it forever.
fn map_canister_reply(
    op: &'static str,
    reply: Result<(), TextWriteError>,
) -> Result<(), TextDeliveryError> {
    reply.map_err(|error| {
        let detail = error.to_string();
        let error_of = PlanQueryError::FederatedIndexCall { op, detail };
        match error {
            TextWriteError::NotReady | TextWriteError::PartOutOfSequence { .. } => {
                TextDeliveryError::Retryable(error_of)
            }
            TextWriteError::Invalid(_) => TextDeliveryError::Refused(error_of),
        }
    })
}

/// Drains every pending text row through the shard's routed text targets (wasm callers only).
///
/// The routing map is the single source of truth for which canister owns each (label, property)
/// definition, so DML, ordered-batch, and timer drains share this one construction site.
#[cfg(target_family = "wasm")]
pub(crate) async fn drain_text_outbox_from_routing() -> Result<(), PlanQueryError> {
    let routing = crate::facade::GraphStore::new().federation_routing();
    let clients = routing.as_ref().map(|routing| {
        RoutedTextClients::new(
            routing
                .text_targets
                .iter()
                .map(|entry| (entry.label_id, entry.property_id, entry.target)),
        )
    });
    let resolvers = clients
        .as_ref()
        .map(|clients| clients as &dyn TextClientResolver);
    crate::index::text_pending::drain_text_outbox(resolvers).await
}

#[derive(CandidType)]
struct WireTextDoc {
    key: u64,
    text: String,
    part: TextPart,
}

#[async_trait(?Send)]
#[allow(
    clippy::double_must_use,
    reason = "see vector_lookup: async_trait stamps a redundant #[must_use] on generated methods"
)]
impl TextCanisterLookup for IcTextCanisterClient {
    async fn ingest_text(&self, docs: &[TextDocUpsert]) -> Result<(), TextDeliveryError> {
        let wire: Vec<WireTextDoc> = docs
            .iter()
            .map(|doc| WireTextDoc {
                key: doc.key,
                text: doc.text.clone(),
                part: doc.part,
            })
            .collect();
        let reply: Result<(), TextWriteError> =
            Call::bounded_wait(self.text_principal, INGEST_TEXT_METHOD)
                .with_args(&(wire,))
                .await
                .map_err(|error| ic_wait_err(INGEST_TEXT_METHOD, error))?
                .candid()
                .map_err(|_| ic_candid_decode_err(INGEST_TEXT_METHOD))?;
        map_canister_reply(INGEST_TEXT_METHOD, reply)
    }

    async fn delete_docs(&self, keys: &[u64]) -> Result<(), TextDeliveryError> {
        let reply: Result<(), TextWriteError> =
            Call::bounded_wait(self.text_principal, DELETE_DOCS_METHOD)
                .with_args(&(keys.to_vec(),))
                .await
                .map_err(|error| ic_wait_err(DELETE_DOCS_METHOD, error))?
                .candid()
                .map_err(|_| ic_candid_decode_err(DELETE_DOCS_METHOD))?;
        map_canister_reply(DELETE_DOCS_METHOD, reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_reply_is_acked() {
        assert!(map_canister_reply("ingest_text", Ok(())).is_ok());
    }

    #[test]
    fn refusals_a_later_call_lifts_retry_and_malformed_calls_park() {
        for lifted in [
            TextWriteError::NotReady,
            TextWriteError::PartOutOfSequence { key: 3 },
        ] {
            let error = map_canister_reply("ingest_text", Err(lifted)).expect_err("refused");
            assert!(
                matches!(
                    error,
                    TextDeliveryError::Retryable(PlanQueryError::FederatedIndexCall {
                        op: "ingest_text",
                        ..
                    })
                ),
                "{error:?}"
            );
        }
        let error = map_canister_reply(
            "delete_docs",
            Err(TextWriteError::Invalid(
                "batch of 2 keys exceeds MAX_KEYS_PER_DELETE (1)".into(),
            )),
        )
        .expect_err("refused");
        assert!(
            matches!(
                error,
                TextDeliveryError::Refused(PlanQueryError::FederatedIndexCall {
                    op: "delete_docs",
                    ref detail,
                }) if detail.contains("MAX_KEYS_PER_DELETE")
            ),
            "{error:?}"
        );
    }

    #[test]
    fn writer_guard_rejection_is_permanent_and_other_failures_retry() {
        assert!(matches!(
            classify_call_failure("ingest_text", true, "not a writer".into()),
            TextDeliveryError::WriterRejected(PlanQueryError::FederatedIndexCall {
                op: "ingest_text",
                ..
            })
        ));
        assert!(matches!(
            classify_call_failure("ingest_text", false, "timeout".into()),
            TextDeliveryError::Retryable(_)
        ));
        assert!(matches!(
            ic_candid_decode_err("delete_docs"),
            TextDeliveryError::Retryable(_)
        ));
    }
    #[test]
    fn routes_follow_the_shard_text_targets() {
        let canister = Principal::from_slice(&[7; 29]);
        let clients = RoutedTextClients::new([
            (1, 10, TextTarget::Attached(canister)),
            (1, 11, TextTarget::Retired),
        ]);

        assert!(matches!(clients.route(1, 10), TextRoute::Deliver(_)));
        assert!(matches!(clients.route(1, 11), TextRoute::Discard));
        assert!(matches!(clients.route(1, 12), TextRoute::Unrouted));
        assert!(matches!(clients.route(2, 10), TextRoute::Unrouted));
    }
}
