use candid::{CandidType, Decode, Encode, Principal};
use gleaph_graph_kernel::federation::ShardId;
use ic_stable_structures::{
    Memory, StableCell,
    storable::{Bound, Storable},
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt;

/// Maximum UTF-8 byte length persisted for [`GraphMetadataV1::logical_graph_name`].
pub const MAX_LOGICAL_GRAPH_NAME_BYTES: usize = 256;

pub struct StableGraphMetadata<M: Memory>(StableCell<GraphMetadata, M>);

impl<M: Memory> StableGraphMetadata<M> {
    pub fn new(memory: M) -> Self {
        Self(StableCell::new(memory, GraphMetadata::default()))
    }

    pub fn init(memory: M, metadata: GraphMetadata) -> StableGraphMetadata<M> {
        Self(StableCell::init(memory, metadata))
    }

    pub fn get(&self) -> &GraphMetadata {
        self.0.get()
    }

    pub fn set(&mut self, metadata: GraphMetadata) -> Result<(), GraphMetadataError> {
        metadata.validate_for_store()?;
        self.0.set(metadata);
        Ok(())
    }
}

#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
/// Where this shard sits in a federation: its router, its shard id and its derived-index targets.
pub struct FederationRouting {
    /// Router canister trusted to drive this shard; never the anonymous principal.
    pub router_canister: Principal,
    /// This shard's id in the router's shard registry.
    pub shard_id: ShardId,
    /// The shard's property-index target. `Principal::anonymous()` is the indexless sentinel
    /// (ADR 0054): the shard runs without an index canister until the Router retrofits an attach,
    /// mirroring the Router shard registry's indexless representation.
    pub index_canister: Principal,
    /// Derived vector canister. `None` on shards with no vector index attached;
    /// the Router owns target selection (no `VectorSyncSpec` is persisted here). When `Some`, it
    /// must not be the anonymous principal.
    #[serde(default)]
    pub vector_canister: Option<Principal>,
    /// Derived text targets, one per TEXT definition the Router attached to or retired on this
    /// shard. An attached entry is the TEXT attach handshake (`admin_set_text_canister`) target
    /// for one (label, property) definition, so the DML and maintenance flushes deliver each
    /// index's pending document log to its own canister; a retired entry
    /// (`admin_retire_text_target`) discards that log. No attached canister may be anonymous.
    #[serde(default)]
    pub text_targets: Vec<TextTargetEntry>,
}

/// One TEXT index target: which (label, property) definition it describes, and where that
/// definition's document log goes.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TextTargetEntry {
    /// Creation-fixed indexed label.
    pub label_id: u16,
    /// Indexed vertex property.
    pub property_id: u32,
    pub target: TextTarget,
}

/// Where one TEXT definition's pending document rows go.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextTarget {
    /// The Router attached this shard to the canister that owns the index's postings.
    Attached(Principal),
    /// The Router dropped the definition (ADR 0138): its canister is being
    /// deleted, so pending rows are discarded instead of delivered. Re-attaching the same
    /// (label, property) replaces this entry.
    Retired,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Why graph metadata was rejected before it was stored.
pub enum GraphMetadataError {
    /// The logical graph name is longer than the stored limit; carries the reason text.
    InvalidLogicalGraphName(String),
    /// The federation-routing `router_canister` (or the derived `vector_canister`) was the
    /// anonymous principal, which can never be a trusted federation identity. An anonymous
    /// `index_canister` is legal: it is the indexless sentinel (ADR 0054).
    AnonymousFederationPrincipal(&'static str),
    /// A federation-routing mutation (e.g. setting the derived vector-index target)
    /// was attempted on a graph that has no federation routing configured.
    MissingFederationRouting,
}

impl fmt::Display for GraphMetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GraphMetadataError::InvalidLogicalGraphName(error) => write!(f, "{error}"),
            GraphMetadataError::AnonymousFederationPrincipal(field) => write!(
                f,
                "federation routing {field} must not be the anonymous principal"
            ),
            GraphMetadataError::MissingFederationRouting => write!(
                f,
                "graph has no federation routing; cannot set a derived-index or vector target"
            ),
        }
    }
}

impl std::error::Error for GraphMetadataError {}

/// Bootstrap payload layout revision 1 (logical graph label + optional index routing).
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct GraphMetadataV1 {
    logical_graph_name: Option<String>,
    federation_routing: Option<FederationRouting>,
}

