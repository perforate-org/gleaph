//! Graph registry records: which canister hosts each graph, who may use it, and its lifecycle.

use candid::Principal;
use candid::{CandidType, Decode, Encode};
use gleaph_graph_kernel::entry::GraphId;
use ic_stable_structures::storable::{Bound, Storable};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// Administrative lifecycle status of a registered graph. Only `Active` and `ReadOnly` graphs
/// resolve; the others report the graph as unavailable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum GraphStatus {
    /// Open for reads and writes.
    Active,
    /// Open for reads; writes are refused.
    ReadOnly,
    /// Retired; no longer resolves.
    Deprecated,
    /// Being deleted; no longer resolves.
    Deleting,
}

/// Progress of the canister provisioning that backs a graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum ProvisioningState {
    /// No provisioning in progress; the graph's canister is in place.
    None,
    /// Provisioning started and has not finished; the graph is unavailable meanwhile.
    Pending {
        /// Identifier of the provisioning request.
        request_id: String,
    },
    /// Provisioning failed.
    Failed {
        /// Identifier of the provisioning request.
        request_id: String,
        /// Why provisioning failed.
        reason: String,
    },
}

/// One registered graph: where it lives, who may use it, and its lifecycle state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct GraphRegistryEntry {
    /// Registry key of the graph.
    pub graph_id: GraphId,
    /// Graph canister that stores the graph.
    pub canister_id: Principal,
    /// Principal that owns the graph; always allowed to resolve it.
    pub owner: Principal,
    /// Further principals allowed to resolve the graph besides `owner`.
    pub admins: BTreeSet<Principal>,
    /// Administrative lifecycle status.
    pub status: GraphStatus,
    /// Optimistic-concurrency version; a status change must name the current value and
    /// increments it.
    pub version: u64,
    /// Time of the last change to the entry, in nanoseconds since the Unix epoch.
    pub updated_at_ns: u64,
    /// Progress of the canister provisioning that backs the graph.
    pub provisioning_state: ProvisioningState,
    /// When true, this graph is the caller's HOME graph (ADR 0011).
    pub is_home: bool,
}

/// Stable-memory wire envelope for [`GraphRegistryEntry`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
enum GraphRegistryStableRecord {
    V1(GraphRegistryEntry),
}

impl Storable for GraphRegistryEntry {
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(
            Encode!(&GraphRegistryStableRecord::V1(self.clone()))
                .expect("encode GraphRegistryEntry"),
        )
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&GraphRegistryStableRecord::V1(self)).expect("encode GraphRegistryEntry")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match Decode!(bytes.as_ref(), GraphRegistryStableRecord).expect("decode GraphRegistryEntry")
        {
            GraphRegistryStableRecord::V1(v1) => v1,
        }
    }

    const BOUND: Bound = Bound::Unbounded;
}

/// Why a graph registry lookup or registration failed.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum GraphRegistryError {
    /// No graph is registered under the named ID.
    #[error("graph `{0}` not found")]
    NotFound(String),
    /// The caller is neither the owner nor an admin of the graph.
    #[error("forbidden")]
    Forbidden,
    /// A graph with the named ID is already registered.
    #[error("graph `{0}` already exists")]
    Conflict(String),
    /// The graph exists but its status does not allow use.
    #[error("graph unavailable")]
    Unavailable,
}

/// Lookup and registration of graphs by ID.
pub trait GraphRegistryStore {
    /// Return the entry for `graph_id` if `caller` may use it.
    ///
    /// # Errors
    ///
    /// Returns [`GraphRegistryError::NotFound`] when no graph has that ID,
    /// [`GraphRegistryError::Forbidden`] when `caller` is neither its owner nor an admin, and
    /// [`GraphRegistryError::Unavailable`] when its status is not `Active` or `ReadOnly`.
    fn resolve_graph(
        &self,
        graph_id: GraphId,
        caller: Principal,
    ) -> Result<GraphRegistryEntry, GraphRegistryError>;

    /// Add a new graph entry.
    ///
    /// # Errors
    ///
    /// Returns [`GraphRegistryError::Conflict`] when a graph with the same ID is already
    /// registered.
    fn register_graph(&mut self, entry: GraphRegistryEntry) -> Result<(), GraphRegistryError>;
}

/// [`GraphRegistryStore`] held in heap memory, for tests and local tools.
#[derive(Clone, Debug, Default)]
pub struct InMemoryGraphRegistry {
    entries: BTreeMap<GraphId, GraphRegistryEntry>,
}

impl InMemoryGraphRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl GraphRegistryStore for InMemoryGraphRegistry {
    fn resolve_graph(
        &self,
        graph_id: GraphId,
        caller: Principal,
    ) -> Result<GraphRegistryEntry, GraphRegistryError> {
        let entry = self
            .entries
            .get(&graph_id)
            .cloned()
            .ok_or_else(|| GraphRegistryError::NotFound(graph_id.to_string()))?;
        if caller != entry.owner && !entry.admins.contains(&caller) {
            return Err(GraphRegistryError::Forbidden);
        }
        if !matches!(entry.status, GraphStatus::Active | GraphStatus::ReadOnly) {
            return Err(GraphRegistryError::Unavailable);
        }
        Ok(entry)
    }

    fn register_graph(&mut self, entry: GraphRegistryEntry) -> Result<(), GraphRegistryError> {
        if self.entries.contains_key(&entry.graph_id) {
            return Err(GraphRegistryError::Conflict(entry.graph_id.to_string()));
        }
        self.entries.insert(entry.graph_id, entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_graph_checks_permissions() {
        let owner = Principal::from_text("2vxsx-fae").expect("owner");
        let other = Principal::from_text("aaaaa-aa").expect("other");
        let graph_canister =
            Principal::from_text("rrkah-fqaaa-aaaaa-aaaaq-cai").expect("graph canister");

        let mut registry = InMemoryGraphRegistry::new();
        registry
            .register_graph(GraphRegistryEntry {
                graph_id: GraphId::from_raw(1),
                canister_id: graph_canister,
                owner,
                admins: BTreeSet::new(),
                status: GraphStatus::Active,
                version: 1,
                updated_at_ns: 0,
                provisioning_state: ProvisioningState::None,
                is_home: false,
            })
            .expect("register");

        let ok = registry
            .resolve_graph(GraphId::from_raw(1), owner)
            .expect("owner resolve");
        assert_eq!(ok.graph_id, GraphId::from_raw(1));

        let err = registry
            .resolve_graph(GraphId::from_raw(1), other)
            .expect_err("non-owner should fail");
        assert_eq!(err, GraphRegistryError::Forbidden);
    }

    #[test]
    fn graph_registry_entry_round_trips_through_storable() {
        let owner = Principal::from_text("2vxsx-fae").expect("owner");
        let graph_canister =
            Principal::from_text("rrkah-fqaaa-aaaaa-aaaaq-cai").expect("graph canister");
        let entry = GraphRegistryEntry {
            graph_id: GraphId::from_raw(1),
            canister_id: graph_canister,
            owner,
            admins: BTreeSet::new(),
            status: GraphStatus::Active,
            version: 1,
            updated_at_ns: 0,
            provisioning_state: ProvisioningState::None,
            is_home: true,
        };
        let bytes = entry.clone().into_bytes();
        let decoded = GraphRegistryEntry::from_bytes(Cow::Owned(bytes));
        assert_eq!(decoded, entry);
        assert!(decoded.is_home);
    }
}
