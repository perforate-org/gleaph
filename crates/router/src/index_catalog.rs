//! Router index catalog mutations and shard fan-out (ADR 0009, ADR 0012).

use gleaph_graph_kernel::entry::{EdgeLabelId, GraphId, PropertyId};
use gleaph_graph_kernel::index::IndexedPropertyKind;
use leaph_gql::ast::ValueType;

use gleaph_graph_kernel::federation::IndexPurgeKind;

use crate::edge_index_direction::to_index_direction;
use crate::facade::stable::ROUTER_EDGE_INLINE_PROPERTY_PROFILES;
use crate::facade::stable::embedding_name_catalog::{
    intern_embedding_name, lookup_embedding_name_id, preflight_embedding_name,
};
use crate::facade::stable::index_name_catalog::{
    intern_index_name, lookup_index_name_id, preflight_index_name,
};
use crate::facade::stable::indexed_catalog::{
    IndexDefRecord, create_named_index, drop_named_index, get_named_index, load_graph_stats,
};
use crate::facade::stable::per_vertex_edge_index_jobs::PerVertexEdgeIndexStage;
use crate::facade::stable::vector_index_catalog;
use crate::facade::store::RouterStore;
use crate::index_ddl::{
    IndexDdlStatement, IndexTarget, TextIndexDdlStatement, VectorIndexDdlStatement,
};
use crate::planner_stats::{IndexCatalogEntry, RouterGraphStats};
use crate::state::RouterError;

/// Per-graph planner projection derived exclusively from `Active` physical-index lifecycle rows.
pub fn graph_stats_for(graph_id: GraphId) -> RouterGraphStats {
    load_graph_stats(graph_id)
}

pub(crate) async fn execute_index_ddl_for_graph(
    graph_id: GraphId,
    stmt: IndexDdlStatement,
) -> Result<(), RouterError> {
    match stmt {
        IndexDdlStatement::Create {
            index_name,
            if_not_exists,
            target,
        } => create_index(graph_id, &index_name, if_not_exists, &target).await,
        IndexDdlStatement::Drop {
            index_name,
            if_exists,
        } => drop_index(graph_id, &index_name, if_exists).await,
    }
}

/// Execute Router-owned semantic vector DDL. In provisioned mode (a `provision_canister` is
/// configured) a `CREATE VECTOR INDEX` on a graph with no vector target provisions a vector
/// canister first, then registers the definition against that target; otherwise it commits one
/// targetless `Registered` definition (dev mode).
pub(crate) async fn execute_vector_index_ddl_for_graph(
    graph_id: GraphId,
    stmt: VectorIndexDdlStatement,
) -> Result<(), RouterError> {
    match stmt {
        // `if_not_exists` is admitted by the parser but carries no creation semantics: an exact
        // re-declaration converges the definition + attach handshake either way, and any differing
        // declaration conflicts (the vector admission mirrors the TEXT admission's exact-replay
        // idempotency, ADR 0065).
        VectorIndexDdlStatement::Create {
            index_name,
            if_not_exists: _,
            target,
        } => create_vector_index(graph_id, &index_name, &target).await,
        VectorIndexDdlStatement::Drop {
            index_name,
            if_exists,
        } => drop_vector_index(graph_id, &index_name, if_exists).await,
        VectorIndexDdlStatement::Alter {
            index_name,
            weights,
            tuned,
        } => alter_vector_index(graph_id, &index_name, &weights, tuned),
    }
}

/// Execute `ALTER VECTOR INDEX <name> SET OPTIONS {...}` (ADR 0159): replace the search weights
/// the statement names. The weights live only in the Router's definition, so nothing is sent to
/// the vector canister and the next search reads them.
fn alter_vector_index(
    graph_id: GraphId,
    index_name: &str,
    weights: &gleaph_graph_kernel::search_weights::SearchWeightsPatch,
    tuned: Option<gleaph_graph_kernel::search_weights::TuningNote>,
) -> Result<(), RouterError> {
    let def = lookup_index_name_id(graph_id, index_name)
        .and_then(|name_id| vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id))
        .ok_or_else(|| RouterError::NotFound(format!("vector index {index_name}")))?;
    if def.lifecycle != vector_index_catalog::VectorIndexLifecycle::Active {
        return Err(RouterError::Conflict(format!(
            "vector index {index_name} is being dropped"
        )));
    }
    let tuned = tuned.map(|note| gleaph_graph_kernel::search_weights::SearchTuning {
        note,
        at_ns: crate::facade::store::ic_time_ns(),
        model_image: def.model_image,
    });
    vector_index_catalog::patch_vector_index_search_weights(
        graph_id,
        def.index_id,
        weights,
        tuned,
    )?;
    Ok(())
}

async fn create_vector_index(
    graph_id: GraphId,
    index_name: &str,
    target: &crate::index_ddl::VectorIndexTarget,
) -> Result<(), RouterError> {
    if index_name.is_empty() || target.embedding_name.is_empty() {
        return Err(RouterError::InvalidArgument(
            "vector index and embedding field names must not be empty".into(),
        ));
    }
    if target.dims == 0 {
        return Err(RouterError::InvalidArgument(
            "vector index dimensions must be positive".into(),
        ));
    }

    // A drop in progress on this graph still owns its definition row and, while it runs, the
    // graph's vector canister: admitting a definition now could race it.
    if vector_index_catalog::graph_has_dropping_index(graph_id) {
        return Err(RouterError::Conflict(
            "a vector index of this graph is being dropped; finish DROP VECTOR INDEX first".into(),
        ));
    }

    let store = RouterStore::new();

    // In provisioned mode, the graph may not yet have a vector canister. If none is set, provision
    // one before registering the definition so the created index has a dispatch target.
    let issued = if crate::facade::stable::router_config::provision_canister().is_some()
        && vector_index_catalog::graph_single_target(graph_id).is_none()
    {
        Some(provision_vector_canister(graph_id).await?)
    } else {
        None
    };
    let provisioned_target = match &issued {
        Some((canister, _)) => Some(*canister),
        None => vector_index_catalog::graph_single_target(graph_id),
    };
    let label_id = store.lookup_vertex_label_id(graph_id, &target.label)?;
    let existing_index_name_id = lookup_index_name_id(graph_id, index_name);
    let existing_embedding_name_id = lookup_embedding_name_id(graph_id, &target.embedding_name);

    if let Some(index_name_id) = existing_index_name_id {
        if get_named_index(graph_id, index_name_id).is_some() {
            return Err(RouterError::Conflict(format!(
                "index name already belongs to a property index: {index_name}"
            )));
        }
        if let Some(existing) =
            vector_index_catalog::get_vector_index_by_name_id(graph_id, index_name_id)
        {
            // The search weights are left out: `ALTER VECTOR INDEX` changes them after creation,
            // and replaying the original statement must not conflict with (or undo) that.
            let exact = existing_embedding_name_id == Some(existing.embedding_name_id)
                && existing.labels == [label_id]
                && existing.kind == target.kind
                && existing.metric == target.metric
                && existing.encoding == target.encoding
                && existing.dims == target.dims
                && existing.model == target.model
                && existing.late == target.late
                && existing.source == target.source;
            if !exact {
                return Err(RouterError::Conflict(format!(
                    "vector index definition already exists with a different declaration: {index_name}"
                )));
            }
            // Exact re-declaration (ADR 0065, mirroring the TEXT admission's exact-replay
            // contract): converge the attach handshake instead of conflicting. The ledger-level
            // replay of an APPLIED vector migration never re-executes this statement; a
            // re-execution happens only after a mid-handshake failure, where the definition
            // survives and the per-shard attach must resume. Idempotent per shard via the durable
            // vector-attach claim; dev mode is targetless and stays a pure no-op.
            if let Some(canister) = vector_index_catalog::graph_single_target(graph_id) {
                complete_vector_registration(None).await?;
                store
                    .attach_live_shards_to_vector_target(graph_id, canister)
                    .await?;
            }
            return Ok(());
        }
    }

    if let Some(embedding_name_id) = existing_embedding_name_id
        && vector_index_catalog::get_vector_index_by_embedding_name_id(graph_id, embedding_name_id)
            .is_some()
    {
        return Err(RouterError::Conflict(format!(
            "embedding field already has a vector index: {}",
            target.embedding_name
        )));
    }

    // Prove every fallible allocation before the first durable write. The following commit region
    // is synchronous and contains no recoverable validation or remote effect.
    preflight_index_name(graph_id, index_name)?;
    preflight_embedding_name(graph_id, &target.embedding_name)?;
    vector_index_catalog::preflight_allocate_vector_index_id()?;

    let index_name_id = intern_index_name(graph_id, index_name)?;
    let embedding_name_id = intern_embedding_name(graph_id, &target.embedding_name)?;
    let index_id = vector_index_catalog::allocate_vector_index_id()?;
    vector_index_catalog::register_vector_index(
        graph_id,
        vector_index_catalog::VectorIndexDefinition {
            index_id,
            index_name_id,
            embedding_name_id,
            labels: vec![label_id],
            kind: target.kind,
            metric: target.metric,
            encoding: target.encoding,
            dims: target.dims,
            model: target.model,
            search_weights: target.search_weights,
            late: target.late,
            source: target.source.clone(),
            target: provisioned_target
                .map(|canister| vector_index_catalog::VectorIndexTarget { canister }),
        },
        false,
    )?;
    // The definition row now owns the graph's vector canister: complete its issuance.
    complete_vector_registration(issued.map(|(_, issuance)| issuance)).await?;

    // ADR 0065 (provisioned mode): drive the shard-attach handshake for every live shard so the
    // migration/GQL-completed definition is dispatch-ready — embedding ingest requires the exact
    // target lane on each shard. Idempotent per shard via the durable vector-attach claim (a
    // replay converges without double-attaching). Dev mode stays targetless: the operator attaches
    // through the admin command (ADR 0065: no automatic attach without a provisioner).
    if let Some(canister) = provisioned_target {
        store
            .attach_live_shards_to_vector_target(graph_id, canister)
            .await?;
    }
    Ok(())
}

/// Execute Router-owned `DROP VECTOR INDEX [IF EXISTS]` (ADR 0065, ADR 0138).
///
/// - An unknown logical name, or a name owned by another index kind (property/TEXT), is not a
///   vector definition: suppressed by `IF EXISTS`, `NotFound` otherwise, never silently unowned
///   from its actual catalog (mirrors the TEXT drop lane).
/// - A targetless (`Registered`) definition owns no remote state: its row is removed at once.
/// - A targeted definition shares the graph's one vector canister with every other vector index
///   of the graph, so the drop retires the index on that canister instead of deleting it.
///   Unresolved `MemoryId` 53 direct-ingestion intents for the target reject the drop before any effect (the
///   rows key on the target principal, never on the logical name). The definition is then marked
///   `Dropping`, which stops ingestion, search and the graph-shard catalog for it, and the Vector
///   canister purges the index's rows. The row is removed only after the purge finishes; a failed
///   purge leaves the row `Dropping`, and the same statement resumes it.
///
/// The interned logical name is shared vocabulary and survives (TEXT-lane precedent); removing the
/// definition row frees the name for reuse via [`ensure_vector_index_name_available`].
pub(crate) async fn drop_vector_index(
    graph_id: GraphId,
    index_name: &str,
    if_exists: bool,
) -> Result<(), RouterError> {
    drop_vector_index_with(
        graph_id,
        index_name,
        if_exists,
        crate::vector_sync::admin_retire_vector_index,
    )
    .await
}

async fn drop_vector_index_with<Retire, RetireFuture>(
    graph_id: GraphId,
    index_name: &str,
    if_exists: bool,
    retire_on_canister: Retire,
) -> Result<(), RouterError>
where
    Retire: FnOnce(candid::Principal, u32) -> RetireFuture,
    RetireFuture: Future<Output = Result<(), String>>,
{
    let Some(name_id) = lookup_index_name_id(graph_id, index_name) else {
        if if_exists {
            return Ok(());
        }
        return Err(RouterError::NotFound(index_name.to_owned()));
    };
    let Some(def) = vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id) else {
        if if_exists {
            return Ok(());
        }
        return Err(RouterError::NotFound(index_name.to_owned()));
    };
    let Some(target) = def.target else {
        vector_index_catalog::remove_vector_index(graph_id, def.index_id);
        return Ok(());
    };
    if def.lifecycle == vector_index_catalog::VectorIndexLifecycle::Active {
        // One synchronous segment with the mark, so no intent is admitted between the gate and
        // the `Dropping` row that ingestion checks.
        if crate::facade::stable::vector_ingest_outbox::has_unresolved_for_target(target.canister) {
            return Err(RouterError::Conflict(format!(
                "vector index {index_name} has unresolved direct-ingestion intents; drop is rejected until they drain"
            )));
        }
        vector_index_catalog::mark_vector_index_dropping(graph_id, def.index_id)?;
    }
    retire_on_canister(target.canister, def.index_id)
        .await
        .map_err(|error| {
            RouterError::Conflict(format!(
                "vector index {index_name} could not be retired on its canister ({error}); it stays Dropping and DROP VECTOR INDEX resumes it"
            ))
        })?;
    vector_index_catalog::remove_vector_index(graph_id, def.index_id);
    Ok(())
}

/// Provision a vector canister for a graph that currently has no vector target, and return the
/// created canister principal. Uses the shared provisioned graph-admission flow with a single
/// `VectorIndex(0)` resource (the whole-graph target). Only callable when a
/// `provision_canister` is configured.
async fn provision_vector_canister(
    graph_id: GraphId,
) -> Result<
    (
        candid::Principal,
        crate::provisioning::graph::ResourceIssuance,
    ),
    RouterError,
> {
    use gleaph_graph_kernel::provisioning::LogicalResource;
    use gleaph_graph_kernel::provisioning::wire::ProvisionableResource;

    let caller = ic_cdk::api::msg_caller();
    let graph_name = crate::facade::stable::graph_catalog::graph_name(graph_id)
        .ok_or_else(|| RouterError::NotFound("graph not found".to_owned()))?;
    let args = crate::types::ProvisionGraphArgs {
        graph_name,
        requested_resources: vec![ProvisionableResource {
            logical_resource: LogicalResource::VectorIndex(GRAPH_VECTOR_RESOURCE),
        }],
        authorized_caller: caller,
        owner: caller,
        admins: std::collections::BTreeSet::new(),
        text_analyzer_id: 0, // plan 0332: koine (0) is the default; this flow carries no TextIndex resource
        text_kinds: Vec::new(),
        text_positions: Default::default(),
        text_language: Default::default(),
        text_stop_words: Default::default(),
        text_document_limit: Default::default(),
    };
    let issuance = crate::provisioning::graph::provision_resource_flow(caller, args).await?;
    let canister = match issuance.response() {
        // A replay is a retry whose earlier call never registered a definition (the ACK follows
        // the registration), so the canister id comes from Provision, not from the catalog.
        crate::types::ProvisionGraphResponse::Accepted {
            created_resources, ..
        }
        | crate::types::ProvisionGraphResponse::Replay {
            created_resources, ..
        } => created_resources
            .iter()
            .find(|r| matches!(r.logical_resource, LogicalResource::VectorIndex(_)))
            .map(|r| r.canister_id)
            .ok_or_else(|| {
                RouterError::Internal(
                    "provisioned vector canister missing from created_resources".to_owned(),
                )
            })?,
        crate::types::ProvisionGraphResponse::Completed => {
            vector_index_catalog::graph_single_target(graph_id).ok_or_else(|| {
                RouterError::Internal("vector target not set after provision".to_owned())
            })?
        }
    };
    Ok((canister, issuance))
}