impl GraphMetadataV1 {
    pub(crate) fn validate_for_store(&self) -> Result<(), GraphMetadataError> {
        if let Some(name) = &self.logical_graph_name {
            GraphMetadataV1::validate_name(name)?;
        }
        if let Some(routing) = &self.federation_routing {
            if routing.router_canister == Principal::anonymous() {
                return Err(GraphMetadataError::AnonymousFederationPrincipal(
                    "router_canister",
                ));
            }
            // An anonymous `index_canister` is the indexless sentinel (ADR 0054) and is stored
            // verbatim; index reads on such a shard have no target until the Router attaches one.
            if routing.vector_canister == Some(Principal::anonymous()) {
                return Err(GraphMetadataError::AnonymousFederationPrincipal(
                    "vector_canister",
                ));
            }
            if routing
                .text_targets
                .iter()
                .any(|entry| entry.target == TextTarget::Attached(Principal::anonymous()))
            {
                return Err(GraphMetadataError::AnonymousFederationPrincipal(
                    "text_targets",
                ));
            }
        }
        Ok(())
    }

    pub fn validate_name(name: &str) -> Result<(), GraphMetadataError> {
        if name.len() > MAX_LOGICAL_GRAPH_NAME_BYTES {
            return Err(GraphMetadataError::InvalidLogicalGraphName(format!(
                "logical_graph_name exceeds {MAX_LOGICAL_GRAPH_NAME_BYTES} UTF-8 bytes"
            )));
        }
        Ok(())
    }
}

/// Versioned graph metadata for stable storage and upgrade-safe evolution.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug)]
pub enum GraphMetadata {
    /// Layout revision 1.
    V1(GraphMetadataV1),
}

impl GraphMetadata {
    /// Check the metadata before it is written to stable memory.
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::InvalidLogicalGraphName`] when the name is too long, and
    /// [`GraphMetadataError::AnonymousFederationPrincipal`] when the router, vector or an attached
    /// text target is the anonymous principal.
    pub fn validate_for_store(&self) -> Result<(), GraphMetadataError> {
        match self {
            GraphMetadata::V1(v) => v.validate_for_store(),
        }
    }

    /// Check a logical graph name against the stored length limit.
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::InvalidLogicalGraphName`] when `name` exceeds
    /// `MAX_LOGICAL_GRAPH_NAME_BYTES` UTF-8 bytes.
    pub fn validate_name(name: &str) -> Result<(), GraphMetadataError> {
        GraphMetadataV1::validate_name(name)
    }

    /// Human-facing graph name, or `None` when none was set.
    #[must_use]
    pub fn logical_graph_name(&self) -> Option<String> {
        match self {
            GraphMetadata::V1(v) => v.logical_graph_name.clone(),
        }
    }

    /// Replace the logical graph name without validating it; `None` clears it.
    pub fn set_logical_graph_name(&mut self, name: Option<String>) {
        match self {
            GraphMetadata::V1(v) => v.logical_graph_name = name,
        }
    }

    /// Federation routing, or `None` on a standalone graph.
    #[must_use]
    pub fn federation_routing(&self) -> Option<FederationRouting> {
        match self {
            GraphMetadata::V1(v) => v.federation_routing.clone(),
        }
    }

    /// Replace the federation routing without validating it; `None` makes the graph standalone.
    pub fn set_federation_routing(&mut self, federation_routing: Option<FederationRouting>) {
        match self {
            GraphMetadata::V1(v) => v.federation_routing = federation_routing,
        }
    }

    /// Whether federation routing is set.
    #[must_use]
    pub fn federation_configured(&self) -> bool {
        match self {
            GraphMetadata::V1(v) => v.federation_routing.is_some(),
        }
    }
}

impl Default for GraphMetadata {
    fn default() -> Self {
        Self::V1(GraphMetadataV1::default())
    }
}

impl Storable for GraphMetadata {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("failed to encode StoredMetadata"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("failed to encode StoredMetadata")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), GraphMetadata).expect("failed to decode StoredMetadata")
    }

    const BOUND: Bound = Bound::Unbounded;
}

#[cfg(test)]
mod tests {
    use super::*;
    use candid::Principal;

    #[test]
    fn validate_name_rejects_oversized_utf8() {
        let name = "x".repeat(MAX_LOGICAL_GRAPH_NAME_BYTES + 1);
        let err = GraphMetadata::validate_name(&name).unwrap_err();
        assert!(matches!(
            err,
            GraphMetadataError::InvalidLogicalGraphName(_)
        ));
    }

