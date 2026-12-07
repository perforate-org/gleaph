//! Row-oriented derived vector-index definition catalog in stable memory.
//!
//! The Router is the sole SSOT for vector-index definitions, mirroring the property index catalog
//! ([`super::indexed_catalog`]) and the unique-constraint catalog ([`super::constraint_catalog`]).
//! A definition pins the embedding it derives from (the Router-interned [`EmbeddingNameId`], see
//! [`super::embedding_name_catalog`]), its physical shape (`kind`/`metric`/`encoding`/`dims`), an
//! optional single [`VectorIndexTarget`], and a fail-closed [`VectorIndexActivationState`].
//!
//! - `ROUTER_VECTOR_INDEXES`: `(graph_id, index_id) → VectorIndexDefRecord`
//!
//! ## Activation gate (fail-closed)
//!
//! The delete-spanning incarnation fence now exists (graph-owned `embedding_incarnation`), so the
//! remaining gate is operational, **dynamic**, and computed at read time — never stored:
//! `dispatch_ready = global activation flag ON && every live shard of the graph vector-attached`
//! (see [`super::vector_activation`] and `RouterStore::graph_vector_dispatch_ready`). A definition's
//! stored [`VectorIndexActivationState`] is the *static* classification (`Registered` with no
//! target, else `DispatchBlocked`); the effective state and the catalog export are recomputed from
//! `dispatch_ready` on every read so flipping the flag (or attaching shards) takes effect at once.

use gleaph_graph_kernel::search_weights::{SearchTuning, SearchWeights, SearchWeightsPatch};
use std::borrow::Cow;
use std::ops::Bound;

use candid::{CandidType, Decode, Encode, Principal};
use gleaph_graph_kernel::entry::{EmbeddingNameId, GraphId, IndexNameId, VertexLabelId};
use gleaph_graph_kernel::vector_index::{
    IndexedEmbeddingCatalog, IndexedEmbeddingSpec, LateFormat, VectorEncoding, VectorIndexKind,
    VectorMetric,
};
use gleaph_routing_wire::EmbeddingModelId;
use ic_stable_structures::storable::{Bound as StorableBound, Storable};
use serde::{Deserialize, Serialize};

use crate::facade::stable::{ROUTER_NEXT_VECTOR_INDEX_ID, ROUTER_VECTOR_INDEXES};
use crate::state::{RouterError, VectorActivationBlockReason};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct VectorIndexKey {
    pub graph_id: GraphId,
    pub index_id: u32,
}

impl VectorIndexKey {
    pub const fn new(graph_id: GraphId, index_id: u32) -> Self {
        Self { graph_id, index_id }
    }
}

/// Single dispatch target for a vector-index definition (target model B).
///
/// Slice 3 stores the target as catalog-local metadata only; it is **not** pushed into graph
/// shards or consumed by any execution path until activation wiring + fencing lands (setter
/// deferral C). Slice 4+ may promote this to a fleet/cluster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) struct VectorIndexTarget {
    pub canister: Principal,
}

/// Lifecycle of a vector-index definition. The **stored** state is static
/// (`Registered`/`DispatchBlocked`); `DispatchEnabled` is only ever produced dynamically by
/// [`effective_activation_state`] from the operational `dispatch_ready` gate, never persisted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) enum VectorIndexActivationState {
    /// Definition created; a target may not be set yet.
    Registered,
    /// Target + shape metadata complete, but production dispatch/backfill are not currently live
    /// (the global activation flag is off, or the graph's shards are not all vector-attached).
    DispatchBlocked,
    /// Dispatch is live: the global flag is on and every live shard of the graph is vector-attached.
    DispatchEnabled,
}

/// Whether a definition is in service or being dropped (ADR 0138). Separate
/// from [`VectorIndexActivationState`], which classifies dispatch of a definition in service.
///
/// `Dropping` is written once the drop has passed its gates and before its first remote effect;
/// the row stays until the drop finishes, so a retried `DROP VECTOR INDEX` resumes it. A dropping
/// definition is excluded from the graph-shard catalog, rejects ingestion and search, and blocks
/// `CREATE VECTOR INDEX` on its graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) enum VectorIndexLifecycle {
    Active,
    Dropping,
}

/// The static classification stored for a definition: `Registered` with no target, else
/// `DispatchBlocked`. The dynamic `DispatchEnabled` promotion happens at read time only.
fn resolve_activation_state(has_target: bool) -> VectorIndexActivationState {
    if has_target {
        VectorIndexActivationState::DispatchBlocked
    } else {
        VectorIndexActivationState::Registered
    }
}

/// The effective activation state of a stored definition given the per-graph `dispatch_ready` gate
/// (global flag ON && all live shards vector-attached). A targeted def is `DispatchEnabled` iff
/// `dispatch_ready`; otherwise it stays `DispatchBlocked`. A def with no target is always
/// `Registered`.
pub(crate) fn effective_activation_state(
    stored: VectorIndexActivationState,
    dispatch_ready: bool,
) -> VectorIndexActivationState {
    match stored {
        VectorIndexActivationState::Registered => VectorIndexActivationState::Registered,
        VectorIndexActivationState::DispatchBlocked
        | VectorIndexActivationState::DispatchEnabled => {
            if dispatch_ready {
                VectorIndexActivationState::DispatchEnabled
            } else {
                VectorIndexActivationState::DispatchBlocked
            }
        }
    }
}