/// The whole-graph vector target is issued as `VectorIndex(0)`.
const GRAPH_VECTOR_RESOURCE: gleaph_graph_kernel::federation::VectorIndexId =
    gleaph_graph_kernel::federation::VectorIndexId::new(0);

/// Complete the graph vector canister's issuance once a definition owns it: the issuance this
/// call made, or one an earlier call left pending.
async fn complete_vector_registration(
    issuance: Option<crate::provisioning::graph::ResourceIssuance>,
) -> Result<(), RouterError> {
    match issuance {
        Some(issuance) => issuance.complete().await,
        None => {
            crate::provisioning::graph::complete_pending_registration(
                gleaph_graph_kernel::provisioning::LogicalResource::VectorIndex(
                    GRAPH_VECTOR_RESOURCE,
                ),
            )
            .await
        }
    }
}

/// Default analyzer for TEXT definitions with no explicit `ANALYZER` clause (plan 0332:
/// the script-dispatched multilingual composite, `ANALYZER_ID=0`, is the DEFAULT; ids 1
/// and 2 stay registered and non-default). Breaking DDL-semantics change under the V1
/// fresh-install policy — a default CREATE TEXT INDEX now requires the dictionary
/// upload flow (the same MPD container as id 2).
pub(crate) const TEXT_INDEX_ANALYZER_V0: u32 = 0;

/// Resolves an `ANALYZER <name>` clause to its registered pipeline id (plan 0331,
/// plan 0332 widening, plan 0343 rename `mecab` → `japanese`). Names are implementation
/// names (MySQL `WITH PARSER ngram` precedent); ids stay internal. Unknown names fail
/// closed at admission with this recorded wording (the old `mecab` name rejects here
/// with the new wording — pre-production rename is free, no alias).
pub(crate) fn resolve_analyzer_name(name: &str) -> Result<u32, RouterError> {
    // Ids mirror `text_canister::ANALYZER_MULTILINGUAL` / `ANALYZER_UNICODE_BIGRAM` /
    // `ANALYZER_MECAB` / `ANALYZER_KOREAN` (the Router does not depend on the canister crate).
    match name {
        "multilingual" => Ok(0),
        "unicode_bigram" => Ok(1),
        "japanese" => Ok(2),
        "korean" => Ok(3),
        other => Err(RouterError::InvalidArgument(format!(
            "unknown ANALYZER name `{other}` (admitted set: multilingual, unicode_bigram, japanese, korean)"
        ))),
    }
}

/// Resolves one `WITH DICTIONARY <lang>` element to its kernel `DictKind` (plan 0343).
/// The index-ddl parser already restricts the surface to the closed lowercase set;
/// this re-normalizes defensively (trim + lowercase) and fails closed on anything
/// outside {japanese, korean, thai, chinese} HERE before any durable or remote effect.
pub(crate) fn resolve_dict_kind(
    name: &str,
) -> Result<gleaph_graph_kernel::provisioning::dictionary::DictKind, RouterError> {
    use gleaph_graph_kernel::provisioning::dictionary::DictKind;
    match name.trim().to_lowercase().as_str() {
        "japanese" => Ok(DictKind::Japanese),
        "korean" => Ok(DictKind::Korean),
        "thai" => Ok(DictKind::Thai),
        "chinese" => Ok(DictKind::Chinese),
        other => Err(RouterError::InvalidArgument(format!(
            "unknown DICTIONARY kind `{other}` (admitted set: japanese, korean, thai, chinese)"
        ))),
    }
}

/// Execute Router-owned TEXT index DDL (plan 0297): `CREATE TEXT INDEX` admission and
/// `DROP TEXT INDEX` catalog removal.
pub(crate) async fn execute_text_index_ddl_for_graph(
    graph_id: GraphId,
    stmt: TextIndexDdlStatement,
) -> Result<(), RouterError> {
    match stmt {
        TextIndexDdlStatement::Create {
            index_name,
            if_not_exists,
            label,
            property,
            analyzer,
            dictionaries,
            language,
            stop_words,
            positions,
            document_limit,
        } => {
            execute_create_text_index(
                graph_id,
                &index_name,
                &label,
                &property,
                if_not_exists,
                TextIndexAnalysis {
                    analyzer: analyzer.as_deref(),
                    dictionaries: &dictionaries,
                    language,
                    stop_words,
                    positions,
                    document_limit,
                },
            )
            .await
        }
        TextIndexDdlStatement::Drop {
            index_name,
            if_exists,
        } => drop_text_index(graph_id, &index_name, if_exists).await,
    }
}

/// How a `CREATE TEXT INDEX` analyzes and stores its text, as the DDL declared it; the default
/// is the default analyzer, no dictionary and no positions.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TextIndexAnalysis<'a> {
    /// `ANALYZER <name>`; `None` is the default analyzer.
    pub(crate) analyzer: Option<&'a str>,
    /// `WITH DICTIONARY <lang>, ...` in declaration order.
    pub(crate) dictionaries: &'a [String],
    /// `LANGUAGE <name>`.
    pub(crate) language: gleaph_graph_kernel::provisioning::init_args::TextLanguage,
    /// `WITHOUT STOP WORDS` after the language.
    pub(crate) stop_words: gleaph_graph_kernel::provisioning::init_args::TextStopWords,
    /// `WITH POSITIONS`.
    pub(crate) positions: gleaph_graph_kernel::provisioning::init_args::TextPositions,
    /// `MAX DOCUMENT BYTES <n>`: values longer than this are left out of the index.
    pub(crate) document_limit: gleaph_graph_kernel::provisioning::init_args::TextDocumentLimit,
}

/// Execute Router-owned TEXT index admission (plan 0297).
///
/// In provisioned mode a standalone `TextIndex(id)` resource is issued through the shared ADR
/// 0035 add-on flow (as for vector indexes: no `GraphShard` in the request); Provision creates and
/// installs the text canister inside the awaited envelope exchange, and the returned canister id
/// is registered as the definition's target, flipping its status to `Ready`. Dev mode commits one
/// targetless `Registered` definition.
///
/// An exact re-issue of an existing declaration is a no-op returning the existing resource — this
/// admits both a bare replay and `IF NOT EXISTS`; any differing re-declaration of the logical name
/// conflicts before any durable or remote effect even under `IF NOT EXISTS`, mirroring the vector
/// catalog's stricter-than-name rule and keeping cross-kind name theft fail-closed. `if_not_exists`
/// additionally arms the catalog co-write's duplicate guard across the provision await window.
pub(crate) async fn execute_create_text_index(
    graph_id: GraphId,
    index_name: &str,
    vertex_label: &str,
    property: &str,
    if_not_exists: bool,
    analysis: TextIndexAnalysis<'_>,
) -> Result<(), RouterError> {
    let TextIndexAnalysis {
        analyzer,
        dictionaries,
        language,
        stop_words,
        positions,
        document_limit,
    } = analysis;
    use crate::facade::stable::text_index_catalog;
    use gleaph_graph_kernel::federation::TextIndexId;

    if index_name.is_empty() {
        return Err(RouterError::InvalidArgument(
            "text index name must not be empty".to_owned(),
        ));
    }
    // Admission-owned analyzer resolution (plan 0331): absent clause = default pipeline
    // (byte-compatible), a known name resolves to its id, an unknown name fails closed
    // HERE before any durable or remote effect.
    let analyzer_id = match analyzer {
        None => TEXT_INDEX_ANALYZER_V0,
        Some(name) => resolve_analyzer_name(name)?,
    };
    text_index_catalog::validate_analyzer_language(analyzer_id, language, stop_words)?;
    // Plan 0343: the kinds selection resolves element-wise (unknown kinds fail
    // closed here); the (analyzer, kinds) strict matrix is enforced inside
    // `register_text_index` before any durable or remote effect. The RESOLVED kinds
    // ride to the canister init args through `provision_text_canister` →
    // `ProvisionGraphArgs.text_kinds` → `build_install_args_with_router`
    // (`TextCanisterInitArgs.kinds`, field name per the landed kernel `init_args.rs`); the
    // definition row pins the same kinds, so admission, catalog, and init agree.
    let mut kinds = dictionaries
        .iter()
        .map(|name| resolve_dict_kind(name))
        .collect::<Result<Vec<_>, _>>()?;
    // Canonical order for replay equality (the DDL preserves input order; the
    // catalog row is sorted — `register_text_index` re-normalizes defensively).
    kinds.sort();
    kinds.dedup();
    let store = RouterStore::new();
    let label_id = store.lookup_vertex_label_id(graph_id, vertex_label)?;
    let property_id = store.lookup_property_id(graph_id, property)?;

    // Resolve every conflict against existing state before any write or remote effect: an exact
    // replay returns the existing resource unchanged; cross-kind logical-name reuse conflicts.
    if let Some(index_name_id) = lookup_index_name_id(graph_id, index_name) {
        if get_named_index(graph_id, index_name_id).is_some() {
            return Err(RouterError::Conflict(format!(
                "index name already belongs to a property index: {index_name}"
            )));
        }
        if vector_index_catalog::get_vector_index_by_name_id(graph_id, index_name_id).is_some() {
            return Err(RouterError::Conflict(format!(
                "index name already belongs to a vector index: {index_name}"
            )));
        }
        if let Some(existing) =
            text_index_catalog::get_text_index_by_name_id(graph_id, index_name_id)
        {
            if existing.status == text_index_catalog::TextIndexStatus::Dropping {
                return Err(RouterError::Conflict(format!(
                    "text index {index_name} is being dropped; repeat DROP TEXT INDEX to finish it before re-creating"
                )));
            }
            let exact = existing.label_id == label_id
                && existing.property_id == property_id
                && existing.analyzer_id == analyzer_id
                && existing.kinds == kinds
                && existing.positions == positions
                && existing.language == language
                && existing.stop_words == stop_words
                && existing.document_limit == document_limit;
            if !exact {
                return Err(RouterError::Conflict(format!(
                    "text index already exists with a different declaration: {index_name}"
                )));
            }
            // Exact re-declaration: converge the registration ACK and the attach handshake
            // instead of conflicting, so a retry after a failure in either finishes it
            // (idempotent).
            if let Some(canister) = existing.target {
                crate::provisioning::graph::complete_pending_registration(
                    gleaph_graph_kernel::provisioning::LogicalResource::TextIndex(
                        TextIndexId::new(existing.text_index_id),
                    ),
                )
                .await?;
                attach_live_shards_to_text_target(
                    graph_id,
                    existing.label_id.raw(),
                    existing.property_id.raw(),
                    canister,
                )
                .await?;
            }
            return Ok(());
        }
    }

    // A new name may not cover a (label, property) another text definition already claims. This
    // runs before the name is interned, the id allocated or a canister provisioned: found later,
    // the conflict would leave a canister no catalog row references.
    text_index_catalog::preflight_text_property_unclaimed(graph_id, label_id, property_id)?;

    // Prove fallible allocations before the first durable write. The commit region below is
    // otherwise synchronous except for the single awaited provision send.
    preflight_index_name(graph_id, index_name)?;
    text_index_catalog::preflight_allocate_text_index_id()?;

    let index_name_id = intern_index_name(graph_id, index_name)?;
    let raw_id = text_index_catalog::allocate_text_index_id()?;

    let issued = if crate::facade::stable::router_config::provision_canister().is_some() {
        Some(
            provision_text_canister(
                graph_id,
                TextIndexId::new(raw_id),
                analyzer_id,
                &kinds,
                TextCreation {
                    positions,
                    language,
                    stop_words,
                    document_limit,
                },
            )
            .await?,
        )
    } else {
        None
    };
    let target = issued.as_ref().map(|(canister, _)| *canister);

    text_index_catalog::register_text_index(
        graph_id,
        text_index_catalog::TextIndexDefinition {
            text_index_id: raw_id,
            index_name_id,
            label_id,
            property_id,
            analyzer_id,
            kinds,
            positions,
            language,
            stop_words,
            document_limit,
            target,
        },
        if_not_exists,
    )?;
    // The definition row now owns the canister: only now may Provision complete the issuance.
    if let Some((canister, issuance)) = issued {
        issuance.complete().await?;
        attach_live_shards_to_text_target(graph_id, label_id.raw(), property_id.raw(), canister)
            .await?;
    }
    Ok(())
}

/// Attach every live shard to the graph's TEXT target: the text canister authorizes the shard as a
/// document writer, then the shard's local routing learns the target (see
/// [`crate::text_sync::attach_shard_to_text_canister`]). The Router keeps no separate text readiness bit: the definition is planner-
/// visible only when `Ready` with a target, and delivery is driven by the shard's local routing.
async fn attach_live_shards_to_text_target(
    graph_id: GraphId,
    label_id: u16,
    property_id: u32,
    text_canister: candid::Principal,
) -> Result<(), RouterError> {
    for shard in crate::facade::stable::graph_catalog::list_shards_for_graph_id(graph_id)? {
        crate::text_sync::attach_shard_to_text_canister(
            &shard,
            label_id,
            property_id,
            text_canister,
        )
        .await
        .map_err(RouterError::Internal)?;
    }
    Ok(())
}

/// Execute Router-owned `DROP TEXT INDEX [IF EXISTS]`: remove the TEXT definition and, when it
/// was provisioned, delete its text canister (ADR 0138).
///
/// - A name owned by another index kind is not a TEXT definition: it is treated as absent
///   (suppressed by `IF EXISTS`, `NotFound` otherwise), never silently unowned from its catalog.
/// - A live migration-driven backfill build rejects with `Conflict` before any effect: its
///   convergence proof keys on this row, so removing it mid-build would orphan the build record
///   and reopen the readiness gate.
/// - A targetless (dev-mode) definition has no canister, so its row is removed directly.
/// - A provisioned definition is first marked `Dropping` (planner-invisible, DML-inert, never
///   attached again, name still taken). Then every live shard retires its text target so pending
///   rows are discarded, Provision stops and deletes the canister, and only after Provision
///   confirms does the Router remove its issuance record and the row. A failure on the way leaves
///   the row `Dropping`; repeating the drop resumes from the first unfinished step, and each step
///   is idempotent.
pub(crate) async fn drop_text_index(
    graph_id: GraphId,
    index_name: &str,
    if_exists: bool,
) -> Result<(), RouterError> {
    drop_text_index_with(
        graph_id,
        index_name,
        if_exists,
        crate::provisioning::resource::delete_provisioned_resource,
    )
    .await
}

