//! `GraphStore` `metadata` implementation.

use super::super::stable::METADATA;
use super::super::stable::metadata::{TextTarget, TextTargetEntry};
use super::super::{FederationRouting, GraphMetadata, GraphMetadataError};

use super::GraphStore;
use candid::Principal;

impl GraphStore {
    /// Handle to this canister's graph store; all state lives in stable memory, so handles are
    /// free to create and interchangeable.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Replace the stored graph metadata after validating it.
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::InvalidLogicalGraphName`] when the name is too long, and
    /// [`GraphMetadataError::AnonymousFederationPrincipal`] when the router, vector or an attached
    /// text target is the anonymous principal. Nothing is stored on error.
    pub fn set_metadata(&self, metadata: GraphMetadata) -> Result<(), GraphMetadataError> {
        METADATA.with_borrow_mut(|m| m.set(metadata))
    }

    /// Stored logical graph name, or `None` when none was set.
    #[must_use]
    pub fn logical_graph_name(&self) -> Option<String> {
        METADATA.with_borrow(|m| m.get().logical_graph_name())
    }

    /// Replace the stored logical graph name; `None` clears it.
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::InvalidLogicalGraphName`] when `name` is too long, and any
    /// [`GraphMetadata::validate_for_store`] error of the resulting metadata.
    pub fn set_logical_graph_name(&self, name: Option<String>) -> Result<(), GraphMetadataError> {
        if let Some(name) = &name {
            GraphMetadata::validate_name(name)?;
        }
        METADATA.with_borrow_mut(|m| {
            let mut metadata = m.get().clone();
            metadata.set_logical_graph_name(name);
            m.set(metadata)
        })
    }

    /// Stored federation routing, or `None` on a standalone graph.
    #[must_use]
    pub fn federation_routing(&self) -> Option<FederationRouting> {
        METADATA.with_borrow(|m| m.get().federation_routing())
    }

    /// Replace the stored federation routing; `None` makes the graph standalone.
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::InvalidLogicalGraphName`] when the name is too long, and
    /// [`GraphMetadataError::AnonymousFederationPrincipal`] when the router, vector or an attached
    /// text target is the anonymous principal. Nothing is stored on error.
    pub fn set_federation_routing(
        &self,
        federation_routing: Option<FederationRouting>,
    ) -> Result<(), GraphMetadataError> {
        METADATA.with_borrow_mut(|m| {
            let mut metadata = m.get().clone();
            metadata.set_federation_routing(federation_routing);
            m.set(metadata)
        })
    }

    /// Whether federation routing is stored.
    #[must_use]
    pub fn federation_configured(&self) -> bool {
        METADATA.with_borrow(|m| m.get().federation_configured())
    }

    /// Sets this shard's local derived vector-index target within its existing federation routing.
    /// The router-guarded `admin_set_vector_canister` endpoint calls this as the first step of the
    /// vector attach handshake, before the Router attaches the shard to the vector canister and
    /// flips its durable readiness bit. Errors if the shard has no federation routing (a standalone
    /// graph cannot host a derived vector index).
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::MissingFederationRouting`] when no routing is stored, and
    /// [`GraphMetadataError::AnonymousFederationPrincipal`] when the new target is anonymous.
    pub fn set_vector_canister(
        &self,
        vector_canister: Option<Principal>,
    ) -> Result<(), GraphMetadataError> {
        METADATA.with_borrow_mut(|m| {
            let mut metadata = m.get().clone();
            let mut routing = metadata
                .federation_routing()
                .ok_or(GraphMetadataError::MissingFederationRouting)?;
            routing.vector_canister = vector_canister;
            metadata.set_federation_routing(Some(routing));
            m.set(metadata)
        })
    }

    /// Sets this shard's local derived text-index target for one (label, property) definition
    /// within its existing federation routing (plan 0297 TEXT attach handshake). The
    /// router-guarded `admin_set_text_canister` endpoint calls this so the shard's DML/maintenance
    /// flushes deliver that index's pending document log to its own canister. Re-attaching the
    /// same definition replaces the entry; distinct definitions accumulate. Errors if the shard
    /// has no federation routing.
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::MissingFederationRouting`] when no routing is stored, and
    /// [`GraphMetadataError::AnonymousFederationPrincipal`] when the new target is anonymous.
    pub fn set_text_target(
        &self,
        label_id: u16,
        property_id: u32,
        text_canister: Principal,
    ) -> Result<(), GraphMetadataError> {
        self.put_text_target(TextTargetEntry {
            label_id,
            property_id,
            target: TextTarget::Attached(text_canister),
        })
    }

    /// Retires this shard's text target for one (label, property) definition
    /// (`DROP TEXT INDEX`): the definition's canister is being deleted, so its pending rows are
    /// discarded from now on. Recorded even when the shard was never attached, so rows a late
    /// in-flight mutation persists are discarded too. Errors if the shard has no federation
    /// routing.
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::MissingFederationRouting`] when no routing is stored.
    pub fn retire_text_target(
        &self,
        label_id: u16,
        property_id: u32,
    ) -> Result<(), GraphMetadataError> {
        self.put_text_target(TextTargetEntry {
            label_id,
            property_id,
            target: TextTarget::Retired,
        })
    }

    /// Replaces the entry for `entry`'s (label, property) definition; distinct definitions
    /// accumulate.
    fn put_text_target(&self, entry: TextTargetEntry) -> Result<(), GraphMetadataError> {
        METADATA.with_borrow_mut(|m| {
            let mut metadata = m.get().clone();
            let mut routing = metadata
                .federation_routing()
                .ok_or(GraphMetadataError::MissingFederationRouting)?;
            routing.text_targets.retain(|existing| {
                (existing.label_id, existing.property_id) != (entry.label_id, entry.property_id)
            });
            routing.text_targets.push(entry);
            metadata.set_federation_routing(Some(routing));
            m.set(metadata)
        })
    }

    /// Sets this shard's local property-index target within its existing federation routing
    /// (ADR 0054 retrofit). The router-guarded `admin_set_index_canister` endpoint calls this as
    /// the graph leg of the retrofit attach handshake: an indexless-bootstrap shard is installed
    /// with the anonymous index sentinel in its local routing, so the Router re-points it here
    /// before the shard's index flushes, the canonical-export default puller resolution, and the
    /// maintenance timer can use it. Errors if the shard has no federation routing (a standalone
    /// graph has no router to flush through).
    ///
    /// # Errors
    ///
    /// Returns [`GraphMetadataError::MissingFederationRouting`] when no routing is stored.
    pub fn set_index_canister(&self, index_canister: Principal) -> Result<(), GraphMetadataError> {
        METADATA.with_borrow_mut(|m| {
            let mut metadata = m.get().clone();
            let mut routing = metadata
                .federation_routing()
                .ok_or(GraphMetadataError::MissingFederationRouting)?;
            routing.index_canister = index_canister;
            metadata.set_federation_routing(Some(routing));
            m.set(metadata)
        })
    }
}