/// The fail-closed block reason for a targeted, not-yet-dispatching definition.
/// `global_enabled` is the operator flag; `dispatch_ready` additionally requires all live shards
/// vector-attached. Returns `None` when the def has no target (`Registered`) or is dispatching.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
pub(crate) fn activation_block_reason(
    stored: VectorIndexActivationState,
    global_enabled: bool,
    dispatch_ready: bool,
) -> Option<VectorActivationBlockReason> {
    match stored {
        VectorIndexActivationState::Registered => None,
        VectorIndexActivationState::DispatchBlocked
        | VectorIndexActivationState::DispatchEnabled => {
            if dispatch_ready {
                None
            } else if !global_enabled {
                Some(VectorActivationBlockReason::DispatchNotActivated)
            } else {
                Some(VectorActivationBlockReason::ShardsNotVectorAttached)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) struct VectorIndexDefRecord {
    pub index_id: u32,
    /// Graph-scoped logical index name. This is distinct from the typed embedding field name.
    pub index_name_id: IndexNameId,
    pub embedding_name_id: EmbeddingNameId,
    /// Creation-fixed label set the index is scoped to (ADR 0064); change = drop +
    /// recreate. The graph uses it as the label-membership upper bound for vector presence.
    pub labels: Vec<VertexLabelId>,
    pub kind: VectorIndexKind,
    pub metric: VectorMetric,
    pub encoding: VectorEncoding,
    pub dims: u16,
    /// The embedding model a text `FOR` is embedded with; `None` for an index searched only with
    /// vectors. Fixed at creation.
    pub model: Option<EmbeddingModelId>,
    /// SHA-256 of the model image the index's vectors were embedded with, recorded by the first
    /// ingestion that names it; text queries are embedded with this exact image, so a deployment can
    /// hold an old and a new image side by side while indexes migrate (ADR 0155). `None` for an index
    /// with no model, and for one that has not ingested yet (queries then use the default image).
    pub model_image: Option<[u8; 32]>,
    /// The weights searches over this index use without a query `WEIGHT`: hybrid TEXT share,
    /// `RERANK` weight and passages, `EXPAND` weights (ADR 0159). Set at creation and changed by
    /// `ALTER VECTOR INDEX`, the only part of a definition that changes after it.
    pub search_weights: SearchWeights,
    /// The `gleaph search tune` run that chose `search_weights`: questions, metric, time and the
    /// model image then. `None` for weights set by hand, which a hand-written `ALTER` also clears.
    pub tuned: Option<SearchTuning>,
    /// The token-vector format each passage row keeps for `RERANK`; `None` without late
    /// interaction. Fixed at creation.
    pub late: Option<LateFormat>,
    /// The text property the vectors are embedded from (the `source` option), which
    /// `RERANK … ON` must name; always set with `late`. Fixed at creation.
    pub source: Option<String>,
    /// `None` while `Registered`; set via [`set_vector_index_target`]. Always non-anonymous when set.
    pub target: Option<VectorIndexTarget>,
    pub activation_state: VectorIndexActivationState,
    pub lifecycle: VectorIndexLifecycle,
}

/// Versioned stable envelope (ADR 0007). The current layout is `V1`; unknown variants fail closed
/// at decode.
#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
enum VectorIndexDefStableRecord {
    V1(VectorIndexDefRecord),
}

impl Storable for VectorIndexKey {
    const BOUND: StorableBound = StorableBound::Bounded {
        max_size: 8,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&self.graph_id.to_le_bytes());
        out.extend_from_slice(&self.index_id.to_le_bytes());
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        let mut graph = [0; 4];
        let mut index = [0; 4];
        graph.copy_from_slice(&bytes[0..4]);
        index.copy_from_slice(&bytes[4..8]);
        Self {
            graph_id: GraphId::from_le_bytes(graph),
            index_id: u32::from_le_bytes(index),
        }
    }
}

impl Storable for VectorIndexDefRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.clone().into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&VectorIndexDefStableRecord::V1(self)).expect("encode vector index def")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match Decode!(bytes.as_ref(), VectorIndexDefStableRecord).expect("decode vector index def")
        {
            VectorIndexDefStableRecord::V1(record) => record,
        }
    }
}

/// Read-only allocator preflight. Allocation is monotonic and zero is permanently invalid.
pub(crate) fn preflight_allocate_vector_index_id() -> Result<(), RouterError> {
    next_available_vector_index_id().map(|_| ())
}

/// Allocate one opaque physical vector-index id. IDs are never rewound or reused.
pub(crate) fn allocate_vector_index_id() -> Result<u32, RouterError> {
    let raw = next_available_vector_index_id()?;
    ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow_mut(|next_id| {
        next_id.set(raw + 1);
        Ok(raw)
    })
}

/// The allocator cursor. Every id at or above it is unused: [`register_vector_index`] advances the
/// cursor past any id it stores, so allocation reads one cell instead of scanning definitions.
fn next_available_vector_index_id() -> Result<u32, RouterError> {
    let raw = ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|next_id| *next_id.get());
    if raw == 0 {
        return Err(RouterError::Internal(
            "vector index allocator stored zero".into(),
        ));
    }
    if raw == u32::MAX {
        return Err(RouterError::IdExhausted("vector index id".into()));
    }
    Ok(raw)
}

fn reject_anonymous(target: VectorIndexTarget) -> Result<VectorIndexTarget, RouterError> {
    if target.canister == Principal::anonymous() {
        return Err(RouterError::InvalidArgument(
            "vector index target canister must not be the anonymous principal".to_owned(),
        ));
    }
    Ok(target)
}

/// Outcome of [`preflight_register`]: whether the caller should proceed to a durable insert.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegisterPreflight {
    /// No definition exists for `index_id` and the target (if any) is valid; proceed to insert.
    Proceed,
    /// A definition already exists and `if_not_exists` was set; the caller should report a no-op
    /// (`Ok(false)`) **without** any side effects (notably without interning an embedding name).
    AlreadyExists,
}

/// Validate a registration request **without mutating any state**. This is the
/// single source of truth for the register decision: it rejects an anonymous target, a conflicting
/// `index_id`, and a target that violates one-target-per-graph, and reports an idempotent no-op for
/// `if_not_exists`.
///
/// [`register_vector_index`] runs it before any durable write, so a rejected or no-op registration
/// leaves no definition behind.
pub(crate) fn preflight_register(
    graph_id: GraphId,
    index_id: u32,
    target: Option<VectorIndexTarget>,
    if_not_exists: bool,
) -> Result<RegisterPreflight, RouterError> {
    if let Some(target) = target {
        let target = reject_anonymous(target)?;
        ensure_target_consistent(graph_id, index_id, target.canister)?;
    }
    let key = VectorIndexKey::new(graph_id, index_id);
    let exists = ROUTER_VECTOR_INDEXES.with_borrow(|map| map.contains_key(&key));
    if exists {
        if if_not_exists {
            return Ok(RegisterPreflight::AlreadyExists);
        }
        return Err(RouterError::Conflict(format!(
            "vector index already exists: {index_id}"
        )));
    }
    Ok(RegisterPreflight::Proceed)
}

/// The definition one vector-index registration writes, apart from the graph it belongs to and the idempotency flag.
///
/// Eleven positional arguments - two ids of different name-id types, a label list, three enums and a `dims` - so a call site could
/// transpose the metric and the encoding (both enums) or the two name ids without a diagnostic.
pub(crate) struct VectorIndexDefinition {
    pub(crate) index_id: u32,
    pub(crate) index_name_id: IndexNameId,
    pub(crate) embedding_name_id: EmbeddingNameId,
    pub(crate) labels: Vec<VertexLabelId>,
    pub(crate) kind: VectorIndexKind,
    pub(crate) metric: VectorMetric,
    pub(crate) encoding: VectorEncoding,
    pub(crate) dims: u16,
    pub(crate) model: Option<EmbeddingModelId>,
    pub(crate) search_weights: SearchWeights,
    pub(crate) late: Option<LateFormat>,
    pub(crate) source: Option<String>,
    pub(crate) target: Option<VectorIndexTarget>,
}

impl VectorIndexDefRecord {
    /// What the Graph and Vector canisters need to sync this index's embeddings: the one mapping
    /// from a definition to its sync spec, for the catalog pushed to shards and for ingestion.
    pub(crate) fn spec(&self) -> IndexedEmbeddingSpec {
        IndexedEmbeddingSpec {
            embedding_name_id: self.embedding_name_id.raw(),
            index_id: self.index_id,
            kind: self.kind,
            metric: self.metric,
            encoding: self.encoding,
            dims: self.dims,
            labels: self.labels.clone(),
            late: self.late,
        }
    }
}