async fn drop_text_index_with<Delete, DeleteFuture>(
    graph_id: GraphId,
    index_name: &str,
    if_exists: bool,
    delete_canister: Delete,
) -> Result<(), RouterError>
where
    Delete: FnOnce(
        gleaph_graph_kernel::provisioning::LogicalResource,
        candid::Principal,
    ) -> DeleteFuture,
    DeleteFuture: Future<Output = Result<(), RouterError>>,
{
    use crate::facade::stable::text_index_catalog;
    use gleaph_graph_kernel::federation::TextIndexId;
    use gleaph_graph_kernel::provisioning::LogicalResource;

    let Some(name_id) = lookup_index_name_id(graph_id, index_name) else {
        if if_exists {
            return Ok(());
        }
        return Err(RouterError::NotFound(index_name.to_owned()));
    };
    let Some(def) = text_index_catalog::get_text_index_by_name_id(graph_id, name_id) else {
        if if_exists {
            return Ok(());
        }
        return Err(RouterError::NotFound(index_name.to_owned()));
    };
    if text_index_catalog::get_text_backfill_build(graph_id, def.text_index_id).is_some() {
        return Err(RouterError::Conflict(format!(
            "text index {index_name} has an active backfill build; drop is rejected until it converges or fails"
        )));
    }
    let Some(canister) = def.target else {
        text_index_catalog::remove_text_index(graph_id, def.text_index_id);
        return Ok(());
    };

    let def = text_index_catalog::mark_text_index_dropping(graph_id, def.text_index_id)?;
    crate::text_sync::retire_text_target_on_live_shards(
        graph_id,
        def.label_id.raw(),
        def.property_id.raw(),
    )
    .await
    .map_err(RouterError::Internal)?;
    delete_canister(
        LogicalResource::TextIndex(TextIndexId::new(def.text_index_id)),
        canister,
    )
    .await?;
    text_index_catalog::remove_text_index(graph_id, def.text_index_id);
    Ok(())
}

/// Project one TEXT definition into its wire view by logical name (plan 0297).
pub(crate) fn text_index_info_by_name(
    graph_id: GraphId,
    index_name: &str,
) -> Result<crate::types::TextIndexInfo, RouterError> {
    use crate::facade::stable::text_index_catalog;

    let Some(index_name_id) = lookup_index_name_id(graph_id, index_name) else {
        return Err(RouterError::NotFound(index_name.to_owned()));
    };
    let def = text_index_catalog::get_text_index_by_name_id(graph_id, index_name_id)
        .ok_or_else(|| RouterError::NotFound(index_name.to_owned()))?;
    Ok(text_index_catalog::text_index_info(&def))
}

/// What a new text canister pins besides its analyzer and dictionary kinds.
#[derive(Clone, Copy, Debug)]
struct TextCreation {
    positions: gleaph_graph_kernel::provisioning::init_args::TextPositions,
    language: gleaph_graph_kernel::provisioning::init_args::TextLanguage,
    stop_words: gleaph_graph_kernel::provisioning::init_args::TextStopWords,
    document_limit: gleaph_graph_kernel::provisioning::init_args::TextDocumentLimit,
}

/// Issue one standalone `TextIndex(id)` resource through the shared provisioned add-on admission
/// flow and return the created canister principal. Only callable when a `provision_canister` is
/// configured (ADR 0035 issuance job → Provision creates the text canister → this caller registers
/// the returned canister id as the definition target).
async fn provision_text_canister(
    graph_id: GraphId,
    text_index_id: gleaph_graph_kernel::federation::TextIndexId,
    analyzer_id: u32,
    kinds: &[gleaph_graph_kernel::provisioning::dictionary::DictKind],
    creation: TextCreation,
) -> Result<
    (
        candid::Principal,
        crate::provisioning::graph::ResourceIssuance,
    ),
    RouterError,
> {
    use gleaph_graph_kernel::provisioning::LogicalResource;
    use gleaph_graph_kernel::provisioning::wire::ProvisionableResource;

    let caller = ic_cdk::api::msg_caller();
    let graph_name = crate::facade::stable::graph_catalog::graph_name(graph_id)
        .ok_or_else(|| RouterError::NotFound("graph not found".to_owned()))?;
    let args = crate::types::ProvisionGraphArgs {
        graph_name,
        requested_resources: vec![ProvisionableResource {
            logical_resource: LogicalResource::TextIndex(text_index_id),
        }],
        authorized_caller: caller,
        owner: caller,
        admins: std::collections::BTreeSet::new(),
        text_analyzer_id: analyzer_id,
        // Plan 0343: admission-canonical (sorted, deduped) kinds ride the provision
        // args into the canister init; empty means the dict-less default and the relay
        // streams zero calls.
        text_kinds: kinds.to_vec(),
        text_positions: creation.positions,
        text_language: creation.language,
        text_stop_words: creation.stop_words,
        text_document_limit: creation.document_limit,
    };
    let issuance = crate::provisioning::graph::provision_resource_flow(caller, args).await?;
    let canister = match issuance.response() {
        crate::types::ProvisionGraphResponse::Accepted {
            created_resources, ..
        }
        | crate::types::ProvisionGraphResponse::Replay {
            created_resources, ..
        } => created_resources
            .iter()
            .find(|r| matches!(r.logical_resource, LogicalResource::TextIndex(_)))
            .map(|r| r.canister_id)
            .ok_or_else(|| {
                RouterError::Internal(
                    "provisioned text canister missing from created_resources".to_owned(),
                )
            })?,
        crate::types::ProvisionGraphResponse::Completed => {
            // A completed prior admission already provisioned the canister; resolve it from the
            // catalog rather than issuing again.
            crate::facade::stable::text_index_catalog::get_text_index(graph_id, text_index_id.raw())
                .and_then(|def| def.target)
                .ok_or_else(|| {
                    RouterError::Internal("text target not set after provision".to_owned())
                })?
        }
    };
    Ok((canister, issuance))
}

#[derive(Debug)]
pub(crate) struct ResolvedIndexDefinition {
    pub entry: IndexCatalogEntry,
    /// Posting identity: the written property for flat indexes, the interned dotted leaf
    /// for nested vertex indexes.
    pub property_id: PropertyId,
    pub label_id: u16,
    pub edge_direction: Option<gleaph_graph_kernel::index::EdgeIndexDirection>,
}

/// Bounded declaration depth for nested vertex index paths (ADR 0073).
pub(crate) const MAX_VERTEX_NESTED_INDEX_SEGMENTS: usize = 8;

/// Resolve one logical CREATE INDEX target without allocating an index name, physical
/// namespace, or catalog row. Immediate DDL and migration preflight share this validation
/// owner. A nested vertex target additionally interns its ancestor and dotted-leaf property
/// names: Graph owns no property-name catalog, so the interned identities are part of the
/// resolved definition (vocabulary interning is idempotent and never allocates namespaces).
pub(crate) fn resolve_index_definition(
    graph_id: GraphId,
    target: &IndexTarget,
) -> Result<ResolvedIndexDefinition, RouterError> {
    let store = RouterStore::new();
    validate_target_labels(&store, graph_id, target)?;
    let property_id = match target.kind {
        IndexedPropertyKind::Vertex if target.property.contains('.') => {
            resolve_vertex_nested_leaf(graph_id, target)?
        }
        _ => store.lookup_property_id(graph_id, &target.property)?,
    };
    let label_id = match target.kind {
        IndexedPropertyKind::Vertex => store.lookup_vertex_label_id(graph_id, &target.label)?.raw(),
        IndexedPropertyKind::Edge | IndexedPropertyKind::PerVertexEdge => {
            store.lookup_edge_label_id(graph_id, &target.label)?.raw()
        }
    };
    let edge_direction = match target.kind {
        IndexedPropertyKind::Vertex => None,
        IndexedPropertyKind::Edge | IndexedPropertyKind::PerVertexEdge => Some(to_index_direction(
            target
                .edge_direction
                .expect("edge CREATE INDEX requires direction"),
        )),
    };

    let indexes_edges = target.kind != IndexedPropertyKind::Vertex;
    if indexes_edges
        && ROUTER_EDGE_INLINE_PROPERTY_PROFILES.with_borrow(|profiles| {
            profiles
                .get_record(graph_id, EdgeLabelId::from_raw(label_id))
                .is_some_and(|record| {
                    record.is_inline_struct() && record.inline_property_id() == Some(property_id)
                })
        })
    {
        return Err(RouterError::Conflict(format!(
            "edge label {} has an inline struct property {}; index a leaf field instead",
            target.label, target.property
        )));
    }
    if indexes_edges && target.property.contains('.') {
        let (top, _) = target
            .property
            .split_once('.')
            .expect("contains dot implies split_once");
        let top_id = store.lookup_property_id(graph_id, top)?;
        let is_field = ROUTER_EDGE_INLINE_PROPERTY_PROFILES.with_borrow(|profiles| {
            profiles
                .get_record(graph_id, EdgeLabelId::from_raw(label_id))
                .is_some_and(|record| {
                    record.is_inline_struct()
                        && record.inline_property_id() == Some(top_id)
                        && record.inline_struct_field_paths().iter().any(|path| {
                            path == &target.property || format!("{top}.{path}") == target.property
                        })
                })
        });
        if !is_field {
            return Err(RouterError::InvalidArgument(format!(
                "edge index property {} is not an inline struct leaf on label {}",
                target.property, target.label
            )));
        }
    }

    Ok(ResolvedIndexDefinition {
        entry: IndexCatalogEntry {
            kind: target.kind,
            vertex_label: (target.kind == IndexedPropertyKind::Vertex)
                .then(|| target.label.clone()),
            edge_label: indexes_edges.then(|| target.label.clone()),
            property: target.property.clone(),
            edge_direction: target.edge_direction,
        },
        property_id,
        label_id,
        edge_direction,
    })
}

/// Validates and interns one nested vertex index target (`ON (n.stats.score)`).
///
/// Validation is fail-closed on what a declaration can prove statically: bounded depth with
/// well-formed segments, and — when a typed graph schema constrains the label — that every
/// intermediate node is a declared record field and the leaf kind is scalar-indexable.
/// Untyped graphs accept the declaration; record shape drift at mutation time is handled by
/// the absence rule, not by schema enforcement in Graph.
fn resolve_vertex_nested_leaf(
    graph_id: GraphId,
    target: &IndexTarget,
) -> Result<PropertyId, RouterError> {
    let segments: Vec<&str> = target.property.split('.').collect();
    if segments.len() < 2 || segments.iter().any(|segment| segment.is_empty()) {
        return Err(RouterError::InvalidArgument(format!(
            "vertex nested index property {} is not a dotted path",
            target.property
        )));
    }
    if segments.len() > MAX_VERTEX_NESTED_INDEX_SEGMENTS {
        return Err(RouterError::InvalidArgument(format!(
            "vertex nested index property {} exceeds the maximum depth of {MAX_VERTEX_NESTED_INDEX_SEGMENTS} segments",
            target.property
        )));
    }
    validate_vertex_nested_leaf_kind(graph_id, target, &segments)?;

    let (top, _) = target
        .property
        .split_once('.')
        .expect("segments >= 2 implies split_once");
    // The ancestor stores the root record, so it must be resolvable by id in Graph; the
    // full dotted path becomes the leaf's posting identity. Catalog projections re-derive
    // both from the Router's own reverse name lookup (one derivation owner).
    RouterStore::commit_intern_property_name(graph_id, top)?;
    RouterStore::commit_intern_property_name(graph_id, &target.property)
}

/// Walks the typed schema along `segments`, rejecting non-record intermediates and
/// container leaves. Labels without any typed declaration are accepted (the runtime
/// absence rule covers shape drift).
fn validate_vertex_nested_leaf_kind(
    graph_id: GraphId,
    target: &IndexTarget,
    segments: &[&str],
) -> Result<(), RouterError> {
    let Some(schema) =
        crate::facade::stable::graph_type_catalog::try_property_schema_for_graph_id(graph_id)?
    else {
        return Ok(());
    };
    nested_leaf_kind_error(&schema, &target.label, &target.property, segments)
        .map_err(RouterError::InvalidArgument)
}

/// Pure typed-schema walk for one declared nested leaf path.
fn nested_leaf_kind_error(
    schema: &dyn leaph_gql::type_check::PropertySchema,
    label: &str,
    property_path: &str,
    segments: &[&str],
) -> Result<(), String> {
    let specs = schema.node_property_types(&[label.to_owned()]);
    let Some((_, value_type, _)) = specs.iter().find(|(name, _, _)| name == segments[0]) else {
        return Ok(());
    };
    let mut current = strip_not_null(value_type);
    for segment in &segments[1..] {
        let ValueType::Record { fields, .. } = current else {
            return Err(format!(
                "vertex nested index property {property_path}: `{}` is not a record type on label {label}",
                segments[0]
            ));
        };
        let Some(field) = fields.iter().find(|field| field.name == *segment) else {
            return Err(format!(
                "vertex nested index property {property_path}: record type has no field `{segment}`"
            ));
        };
        current = strip_not_null(&field.value_type);
    }
    if value_type_is_container(current) {
        return Err(format!(
            "vertex nested index property {property_path}: leaf kind is not scalar-indexable"
        ));
    }
    Ok(())
}

fn strip_not_null(value_type: &ValueType) -> &ValueType {
    match value_type {
        ValueType::NotNull(inner) => inner,
        other => other,
    }
}

/// Container kinds stay unindexable (ADR 0073): their leaves would need a second key domain.
fn value_type_is_container(value_type: &ValueType) -> bool {
    // Enumerate the scalar domain that indexing supports. Anything else (including a future
    // variant) is rejected, so an unknown type cannot silently become indexable.
    let scalar = matches!(
        value_type,
        ValueType::Bool { .. }
            | ValueType::String { .. }
            | ValueType::Char { .. }
            | ValueType::Varchar { .. }
            | ValueType::Bytes { .. }
            | ValueType::Binary { .. }
            | ValueType::Varbinary { .. }
            | ValueType::Int8 { .. }
            | ValueType::Int16 { .. }
            | ValueType::Int32 { .. }
            | ValueType::Int64 { .. }
            | ValueType::IntPrecision { .. }
            | ValueType::Int128 { .. }
            | ValueType::Int256 { .. }
            | ValueType::Uint8 { .. }
            | ValueType::Uint16 { .. }
            | ValueType::Uint32 { .. }
            | ValueType::Uint64 { .. }
            | ValueType::UintPrecision { .. }
            | ValueType::Uint128 { .. }
            | ValueType::Uint256 { .. }
            | ValueType::Float16 { .. }
            | ValueType::Float32 { .. }
            | ValueType::Float64 { .. }
            | ValueType::Float128
            | ValueType::Float256
            | ValueType::FloatPrecision { .. }
            | ValueType::Decimal { .. }
            | ValueType::Date
            | ValueType::Time
            | ValueType::LocalTime { .. }
            | ValueType::ZonedTime { .. }
            | ValueType::DateTime
            | ValueType::LocalDateTime { .. }
            | ValueType::ZonedDateTime { .. }
            | ValueType::Timestamp
            | ValueType::Duration
            | ValueType::DurationYearToMonth
            | ValueType::DurationDayToSecond
    );
    match value_type {
        ValueType::NotNull(inner) => value_type_is_container(inner),
        ValueType::ClosedDynamicUnion(members) => members.iter().any(value_type_is_container),
        _ if scalar => false,
        _ => true,
    }
}