    #[test]
    fn validate_name_accepts_max_length() {
        let name = "x".repeat(MAX_LOGICAL_GRAPH_NAME_BYTES);
        GraphMetadata::validate_name(&name).expect("max length name should be valid");
    }

    #[test]
    fn validate_rejects_anonymous_router_canister() {
        let mut metadata = GraphMetadata::default();
        metadata.set_federation_routing(Some(FederationRouting {
            router_canister: Principal::anonymous(),
            shard_id: ShardId::new(0),
            index_canister: Principal::from_slice(&[3; 29]),
            vector_canister: None,
            text_targets: Vec::new(),
        }));
        assert_eq!(
            metadata.validate_for_store(),
            Err(GraphMetadataError::AnonymousFederationPrincipal(
                "router_canister"
            ))
        );
    }

    #[test]
    fn validate_accepts_anonymous_index_canister_as_indexless_sentinel() {
        let mut metadata = GraphMetadata::default();
        metadata.set_federation_routing(Some(FederationRouting {
            router_canister: Principal::management_canister(),
            shard_id: ShardId::new(0),
            // ADR 0054: an indexless shard stores the anonymous index sentinel.
            index_canister: Principal::anonymous(),
            vector_canister: None,
            text_targets: Vec::new(),
        }));
        metadata
            .validate_for_store()
            .expect("anonymous index_canister is the legal indexless sentinel");
    }

    #[test]
    fn validate_rejects_anonymous_vector_canister() {
        let mut metadata = GraphMetadata::default();
        metadata.set_federation_routing(Some(FederationRouting {
            router_canister: Principal::management_canister(),
            shard_id: ShardId::new(0),
            index_canister: Principal::from_slice(&[3; 29]),
            vector_canister: Some(Principal::anonymous()),
            text_targets: Vec::new(),
        }));
        assert_eq!(
            metadata.validate_for_store(),
            Err(GraphMetadataError::AnonymousFederationPrincipal(
                "vector_canister"
            ))
        );
    }

    #[test]
    fn validate_rejects_anonymous_text_target() {
        let mut metadata = GraphMetadata::default();
        metadata.set_federation_routing(Some(FederationRouting {
            router_canister: Principal::management_canister(),
            shard_id: ShardId::new(0),
            index_canister: Principal::from_slice(&[3; 29]),
            vector_canister: None,
            text_targets: vec![TextTargetEntry {
                label_id: 1,
                property_id: 2,
                target: TextTarget::Attached(Principal::anonymous()),
            }],
        }));
        assert_eq!(
            metadata.validate_for_store(),
            Err(GraphMetadataError::AnonymousFederationPrincipal(
                "text_targets"
            ))
        );
    }

    #[test]
    fn store_set_rejects_anonymous_routing_and_leaves_state_unchanged() {
        use ic_stable_structures::DefaultMemoryImpl;
        let mut cell = StableGraphMetadata::new(DefaultMemoryImpl::default());
        assert!(cell.get().federation_routing().is_none());

        let mut metadata = GraphMetadata::default();
        metadata.set_federation_routing(Some(FederationRouting {
            router_canister: Principal::anonymous(),
            shard_id: ShardId::new(0),
            index_canister: Principal::from_slice(&[3; 29]),
            vector_canister: None,
            text_targets: Vec::new(),
        }));
        let err = cell
            .set(metadata)
            .expect_err("anonymous router must be rejected at the persistence boundary");
        assert_eq!(
            err,
            GraphMetadataError::AnonymousFederationPrincipal("router_canister")
        );
        assert!(
            cell.get().federation_routing().is_none(),
            "rejected routing must not be persisted"
        );
    }

    #[test]
    fn metadata_round_trip_storable_encoding() {
        let mut metadata = GraphMetadata::default();
        metadata.set_logical_graph_name(Some("gleaph-test".into()));
        metadata.set_federation_routing(Some(FederationRouting {
            router_canister: Principal::management_canister(),
            shard_id: ShardId::new(0),
            index_canister: Principal::from_slice(&[3; 29]),
            vector_canister: None,
            text_targets: Vec::new(),
        }));
        metadata.validate_for_store().expect("valid metadata");

        let bytes = metadata.to_bytes();
        let decoded = GraphMetadata::from_bytes(bytes);
        assert_eq!(decoded.logical_graph_name(), Some("gleaph-test".into()));
        assert!(decoded.federation_configured());
        assert_eq!(
            decoded.federation_routing().unwrap().shard_id,
            ShardId::new(0)
        );
    }
}