/// Register a new vector-index definition. The embedding is identified by an already-interned
/// [`EmbeddingNameId`] (resolved by name via [`super::embedding_name_catalog`]). Validation goes
/// through [`preflight_register`] (anonymous target rejected, conflicts/no-ops handled); the
/// activation state is computed by the fail-closed gate.
pub(crate) fn register_vector_index(
    graph_id: GraphId,
    definition: VectorIndexDefinition,
    if_not_exists: bool,
) -> Result<bool, RouterError> {
    let VectorIndexDefinition {
        index_id,
        index_name_id,
        embedding_name_id,
        labels,
        kind,
        metric,
        encoding,
        dims,
        model,
        search_weights,
        late,
        source,
        target,
    } = definition;
    let key = VectorIndexKey::new(graph_id, index_id);
    match preflight_register(graph_id, index_id, target, if_not_exists)? {
        RegisterPreflight::AlreadyExists => return Ok(false),
        RegisterPreflight::Proceed => {}
    }

    if super::index_name_catalog::index_name(graph_id, index_name_id).is_none() {
        return Err(RouterError::InvalidArgument(format!(
            "logical vector index name id {} is not registered in this graph",
            index_name_id.raw()
        )));
    }
    if super::embedding_name_catalog::embedding_name(graph_id, embedding_name_id).is_none() {
        return Err(RouterError::InvalidArgument(format!(
            "embedding field name id {} is not registered in this graph",
            embedding_name_id.raw()
        )));
    }
    if super::indexed_catalog::get_named_index(graph_id, index_name_id).is_some() {
        return Err(RouterError::Conflict(format!(
            "logical index name id {} already belongs to a property index",
            index_name_id.raw()
        )));
    }

    let index_name_conflict = ROUTER_VECTOR_INDEXES.with_borrow(|map| {
        let start = VectorIndexKey::new(graph_id, 0);
        map.range((Bound::Included(start), graph_upper(graph_id)))
            .any(|entry| entry.value().index_name_id == index_name_id)
    });
    if index_name_conflict {
        return Err(RouterError::Conflict(format!(
            "logical index name id {} already has a vector index in this graph",
            index_name_id.raw()
        )));
    }

    // One vector index per embedding name per graph: dispatch/backfill key by
    // `embedding_name_id`, so a second index on the same embedding would have its writes silently
    // collapsed onto a single target. Reject before insert. The name was interned by the caller; for
    // a brand-new name no existing def can match, so this only fires on genuine reuse.
    let embedding_name_conflict = ROUTER_VECTOR_INDEXES.with_borrow(|map| {
        let start = VectorIndexKey::new(graph_id, 0);
        map.range((Bound::Included(start), graph_upper(graph_id)))
            .any(|entry| entry.value().embedding_name_id == embedding_name_id)
    });
    if embedding_name_conflict {
        return Err(RouterError::Conflict(format!(
            "embedding name id {} already has a vector index in this graph",
            embedding_name_id.raw()
        )));
    }

    // One vector-index target per graph is enforced pre-intern by `preflight_register` (called
    // above), so a target conflict has already failed closed without allocating an embedding name.

    let activation_state = resolve_activation_state(target.is_some());
    let def = VectorIndexDefRecord {
        index_id,
        index_name_id,
        embedding_name_id,
        labels,
        kind,
        metric,
        encoding,
        dims,
        model,
        model_image: None,
        search_weights,
        tuned: None,
        late,
        source,
        target,
        activation_state,
        lifecycle: VectorIndexLifecycle::Active,
    };
    ROUTER_VECTOR_INDEXES.with_borrow_mut(|map| {
        map.insert(key, def);
    });
    // Keep the allocator cursor above every stored id so allocation never collides.
    ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow_mut(|next_id| {
        if *next_id.get() <= index_id {
            next_id.set(index_id.saturating_add(1));
        }
    });
    Ok(true)
}

/// Assign the single target of an existing definition and recompute its activation state through
/// the fail-closed gate. Assignment is immutable: an unset target may be assigned once, an exact
/// replay is idempotent, and a different target is rejected. Rejects an anonymous principal.
pub(crate) fn set_vector_index_target(
    graph_id: GraphId,
    index_id: u32,
    target: VectorIndexTarget,
) -> Result<(), RouterError> {
    let target = reject_anonymous(target)?;
    let key = VectorIndexKey::new(graph_id, index_id);
    let current = ROUTER_VECTOR_INDEXES
        .with_borrow(|map| map.get(&key))
        .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
    match current.target.map(|current| current.canister) {
        None => {}
        Some(current) if current == target.canister => return Ok(()),
        Some(current) => {
            return Err(RouterError::Conflict(format!(
                "vector index {index_id} target is immutable; already assigned to {current}"
            )));
        }
    }
    // One vector-index target per graph: a target differing from any *other*
    // def's already-set target is a misrouting hazard. Checked before the mutation (and after the
    // existence check above, so a missing def still reports `NotFound`).
    ensure_target_consistent(graph_id, index_id, target.canister)?;
    ROUTER_VECTOR_INDEXES.with_borrow_mut(|map| {
        let mut def = map.get(&key).expect("existence checked above");
        def.target = Some(target);
        def.activation_state = resolve_activation_state(true);
        map.insert(key, def);
    });
    Ok(())
}

/// Record the model image an index's vectors are embedded with (ADR 0155). The first ingestion
/// that names an image records it; a replay of the same image is a no-op, and a different image is
/// rejected: vectors from two images in one index would not be comparable with one query vector.
/// To move an index to a new image, create a new index and ingest into it.
pub(crate) fn record_vector_index_model_image(
    graph_id: GraphId,
    index_id: u32,
    image: [u8; 32],
) -> Result<(), RouterError> {
    let key = VectorIndexKey::new(graph_id, index_id);
    let mut def = ROUTER_VECTOR_INDEXES
        .with_borrow(|map| map.get(&key))
        .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
    match def.model_image {
        Some(current) if current == image => Ok(()),
        Some(current) => Err(RouterError::Conflict(format!(
            "vector index {index_id} holds vectors from model image {}, not {}; \
             create a new index for the new image",
            hex_sha(&current),
            hex_sha(&image)
        ))),
        None => {
            def.model_image = Some(image);
            ROUTER_VECTOR_INDEXES.with_borrow_mut(|map| {
                map.insert(key, def);
            });
            Ok(())
        }
    }
}

/// Replace the values `patch` sets in an index's search weights (`ALTER VECTOR INDEX`, ADR 0159),
/// record the tuning that chose them (`None` for a hand-written change), and return the weights
/// now stored. Searches read them per query, so nothing else changes.
pub(crate) fn patch_vector_index_search_weights(
    graph_id: GraphId,
    index_id: u32,
    patch: &SearchWeightsPatch,
    tuned: Option<SearchTuning>,
) -> Result<SearchWeights, RouterError> {
    let key = VectorIndexKey::new(graph_id, index_id);
    ROUTER_VECTOR_INDEXES.with_borrow_mut(|map| {
        let mut def = map
            .get(&key)
            .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
        def.search_weights = def.search_weights.patched(patch);
        def.tuned = tuned;
        let weights = def.search_weights;
        map.insert(key, def);
        Ok(weights)
    })
}