/// Test shorthand for `CREATE INDEX <kind>_<label>_<property> IF NOT EXISTS ...` through the
/// ordinary index DDL entry point.
#[cfg(test)]
pub(crate) async fn create_test_property_index(
    graph_id: GraphId,
    target: IndexTarget,
) -> Result<(), RouterError> {
    let kind_tag = match target.kind {
        IndexedPropertyKind::Vertex => "vertex",
        IndexedPropertyKind::Edge => "edge",
        IndexedPropertyKind::PerVertexEdge => "per_vertex_edge",
    };
    let index_name = format!("{kind_tag}_{}_{}", target.label, target.property);
    execute_index_ddl_for_graph(
        graph_id,
        IndexDdlStatement::Create {
            index_name,
            if_not_exists: true,
            target,
        },
    )
    .await
}

async fn create_index(
    graph_id: GraphId,
    index_name: &str,
    if_not_exists: bool,
    target: &IndexTarget,
) -> Result<(), RouterError> {
    let resolved = resolve_index_definition(graph_id, target)?;

    if let Some(index_name_id) = lookup_index_name_id(graph_id, index_name)
        && vector_index_catalog::get_vector_index_by_name_id(graph_id, index_name_id).is_some()
    {
        return Err(RouterError::Conflict(format!(
            "index name already belongs to a vector index: {index_name}"
        )));
    }

    // Defer to `create_named_index`'s if_not_exists semantics without provisioning canisters for a
    // no-op or a rejected re-declaration.
    if let Some(index_name_id) = lookup_index_name_id(graph_id, index_name)
        && get_named_index(graph_id, index_name_id).is_some()
    {
        if if_not_exists {
            return Ok(());
        }
        return Err(RouterError::Conflict(format!(
            "index already exists: {index_name}"
        )));
    }

    // In provisioned mode, ensure every live shard group has an index canister before registering
    // the definition so the created index has a dispatch target (ADR 0035).
    ensure_index_canisters_provisioned(graph_id).await?;

    let index_name_id = intern_index_name(graph_id, index_name)?;
    // ADR 0023: the router is the sole SSOT for index definitions. Shards learn
    // indexed-ness per operation from the router-supplied catalog, so CREATE INDEX
    // no longer fans out registrations to shards.
    // ADR 0059 foundation bridge: ordinary CREATE INDEX preserves ADR 0009's immediate publication
    // contract. Migration CREATE INDEX will enter through prepare/build/seal instead.
    let _outcome = create_named_index(
        graph_id,
        index_name_id,
        resolved.entry,
        resolved.property_id,
        resolved.label_id,
        resolved.edge_direction,
        if_not_exists,
    )?;
    // Writes keep a per-vertex edge index from now on; the edges already there are posted by the
    // recovery lane, and reads use the index on a shard only once it reports the build finished.
    if let Some(def) = get_named_index(graph_id, index_name_id)
        && def.kind == IndexedPropertyKind::PerVertexEdge
    {
        start_per_vertex_edge_index(graph_id, &def, PerVertexEdgeIndexStage::Building);
    }
    Ok(())
}

fn start_per_vertex_edge_index(
    graph_id: GraphId,
    def: &IndexDefRecord,
    stage: PerVertexEdgeIndexStage,
) {
    crate::per_vertex_edge_index::start(
        &crate::per_vertex_edge_index::PerVertexEdgeIndex {
            graph_id,
            physical_index_id: def.physical_index_id,
            label: EdgeLabelId::from_raw(def.label_id),
            property: def.property_id,
        },
        stage,
    );
}

/// In provisioned mode, ensure every live shard group of `graph_id` has an index canister
/// assigned. Unassigned groups are provisioned through the shared admission flow and their
/// canisters assigned to `index_cluster` + retrofit-attached to the group's shards. Dev mode (no
/// `provision_canister`) is a no-op (indexless). Also drives the migration lane's CREATE INDEX
/// precondition (`apply_index_migration`), which captures per-shard index targets.
pub(crate) async fn ensure_index_canisters_provisioned(
    graph_id: GraphId,
) -> Result<(), RouterError> {
    if crate::facade::stable::router_config::provision_canister().is_none() {
        return Ok(());
    }
    let store = RouterStore::new();
    let unassigned = store.unassigned_index_groups(graph_id)?;
    if unassigned.is_empty() {
        // Every group is attached; finish an issuance whose ACK failed after the attach.
        for group in 0..store.graph_index_cluster(graph_id)?.len() {
            let group = u32::try_from(group)
                .map_err(|_| RouterError::InvalidState("index group ordinal overflow".into()))?;
            crate::provisioning::graph::complete_pending_registration(
                gleaph_graph_kernel::provisioning::LogicalResource::PropertyIndex(
                    gleaph_graph_kernel::federation::IndexClusterId::new(group),
                ),
            )
            .await?;
        }
        return Ok(());
    }
    let (canisters, issuance) = provision_index_canisters(graph_id, &unassigned).await?;
    store
        .attach_provisioned_index_canisters(graph_id, &canisters)
        .await?;
    // The groups now own their canisters: complete the issuance.
    issuance.complete().await
}

/// Provision index canisters for the given shard groups through the shared admission flow and
/// return `group_index -> canister`. Only callable when a `provision_canister` is configured.
async fn provision_index_canisters(
    graph_id: GraphId,
    groups: &[u32],
) -> Result<
    (
        std::collections::BTreeMap<u32, candid::Principal>,
        crate::provisioning::graph::ResourceIssuance,
    ),
    RouterError,
> {
    use gleaph_graph_kernel::federation::IndexClusterId;
    use gleaph_graph_kernel::provisioning::LogicalResource;
    use gleaph_graph_kernel::provisioning::wire::ProvisionableResource;

    let caller = ic_cdk::api::msg_caller();
    let graph_name = crate::facade::stable::graph_catalog::graph_name(graph_id)
        .ok_or_else(|| RouterError::NotFound("graph not found".to_owned()))?;
    let args = crate::types::ProvisionGraphArgs {
        graph_name,
        requested_resources: groups
            .iter()
            .map(|g| ProvisionableResource {
                logical_resource: LogicalResource::PropertyIndex(IndexClusterId::new(*g)),
            })
            .collect(),
        authorized_caller: caller,
        owner: caller,
        admins: std::collections::BTreeSet::new(),
        text_analyzer_id: 0, // plan 0332: koine (0) is the default; this flow carries no TextIndex resource
        text_kinds: Vec::new(),
        text_positions: Default::default(),
        text_language: Default::default(),
        text_stop_words: Default::default(),
        text_document_limit: Default::default(),
    };
    let issuance = crate::provisioning::graph::provision_resource_flow(caller, args).await?;
    let canisters = match issuance.response() {
        crate::types::ProvisionGraphResponse::Accepted {
            created_resources, ..
        }
        | crate::types::ProvisionGraphResponse::Replay {
            created_resources, ..
        } => {
            let mut out = std::collections::BTreeMap::new();
            for r in created_resources {
                if let LogicalResource::PropertyIndex(cluster) = r.logical_resource {
                    out.insert(cluster.raw(), r.canister_id);
                }
            }
            for g in groups {
                if !out.contains_key(g) {
                    return Err(RouterError::Internal(format!(
                        "provisioned index canister for group {g} missing from created_resources"
                    )));
                }
            }
            out
        }
        crate::types::ProvisionGraphResponse::Completed => {
            // A replayed/acknowledged admission means a prior call already provisioned and
            // assigned the canisters; resolve them from the graph's index_cluster.
            let cluster = RouterStore::new().graph_index_cluster(graph_id)?;
            groups
                .iter()
                .map(|g| {
                    let canister = *cluster.get(*g as usize).ok_or_else(|| {
                        RouterError::Internal(format!(
                            "index canister for group {g} missing after provision"
                        ))
                    })?;
                    Ok((*g, canister))
                })
                .collect::<Result<_, RouterError>>()?
        }
    };
    Ok((canisters, issuance))
}

async fn drop_index(
    graph_id: GraphId,
    index_name: &str,
    if_exists: bool,
) -> Result<(), RouterError> {
    let Some(index_name_id) = lookup_index_name_id(graph_id, index_name) else {
        if if_exists {
            return Ok(());
        }
        return Err(RouterError::NotFound(index_name.to_owned()));
    };
    // Preflight BEFORE the destructive catalog mutation: freeze the graph's live index
    // canisters as the retirement's drain targets so a registry error rejects the DDL
    // before any state is removed.
    let targets = RouterStore::new().graph_index_lookup_targets(graph_id)?;
    let removed = drop_named_index(graph_id, index_name_id, if_exists)?;

    let Some(def) = removed else {
        return Ok(());
    };

    // ADR 0023 (+ GAP-2026-08-20-005): co-write the catalog removal with a durable
    // retirement record keyed by PhysicalIndexId. Postings are namespaced by physical id
    // and no reader can reach a namespace whose catalog row is gone, so EVERY dropped
    // definition retires its own namespace unconditionally — a sibling index on the same
    // property neither needs those postings nor protects them. The record — not this
    // call — owns purge progress from here on: a response loss, a stopped target, or an
    // upgrade defers the remainder to the recovery lane instead of orphaning them.
    let kind = match def.kind {
        IndexedPropertyKind::Vertex => IndexPurgeKind::Vertex,
        IndexedPropertyKind::Edge => IndexPurgeKind::Edge,
        // A per-vertex edge index keeps its postings on the shards (ADR 0173); with its catalog
        // row gone no shard maintains or reads it, and the recovery lane takes them away.
        IndexedPropertyKind::PerVertexEdge => {
            start_per_vertex_edge_index(graph_id, &def, PerVertexEdgeIndexStage::Dropping);
            return Ok(());
        }
    };
    // A graph with no live index canister owns its posting cleanup through the shard
    // detach flow instead; an empty fan-out would enqueue a self-deleting record.
    if !targets.is_empty() {
        crate::facade::stable::index_retirement::enqueue_retirement(
            def.physical_index_id,
            crate::facade::stable::index_retirement::RetiredIndexRecord {
                graph_id,
                kind,
                property_id: def.property_id.raw(),
                label_id: def.label_id,
                pending: targets
                    .iter()
                    .map(|canister| {
                        crate::facade::stable::index_retirement::RetirementTargetDrain {
                            canister: *canister,
                            resume: None,
                        }
                    })
                    .collect(),
                enqueued_at_ns: crate::facade::store::ic_time_ns(),
            },
        );
        // Arm the autonomous lane first so even a trapped inline drain converges without a caller.
        crate::recovery::arm_if_needed();
        // Inline fast path: bounded rounds until done or hold; holds defer to the recovery lane.
        crate::index_retirement::drain_retirement_inline(def.physical_index_id).await;
    }
    Ok(())
}