/// The distinct model images the vector indexes of every graph query with (ADR 0155): an image absent
/// from this list (across every graph) can be retired from the inference canister.
pub(crate) fn model_images_in_use() -> Vec<[u8; 32]> {
    let mut images: Vec<[u8; 32]> = ROUTER_VECTOR_INDEXES.with_borrow(|map| {
        map.iter()
            .filter_map(|entry| entry.value().model_image)
            .collect()
    });
    images.sort_unstable();
    images.dedup();
    images
}

/// Lower-case hex of a SHA-256, for error messages.
pub(crate) fn hex_sha(sha: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    sha.iter()
        .fold(String::with_capacity(64), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

/// Test-only override of the stored activation state. Production dispatch paths must never use
/// this helper; it exists so unit tests can exercise search logic without requiring a fully
/// vector-attached shard fleet and enabled global flag.
#[cfg(test)]
pub(crate) fn set_vector_index_activation_state_for_test(
    graph_id: GraphId,
    index_id: u32,
    state: VectorIndexActivationState,
) -> Result<(), RouterError> {
    let key = VectorIndexKey::new(graph_id, index_id);
    ROUTER_VECTOR_INDEXES.with_borrow_mut(|map| {
        let mut def = map
            .get(&key)
            .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
        def.activation_state = state;
        map.insert(key, def);
        Ok(())
    })
}

/// Reject a `requested` target that differs from any *other* definition's already-set target in the
/// graph (one vector-index target per graph). `exclude_index_id` skips the
/// definition being registered or assigned so an exact target replay remains idempotent.
fn ensure_target_consistent(
    graph_id: GraphId,
    exclude_index_id: u32,
    requested: Principal,
) -> Result<(), RouterError> {
    let conflict = ROUTER_VECTOR_INDEXES.with_borrow(|map| {
        let start = VectorIndexKey::new(graph_id, 0);
        map.range((Bound::Included(start), graph_upper(graph_id)))
            .filter_map(|entry| {
                let def = entry.value();
                (def.index_id != exclude_index_id)
                    .then_some(def.target)
                    .flatten()
            })
            .map(|t| t.canister)
            .find(|&existing| existing != requested)
    });
    match conflict {
        Some(existing) => Err(RouterError::Conflict(format!(
            "graph already targets vector canister {existing}; one vector-index target per graph"
        ))),
        None => Ok(()),
    }
}

/// The single vector-index target principal for a graph, derived from its definitions. `None` when
/// no definition has a target yet. With the one-target-per-graph invariant every targeted def shares
/// one principal, so this returns the first target found (defensively still consistent under the
/// invariant). Used by the readiness predicate to require each live shard be attached to *this*
/// target, not merely to some non-anonymous canister.
pub(crate) fn graph_single_target(graph_id: GraphId) -> Option<Principal> {
    ROUTER_VECTOR_INDEXES.with_borrow(|map| {
        let start = VectorIndexKey::new(graph_id, 0);
        map.range((Bound::Included(start), graph_upper(graph_id)))
            .find_map(|entry| entry.value().target.map(|t| t.canister))
    })
}

pub(crate) fn get_vector_index(graph_id: GraphId, index_id: u32) -> Option<VectorIndexDefRecord> {
    ROUTER_VECTOR_INDEXES.with_borrow(|map| map.get(&VectorIndexKey::new(graph_id, index_id)))
}

/// Resolve the single vector-index definition that derives from `embedding_name_id`, if any.
/// Registration enforces one vector index per embedding name per graph, so at most one record
/// matches.
pub(crate) fn get_vector_index_by_embedding_name_id(
    graph_id: GraphId,
    embedding_name_id: EmbeddingNameId,
) -> Option<VectorIndexDefRecord> {
    list_vector_indexes(graph_id)
        .into_iter()
        .find(|def| def.embedding_name_id == embedding_name_id)
}

/// Resolve one vector definition by its graph-scoped logical name. The catalog enforces uniqueness
/// at creation, so the bounded graph-local scan returns at most one record.
pub(crate) fn get_vector_index_by_name_id(
    graph_id: GraphId,
    index_name_id: IndexNameId,
) -> Option<VectorIndexDefRecord> {
    list_vector_indexes(graph_id)
        .into_iter()
        .find(|def| def.index_name_id == index_name_id)
}

/// Marks one definition `Dropping` and returns it with the new lifecycle. Idempotent.
pub(crate) fn mark_vector_index_dropping(
    graph_id: GraphId,
    index_id: u32,
) -> Result<VectorIndexDefRecord, RouterError> {
    let key = VectorIndexKey::new(graph_id, index_id);
    ROUTER_VECTOR_INDEXES.with_borrow_mut(|map| {
        let mut def = map
            .get(&key)
            .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
        def.lifecycle = VectorIndexLifecycle::Dropping;
        map.insert(key, def.clone());
        Ok(def)
    })
}

/// Whether any definition of the graph is being dropped.
pub(crate) fn graph_has_dropping_index(graph_id: GraphId) -> bool {
    list_vector_indexes(graph_id)
        .iter()
        .any(|def| def.lifecycle == VectorIndexLifecycle::Dropping)
}

/// Removes one vector definition row. The caller owns every precondition: a targetless drop
/// rejects while the definition is activation-gated active, and a targeted drop removes the row
/// only after the Vector canister retired the index or was deleted, so no dispatch or remote
/// state can be orphaned here. The interned logical name is shared catalog vocabulary and
/// survives, exactly like the TEXT lane (`index_name_catalog` owns no release API); removing
/// the definition row is what frees the name for reuse via
/// `ensure_vector_index_name_available`. Returns the removed record; `None` means the key was
/// already absent.
pub(crate) fn remove_vector_index(
    graph_id: GraphId,
    index_id: u32,
) -> Option<VectorIndexDefRecord> {
    ROUTER_VECTOR_INDEXES
        .with_borrow_mut(|map| map.remove(&VectorIndexKey::new(graph_id, index_id)))
}

/// Fail closed unless the dynamic per-graph vector dispatch gate is satisfied for `def`.
///
/// The gate is `global activation flag ON && every live shard of the graph vector-attached`. This
/// is the same check performed by the public `vector_search` surface and must precede any internal
/// Router → vector-canister forwarding (including empty-candidate early returns in GQL SEARCH).
pub(crate) fn assert_vector_search_dispatch_ready(
    graph_id: GraphId,
    store: &crate::facade::store::RouterStore,
    def: &VectorIndexDefRecord,
) -> Result<(), RouterError> {
    if def.lifecycle == VectorIndexLifecycle::Dropping {
        return Err(RouterError::Conflict(format!(
            "vector index {} is being dropped",
            def.index_id
        )));
    }
    let global_enabled =
        crate::facade::stable::vector_activation::vector_dispatch_globally_enabled();
    let dispatch_ready = store.graph_vector_dispatch_ready(graph_id);
    if let Some(reason) =
        activation_block_reason(def.activation_state, global_enabled, dispatch_ready)
    {
        return Err(RouterError::VectorDispatchActivationBlocked(reason));
    }
    Ok(())
}

/// Resolve the single dispatch target of a definition to its canister principal (target
/// model B). Rejects a missing definition, an unset target, and (defensively) an anonymous
/// principal.
///
/// **Inspect/admin-visible only in Slice 3.** The target is never pushed to graph shards (setter
/// deferral C), so this helper MUST NOT be consumed by graph execution, ephemeral catalog injection,
/// pending flush, the repair drain, or backfill until activation wiring + incarnation fencing lands.
/// Its only Slice 3 consumers are the Router admin/query surface and tests.
pub(crate) fn vector_index_target_for(
    graph_id: GraphId,
    index_id: u32,
) -> Result<Principal, RouterError> {
    let def = get_vector_index(graph_id, index_id)
        .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
    let target = def.target.ok_or_else(|| {
        RouterError::Conflict(format!("vector index {index_id} has no target set"))
    })?;
    Ok(reject_anonymous(target)?.canister)
}

pub(crate) fn list_vector_indexes(graph_id: GraphId) -> Vec<VectorIndexDefRecord> {
    ROUTER_VECTOR_INDEXES.with_borrow(|map| {
        let start = VectorIndexKey::new(graph_id, 0);
        map.range((Bound::Included(start), graph_upper(graph_id)))
            .map(|entry| entry.value())
            .collect()
    })
}

/// The public state of one definition (ADR 0056; shared by the L2 catalog query and the L3
/// activation-status query): `Dropping` while a drop is in progress, else the effective
/// activation state under the per-graph `dispatch_ready` gate.
pub(crate) fn definition_state_view(
    def: &VectorIndexDefRecord,
    dispatch_ready: bool,
) -> crate::types::VectorIndexActivationStateView {
    match def.lifecycle {
        VectorIndexLifecycle::Active => activation_state_view(effective_activation_state(
            def.activation_state,
            dispatch_ready,
        )),
        VectorIndexLifecycle::Dropping => crate::types::VectorIndexActivationStateView::Dropping,
    }
}

fn activation_state_view(
    state: VectorIndexActivationState,
) -> crate::types::VectorIndexActivationStateView {
    match state {
        VectorIndexActivationState::Registered => {
            crate::types::VectorIndexActivationStateView::Registered
        }
        VectorIndexActivationState::DispatchBlocked => {
            crate::types::VectorIndexActivationStateView::DispatchBlocked
        }
        VectorIndexActivationState::DispatchEnabled => {
            crate::types::VectorIndexActivationStateView::DispatchEnabled
        }
    }
}

/// Router view row for one derived vector-index definition (shared by the L2
/// catalog query and the L3 activation-status query).
pub(crate) fn vector_index_info(
    def: &VectorIndexDefRecord,
    dispatch_ready: bool,
) -> crate::types::VectorIndexInfo {
    crate::types::VectorIndexInfo {
        index_id: def.index_id,
        embedding_name_id: def.embedding_name_id.raw(),
        dims: def.dims,
        metric: def.metric,
        target: def.target.map(|t| t.canister),
        activation_state: definition_state_view(def, dispatch_ready),
        model_image: def.model_image,
        search_weights: def.search_weights,
        tuned: def.tuned.clone(),
    }
}

/// Build the ephemeral indexed-embedding catalog the Router stamps onto `ExecutePlanArgs` for a
/// graph, mirroring the Router's indexed-property catalog projection.
///
/// **This is the single fail-closed activation gate.** When `dispatch_ready` is `false` the catalog
/// is empty, so `vector_dispatch::spec_for` returns `None` and derived vector sync stays inert.
/// `dispatch_ready` must be the per-graph predicate (global activation flag ON **and** every live
/// shard vector-attached); the caller computes it via `RouterStore::graph_vector_dispatch_ready` so
/// this lower stable layer does not reach up into the shard registry. With one vector-index target
/// per graph, every targeted definition is exported when ready.
pub(crate) fn to_indexed_embedding_catalog(
    graph_id: GraphId,
    dispatch_ready: bool,
) -> IndexedEmbeddingCatalog {
    if !dispatch_ready {
        return IndexedEmbeddingCatalog {
            embeddings: Vec::new(),
        };
    }
    let embeddings = ROUTER_VECTOR_INDEXES.with_borrow(|map| {
        let start = VectorIndexKey::new(graph_id, 0);
        map.range((Bound::Included(start), graph_upper(graph_id)))
            .map(|entry| entry.value())
            .filter(|def| def.target.is_some() && def.lifecycle == VectorIndexLifecycle::Active)
            .map(|def| def.spec())
            .collect()
    });
    IndexedEmbeddingCatalog { embeddings }
}

pub(crate) fn purge_graph_vector_indexes(graph_id: GraphId) -> Result<(), RouterError> {
    if super::vector_ingest_outbox::has_pending() {
        return Err(RouterError::Conflict(
            "cannot purge vector-index definitions while direct vector-ingest work remains pending"
                .into(),
        ));
    }
    ROUTER_VECTOR_INDEXES.with_borrow_mut(|map| {
        let start = VectorIndexKey::new(graph_id, 0);
        let keys: Vec<_> = map
            .range((Bound::Included(start), graph_upper(graph_id)))
            .map(|entry| *entry.key())
            .collect();
        for key in keys {
            map.remove(&key);
        }
    });
    Ok(())
}

/// Exclusive upper bound of one graph's `VectorIndexKey` range. `graph_id` is the most-significant
/// key component, so `[(graph_id, 0), (graph_id + 1, 0))` covers exactly that graph. At
/// `GraphId::MAX` there is no `graph_id + 1`; the bound must be `Unbounded` — a saturating `+1`
/// would collapse to `(MAX, 0)` and silently drop the max graph's definitions.
fn graph_upper(graph_id: GraphId) -> Bound<VectorIndexKey> {
    match graph_id.raw().checked_add(1) {
        Some(next) => Bound::Excluded(VectorIndexKey::new(GraphId::from_raw(next), 0)),
        None => Bound::Unbounded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_index_name_id(graph: GraphId, index_id: u32) -> IndexNameId {
        super::super::index_name_catalog::intern_index_name(
            graph,
            &format!("test_vector_index_{index_id}"),
        )
        .expect("intern test vector index name")
    }

    fn test_embedding_name_id(graph: GraphId, index_id: u32) -> EmbeddingNameId {
        super::super::embedding_name_catalog::intern_embedding_name(
            graph,
            &format!("test_embedding_field_{index_id}"),
        )
        .expect("intern test embedding field name")
    }

    fn sample_def(graph: GraphId, index_id: u32, target: Option<VectorIndexTarget>) -> bool {
        // Distinct embedding-name id per index so the one-index-per-embedding-name invariant does
        // not collapse unrelated test definitions in the same graph.
        register_vector_index(
            graph,
            VectorIndexDefinition {
                index_id,
                index_name_id: test_index_name_id(graph, index_id),
                embedding_name_id: test_embedding_name_id(graph, index_id),
                labels: vec![VertexLabelId::from_raw(1)],
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::L2Squared,
                encoding: VectorEncoding::F32,
                dims: 16,
                model: None,
                target,
                search_weights: SearchWeights::default(),
                late: None,
                source: None,
            },
            false,
        )
        .expect("register vector index")
    }

    #[test]
    fn the_first_model_image_sticks_and_a_different_one_is_refused() {
        let graph = GraphId::from_raw(915_501);
        sample_def(graph, 1, None);
        sample_def(graph, 2, None);
        assert_eq!(get_vector_index(graph, 1).unwrap().model_image, None);

        record_vector_index_model_image(graph, 1, [5; 32]).unwrap();
        record_vector_index_model_image(graph, 1, [5; 32]).unwrap();
        assert_eq!(
            get_vector_index(graph, 1).unwrap().model_image,
            Some([5; 32])
        );
        let err = record_vector_index_model_image(graph, 1, [6; 32]).unwrap_err();
        assert!(matches!(err, RouterError::Conflict(message) if message.contains("new index")));

        record_vector_index_model_image(graph, 2, [6; 32]).unwrap();
        let in_use = model_images_in_use();
        assert!(in_use.contains(&[5; 32]) && in_use.contains(&[6; 32]));
        assert!(matches!(
            record_vector_index_model_image(graph, 9, [5; 32]),
            Err(RouterError::NotFound(_))
        ));
    }

    fn pending_intent(
        graph: GraphId,
        index_id: u32,
        vector_target: Principal,
        mutation_id: u64,
        shard_id: u32,
    ) -> super::super::vector_ingest_outbox::VectorIngestOutboxState {
        let definition = get_vector_index(graph, index_id).expect("vector definition");
        let dims = definition.dims;
        super::super::vector_ingest_outbox::intent_for_test(
            super::super::vector_ingest_outbox::NewVectorIngestIntent {
                graph_id: graph,
                graph_target: Principal::from_slice(&[8; 29]),
                vector_target,
                shard_id: gleaph_graph_kernel::federation::ShardId::new(shard_id),
                local_vertex_id: gleaph_graph_kernel::federation::LocalVertexId::from(1u32),
                spec: IndexedEmbeddingSpec {
                    embedding_name_id: definition.embedding_name_id.raw(),
                    index_id: definition.index_id,
                    kind: definition.kind,
                    metric: definition.metric,
                    encoding: definition.encoding,
                    dims,
                    labels: definition.labels,
                    late: None,
                },
                bytes: vec![0; usize::from(dims) * 4],
                late_bytes: Vec::new(),
            },
            mutation_id,
            super::super::vector_ingest_outbox::VectorIngestIntentPhase::AwaitingVector,
        )
    }

    #[test]
    fn key_storable_roundtrip() {
        let key = VectorIndexKey::new(GraphId::from_raw(7), 42);
        assert_eq!(
            VectorIndexKey::from_bytes(Cow::Owned(key.into_bytes())),
            key
        );
    }

    #[test]
    fn registration_advances_the_allocator_past_its_id() {
        let graph = GraphId::from_raw(920_900);
        let cursor = ROUTER_NEXT_VECTOR_INDEX_ID.with_borrow(|cell| *cell.get());
        let explicit = cursor + 3;
        assert!(sample_def(graph, explicit, None));

        let allocated = allocate_vector_index_id().expect("allocate after an explicit id");
        assert_eq!(allocated, explicit + 1);
        assert_eq!(
            allocate_vector_index_id().expect("allocate again"),
            allocated + 1
        );
    }

    #[test]
    fn record_storable_roundtrip() {
        let record = VectorIndexDefRecord {
            index_id: 9,
            index_name_id: IndexNameId::from_raw(4),
            embedding_name_id: EmbeddingNameId::from_raw(3),
            labels: vec![VertexLabelId::from_raw(1), VertexLabelId::from_raw(2)],
            kind: VectorIndexKind::IvfFlat,
            metric: VectorMetric::L2Squared,
            encoding: VectorEncoding::F32,
            dims: 8,
            model: None,
            model_image: Some([7; 32]),
            target: Some(VectorIndexTarget {
                canister: Principal::management_canister(),
            }),
            activation_state: VectorIndexActivationState::DispatchBlocked,
            lifecycle: VectorIndexLifecycle::Dropping,
            search_weights: SearchWeights::default(),
            tuned: Some(SearchTuning {
                note: gleaph_graph_kernel::search_weights::TuningNote::new(100, "mrr@10")
                    .expect("a note"),
                at_ns: 5,
                model_image: Some([7; 32]),
            }),
            late: None,
            source: Some("body".into()),
        };
        assert_eq!(
            VectorIndexDefRecord::from_bytes(Cow::Owned(record.clone().into_bytes())),
            record
        );
    }

    #[test]
    fn registration_rejects_unmapped_embedding_name_without_inserting() {
        let graph = GraphId::from_raw(920_901);
        let err = register_vector_index(
            graph,
            VectorIndexDefinition {
                index_id: 1,
                index_name_id: test_index_name_id(graph, 1),
                embedding_name_id: EmbeddingNameId::from_raw(777),
                labels: vec![VertexLabelId::from_raw(1)],
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::L2Squared,
                encoding: VectorEncoding::F32,
                dims: 16,
                model: None,
                target: None,
                search_weights: SearchWeights::default(),
                late: None,
                source: None,
            },
            false,
        )
        .expect_err("unmapped embedding field id must fail closed");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
        assert!(get_vector_index(graph, 1).is_none());
    }

    #[test]
    fn registration_without_target_is_registered() {
        let graph = GraphId::from_raw(920_001);
        assert!(sample_def(graph, 1, None));
        let def = get_vector_index(graph, 1).expect("def");
        assert_eq!(def.activation_state, VectorIndexActivationState::Registered);
        assert!(def.target.is_none());
    }

    #[test]
    fn i8_encoding_registers_and_reads_back() {
        // The Router catalog records the stored encoding (I8) so the vector canister's lazy
        // `ensure_def_for_upsert` can create a matching def from the op's encoding.
        let graph = GraphId::from_raw(920_300);
        register_vector_index(
            graph,
            VectorIndexDefinition {
                index_id: 3,
                index_name_id: test_index_name_id(graph, 3),
                embedding_name_id: test_embedding_name_id(graph, 3),
                labels: vec![VertexLabelId::from_raw(1)],
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::L2Squared,
                encoding: VectorEncoding::I8,
                dims: 16,
                model: None,
                target: None,
                search_weights: SearchWeights::default(),
                late: None,
                source: None,
            },
            false,
        )
        .expect("register i8");
        let def = get_vector_index(graph, 3).expect("def");
        assert_eq!(def.encoding, VectorEncoding::I8);
        assert_eq!(def.dims, 16);
    }

    #[test]
    fn registration_with_target_is_dispatch_blocked_until_ready() {
        let graph = GraphId::from_raw(920_002);
        let target = VectorIndexTarget {
            canister: Principal::management_canister(),
        };
        assert!(sample_def(graph, 1, Some(target)));
        let def = get_vector_index(graph, 1).expect("def");
        assert_eq!(
            def.activation_state,
            VectorIndexActivationState::DispatchBlocked,
            "a targeted def stores DispatchBlocked; DispatchEnabled is computed dynamically"
        );
        assert_eq!(
            effective_activation_state(def.activation_state, false),
            VectorIndexActivationState::DispatchBlocked
        );
        assert_eq!(
            effective_activation_state(def.activation_state, true),
            VectorIndexActivationState::DispatchEnabled
        );
    }

    #[test]
    fn target_assignment_sets_unset_target() {
        let graph = GraphId::from_raw(920_003);
        assert!(sample_def(graph, 1, None));
        let target = VectorIndexTarget {
            canister: Principal::management_canister(),
        };
        set_vector_index_target(graph, 1, target).expect("set target");
        let def = get_vector_index(graph, 1).expect("def");
        assert_eq!(
            def.activation_state,
            VectorIndexActivationState::DispatchBlocked
        );
        assert_eq!(def.target, Some(target));
    }

    #[test]
    fn target_assignment_same_target_is_idempotent() {
        let graph = GraphId::from_raw(920_005);
        let target = VectorIndexTarget {
            canister: Principal::from_slice(&[5u8; 29]),
        };
        assert!(sample_def(graph, 1, Some(target)));
        let before = get_vector_index(graph, 1).expect("definition before replay");

        set_vector_index_target(graph, 1, target).expect("same target replay");

        assert_eq!(
            get_vector_index(graph, 1).expect("definition after replay"),
            before,
            "an exact target replay must preserve the complete catalog row"
        );
    }

    #[test]
    fn target_assignment_different_target_rejects_without_mutation() {
        let _guard = super::super::vector_ingest_outbox::test_lock();
        let graph = GraphId::from_raw(920_006);
        let current_target = VectorIndexTarget {
            canister: Principal::from_slice(&[5u8; 29]),
        };
        let replacement_target = VectorIndexTarget {
            canister: Principal::from_slice(&[6u8; 29]),
        };
        assert!(sample_def(graph, 1, Some(current_target)));
        let before = get_vector_index(graph, 1).expect("definition before conflict");

        let intent = pending_intent(graph, 1, current_target.canister, 1, 1);
        super::super::vector_ingest_outbox::insert_intents_for_test(&[intent])
            .expect("append pending ingestion");
        let pending_before = super::super::vector_ingest_outbox::scan(None, 16).0;

        let error = set_vector_index_target(graph, 1, replacement_target)
            .expect_err("a different target must be rejected");
        assert_eq!(
            error,
            RouterError::Conflict(format!(
                "vector index 1 target is immutable; already assigned to {}",
                current_target.canister
            ))
        );
        assert_eq!(
            get_vector_index(graph, 1).expect("definition remains after rejected assignment"),
            before,
            "a rejected target assignment must preserve the complete catalog row"
        );
        assert_eq!(
            super::super::vector_ingest_outbox::scan(None, 16).0,
            pending_before,
            "a rejected target assignment must preserve pending outbox state"
        );
        super::super::ROUTER_VECTOR_INGEST_OUTBOX
            .with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
    }

    #[test]
    fn anonymous_target_is_rejected() {
        let graph = GraphId::from_raw(920_004);
        let anon = Some(VectorIndexTarget {
            canister: Principal::anonymous(),
        });
        assert!(matches!(
            register_vector_index(
                graph,
                VectorIndexDefinition {
                    index_id: 1,
                    index_name_id: test_index_name_id(graph, 1),
                    embedding_name_id: test_embedding_name_id(graph, 1),
                    labels: vec![VertexLabelId::from_raw(1)],
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    model: None,
                    target: anon,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
                false
            ),
            Err(RouterError::InvalidArgument(_))
        ));
        assert!(
            get_vector_index(graph, 1).is_none(),
            "rejected def must not persist"
        );

        assert!(sample_def(graph, 1, None));
        assert!(matches!(
            set_vector_index_target(
                graph,
                1,
                VectorIndexTarget {
                    canister: Principal::anonymous()
                }
            ),
            Err(RouterError::InvalidArgument(_))
        ));
    }

    #[test]
    fn preflight_validates_without_mutating_state() {
        let graph = GraphId::from_raw(920_030);
        let anon = VectorIndexTarget {
            canister: Principal::anonymous(),
        };
        // Anonymous target is rejected and nothing is inserted.
        assert!(matches!(
            preflight_register(graph, 1, Some(anon), false),
            Err(RouterError::InvalidArgument(_))
        ));
        // A fresh def proceeds; preflight itself must not insert it.
        assert_eq!(
            preflight_register(graph, 1, None, false).expect("preflight"),
            RegisterPreflight::Proceed
        );
        assert!(
            get_vector_index(graph, 1).is_none(),
            "preflight must not mutate the catalog"
        );

        // After a real registration, conflict vs. if-not-exists no-op are distinguished.
        assert!(sample_def(graph, 1, None));
        assert!(matches!(
            preflight_register(graph, 1, None, false),
            Err(RouterError::Conflict(_))
        ));
        assert_eq!(
            preflight_register(graph, 1, None, true).expect("preflight if-not-exists"),
            RegisterPreflight::AlreadyExists
        );
    }

    #[test]
    fn duplicate_registration_conflicts_unless_if_not_exists() {
        let graph = GraphId::from_raw(920_005);
        assert!(sample_def(graph, 1, None));
        assert!(matches!(
            register_vector_index(
                graph,
                VectorIndexDefinition {
                    index_id: 1,
                    index_name_id: test_index_name_id(graph, 1),
                    embedding_name_id: test_embedding_name_id(graph, 1),
                    labels: vec![VertexLabelId::from_raw(1)],
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    model: None,
                    target: None,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
                false
            ),
            Err(RouterError::Conflict(_))
        ));
        // Idempotent replay with IF NOT EXISTS reports "not newly created".
        assert!(
            !register_vector_index(
                graph,
                VectorIndexDefinition {
                    index_id: 1,
                    index_name_id: test_index_name_id(graph, 1),
                    embedding_name_id: test_embedding_name_id(graph, 1),
                    labels: vec![VertexLabelId::from_raw(1)],
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    model: None,
                    target: None,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
                true
            )
            .expect("if-not-exists replay")
        );
    }

    #[test]
    fn second_index_on_same_embedding_name_conflicts() {
        let graph = GraphId::from_raw(920_040);
        assert!(
            register_vector_index(
                graph,
                VectorIndexDefinition {
                    index_id: 1,
                    index_name_id: test_index_name_id(graph, 1),
                    embedding_name_id: test_embedding_name_id(graph, 5),
                    labels: vec![VertexLabelId::from_raw(1)],
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    model: None,
                    target: None,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
                false
            )
            .expect("first index")
        );
        // A different index_id but the SAME embedding name must be rejected.
        assert!(matches!(
            register_vector_index(
                graph,
                VectorIndexDefinition {
                    index_id: 2,
                    index_name_id: test_index_name_id(graph, 2),
                    embedding_name_id: test_embedding_name_id(graph, 5),
                    labels: vec![VertexLabelId::from_raw(1)],
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    model: None,
                    target: None,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
                false
            ),
            Err(RouterError::Conflict(_))
        ));
        // A different graph with the same name id is fine (graph-scoped).
        let other = GraphId::from_raw(920_041);
        assert!(
            register_vector_index(
                other,
                VectorIndexDefinition {
                    index_id: 2,
                    index_name_id: test_index_name_id(other, 2),
                    embedding_name_id: test_embedding_name_id(other, 5),
                    labels: vec![VertexLabelId::from_raw(1)],
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    model: None,
                    target: None,
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
                false
            )
            .expect("other graph same name id")
        );
    }

    #[test]
    fn list_and_purge_are_graph_scoped() {
        let graph = GraphId::from_raw(920_006);
        let other = GraphId::from_raw(920_007);
        assert!(sample_def(graph, 1, None));
        assert!(sample_def(graph, 2, None));
        assert!(sample_def(other, 1, None));

        let listed = list_vector_indexes(graph);
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|d| d.index_id == 1));
        assert!(listed.iter().any(|d| d.index_id == 2));

        purge_graph_vector_indexes(graph).expect("purge vector indexes");
        assert!(list_vector_indexes(graph).is_empty());
        // A different graph is untouched.
        assert_eq!(list_vector_indexes(other).len(), 1);
    }

    #[test]
    fn purge_rejects_pending_direct_vector_work_before_catalog_mutation() {
        let _guard = super::super::vector_ingest_outbox::test_lock();
        let graph = GraphId::from_raw(920_008);
        assert!(sample_def(graph, 1, None));
        let before = list_vector_indexes(graph);
        let intent = pending_intent(graph, 1, Principal::from_slice(&[9; 29]), 1, 0);
        super::super::vector_ingest_outbox::insert_intents_for_test(&[intent])
            .expect("pending vector work");

        let err = purge_graph_vector_indexes(graph)
            .expect_err("pending vector work must block catalog purge");
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        assert_eq!(list_vector_indexes(graph), before);
        super::super::ROUTER_VECTOR_INGEST_OUTBOX
            .with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
    }

    #[test]
    fn production_embedding_catalog_gated_on_dispatch_ready() {
        let graph = GraphId::from_raw(920_020);
        assert!(sample_def(
            graph,
            1,
            Some(VectorIndexTarget {
                canister: Principal::management_canister(),
            })
        ));
        // Fail-closed: not ready ⇒ empty catalog, so derived vector sync stays inert.
        assert!(
            to_indexed_embedding_catalog(graph, false).is_empty(),
            "fail-closed: no specs exported while dispatch is not ready"
        );
        // Ready ⇒ the targeted definition is exported with its creation-fixed label set.
        let catalog = to_indexed_embedding_catalog(graph, true);
        assert_eq!(catalog.embeddings.len(), 1);
        assert_eq!(catalog.embeddings[0].index_id, 1);
        assert_eq!(
            catalog.embeddings[0].labels,
            vec![VertexLabelId::from_raw(1)],
            "the spec carries the def's creation-fixed label set"
        );
    }

    #[test]
    fn activation_block_reason_reflects_dynamic_gate() {
        // No target ⇒ never blocked.
        assert_eq!(
            activation_block_reason(VectorIndexActivationState::Registered, true, true),
            None
        );
        // Targeted + ready ⇒ not blocked.
        assert_eq!(
            activation_block_reason(VectorIndexActivationState::DispatchBlocked, true, true),
            None
        );
        // Targeted + global flag off ⇒ blocked on activation.
        assert_eq!(
            activation_block_reason(VectorIndexActivationState::DispatchBlocked, false, false),
            Some(VectorActivationBlockReason::DispatchNotActivated)
        );
        // Targeted + global flag on but shards not attached ⇒ blocked on attach.
        assert_eq!(
            activation_block_reason(VectorIndexActivationState::DispatchBlocked, true, false),
            Some(VectorActivationBlockReason::ShardsNotVectorAttached)
        );
    }

    #[test]
    fn target_resolution_returns_the_single_canister() {
        let graph = GraphId::from_raw(920_010);
        let canister = Principal::management_canister();
        assert!(sample_def(graph, 1, Some(VectorIndexTarget { canister })));
        assert_eq!(
            vector_index_target_for(graph, 1).expect("resolve"),
            canister
        );
    }

    #[test]
    fn target_resolution_rejects_missing_def_and_unset_target() {
        let graph = GraphId::from_raw(920_011);
        assert!(matches!(
            vector_index_target_for(graph, 99),
            Err(RouterError::NotFound(_))
        ));
        assert!(sample_def(graph, 1, None));
        assert!(matches!(
            vector_index_target_for(graph, 1),
            Err(RouterError::Conflict(_))
        ));
    }

    #[test]
    fn second_index_with_different_target_conflicts() {
        let graph = GraphId::from_raw(920_050);
        let target_a = VectorIndexTarget {
            canister: Principal::management_canister(),
        };
        let target_b = VectorIndexTarget {
            canister: Principal::from_slice(&[4u8; 29]),
        };
        // index 1 -> A (distinct embedding name via sample_def).
        assert!(sample_def(graph, 1, Some(target_a)));
        // A different index pointing at a *different* canister must be rejected (one target/graph).
        assert!(matches!(
            register_vector_index(
                graph,
                VectorIndexDefinition {
                    index_id: 2,
                    index_name_id: test_index_name_id(graph, 2),
                    embedding_name_id: test_embedding_name_id(graph, 2),
                    labels: vec![VertexLabelId::from_raw(1)],
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    model: None,
                    target: Some(target_b),
                    search_weights: SearchWeights::default(),
                    late: None,
                    source: None,
                },
                false
            ),
            Err(RouterError::Conflict(_))
        ));
        assert!(
            get_vector_index(graph, 2).is_none(),
            "a target-conflicting registration must not persist"
        );
        // The same target is allowed; the graph keeps a single resolved target.
        assert!(sample_def(graph, 2, Some(target_a)));
        assert_eq!(graph_single_target(graph), Some(target_a.canister));
    }

    #[test]
    fn set_target_to_different_principal_conflicts() {
        let graph = GraphId::from_raw(920_051);
        let target_a = VectorIndexTarget {
            canister: Principal::management_canister(),
        };
        let target_b = VectorIndexTarget {
            canister: Principal::from_slice(&[4u8; 29]),
        };
        assert!(sample_def(graph, 1, Some(target_a)));
        assert!(sample_def(graph, 2, None));
        // Retargeting index 2 to a different canister than index 1's target is rejected.
        assert!(matches!(
            set_vector_index_target(graph, 2, target_b),
            Err(RouterError::Conflict(_))
        ));
        // Re-setting index 1 to its own existing target is a no-op (excluded from the scan).
        set_vector_index_target(graph, 1, target_a).expect("idempotent re-set");
        // Setting index 2 to the shared target succeeds.
        set_vector_index_target(graph, 2, target_a).expect("shared target");
        assert_eq!(graph_single_target(graph), Some(target_a.canister));
    }

    #[test]
    fn range_scans_cover_the_max_graph_id() {
        let graph = GraphId::from_raw(u32::MAX);
        assert!(sample_def(graph, 1, None));
        assert!(sample_def(graph, 2, None));
        assert_eq!(list_vector_indexes(graph).len(), 2);
        purge_graph_vector_indexes(graph).expect("purge vector indexes");
        assert!(list_vector_indexes(graph).is_empty());
    }
}