fn validate_target_labels(
    store: &RouterStore,
    graph_id: GraphId,
    target: &IndexTarget,
) -> Result<(), RouterError> {
    match target.kind {
        IndexedPropertyKind::Vertex => {
            store.lookup_vertex_label_id(graph_id, &target.label)?;
        }
        IndexedPropertyKind::Edge | IndexedPropertyKind::PerVertexEdge => {
            store.lookup_edge_label_id(graph_id, &target.label)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::indexed_catalog::{PreparedCatalogEpoch, TopologyEpoch};

    #[test]
    fn container_classification_rejects_unknown_types() {
        use leaph_gql::ast::{Keyword, ValueType};
        assert!(!value_type_is_container(&ValueType::Int64 {
            keyword: Keyword::new("INT64")
        }));
        assert!(!value_type_is_container(&ValueType::String {
            min_length: None,
            max_length: None
        }));
        assert!(value_type_is_container(&ValueType::Path));
        assert!(value_type_is_container(&ValueType::List {
            keyword: Keyword::new("LIST"),
            element_type: Box::new(ValueType::Int64 {
                keyword: Keyword::new("INT64")
            }),
            max_length: None,
        }));
    }

    use gleaph_gql_ic::graph_registry::{GraphRegistryEntry, GraphStatus, ProvisioningState};
    use gleaph_graph_kernel::entry::GraphId;
    use gleaph_graph_kernel::vector_index::{VectorEncoding, VectorIndexKind, VectorMetric};
    use gleaph_index_ddl::VectorIndexDdlParseError;
    use leaph_gql::types::EdgeDirection;
    use leaph_gql_planner::GraphStats;

    fn register_test_graph(store: &RouterStore, name: &str) -> GraphId {
        let owner = candid::Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[owner]);
        store
            .admin_register_graph(
                owner,
                GraphRegistryEntry {
                    graph_id: GraphId::from_raw(0),
                    canister_id: candid::Principal::management_canister(),
                    owner,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: false,
                },
                name,
            )
            .expect("register graph");
        crate::facade::stable::graph_catalog::lookup_graph_id(name).expect("graph id")
    }

    fn register_vector_label(store: &RouterStore, graph_name: &str, label: &str) {
        store
            .admin_intern_vertex_label(candid::Principal::from_slice(&[1; 29]), graph_name, label)
            .expect("intern vector label");
    }

    fn vector_statement(
        index_name: &str,
        embedding_name: &str,
        dims: u16,
        if_not_exists: bool,
    ) -> VectorIndexDdlStatement {
        VectorIndexDdlStatement::Create {
            index_name: index_name.into(),
            if_not_exists,
            target: crate::index_ddl::VectorIndexTarget {
                label: "Document".into(),
                embedding_name: embedding_name.into(),
                dims,
                metric: VectorMetric::Cosine,
                encoding: VectorEncoding::F32,
                kind: VectorIndexKind::IvfFlat,
                model: None,
                search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
                late: None,
                source: None,
            },
        }
    }

    #[test]
    fn vector_ddl_registers_distinct_names_as_targetless_registered() {
        let store = RouterStore::new();
        let graph_name = "tenant.vector.ddl";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");

        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("document_embedding_idx", "embedding", 768, false),
        ))
        .expect("create vector index");

        let index_name_id =
            lookup_index_name_id(graph_id, "document_embedding_idx").expect("logical index name");
        let embedding_name_id =
            lookup_embedding_name_id(graph_id, "embedding").expect("embedding field name");
        let def = vector_index_catalog::get_vector_index_by_name_id(graph_id, index_name_id)
            .expect("vector definition");
        assert_eq!(def.index_name_id, index_name_id);
        assert_eq!(def.embedding_name_id, embedding_name_id);
        assert_eq!(def.labels.len(), 1);
        assert_eq!(def.dims, 768);
        assert!(def.target.is_none());
        assert_eq!(
            def.activation_state,
            vector_index_catalog::VectorIndexActivationState::Registered
        );
    }

    #[test]
    fn vector_ddl_if_not_exists_requires_exact_definition_without_side_effects() {
        let store = RouterStore::new();
        let graph_name = "tenant.vector.replay";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");

        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("document_embedding_idx", "embedding", 384, false),
        ))
        .expect("initial create");
        let next_before =
            crate::facade::stable::ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get());

        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("document_embedding_idx", "embedding", 384, true),
        ))
        .expect("exact replay");
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get()),
            next_before,
            "exact replay must not allocate a physical id"
        );

        let err = futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("document_embedding_idx", "other_embedding", 385, true),
        ))
        .expect_err("shape mismatch must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        assert_eq!(
            lookup_embedding_name_id(graph_id, "other_embedding"),
            None,
            "conflict must not allocate an embedding field name"
        );
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get()),
            next_before,
            "conflict must not allocate a physical id"
        );

        register_vector_label(&store, graph_name, "OtherDocument");
        let base = crate::index_ddl::VectorIndexTarget {
            label: "Document".into(),
            embedding_name: "embedding".into(),
            dims: 384,
            metric: VectorMetric::Cosine,
            encoding: VectorEncoding::F32,
            kind: VectorIndexKind::IvfFlat,
            model: None,
            search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
            late: None,
            source: None,
        };
        let mut label_mismatch = base.clone();
        label_mismatch.label = "OtherDocument".into();
        let mut embedding_mismatch = base.clone();
        embedding_mismatch.embedding_name = "other_embedding_single".into();
        let mut dims_mismatch = base.clone();
        dims_mismatch.dims = 385;
        let mut metric_mismatch = base.clone();
        metric_mismatch.metric = VectorMetric::L2Squared;
        let mut encoding_mismatch = base.clone();
        encoding_mismatch.encoding = VectorEncoding::I8;
        let mut source_mismatch = base.clone();
        source_mismatch.source = Some("body".into());
        let mut model_mismatch = base;
        model_mismatch.model = Some(gleaph_routing_wire::EmbeddingModelId::BekkoEmbeddingV1A8m);
        let original = vector_index_catalog::get_vector_index_by_name_id(
            graph_id,
            lookup_index_name_id(graph_id, "document_embedding_idx").expect("index name"),
        )
        .expect("original definition");
        for (field, target) in [
            ("label", label_mismatch),
            ("embedding", embedding_mismatch),
            ("dimensions", dims_mismatch),
            ("metric", metric_mismatch),
            ("encoding", encoding_mismatch),
            ("model", model_mismatch),
            ("source", source_mismatch),
        ] {
            let result = futures::executor::block_on(execute_vector_index_ddl_for_graph(
                graph_id,
                VectorIndexDdlStatement::Create {
                    index_name: "document_embedding_idx".into(),
                    if_not_exists: true,
                    target,
                },
            ));
            assert!(
                matches!(result, Err(RouterError::Conflict(_))),
                "single-field {field} mismatch must conflict: {result:?}"
            );
            assert_eq!(
                vector_index_catalog::get_vector_index(graph_id, original.index_id),
                Some(original.clone()),
                "field={field}: original definition must survive"
            );
            assert_eq!(
                crate::facade::stable::ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get()),
                next_before,
                "field={field}: allocator must not advance"
            );
            assert_eq!(
                lookup_index_name_id(graph_id, "document_embedding_idx"),
                Some(original.index_name_id),
                "field={field}: logical name mapping must remain canonical"
            );
            assert_eq!(
                lookup_embedding_name_id(graph_id, "embedding"),
                Some(original.embedding_name_id),
                "field={field}: embedding name mapping must remain canonical"
            );
        }
        assert_eq!(
            lookup_embedding_name_id(graph_id, "other_embedding_single"),
            None,
            "embedding mismatch must not allocate its candidate name"
        );

        let invalid_kind = crate::index_ddl::try_parse_vector(
            r#"CREATE VECTOR INDEX document_embedding_idx IF NOT EXISTS
               FOR (d:Document) ON d.embedding
               OPTIONS { dimensions: 384, metric: "cosine", encoding: "f32", algorithm: "hnsw" }"#,
        )
        .expect("vector DDL detection")
        .expect_err("unsupported kind must be rejected before Router registration");
        assert!(matches!(
            invalid_kind,
            VectorIndexDdlParseError::InvalidOptionValue { .. }
        ));
        assert_eq!(
            vector_index_catalog::get_vector_index(graph_id, original.index_id),
            Some(original)
        );
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get()),
            next_before,
            "unsupported kind must not allocate"
        );
    }

    #[test]
    fn vector_registration_rejects_property_index_logical_name_collision() {
        let store = RouterStore::new();
        let graph_name = "tenant.vector.name_collision";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "title",
        );
        let name = "embedding";
        futures::executor::block_on(create_index(
            graph_id,
            name,
            false,
            &IndexTarget {
                kind: IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "title".into(),
                edge_direction: None,
            },
        ))
        .expect("create property index");
        let index_name_id = lookup_index_name_id(graph_id, name).expect("property index name");
        let embedding_name_id = intern_embedding_name(graph_id, "embedding")
            .expect("intern embedding name for direct registration");

        let err = vector_index_catalog::register_vector_index(
            graph_id,
            vector_index_catalog::VectorIndexDefinition {
                index_id: 77,
                index_name_id,
                embedding_name_id,
                labels: vec![
                    store
                        .lookup_vertex_label_id(graph_id, "Document")
                        .expect("label"),
                ],
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::Cosine,
                encoding: VectorEncoding::F32,
                dims: 16,
                model: None,
                target: None,
                search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
                late: None,
                source: None,
            },
            false,
        )
        .expect_err("cross-kind logical name must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        assert!(
            vector_index_catalog::get_vector_index(graph_id, 77).is_none(),
            "rejected registration must not persist a vector definition"
        );
    }

    #[test]
    fn analyzer_names_resolve_to_registered_ids() {
        assert_eq!(resolve_analyzer_name("multilingual").expect("composite"), 0);
        assert_eq!(resolve_analyzer_name("unicode_bigram").expect("bigram"), 1);
        assert_eq!(resolve_analyzer_name("japanese").expect("japanese"), 2);
        assert_eq!(resolve_analyzer_name("korean").expect("korean"), 3);
        let err = resolve_analyzer_name("nonsense").expect_err("unknown name");
        match err {
            RouterError::InvalidArgument(message) => {
                assert!(
                    message.contains("unknown ANALYZER name `nonsense`")
                        && message.contains("multilingual, unicode_bigram, japanese, korean"),
                    "unexpected wording: {message}"
                );
            }
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }

    #[test]
    fn dictionary_kinds_resolve() {
        use gleaph_graph_kernel::provisioning::dictionary::DictKind;
        assert_eq!(
            resolve_dict_kind("japanese").expect("japanese"),
            DictKind::Japanese
        );
        assert_eq!(
            resolve_dict_kind("korean").expect("korean"),
            DictKind::Korean
        );
        assert_eq!(resolve_dict_kind(" Thai ").expect("thai"), DictKind::Thai);
        assert_eq!(
            resolve_dict_kind("Chinese").expect("chinese"),
            DictKind::Chinese
        );
        assert!(resolve_dict_kind("lao").is_err());
    }

    /// Plan 0332: the absent `ANALYZER` clause resolves to the multilingual
    /// composite (id 0) at admission.
    #[test]
    fn absent_clause_defaults_to_multilingual() {
        assert_eq!(TEXT_INDEX_ANALYZER_V0, 0);
    }

    #[test]
    fn catalog_rejects_unregistered_analyzer_pins_without_any_row() {
        let store = RouterStore::new();
        let graph_name = "tenant.text.pin";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Doc");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "title",
        );
        intern_index_name(graph_id, "pin_test_idx").expect("intern name");
        let label_id = store
            .lookup_vertex_label_id(graph_id, "Doc")
            .expect("label");
        let property_id = store.lookup_property_id(graph_id, "title").expect("prop");
        let err = crate::facade::stable::text_index_catalog::register_text_index(
            graph_id,
            crate::facade::stable::text_index_catalog::TextIndexDefinition {
                text_index_id: 4040,
                index_name_id: lookup_index_name_id(graph_id, "pin_test_idx").expect("name id"),
                label_id,
                property_id,
                analyzer_id: 7,
                kinds: vec![],
                positions: Default::default(),
                language: Default::default(),
                stop_words: Default::default(),
                document_limit: Default::default(),
                target: None,
            },
            false,
        )
        .expect_err("unregistered analyzer id");
        assert!(
            err.to_string().contains("unregistered text analyzer id 7"),
            "unexpected wording: {err}"
        );
        assert!(
            crate::facade::stable::text_index_catalog::get_text_index(graph_id, 4040).is_none(),
            "rejected registration must not persist a definition row"
        );
    }

    #[test]
    fn text_index_dev_mode_registers_registered_and_exact_replay_is_noop() {
        let store = RouterStore::new();
        let graph_name = "tenant.text.ddl";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "title",
        );
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "body",
        );

        futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_text_idx",
            "Document",
            "title",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect("create text index");
        let info =
            text_index_info_by_name(graph_id, "doc_title_text_idx").expect("text definition");
        assert_eq!(info.analyzer_id, TEXT_INDEX_ANALYZER_V0);
        assert_eq!(info.canister, None, "dev mode registers targetless");
        assert_eq!(info.status, crate::types::TextIndexStatusView::Registered);
        let cursor_before =
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get());

        // An exact re-issue is a no-op returning the existing resource.
        futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_text_idx",
            "Document",
            "title",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect("exact replay");
        assert_eq!(
            text_index_info_by_name(graph_id, "doc_title_text_idx").expect("replayed def"),
            info,
            "exact replay must return the unchanged resource"
        );
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "exact replay must not allocate a physical id"
        );

        // A differing declaration conflicts without mutating the original row.
        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_text_idx",
            "Document",
            "body",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect_err("differing re-declaration must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        // So does the same declaration asking for positions: they are pinned at creation.
        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_text_idx",
            "Document",
            "title",
            false,
            TextIndexAnalysis {
                positions: gleaph_graph_kernel::provisioning::init_args::TextPositions::Kept,
                ..TextIndexAnalysis::default()
            },
        ))
        .expect_err("a positions change must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        // And a language: it changes the terms, so it is pinned at creation too.
        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_text_idx",
            "Document",
            "title",
            false,
            TextIndexAnalysis {
                language: gleaph_graph_kernel::provisioning::init_args::TextLanguage::English,
                ..TextIndexAnalysis::default()
            },
        ))
        .expect_err("a language change must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        // Dropping stop words changes the terms too.
        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_text_idx",
            "Document",
            "title",
            false,
            TextIndexAnalysis {
                stop_words: gleaph_graph_kernel::provisioning::init_args::TextStopWords::Dropped,
                language: gleaph_graph_kernel::provisioning::init_args::TextLanguage::English,
                ..TextIndexAnalysis::default()
            },
        ))
        .expect_err("a stop-word change must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        // Without a language no list says which words to drop.
        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_body_stop_idx",
            "Document",
            "body",
            false,
            TextIndexAnalysis {
                stop_words: gleaph_graph_kernel::provisioning::init_args::TextStopWords::Dropped,
                ..TextIndexAnalysis::default()
            },
        ))
        .expect_err("stop words without a language must be refused");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
        // An analyzer that does not stem refuses a language instead of ignoring it.
        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_body_bigram_idx",
            "Document",
            "body",
            false,
            TextIndexAnalysis {
                analyzer: Some("unicode_bigram"),
                language: gleaph_graph_kernel::provisioning::init_args::TextLanguage::English,
                ..TextIndexAnalysis::default()
            },
        ))
        .expect_err("a language on a non-stemming analyzer must be refused");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
        assert!(
            text_index_info_by_name(graph_id, "doc_body_bigram_idx").is_err(),
            "a refused declaration leaves no row"
        );
        assert_eq!(
            text_index_info_by_name(graph_id, "doc_title_text_idx").expect("original survives"),
            info
        );
    }

    #[test]
    fn text_index_rejects_unknown_label_and_cross_kind_name_reuse() {
        let store = RouterStore::new();
        let graph_name = "tenant.text.guards";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "title",
        );

        let unknown_label = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_text_idx",
            "MissingLabel",
            "title",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect_err("unknown label must fail closed");
        assert!(matches!(unknown_label, RouterError::NotFound(_)));

        // Cross-kind logical-name reuse: the property-index owner wins, text admission conflicts
        // before any durable write.
        let name = "shared_idx";
        futures::executor::block_on(create_index(
            graph_id,
            name,
            false,
            &IndexTarget {
                kind: IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "title".into(),
                edge_direction: None,
            },
        ))
        .expect("create property index");
        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            name,
            "Document",
            "title",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect_err("property-index-owned name must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        assert!(text_index_info_by_name(graph_id, name).is_err());
    }

    /// A second name on a (label, property) that a text definition already covers is rejected at
    /// admission: no name interned, no physical id allocated, no definition written.
    #[test]
    fn text_index_property_conflict_rejects_before_any_effect() {
        let store = RouterStore::new();
        let graph_name = "tenant.text.propconflict";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "title",
        );
        futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_title_a",
            "Document",
            "title",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect("create first text index");
        let cursor_before =
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get());

        for if_not_exists in [false, true] {
            let err = futures::executor::block_on(execute_create_text_index(
                graph_id,
                "doc_title_b",
                "Document",
                "title",
                if_not_exists,
                TextIndexAnalysis::default(),
            ))
            .expect_err("a covered (label, property) must conflict");
            assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        }
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "a rejected create must not allocate a physical id"
        );
        assert!(
            lookup_index_name_id(graph_id, "doc_title_b").is_none(),
            "a rejected create must not intern its name"
        );
        assert!(text_index_info_by_name(graph_id, "doc_title_b").is_err());
        assert_eq!(
            crate::facade::stable::text_index_catalog::list_text_indexes(graph_id).len(),
            1
        );
    }

    /// With Provision configured, a (label, property) still claimed by a `Dropping` definition
    /// rejects a new name before `provision_text_canister` runs. Reaching it would read the IC
    /// caller and send a Provision call, neither of which exists in a native test.
    #[test]
    fn provisioned_text_create_on_dropping_property_rejects_before_provisioning() {
        use crate::facade::stable::text_index_catalog::{self, TextIndexDefinition};

        let store = RouterStore::new();
        let graph_name = "tenant.text.propconflict.provisioned";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "bio",
        );
        let label_id = store
            .lookup_vertex_label_id(graph_id, "Document")
            .expect("label");
        let property_id = store.lookup_property_id(graph_id, "bio").expect("property");
        let text_index_id = text_index_catalog::allocate_text_index_id().expect("id");
        text_index_catalog::register_text_index(
            graph_id,
            TextIndexDefinition {
                text_index_id,
                index_name_id: intern_index_name(graph_id, "doc_bio_a").expect("name"),
                label_id,
                property_id,
                analyzer_id: 1,
                kinds: Vec::new(),
                positions: Default::default(),
                language: Default::default(),
                stop_words: Default::default(),
                document_limit: Default::default(),
                target: Some(candid::Principal::from_slice(&[63; 29])),
            },
            false,
        )
        .expect("register provisioned definition");
        text_index_catalog::mark_text_index_dropping(graph_id, text_index_id)
            .expect("mark dropping");
        crate::facade::stable::router_config::update(|config| {
            config.provision_canister = Some(candid::Principal::from_slice(&[64; 29]));
        });
        let cursor_before =
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get());

        let err = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_bio_b",
            "Document",
            "bio",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect_err("a dropping definition still claims its (label, property)");
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "a rejected create must not allocate a physical id"
        );
        assert!(lookup_index_name_id(graph_id, "doc_bio_b").is_none());
        assert_eq!(text_index_catalog::list_text_indexes(graph_id).len(), 1);
    }

    #[test]
    fn text_ddl_if_not_exists_replays_exactly_and_conflicts_on_drift() {
        let store = RouterStore::new();
        let graph_name = "tenant.text.inr";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "title",
        );
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "body",
        );
        let statement = |property: &str| TextIndexDdlStatement::Create {
            index_name: "doc_text_idx".into(),
            if_not_exists: true,
            label: "Document".into(),
            property: property.into(),
            analyzer: None,
            dictionaries: Vec::new(),
            positions: Default::default(),
            language: Default::default(),
            stop_words: Default::default(),
            document_limit: Default::default(),
        };

        futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            statement("title"),
        ))
        .expect("create");
        let info = text_index_info_by_name(graph_id, "doc_text_idx").expect("definition");
        let cursor_before =
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get());

        futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            statement("title"),
        ))
        .expect("exact IF NOT EXISTS replay is a no-op");
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "exact replay must not allocate a physical id"
        );

        // A differing declaration conflicts even under IF NOT EXISTS: drift stays fail-closed.
        let err = futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            statement("body"),
        ))
        .expect_err("differing re-declaration must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        assert_eq!(
            text_index_info_by_name(graph_id, "doc_text_idx").expect("original survives"),
            info
        );
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "conflicting re-declaration must not allocate a physical id"
        );
    }

    #[test]
    fn drop_text_index_removes_definition_and_honors_if_exists() {
        let store = RouterStore::new();
        let graph_name = "tenant.text.drop";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "bio",
        );
        let drop_statement = |index_name: &str, if_exists: bool| TextIndexDdlStatement::Drop {
            index_name: index_name.to_owned(),
            if_exists,
        };
        futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_drop_text_idx",
            "Document",
            "bio",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect("create");
        let cursor_before =
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get());
        let name_id = lookup_index_name_id(graph_id, "doc_drop_text_idx").expect("name interned");

        let err = futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            drop_statement("no_such_idx", false),
        ))
        .expect_err("absent drop without IF EXISTS must fail closed");
        assert!(matches!(err, RouterError::NotFound(_)));

        futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            drop_statement("no_such_idx", true),
        ))
        .expect("IF EXISTS suppresses the absent-name error");

        futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            drop_statement("doc_drop_text_idx", false),
        ))
        .expect("drop removes the definition");
        assert!(text_index_info_by_name(graph_id, "doc_drop_text_idx").is_err());
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "drop must not touch the id allocator"
        );
        assert_eq!(
            lookup_index_name_id(graph_id, "doc_drop_text_idx"),
            Some(name_id),
            "the interned logical name is shared vocabulary and survives"
        );

        futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            drop_statement("doc_drop_text_idx", true),
        ))
        .expect("re-drop under IF EXISTS is a no-op");
    }

    #[test]
    fn drop_text_index_fails_closed_during_active_backfill_build() {
        use gleaph_graph_kernel::index::PhysicalIndexId;

        let store = RouterStore::new();
        let graph_name = "tenant.text.dropgate";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "bio",
        );
        futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_gate_text_idx",
            "Document",
            "bio",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect("create");
        let name_id = lookup_index_name_id(graph_id, "doc_gate_text_idx").expect("name interned");
        let def =
            crate::facade::stable::text_index_catalog::get_text_index_by_name_id(graph_id, name_id)
                .expect("definition");

        // A live migration-driven backfill build rejects the drop before any mutation.
        crate::facade::stable::text_index_catalog::prepare_text_backfill_build(
            graph_id,
            def.text_index_id,
            crate::facade::stable::text_index_catalog::TextBackfillBuildRecord {
                migration_id: "mig-dropgate".into(),
                topology_epoch: TopologyEpoch::from_raw(1),
                prepared_catalog_epoch: PreparedCatalogEpoch::from_raw(1),
                physical_index_id: PhysicalIndexId::new(9).expect("valid physical id"),
                home_shard_id: 0,
                home_graph_canister: candid::Principal::management_canister(),
                registered: true,
                phase: crate::facade::stable::text_index_catalog::TextBackfillBuildPhase::Building,
            },
        )
        .expect("seed active backfill build");
        let err = futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            TextIndexDdlStatement::Drop {
                index_name: "doc_gate_text_idx".into(),
                if_exists: true,
            },
        ))
        .expect_err("active backfill build must reject the drop");
        assert!(
            matches!(err, RouterError::Conflict(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            crate::facade::stable::text_index_catalog::get_text_index(graph_id, def.text_index_id),
            Some(def.clone()),
            "rejected drop must leave the definition intact"
        );

        // Once the build record is released (converged or failed), the drop proceeds.
        crate::facade::stable::text_index_catalog::drop_text_backfill_build(
            graph_id,
            def.text_index_id,
        );
        futures::executor::block_on(execute_text_index_ddl_for_graph(
            graph_id,
            TextIndexDdlStatement::Drop {
                index_name: "doc_gate_text_idx".into(),
                if_exists: false,
            },
        ))
        .expect("drop after build release");
        assert!(text_index_info_by_name(graph_id, "doc_gate_text_idx").is_err());
    }

    /// `DROP TEXT INDEX` on a provisioned definition (ADR 0138): it is marked `Dropping` before
    /// any remote effect, every live shard retires the definition, and the row goes only after
    /// the canister deletion succeeded. A failed deletion leaves a `Dropping` row that is
    /// invisible, blocks re-creation and new-shard attachment, and a repeated drop finishes it.
    #[test]
    fn drop_provisioned_text_index_retires_shards_and_removes_the_row_only_after_deletion() {
        use crate::facade::stable::text_index_catalog::{
            self, TextIndexDefinition, TextIndexStatus,
        };
        use crate::text_sync::{TextHandshakeCall, take_test_calls};
        use gleaph_graph_kernel::federation::TextIndexId;
        use gleaph_graph_kernel::provisioning::LogicalResource;

        let store = RouterStore::new();
        let admin = candid::Principal::from_slice(&[1; 29]);
        let graph_name = "tenant.text.dropcanister";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store, admin, graph_name, "bio",
        );
        register_indexless_shard(&store, admin, graph_name, 0, 61);
        register_indexless_shard(&store, admin, graph_name, 1, 62);
        let label_id = store
            .lookup_vertex_label_id(graph_id, "Document")
            .expect("label");
        let property_id = store.lookup_property_id(graph_id, "bio").expect("property");
        let canister = candid::Principal::from_slice(&[63; 29]);
        let text_index_id = text_index_catalog::allocate_text_index_id().expect("id");
        text_index_catalog::register_text_index(
            graph_id,
            TextIndexDefinition {
                text_index_id,
                index_name_id: intern_index_name(graph_id, "doc_bio_text").expect("name"),
                label_id,
                property_id,
                analyzer_id: 1,
                kinds: Vec::new(),
                positions: Default::default(),
                language: Default::default(),
                stop_words: Default::default(),
                document_limit: Default::default(),
                target: Some(canister),
            },
            false,
        )
        .expect("register provisioned definition");
        text_index_catalog::complete_text_backfill(graph_id, text_index_id).expect("ready");
        take_test_calls();
        let drop = || TextIndexDdlStatement::Drop {
            index_name: "doc_bio_text".into(),
            if_exists: false,
        };
        let retired = |graph_byte: u8| TextHandshakeCall::RetireGraphTarget {
            graph_canister: candid::Principal::from_slice(&[graph_byte; 29]),
            label_id: label_id.raw(),
            property_id: property_id.raw(),
        };

        let err = futures::executor::block_on(drop_text_index_with(
            graph_id,
            "doc_bio_text",
            false,
            |_, _| async { Err(RouterError::ProvisionCallFailed("provision down".into())) },
        ))
        .expect_err("a failed deletion fails the drop");
        assert!(
            matches!(err, RouterError::ProvisionCallFailed(_)),
            "{err:?}"
        );
        assert_eq!(take_test_calls(), vec![retired(61), retired(62)]);
        let dropping = text_index_catalog::get_text_index(graph_id, text_index_id)
            .expect("the row survives a failed deletion");
        assert_eq!(dropping.status, TextIndexStatus::Dropping);
        assert_eq!(dropping.target, Some(canister));
        assert!(text_index_catalog::planning_visible_text_indexes(graph_id).is_empty());
        assert_eq!(
            text_index_info_by_name(graph_id, "doc_bio_text")
                .expect("still listed")
                .status,
            crate::types::TextIndexStatusView::Dropping
        );

        // Re-creating the name, even with the identical declaration, waits for the drop.
        let recreate = futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_bio_text",
            "Document",
            "bio",
            true,
            TextIndexAnalysis::default(),
        ))
        .expect_err("a dropping definition is not re-attached");
        assert!(matches!(recreate, RouterError::Conflict(_)), "{recreate:?}");
        // A shard registered meanwhile never becomes a writer of the dropping definition.
        futures::executor::block_on(crate::text_sync::attach_shard_to_graph_text_indexes(
            graph_id,
            &crate::facade::stable::graph_catalog::list_shards_for_graph_id(graph_id)
                .expect("shards")[0],
        ))
        .expect("attach skips the dropping definition");
        assert!(take_test_calls().is_empty());
        // Unregistering a shard revokes nothing on a canister that may already be deleted.
        futures::executor::block_on(store.admin_unregister_shard(
            admin,
            graph_name,
            gleaph_graph_kernel::federation::ShardId::new(1),
        ))
        .expect("unregister shard");
        assert!(take_test_calls().is_empty());

        let deleted = std::cell::RefCell::new(Vec::new());
        futures::executor::block_on(drop_text_index_with(
            graph_id,
            "doc_bio_text",
            false,
            |resource, target| {
                deleted.borrow_mut().push((resource, target));
                async { Ok(()) }
            },
        ))
        .expect("the repeated drop finishes");
        assert_eq!(take_test_calls(), vec![retired(61)]);
        assert_eq!(
            deleted.into_inner(),
            vec![(
                LogicalResource::TextIndex(TextIndexId::new(text_index_id)),
                canister
            )]
        );
        assert!(text_index_catalog::get_text_index(graph_id, text_index_id).is_none());
        let err = futures::executor::block_on(execute_text_index_ddl_for_graph(graph_id, drop()))
            .expect_err("the definition is gone");
        assert!(matches!(err, RouterError::NotFound(_)));
    }

    #[test]
    fn alter_vector_index_changes_only_the_search_weights_and_survives_a_replay() {
        use gleaph_graph_kernel::search_weights::{RerankWeight, SearchWeightsPatch, TextShare};
        let store = RouterStore::new();
        let graph_name = "tenant.vector.alter";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        let create = vector_statement("doc_alter_vec_idx", "embedding", 768, false);
        futures::executor::block_on(execute_vector_index_ddl_for_graph(graph_id, create.clone()))
            .expect("create");
        let name_id = lookup_index_name_id(graph_id, "doc_alter_vec_idx").expect("name");
        let before =
            vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id).expect("def");

        let patch = SearchWeightsPatch {
            text_share: TextShare::new(0.2),
            rerank_weight: RerankWeight::new(0.6),
            ..SearchWeightsPatch::default()
        };
        let note = gleaph_graph_kernel::search_weights::TuningNote::new(120, "ndcg@10");
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            VectorIndexDdlStatement::Alter {
                index_name: "doc_alter_vec_idx".into(),
                weights: patch,
                tuned: note.clone(),
            },
        ))
        .expect("alter");
        let after =
            vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id).expect("def");
        assert_eq!(after.search_weights, before.search_weights.patched(&patch));
        assert_eq!(
            after
                .tuned
                .as_ref()
                .map(|tuned| (&tuned.note, tuned.model_image)),
            note.as_ref().map(|note| (note, before.model_image)),
            "a tuned ALTER records the note and the model image then"
        );
        let mut unchanged = after.clone();
        unchanged.search_weights = before.search_weights;
        unchanged.tuned = None;
        assert_eq!(unchanged, before, "ALTER touches nothing but the weights");

        // Replaying the original CREATE neither conflicts nor resets the altered weights.
        futures::executor::block_on(execute_vector_index_ddl_for_graph(graph_id, create))
            .expect("exact replay");
        assert_eq!(
            vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id)
                .expect("def")
                .search_weights,
            after.search_weights
        );

        // A hand-written ALTER clears the record: the weights are no longer the tuned ones.
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            VectorIndexDdlStatement::Alter {
                index_name: "doc_alter_vec_idx".into(),
                weights: patch,
                tuned: None,
            },
        ))
        .expect("hand alter");
        assert_eq!(
            vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id)
                .expect("def")
                .tuned,
            None
        );

        let missing = futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            VectorIndexDdlStatement::Alter {
                index_name: "no_such_idx".into(),
                weights: patch,
                tuned: None,
            },
        ))
        .expect_err("absent index");
        assert!(matches!(missing, RouterError::NotFound(_)));
    }

    #[test]
    fn drop_vector_index_removes_definition_and_honors_if_exists() {
        let store = RouterStore::new();
        let graph_name = "tenant.vector.drop";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        let drop_statement = |index_name: &str, if_exists: bool| VectorIndexDdlStatement::Drop {
            index_name: index_name.to_owned(),
            if_exists,
        };
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("doc_drop_vec_idx", "embedding", 768, false),
        ))
        .expect("create");
        let cursor_before =
            crate::facade::stable::ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get());
        let name_id = lookup_index_name_id(graph_id, "doc_drop_vec_idx").expect("name interned");
        let def = vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id)
            .expect("definition");

        let err = futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            drop_statement("no_such_idx", false),
        ))
        .expect_err("absent drop without IF EXISTS must fail closed");
        assert!(matches!(err, RouterError::NotFound(_)));

        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            drop_statement("no_such_idx", true),
        ))
        .expect("IF EXISTS suppresses the absent-name error");

        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            drop_statement("doc_drop_vec_idx", false),
        ))
        .expect("drop removes the definition");
        assert!(vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id).is_none());
        assert_eq!(
            crate::facade::stable::ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "drop must not touch the id allocator"
        );
        assert_eq!(
            lookup_index_name_id(graph_id, "doc_drop_vec_idx"),
            Some(name_id),
            "the interned logical name is shared vocabulary and survives"
        );
        assert!(
            vector_index_catalog::get_vector_index(graph_id, def.index_id).is_none(),
            "dropped definition must leave the vector catalog"
        );

        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            drop_statement("doc_drop_vec_idx", true),
        ))
        .expect("re-drop under IF EXISTS is a no-op");
    }

    #[test]
    fn drop_vector_index_treats_other_kind_names_as_absent() {
        let store = RouterStore::new();
        let graph_name = "tenant.vector.dropkind";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            graph_name,
            "bio",
        );
        futures::executor::block_on(execute_create_text_index(
            graph_id,
            "doc_kind_text_idx",
            "Document",
            "bio",
            false,
            TextIndexAnalysis::default(),
        ))
        .expect("create text index");
        let text_name_id =
            lookup_index_name_id(graph_id, "doc_kind_text_idx").expect("name interned");

        let err = futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            VectorIndexDdlStatement::Drop {
                index_name: "doc_kind_text_idx".into(),
                if_exists: false,
            },
        ))
        .expect_err("a TEXT-owned name is not a vector definition");
        assert!(matches!(err, RouterError::NotFound(_)));
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            VectorIndexDdlStatement::Drop {
                index_name: "doc_kind_text_idx".into(),
                if_exists: true,
            },
        ))
        .expect("IF EXISTS suppresses the cross-kind absent error");
        assert!(
            crate::facade::stable::text_index_catalog::get_text_index_by_name_id(
                graph_id,
                text_name_id
            )
            .is_some(),
            "rejected vector drop must never unown another kind's definition"
        );
    }

    #[test]
    fn drop_vector_index_fails_closed_on_pending_intents_for_its_target() {
        let store = RouterStore::new();
        let graph_name = "tenant.vector.dropgate";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("doc_gate_vec_idx", "embedding", 384, false),
        ))
        .expect("create");
        let name_id = lookup_index_name_id(graph_id, "doc_gate_vec_idx").expect("name interned");
        let def = vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id)
            .expect("definition");
        let target = candid::Principal::from_slice(&[7; 29]);

        // Pending MemoryId 53 intents for the definition's target reject first, even under
        // IF EXISTS, and leave pre-state intact.
        let intent = crate::facade::stable::vector_ingest_outbox::intent_for_test(
            crate::facade::stable::vector_ingest_outbox::NewVectorIngestIntent {
                graph_id,
                graph_target: candid::Principal::management_canister(),
                vector_target: target,
                shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
                local_vertex_id: gleaph_graph_kernel::federation::LocalVertexId::from(1u32),
                spec: gleaph_graph_kernel::vector_index::IndexedEmbeddingSpec {
                    embedding_name_id: def.embedding_name_id.raw(),
                    index_id: def.index_id,
                    kind: def.kind,
                    metric: def.metric,
                    encoding: def.encoding,
                    dims: def.dims,
                    labels: def.labels.clone(),
                    late: None,
                },
                bytes: vec![0; usize::from(def.dims) * 4],
                late_bytes: Vec::new(),
            },
            71,
            crate::facade::stable::vector_ingest_outbox::VectorIngestIntentPhase::AwaitingVector,
        );
        crate::facade::stable::vector_ingest_outbox::insert_intents_for_test(std::slice::from_ref(
            &intent,
        ))
        .expect("seed pending intent");
        vector_index_catalog::set_vector_index_target(
            graph_id,
            def.index_id,
            vector_index_catalog::VectorIndexTarget { canister: target },
        )
        .expect("assign target");
        let err = futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            VectorIndexDdlStatement::Drop {
                index_name: "doc_gate_vec_idx".into(),
                if_exists: true,
            },
        ))
        .expect_err("pending intents must reject the drop");
        assert!(
            matches!(err, RouterError::Conflict(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            vector_index_catalog::get_vector_index(graph_id, def.index_id)
                .map(|current| current.target),
            Some(Some(vector_index_catalog::VectorIndexTarget {
                canister: target
            })),
            "rejected drop must leave the targeted definition intact"
        );

        // Once the unresolved row drains, the targeted drop retires the index on its canister
        // and removes the row. A resolved row that waits only for its lane frontier does not
        // block it.
        crate::facade::stable::vector_ingest_outbox::clear_for_test();
        let mut resolved = intent.clone();
        resolved.phase =
            crate::facade::stable::vector_ingest_outbox::VectorIngestIntentPhase::AwaitingFrontier;
        crate::facade::stable::vector_ingest_outbox::insert_intents_for_test(&[resolved])
            .expect("seed resolved intent");
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            VectorIndexDdlStatement::Drop {
                index_name: "doc_gate_vec_idx".into(),
                if_exists: false,
            },
        ))
        .expect("drained target drops");
        assert!(vector_index_catalog::get_vector_index(graph_id, def.index_id).is_none());
        crate::facade::stable::vector_ingest_outbox::clear_for_test();
    }

    /// Two targeted definitions on one graph share its vector canister (`doc_a`, `doc_b`).
    fn two_targeted_vector_indexes(
        graph_name: &str,
    ) -> (
        GraphId,
        candid::Principal,
        vector_index_catalog::VectorIndexDefRecord,
        vector_index_catalog::VectorIndexDefRecord,
    ) {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");
        let target = candid::Principal::from_slice(&[8; 29]);
        let mut defs = Vec::new();
        for (index_name, embedding) in [("doc_a", "embedding_a"), ("doc_b", "embedding_b")] {
            futures::executor::block_on(execute_vector_index_ddl_for_graph(
                graph_id,
                vector_statement(index_name, embedding, 8, false),
            ))
            .expect("create");
            let name_id = lookup_index_name_id(graph_id, index_name).expect("name interned");
            let def = vector_index_catalog::get_vector_index_by_name_id(graph_id, name_id)
                .expect("definition");
            vector_index_catalog::set_vector_index_target(
                graph_id,
                def.index_id,
                vector_index_catalog::VectorIndexTarget { canister: target },
            )
            .expect("assign shared target");
            defs.push(def);
        }
        let second = defs.pop().expect("doc_b");
        let first = defs.pop().expect("doc_a");
        (graph_id, target, first, second)
    }

    fn exported_index_ids(graph_id: GraphId) -> Vec<u32> {
        vector_index_catalog::to_indexed_embedding_catalog(graph_id, true)
            .embeddings
            .iter()
            .map(|spec| spec.index_id)
            .collect()
    }

    fn lifecycle_of(
        graph_id: GraphId,
        index_id: u32,
    ) -> vector_index_catalog::VectorIndexLifecycle {
        vector_index_catalog::get_vector_index(graph_id, index_id)
            .expect("definition")
            .lifecycle
    }

    #[test]
    fn targeted_drop_retires_the_index_on_the_shared_canister_and_then_removes_the_row() {
        let (graph_id, target, doc_a, doc_b) =
            two_targeted_vector_indexes("tenant.vector.dropretire");
        assert_eq!(
            exported_index_ids(graph_id),
            vec![doc_a.index_id, doc_b.index_id]
        );
        let calls = std::cell::RefCell::new(Vec::new());

        futures::executor::block_on(drop_vector_index_with(
            graph_id,
            "doc_a",
            false,
            |canister, index_id| {
                // The definition is already Dropping when the canister purge runs: the graph
                // shards no longer see it and search refuses it.
                assert_eq!(
                    lifecycle_of(graph_id, index_id),
                    vector_index_catalog::VectorIndexLifecycle::Dropping
                );
                assert_eq!(exported_index_ids(graph_id), vec![doc_b.index_id]);
                calls.borrow_mut().push((canister, index_id));
                async { Ok(()) }
            },
        ))
        .expect("drop");

        assert_eq!(calls.into_inner(), vec![(target, doc_a.index_id)]);
        assert!(vector_index_catalog::get_vector_index(graph_id, doc_a.index_id).is_none());
        assert_eq!(
            lifecycle_of(graph_id, doc_b.index_id),
            vector_index_catalog::VectorIndexLifecycle::Active
        );
        assert_eq!(
            vector_index_catalog::graph_single_target(graph_id),
            Some(target),
            "the shared canister stays the graph's vector target"
        );
        assert_eq!(exported_index_ids(graph_id), vec![doc_b.index_id]);
    }

    #[test]
    fn a_failed_retirement_leaves_the_index_dropping_and_the_same_drop_resumes_it() {
        let (graph_id, _target, doc_a, doc_b) =
            two_targeted_vector_indexes("tenant.vector.dropresume");

        let err = futures::executor::block_on(drop_vector_index_with(
            graph_id,
            "doc_a",
            false,
            |_, _| async { Err("a vector rebuild is already active for this index".to_owned()) },
        ))
        .expect_err("a refused retirement fails the drop");
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        let dropping = vector_index_catalog::get_vector_index(graph_id, doc_a.index_id)
            .expect("row stays until the purge finishes");
        assert_eq!(
            dropping.lifecycle,
            vector_index_catalog::VectorIndexLifecycle::Dropping
        );

        // While it is Dropping: search refuses it, its graph admits no new vector index, and its
        // public state says so.
        assert!(matches!(
            vector_index_catalog::assert_vector_search_dispatch_ready(
                graph_id,
                &RouterStore::new(),
                &dropping
            ),
            Err(RouterError::Conflict(_))
        ));
        let create = futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("doc_c", "embedding_c", 8, false),
        ))
        .expect_err("no definition is admitted while a drop is in progress");
        assert!(matches!(create, RouterError::Conflict(_)), "{create:?}");
        assert_eq!(
            vector_index_catalog::vector_index_info(&dropping, true).activation_state,
            crate::types::VectorIndexActivationStateView::Dropping
        );

        // A pending intent no longer gates a resumed drop: ingestion already refuses the index.
        let resumed = std::cell::Cell::new(false);
        futures::executor::block_on(drop_vector_index_with(
            graph_id,
            "doc_a",
            false,
            |_, index_id| {
                assert_eq!(index_id, doc_a.index_id);
                resumed.set(true);
                async { Ok(()) }
            },
        ))
        .expect("the same statement resumes the drop");
        assert!(resumed.get());
        assert!(vector_index_catalog::get_vector_index(graph_id, doc_a.index_id).is_none());
        assert!(vector_index_catalog::get_vector_index(graph_id, doc_b.index_id).is_some());
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("doc_c", "embedding_c", 8, false),
        ))
        .expect("creation is admitted again once the drop finished");
    }

    #[test]
    fn create_test_property_index_registers_named_index() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.main");
        store
            .admin_intern_vertex_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.main",
                "Person",
            )
            .expect("intern label");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.main",
            "age",
        );
        futures::executor::block_on(create_test_property_index(
            graph_id,
            IndexTarget {
                kind: IndexedPropertyKind::Vertex,
                label: "Person".into(),
                property: "age".into(),
                edge_direction: None,
            },
        ))
        .expect("create index");
        let stats = graph_stats_for(graph_id);
        assert!(stats.is_vertex_property_indexed("age"));
        let name = "vertex_Person_age".to_owned();
        assert!(lookup_index_name_id(graph_id, &name).is_some());
    }

    fn nested_vertex_target(label: &str, property: &str) -> IndexTarget {
        IndexTarget {
            kind: IndexedPropertyKind::Vertex,
            label: label.into(),
            property: property.into(),
            edge_direction: None,
        }
    }

    #[test]
    fn nested_vertex_ddl_interns_leaf_and_ancestor_and_projects_the_membership() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.nested_intern");
        store
            .admin_intern_vertex_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.nested_intern",
                "Person",
            )
            .expect("intern label");
        // Neither `stats` nor `stats.score` is pre-interned: the DDL owns the vocabulary.
        futures::executor::block_on(create_test_property_index(
            graph_id,
            nested_vertex_target("Person", "stats.score"),
        ))
        .expect("create nested vertex index");

        let ancestor =
            RouterStore::commit_intern_property_name(graph_id, "stats").expect("ancestor interned");
        let leaf = store
            .lookup_property_id(graph_id, "stats.score")
            .expect("leaf interned by DDL");
        assert_ne!(ancestor.raw(), 0);
        assert_ne!(leaf.raw(), ancestor.raw());

        let catalog =
            crate::facade::stable::indexed_catalog::load_active_indexed_property_catalog(graph_id);
        let [membership] = &catalog.vertex_indexes[..] else {
            panic!("exactly one vertex membership expected");
        };
        assert_eq!(membership.property_id, leaf.raw());
        assert_eq!(membership.field_path, "stats.score");
        assert_eq!(membership.ancestor_property_id, ancestor.raw());
        assert_eq!(membership.label_id, 1);
    }

    #[test]
    fn nested_vertex_ddl_rejects_depth_overrun_without_partial_state() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.nested_depth");
        store
            .admin_intern_vertex_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.nested_depth",
                "Person",
            )
            .expect("intern label");
        let deep = "a.b.c.d.e.f.g.h.i";
        let err = futures::executor::block_on(create_test_property_index(
            graph_id,
            nested_vertex_target("Person", deep),
        ))
        .expect_err("depth overrun must be rejected at declare time");
        assert!(
            matches!(err, RouterError::InvalidArgument(_)),
            "expected InvalidArgument, got {err:?}"
        );
        assert!(store.lookup_property_id(graph_id, "a").is_err());
        assert!(
            lookup_index_name_id(graph_id, &format!("vertex_Person_{deep}")).is_none(),
            "rejected declaration must not persist an index name"
        );
    }

    #[test]
    fn nested_vertex_ddl_rejects_malformed_dotted_path() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.nested_shape");
        store
            .admin_intern_vertex_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.nested_shape",
                "Person",
            )
            .expect("intern label");
        let err = resolve_index_definition(graph_id, &nested_vertex_target("Person", "stats."))
            .expect_err("trailing dot is not a dotted path");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
    }

    #[test]
    fn nested_vertex_ddl_rejects_container_leaves_in_typed_schema() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.nested_typed");
        let ddl = "CREATE GRAPH tenant.nested_typed { NODE Person LABEL Person { age INT64, stats RECORD { score INT64, tags LIST<STRING> } } }";
        crate::facade::stable::graph_type_catalog::apply_catalog_statement_block(
            &leaph_gql::parser::parse(ddl)
                .expect("parse")
                .transaction_activity
                .expect("tx")
                .body
                .expect("body"),
            ddl,
        )
        .expect("apply typed graph");

        // The declared record field is accepted and interned.
        futures::executor::block_on(create_test_property_index(
            graph_id,
            nested_vertex_target("Person", "stats.score"),
        ))
        .expect("scalar record leaf is indexable");

        let err = resolve_index_definition(graph_id, &nested_vertex_target("Person", "stats.tags"))
            .expect_err("list leaves stay unindexable");
        let RouterError::InvalidArgument(message) = err else {
            panic!("expected InvalidArgument");
        };
        assert!(
            message.contains("not scalar-indexable"),
            "unexpected message: {message}"
        );

        // A typed scalar intermediate is rejected before any interning.
        let err = resolve_index_definition(graph_id, &nested_vertex_target("Person", "age.x"))
            .expect_err("scalar intermediate cannot be walked");
        let RouterError::InvalidArgument(message) = err else {
            panic!("expected InvalidArgument");
        };
        assert!(message.contains("is not a record type"));

        // A typed record without the declared field fails closed.
        let err =
            resolve_index_definition(graph_id, &nested_vertex_target("Person", "stats.missing"))
                .expect_err("typed records reject undeclared fields");
        let RouterError::InvalidArgument(message) = err else {
            panic!("expected InvalidArgument");
        };
        assert!(message.contains("has no field"));
    }

    #[test]
    fn per_vertex_edge_index_is_recorded_apart_from_graph_wide_edge_indexes() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.per_vertex");
        store
            .admin_intern_edge_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.per_vertex",
                "POSTED",
            )
            .expect("intern edge");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.per_vertex",
            "at",
        );
        let shard = candid::Principal::from_slice(&[7; 29]);
        futures::executor::block_on(store.admin_register_shard(
            candid::Principal::from_slice(&[1; 29]),
            crate::types::AdminRegisterShardArgs {
                shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
                graph_canister: shard,
                logical_graph_name: "tenant.per_vertex".into(),
            },
        ))
        .expect("register shard");
        let per_vertex = IndexTarget {
            kind: IndexedPropertyKind::PerVertexEdge,
            label: "POSTED".into(),
            property: "at".into(),
            edge_direction: Some(EdgeDirection::PointingRight),
        };
        let create = |name: &str, target: IndexTarget| {
            futures::executor::block_on(execute_index_ddl_for_graph(
                graph_id,
                IndexDdlStatement::Create {
                    index_name: name.into(),
                    if_not_exists: false,
                    target,
                },
            ))
        };
        create("posts_by_time", per_vertex.clone()).expect("create per-vertex index");

        let name_id = lookup_index_name_id(graph_id, "posts_by_time").expect("name interned");
        let record = get_named_index(graph_id, name_id).expect("catalog row");
        assert_eq!(record.kind, IndexedPropertyKind::PerVertexEdge);
        // The shards it had then owe it their existing edges.
        let job = || {
            crate::facade::stable::per_vertex_edge_index_jobs::lookup(record.physical_index_id)
                .map(|job| (job.stage, job.pending))
        };
        assert_eq!(
            job(),
            Some((PerVertexEdgeIndexStage::Building, vec![shard]))
        );
        assert_eq!(
            record.edge_direction,
            Some(gleaph_graph_kernel::index::EdgeIndexDirection::Outgoing)
        );
        // Graph-wide edge lookups never see it; shards learn it with its placement, so they
        // write it beside the edges instead of sending it to graph-index.
        assert!(!graph_stats_for(graph_id).is_edge_property_indexed_for(
            Some("POSTED"),
            "at",
            EdgeDirection::PointingRight,
        ));
        let placements: Vec<_> =
            crate::facade::stable::indexed_catalog::load_indexed_property_catalog(graph_id)
                .edge_indexes
                .iter()
                .map(|membership| membership.placement)
                .collect();
        assert_eq!(
            placements,
            [gleaph_graph_kernel::index::EdgeIndexPlacement::PerVertex]
        );

        // A second per-vertex index on the same edges is a conflict; a graph-wide one is not.
        assert!(matches!(
            create("posts_again", per_vertex.clone()),
            Err(RouterError::Conflict(_))
        ));
        create(
            "posts_graph_wide",
            IndexTarget {
                kind: IndexedPropertyKind::Edge,
                ..per_vertex
            },
        )
        .expect("graph-wide index beside the per-vertex one");

        futures::executor::block_on(execute_index_ddl_for_graph(
            graph_id,
            IndexDdlStatement::Drop {
                index_name: "posts_by_time".into(),
                if_exists: false,
            },
        ))
        .expect("drop per-vertex index");
        assert!(get_named_index(graph_id, name_id).is_none());
        // Dropping replaces the build: every shard takes the postings away.
        assert_eq!(
            job(),
            Some((PerVertexEdgeIndexStage::Dropping, vec![shard]))
        );
    }

    #[test]
    fn any_direction_edge_index_is_indexed() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.edge");
        store
            .admin_intern_edge_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.edge",
                "KNOWS",
            )
            .expect("intern edge");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.edge",
            "weight",
        );
        futures::executor::block_on(create_test_property_index(
            graph_id,
            IndexTarget {
                kind: IndexedPropertyKind::Edge,
                label: "KNOWS".into(),
                property: "weight".into(),
                edge_direction: Some(EdgeDirection::AnyDirection),
            },
        ))
        .expect("create edge index");
        let stats = graph_stats_for(graph_id);
        assert!(stats.is_edge_property_indexed_for(
            Some("KNOWS"),
            "weight",
            EdgeDirection::PointingRight
        ));
    }
    use crate::facade::stable::edge_inline_property_profiles::InlineScalarType;

    #[test]
    fn edge_index_create_allows_inline_scalar_property() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.inline_index_conflict");
        store
            .admin_intern_edge_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.inline_index_conflict",
                "ROAD",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.inline_index_conflict",
            "distance",
        );
        store
            .commit_set_edge_label_inline_scalar_schema(
                graph_id,
                "ROAD",
                "distance",
                InlineScalarType::F32,
            )
            .expect("create inline schema");

        futures::executor::block_on(create_test_property_index(
            graph_id,
            IndexTarget {
                kind: IndexedPropertyKind::Edge,
                label: "ROAD".into(),
                property: "distance".into(),
                edge_direction: Some(EdgeDirection::AnyDirection),
            },
        ))
        .expect("edge index on inline scalar property");
        assert!(graph_stats_for(graph_id).is_edge_property_indexed_for(
            Some("ROAD"),
            "distance",
            EdgeDirection::PointingRight,
        ));
    }

    #[test]
    fn inline_schema_create_allows_existing_edge_index() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.index_inline_conflict");
        store
            .admin_intern_edge_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.index_inline_conflict",
                "ROAD",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.index_inline_conflict",
            "distance",
        );
        futures::executor::block_on(create_test_property_index(
            graph_id,
            IndexTarget {
                kind: IndexedPropertyKind::Edge,
                label: "ROAD".into(),
                property: "distance".into(),
                edge_direction: Some(EdgeDirection::AnyDirection),
            },
        ))
        .expect("create edge index");

        store
            .commit_set_edge_label_inline_scalar_schema(
                graph_id,
                "ROAD",
                "distance",
                InlineScalarType::F32,
            )
            .expect("inline schema on indexed scalar property");
    }

    #[test]
    fn edge_index_create_rejects_existing_inline_struct() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.inline_struct_index_conflict");
        store
            .admin_intern_edge_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.inline_struct_index_conflict",
                "AFFINITY",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.inline_struct_index_conflict",
            "stats",
        );
        store
            .commit_set_edge_label_inline_struct_schema(
                graph_id,
                "AFFINITY",
                "stats",
                vec![
                    crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                        name: "score".into(),
                        scalar_type: InlineScalarType::F32,
                    },
                ],
            )
            .expect("create inline struct schema");

        let err = futures::executor::block_on(create_test_property_index(
            graph_id,
            IndexTarget {
                kind: IndexedPropertyKind::Edge,
                label: "AFFINITY".into(),
                property: "stats".into(),
                edge_direction: Some(EdgeDirection::AnyDirection),
            },
        ))
        .expect_err("edge index on inline struct property should fail");
        assert!(
            matches!(err, RouterError::Conflict(_)),
            "expected Conflict, got {err:?}"
        );
    }

    #[test]
    fn inline_struct_create_rejects_existing_edge_index() {
        let store = RouterStore::new();
        let graph_id = register_test_graph(&store, "tenant.index_inline_struct_conflict");
        store
            .admin_intern_edge_label(
                candid::Principal::from_slice(&[1; 29]),
                "tenant.index_inline_struct_conflict",
                "AFFINITY",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.index_inline_struct_conflict",
            "stats",
        );
        futures::executor::block_on(create_test_property_index(
            graph_id,
            IndexTarget {
                kind: IndexedPropertyKind::Edge,
                label: "AFFINITY".into(),
                property: "stats".into(),
                edge_direction: Some(EdgeDirection::AnyDirection),
            },
        ))
        .expect("create edge index");

        let err = store
            .commit_set_edge_label_inline_struct_schema(
                graph_id,
                "AFFINITY",
                "stats",
                vec![
                    crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                        name: "score".into(),
                        scalar_type: InlineScalarType::F32,
                    },
                ],
            )
            .expect_err("inline struct on indexed property should fail");
        assert!(
            matches!(err, RouterError::Conflict(_)),
            "expected Conflict, got {err:?}"
        );
    }

    #[test]
    fn vector_ddl_new_definition_inherits_existing_graph_target() {
        let store = RouterStore::new();
        let graph_name = "tenant.vector.target";
        let graph_id = register_test_graph(&store, graph_name);
        register_vector_label(&store, graph_name, "Document");

        // First definition is targetless (dev mode, no provision_canister, no prior target).
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("first_idx", "embedding", 384, false),
        ))
        .expect("first create");
        let first_idx = lookup_index_name_id(graph_id, "first_idx").expect("first index name");
        let first_def = vector_index_catalog::get_vector_index_by_name_id(graph_id, first_idx)
            .expect("first def");
        assert!(first_def.target.is_none());

        // Set the graph's single target to a concrete canister.
        let target_canister = candid::Principal::from_slice(&[0x50; 29]);
        vector_index_catalog::set_vector_index_target(
            graph_id,
            first_def.index_id,
            vector_index_catalog::VectorIndexTarget {
                canister: target_canister,
            },
        )
        .expect("set target");
        assert_eq!(
            vector_index_catalog::graph_single_target(graph_id),
            Some(target_canister)
        );

        // A second definition in the same graph inherits the graph's single target.
        register_vector_label(&store, graph_name, "OtherDocument");
        futures::executor::block_on(execute_vector_index_ddl_for_graph(
            graph_id,
            vector_statement("second_idx", "embedding2", 384, false),
        ))
        .expect("second create");
        let second_idx = lookup_index_name_id(graph_id, "second_idx").expect("second index name");
        let second_def = vector_index_catalog::get_vector_index_by_name_id(graph_id, second_idx)
            .expect("second def");
        assert_eq!(
            second_def.target.map(|t| t.canister),
            Some(target_canister),
            "new definition must inherit the graph's single target"
        );
    }

    fn register_indexless_shard(
        store: &RouterStore,
        admin: candid::Principal,
        graph_name: &str,
        shard_id: u32,
        graph_byte: u8,
    ) {
        futures::executor::block_on(store.admin_register_shard(
            admin,
            crate::types::AdminRegisterShardArgs {
                shard_id: gleaph_graph_kernel::federation::ShardId::new(shard_id),
                graph_canister: candid::Principal::from_slice(&[graph_byte; 29]),
                logical_graph_name: graph_name.into(),
            },
        ))
        .expect("register indexless shard");
    }

    #[test]
    fn create_index_dev_mode_leaves_graph_indexless() {
        let store = RouterStore::new();
        let graph_name = "tenant.indexless.dev";
        let graph_id = register_test_graph(&store, graph_name);
        let admin = candid::Principal::from_slice(&[1; 29]);
        store
            .admin_intern_vertex_label(admin, graph_name, "Person")
            .expect("intern label");
        crate::facade::store::catalog_test_support::intern_property(
            &store, admin, graph_name, "age",
        );
        register_indexless_shard(&store, admin, graph_name, 0, 0x50);

        // No provision_canister configured (dev mode): CREATE INDEX must not assign an index
        // canister; the graph stays indexless.
        futures::executor::block_on(create_index(
            graph_id,
            "age_idx",
            false,
            &IndexTarget {
                kind: IndexedPropertyKind::Vertex,
                label: "Person".into(),
                property: "age".into(),
                edge_direction: None,
            },
        ))
        .expect("create index");
        let shard = store
            .resolve_shard(graph_id, gleaph_graph_kernel::federation::ShardId::new(0))
            .expect("shard");
        assert_eq!(shard.index_canister, candid::Principal::anonymous());
        assert_eq!(
            store.graph_index_cluster(graph_id).expect("cluster"),
            Vec::<candid::Principal>::new()
        );
    }

    #[test]
    fn unassigned_index_groups_reports_indexless_groups() {
        let store = RouterStore::new();
        let graph_name = "tenant.indexless.groups";
        let graph_id = register_test_graph(&store, graph_name);
        let admin = candid::Principal::from_slice(&[1; 29]);
        // index_group_size defaults to 1, so shard 0 → group 0 and shard 1 → group 1.
        register_indexless_shard(&store, admin, graph_name, 0, 0x50);
        register_indexless_shard(&store, admin, graph_name, 1, 0x51);
        assert_eq!(
            store.unassigned_index_groups(graph_id).expect("groups"),
            vec![0, 1]
        );
    }

    #[test]
    fn attach_provisioned_index_canisters_assigns_cluster_and_attaches() {
        let store = RouterStore::new();
        let graph_name = "tenant.indexless.attach";
        let graph_id = register_test_graph(&store, graph_name);
        let admin = candid::Principal::from_slice(&[1; 29]);
        register_indexless_shard(&store, admin, graph_name, 0, 0x50);

        let canister = candid::Principal::from_slice(&[0x60; 29]);
        futures::executor::block_on(store.attach_provisioned_index_canisters(
            graph_id,
            &std::collections::BTreeMap::from([(0u32, canister)]),
        ))
        .expect("attach");
        let shard = store
            .resolve_shard(graph_id, gleaph_graph_kernel::federation::ShardId::new(0))
            .expect("shard");
        assert_eq!(shard.index_canister, canister);
        assert_eq!(
            store.graph_index_cluster(graph_id).expect("cluster"),
            vec![canister]
        );
        // Idempotent: re-attaching the same canister is a no-op.
        futures::executor::block_on(store.attach_provisioned_index_canisters(
            graph_id,
            &std::collections::BTreeMap::from([(0u32, canister)]),
        ))
        .expect("re-attach");
        assert_eq!(
            store
                .resolve_shard(graph_id, gleaph_graph_kernel::federation::ShardId::new(0))
                .expect("shard")
                .index_canister,
            canister
        );
    }
}
