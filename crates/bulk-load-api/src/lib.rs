//! Versioned Router bulk-load and ordered atomic-insert wire contract (ADR 0057 / 0060).
//!
//! This crate owns the public Candid wire types shared by the Router, the CLI, and (longer term)
//! the SDK CDK, so every consumer encodes and validates one contract. Router-internal execution
//! logic (classification into shard requests, request fingerprints, response projection from
//! durable records, response-bound preflight) stays in the Router; this crate holds the wire
//! shapes and their pure validation.

#![expect(
    clippy::exhaustive_structs,
    reason = "Candid records: the fields are the wire contract, and both ends build them by literal"
)]
#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use std::collections::BTreeSet;

use candid::{CandidType, Encode};
use gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES;
use gleaph_graph_kernel::index::validate_index_value_key_bytes;
use gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum number of logical operations admitted by one public atomic insert.
pub const MAX_ATOMIC_INSERT_OPERATIONS: usize = 1024;

/// Maximum number of receipt rows returned by one status page.
pub const MAX_BULK_LOAD_RECEIPTS_PER_PAGE: u32 = 64;

/// Router-owned projection of the Graph-specific durable receipts.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AtomicInsertReceiptV1 {
    /// Logical operations committed; always `logical_vertex_count + logical_edge_count`.
    pub logical_operation_count: u64,
    /// Vertex operations committed; equals the length of `allocated_vertex_ids`.
    pub logical_vertex_count: u64,
    /// Edge operations committed.
    pub logical_edge_count: u64,
    /// Opaque graph-scoped encoded IDs in vertex-operation ordinal order.
    /// Edge-only inserts always return an empty list.
    pub allocated_vertex_ids: Vec<Vec<u8>>,
}

impl AtomicInsertReceiptV1 {
    /// Check that the receipt is internally consistent and fits one inter-canister message.
    ///
    /// # Errors
    ///
    /// Returns a message when the vertex and edge counts overflow or do not sum to
    /// `logical_operation_count`, when `allocated_vertex_ids` does not hold exactly
    /// `logical_vertex_count` IDs of [`ENCODED_VERTEX_ID_BYTES`] bytes each, or when the
    /// Candid-encoded receipt fails to encode or exceeds
    /// [`MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        let expected_operations = self
            .logical_vertex_count
            .checked_add(self.logical_edge_count)
            .ok_or_else(|| "atomic insert receipt logical counts overflow".to_string())?;
        if expected_operations != self.logical_operation_count {
            return Err(
                "atomic insert receipt logical counts must sum to logical operation count".into(),
            );
        }
        let expected_vertex_count = usize::try_from(self.logical_vertex_count)
            .map_err(|_| "atomic insert receipt logical vertex count overflows usize")?;
        if self.allocated_vertex_ids.len() != expected_vertex_count {
            return Err(
                "atomic insert receipt allocated vertex ID count must equal logical vertex count"
                    .into(),
            );
        }
        for (ordinal, id) in self.allocated_vertex_ids.iter().enumerate() {
            if id.len() != ENCODED_VERTEX_ID_BYTES {
                return Err(format!(
                    "atomic insert receipt allocated vertex ID {ordinal} must be exactly {ENCODED_VERTEX_ID_BYTES} bytes"
                ));
            }
        }
        let encoded = Encode!(self)
            .map_err(|error| format!("atomic insert receipt encode failed: {error}"))?;
        if encoded.len() > MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err("atomic insert receipt exceeds the safe payload bound".into());
        }
        Ok(())
    }
}

/// One logical operation in an ordered atomic insert.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum AtomicInsertOperationV1 {
    /// Create one new vertex; its allocated ID is reported in the receipt.
    Vertex(AtomicInsertVertexV1),
    /// Create one edge between existing vertices or vertices created earlier in the request.
    Edge(AtomicInsertEdgeV1),
}

/// One new vertex in an atomic insert or a bulk-load vertex chunk.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AtomicInsertVertexV1 {
    /// Labels attached to the vertex; none may be empty.
    pub vertex_labels: Vec<String>,
    /// Properties set on the new vertex; names must be non-empty and distinct.
    pub initial_properties: Vec<AtomicInsertPropertyV1>,
}

/// One new edge in an atomic insert.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "`directed` is the edge's own property, as GQL's `DIRECTED` keyword states it"
)]
pub struct AtomicInsertEdgeV1 {
    /// Vertex the edge starts at.
    pub source: AtomicInsertEndpointV1,
    /// Vertex the edge ends at.
    pub target: AtomicInsertEndpointV1,
    /// `true` for an edge directed from `source` to `target`, `false` for an undirected edge.
    pub directed: bool,
    /// Edge label, or `None` for an unlabeled edge; `Some("")` is rejected.
    pub edge_label_name: Option<String>,
    /// Raw bytes stored inline in the edge entry, at most
    /// `gleaph_graph_kernel::entry::MAX_EDGE_INLINE_PROPERTY_BYTES` long.
    pub inline_property: Option<Vec<u8>>,
    /// Properties set on the new edge; names must be non-empty and distinct.
    pub initial_edge_properties: Vec<AtomicInsertPropertyV1>,
}

/// One edge endpoint in an atomic insert.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum AtomicInsertEndpointV1 {
    /// Graph-scoped encoded ID of an existing vertex, exactly [`ENCODED_VERTEX_ID_BYTES`] long.
    Existing(Vec<u8>),
    /// Ordinal among vertex operations, not the position in the mixed operation array.
    NewVertexOrdinal(u32),
}

/// One property assignment on a new vertex or edge, or a SET in a bulk-load update row.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AtomicInsertPropertyV1 {
    /// Property name; must be non-empty and unique within its list.
    pub property_name: String,
    /// Encoded property value, bounded by the safe inter-canister payload size.
    pub value: Vec<u8>,
}

pub use gleaph_graph_kernel::federation::MutationRequest;

/// A durable bulk-load job: the mutation request that started it, `seq` of the caller's
/// mutation `session`. Append, Finalize and Abort name the job by it and renew the session;
/// none of them takes a sequence number of its own.
#[derive(CandidType, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BulkLoadJobId {
    /// Mutation session the job was started in.
    pub session: u64,
    /// Sequence number of the Start request within `session`.
    pub seq: u64,
}

/// Public durable bulk-load command family (ADR 0057).
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum BulkLoadCommand {
    /// Open a new job; the job is named by the `session` and `seq` of `request`.
    Start {
        /// Target graph, or `None` for the caller's default graph; 1..=256 bytes when present.
        graph_name: Option<String>,
        /// Mutation request whose session and sequence number identify the job.
        request: MutationRequest,
    },
    /// Commit one chunk of the job.
    Append {
        /// Target graph, or `None` for the caller's default graph; 1..=256 bytes when present.
        graph_name: Option<String>,
        /// Job the chunk belongs to.
        job: BulkLoadJobId,
        /// Position of the chunk; must equal the job's next chunk index.
        chunk_index: u32,
        /// Operations of the chunk.
        chunk: BulkLoadChunkV1,
    },
    /// Close the job after its last chunk.
    Finalize {
        /// Target graph, or `None` for the caller's default graph; 1..=256 bytes when present.
        graph_name: Option<String>,
        /// Job to finalize.
        job: BulkLoadJobId,
    },
    /// Stop the job; no further chunks are accepted.
    Abort {
        /// Target graph, or `None` for the caller's default graph; 1..=256 bytes when present.
        graph_name: Option<String>,
        /// Job to abort.
        job: BulkLoadJobId,
    },
}

/// Self-contained vertex-only, existing-ID edge-only, or vertex-property-update chunk.
/// Update chunks carry one `{ label, property, value }` match key per row plus absolute SET
/// assignments; the Router resolves every match key before any row executes.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum BulkLoadChunkV1 {
    /// New vertices only.
    Vertices(Vec<AtomicInsertVertexV1>),
    /// New edges between vertices that already exist.
    Edges(Vec<BulkLoadEdgeV1>),
    /// Property updates on existing vertices, each found by a match key.
    Updates(Vec<BulkLoadUpdateV1>),
}

/// One vertex-property update in a durable bulk-load chunk.
///
/// `match_value` is the binary-encoded GQL value (`Value::to_binary_bytes`) compared for
/// equality against `property_name`; the Router derives the sortable index key from it, so the
/// wire carries a single source of truth. Resolution runs through the converged property index
/// for (`vertex_label`, `property_name`) before the chunk is admitted: the index must exist
/// (same requirement as [`BulkLoadEndpointV1::ByProperty`]) or the whole chunk rejects.
/// `set_properties` reuses the atomic-insert property encoding: absolute assignments applied
/// when the match key resolves to exactly one vertex. `remove_properties` names vertex
/// properties cleared by the same row through the `RemoveProperties` execution primitive,
/// mirroring single-statement GQL `REMOVE`: a never-registered name rejects the chunk with
/// `NotFound` (plan-declared `ReadExisting` intent, resolved in the Router seed), while
/// removing a registered-but-absent value is a no-op success. At least one of the two lists
/// must be non-empty, and a property named in both rejects (ambiguous SET-vs-REMOVE order
/// fails closed).
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BulkLoadUpdateV1 {
    /// Label of the vertex to update; 1..=256 bytes.
    pub vertex_label: String,
    /// Property the match key compares against; 1..=256 bytes.
    pub property_name: String,
    /// Binary-encoded GQL value the property must equal.
    pub match_value: Vec<u8>,
    /// Absolute property assignments applied to the matched vertex.
    pub set_properties: Vec<AtomicInsertPropertyV1>,
    /// Names of properties cleared on the matched vertex; each 1..=256 bytes.
    pub remove_properties: Vec<String>,
}
/// One new edge in a durable bulk-load chunk.
///
/// Endpoints reference existing vertices either by their graph-scoped encoded ID
/// ([`BulkLoadEndpointV1::Existing`]) or by vertex label + property equality
/// ([`BulkLoadEndpointV1::ByProperty`]); the Router resolves `ByProperty` endpoints through the
/// graph property index before the chunk is admitted.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "`directed` is the edge's own property, as GQL's `DIRECTED` keyword states it"
)]
pub struct BulkLoadEdgeV1 {
    /// Vertex the edge starts at.
    pub source: BulkLoadEndpointV1,
    /// Vertex the edge ends at.
    pub target: BulkLoadEndpointV1,
    /// `true` for an edge directed from `source` to `target`, `false` for an undirected edge.
    pub directed: bool,
    /// Edge label, or `None` for an unlabeled edge; `Some("")` is rejected.
    pub edge_label_name: Option<String>,
    /// Raw bytes stored inline in the edge entry, at most
    /// `gleaph_graph_kernel::entry::MAX_EDGE_INLINE_PROPERTY_BYTES` long.
    pub inline_property: Option<Vec<u8>>,
    /// Properties set on the new edge; names must be non-empty and distinct.
    pub initial_edge_properties: Vec<AtomicInsertPropertyV1>,
}

/// One edge endpoint in a durable bulk-load chunk.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum BulkLoadEndpointV1 {
    /// Graph-scoped encoded existing vertex ID (`encode_global_vertex_id` output).
    Existing(Vec<u8>),
    /// Vertex referenced by label + property equality, resolved by the Router through the
    /// converged property index on `(vertex_label, property_name)`.
    ByProperty(BulkLoadPropertyEndpointV1),
}

/// Property-based vertex reference for a bulk-load edge endpoint.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BulkLoadPropertyEndpointV1 {
    /// Label of the referenced vertex; 1..=256 bytes.
    pub vertex_label: String,
    /// Indexed property compared for equality; 1..=256 bytes.
    pub property_name: String,
    /// Sortable index key bytes for the GQL value (`gleaph_gql::value_to_index_key_bytes`).
    pub value: Vec<u8>,
}

/// Response to one public bulk-load command.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum BulkLoadResponse {
    /// The job is open.
    Started {
        /// Index the first `Append` must carry.
        next_chunk_index: u32,
    },
    /// An insert chunk committed, possibly only a prefix of it.
    Appended {
        /// Index the chunk was committed as.
        chunk_index: u32,
        /// Operations of this candidate batch committed as this chunk. The client resumes the
        /// remainder at `chunk_index + 1` (ADR 0060 `Resumable` execution).
        next_offset: u32,
        /// Counts and allocated vertex IDs of the committed operations.
        receipt: AtomicInsertReceiptV1,
    },
    /// An update chunk committed, possibly only a prefix of it.
    Updated {
        /// Index the chunk was committed as.
        chunk_index: u32,
        /// Update rows of this candidate batch committed as this chunk. The client resumes the
        /// remainder at `chunk_index + 1`, mirroring `Appended.next_offset`.
        next_offset: u32,
        /// Update rows committed by this chunk.
        updated_row_count: u64,
    },
    /// The Router accepted the Finalize command.
    FinalizeAccepted {
        /// Job state after acceptance; finalization may still be pending.
        state: BulkLoadPublicStateV1,
    },
    /// The Router accepted the Abort command.
    AbortAccepted {
        /// Job state after acceptance; the abort may still be pending.
        state: BulkLoadPublicStateV1,
    },
}

/// Public projection of the durable bulk-load lifecycle. Internal placement and cursors are never
/// exposed through this enum.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum BulkLoadPublicStateV1 {
    /// Accepting the next chunk.
    Open,
    /// A chunk is in flight; the next chunk waits until it completes.
    AppendPending,
    /// Finalize was accepted and is still running.
    FinalizePending,
    /// Abort was accepted and is still running.
    AbortPending,
    /// Finalized; terminal.
    Completed,
    /// Aborted; terminal.
    Aborted,
    /// Stopped by an error; terminal.
    Failed {
        /// Why the job failed; never empty.
        reason: String,
    },
}

/// One committed chunk receipt in a status page.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BulkLoadChunkReceiptV1 {
    /// Index of the committed chunk.
    pub chunk_index: u32,
    /// Insert receipt of the chunk; all zero and empty for an update chunk.
    pub receipt: AtomicInsertReceiptV1,
    /// Rows committed by an update chunk. Insert chunks always report zero.
    pub updated_row_count: u64,
}

/// Bounded status response for one graph-scoped durable bulk-load job.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BulkLoadStatusPage {
    /// Current lifecycle state of the job.
    pub state: BulkLoadPublicStateV1,
    /// Index the next `Append` must carry; a client resumes from here.
    pub next_chunk_index: u32,
    /// Chunks whose graph writes have committed.
    pub committed_chunk_count: u32,
    /// Chunks fully completed, with their receipt public in status pages.
    pub completed_chunk_count: u32,
    /// Time in nanoseconds the job reached a terminal state, or `None` while it is live.
    pub terminal_at_ns: Option<u64>,
    /// Lease end in nanoseconds of the job's mutation session once the job is terminal, after
    /// which its records may be reclaimed; `None` while the job is live or the session is gone.
    pub expires_at_ns: Option<u64>,
    /// Receipts of completed chunks in chunk-index order, at most
    /// [`MAX_BULK_LOAD_RECEIPTS_PER_PAGE`] of them.
    pub receipts: Vec<BulkLoadChunkReceiptV1>,
    /// Chunk index to pass as the cursor for the next page, or `None` when no receipts follow.
    pub next_receipt_cursor: Option<u32>,
}

impl BulkLoadCommand {
    /// Validate the public command before graph resolution, stable lookup, or dispatch.
    ///
    /// # Errors
    ///
    /// Returns a message when `graph_name` is present but empty or longer than 256 bytes, when
    /// an `Append` chunk fails [`BulkLoadChunkV1::validate`], or when the encoded command fails
    /// to encode or exceeds [`MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        let graph_name = match self {
            Self::Start { graph_name, .. }
            | Self::Finalize { graph_name, .. }
            | Self::Abort { graph_name, .. }
            | Self::Append { graph_name, .. } => graph_name,
        };
        if let Some(name) = graph_name
            && (name.is_empty() || name.len() > 256)
        {
            return Err("graph_name must be 1..=256 UTF-8 bytes when present".into());
        }
        if let Self::Append { chunk, .. } = self {
            chunk.validate()?;
        }
        let encoded =
            Encode!(self).map_err(|error| format!("bulk-load command encode: {error}"))?;
        if encoded.len() > MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err("bulk-load command exceeds the safe payload bound".into());
        }
        Ok(())
    }
}

impl BulkLoadChunkV1 {
    /// Number of rows in the chunk: vertices, edges or update rows.
    #[must_use]
    pub fn operation_count(&self) -> usize {
        match self {
            Self::Vertices(items) => items.len(),
            Self::Edges(items) => items.len(),
            Self::Updates(items) => items.len(),
        }
    }

    /// Validate one self-contained chunk and its exact envelope bound.
    ///
    /// `Resumable` bulk-load chunks (ADR 0060) are not capped by
    /// [`MAX_ATOMIC_INSERT_OPERATIONS`]: the runtime instruction budget decides the committed
    /// prefix, and the message payload bound and the durable receipt-row bound bound the
    /// candidate size.
    ///
    /// # Errors
    ///
    /// Returns a message when the chunk is empty; when a vertex has an empty label or a bad
    /// property list; when an edge has a malformed endpoint, an empty label, an oversized inline
    /// property or a bad property list; when an update row has an out-of-range label or name,
    /// no assignment, or a property both set and removed; or when the encoded chunk fails to
    /// encode or exceeds [`MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES`].
    pub fn validate(&self) -> Result<(), String> {
        if self.operation_count() == 0 {
            return Err("bulk-load chunk must contain at least one operation".into());
        }
        match self {
            Self::Vertices(items) => {
                let vertex_count = items.len() as u32;
                let operations: Vec<AtomicInsertOperationV1> = items
                    .iter()
                    .cloned()
                    .map(AtomicInsertOperationV1::Vertex)
                    .collect();
                validate_atomic_insert_operations(&operations, vertex_count)?;
            }
            Self::Edges(items) => {
                for (ordinal, item) in items.iter().enumerate() {
                    validate_bulk_load_endpoint(ordinal, "source", &item.source)?;
                    validate_bulk_load_endpoint(ordinal, "target", &item.target)?;
                    if item.edge_label_name.as_deref() == Some("") {
                        return Err(format!(
                            "bulk-load edge {ordinal} contains an empty edge label"
                        ));
                    }
                    if let Some(inline) = &item.inline_property
                        && inline.len() > gleaph_graph_kernel::entry::MAX_EDGE_INLINE_PROPERTY_BYTES
                    {
                        return Err(format!(
                            "bulk-load edge {ordinal} inline property exceeds the byte bound"
                        ));
                    }
                    validate_batch_properties(ordinal, &item.initial_edge_properties)?;
                }
            }
            Self::Updates(items) => {
                for (ordinal, item) in items.iter().enumerate() {
                    Self::validate_update_row(ordinal, item)?;
                }
            }
        }
        let encoded = Encode!(self).map_err(|error| format!("bulk-load chunk encode: {error}"))?;
        if encoded.len() > MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err("bulk-load chunk exceeds the safe payload bound".into());
        }
        Ok(())
    }

    fn validate_update_row(ordinal: usize, item: &BulkLoadUpdateV1) -> Result<(), String> {
        if item.vertex_label.is_empty() || item.vertex_label.len() > 256 {
            return Err(format!(
                "bulk-load update {ordinal} vertex label must be 1..=256 bytes"
            ));
        }
        if item.property_name.is_empty() || item.property_name.len() > 256 {
            return Err(format!(
                "bulk-load update {ordinal} match property name must be 1..=256 bytes"
            ));
        }
        if item.set_properties.is_empty() && item.remove_properties.is_empty() {
            return Err(format!(
                "bulk-load update {ordinal} must set or remove at least one property"
            ));
        }
        validate_batch_properties(ordinal, &item.set_properties)?;
        for name in &item.remove_properties {
            if name.is_empty() || name.len() > 256 {
                return Err(format!(
                    "bulk-load update {ordinal} remove property name must be 1..=256 bytes"
                ));
            }
            if item
                .set_properties
                .iter()
                .any(|set| set.property_name == *name)
            {
                return Err(format!(
                    "bulk-load update {ordinal} property {name:?} is both set and removed"
                ));
            }
        }
        Ok(())
    }

    /// Compute the canonical chunk fingerprint used by Router admission and durable replay.
    ///
    /// Labels, property assignments and removed names are sorted first, so their order does
    /// not change the fingerprint.
    ///
    /// # Errors
    ///
    /// Returns a message when the chunk fails [`Self::validate`] or the normalized chunk fails
    /// to encode.
    pub fn fingerprint(&self) -> Result<[u8; 32], String> {
        self.validate()?;
        let mut normalized = self.clone();
        match &mut normalized {
            Self::Vertices(items) => {
                for item in items {
                    item.vertex_labels
                        .sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
                    item.initial_properties.sort_by(|left, right| {
                        left.property_name
                            .as_bytes()
                            .cmp(right.property_name.as_bytes())
                    });
                }
            }
            Self::Edges(items) => {
                for item in items {
                    item.initial_edge_properties.sort_by(|left, right| {
                        left.property_name
                            .as_bytes()
                            .cmp(right.property_name.as_bytes())
                    });
                }
            }
            Self::Updates(items) => {
                for item in items {
                    item.set_properties.sort_by(|left, right| {
                        left.property_name
                            .as_bytes()
                            .cmp(right.property_name.as_bytes())
                    });
                    item.remove_properties.sort();
                }
            }
        }
        let encoded = Encode!(&normalized)
            .map_err(|error| format!("bulk-load chunk fingerprint encode: {error}"))?;
        let mut hasher = Sha256::new();
        hasher.update(b"gleaph:bulk-load-chunk:v1\0");
        hasher.update(encoded);
        Ok(hasher.finalize().into())
    }
}

/// Validate one bulk-load edge endpoint: `Existing` must carry a full-width encoded vertex ID,
/// and `ByProperty` must carry a non-empty label/property plus a valid index-value key.
fn validate_bulk_load_endpoint(
    ordinal: usize,
    name: &str,
    endpoint: &BulkLoadEndpointV1,
) -> Result<(), String> {
    match endpoint {
        BulkLoadEndpointV1::Existing(bytes) if bytes.len() != ENCODED_VERTEX_ID_BYTES => {
            Err(format!(
                "bulk-load edge {ordinal} {name} must be exactly {ENCODED_VERTEX_ID_BYTES} bytes"
            ))
        }
        BulkLoadEndpointV1::Existing(_) => Ok(()),
        BulkLoadEndpointV1::ByProperty(property) => {
            if property.vertex_label.is_empty() || property.vertex_label.len() > 256 {
                return Err(format!(
                    "bulk-load edge {ordinal} {name} vertex label must be 1..=256 bytes"
                ));
            }
            if property.property_name.is_empty() || property.property_name.len() > 256 {
                return Err(format!(
                    "bulk-load edge {ordinal} {name} property name must be 1..=256 bytes"
                ));
            }
            validate_index_value_key_bytes(&property.value)
                .map_err(|error| format!("bulk-load edge {ordinal} {name}: {error}"))?;
            Ok(())
        }
    }
}

/// Validate per-operation labels, properties, and endpoints shared by atomic insert and
/// bulk-load chunks. `vertex_count` bounds `NewVertexOrdinal` endpoints; bulk-load edge chunks
/// pass zero because their endpoints are always `Existing`.
///
/// Public because the Router applies the same operation-level validation to its
/// `AtomicInsertRequestV1` envelope before classification.
///
/// # Errors
///
/// Returns a message naming the first offending operation: an empty vertex or edge label, an
/// endpoint that is not a full-width encoded ID or names a vertex ordinal at or past
/// `vertex_count`, an oversized inline property, or a property list with an empty, repeated or
/// oversized entry.
pub fn validate_atomic_insert_operations(
    operations: &[AtomicInsertOperationV1],
    vertex_count: u32,
) -> Result<(), String> {
    for (ordinal, operation) in operations.iter().enumerate() {
        match operation {
            AtomicInsertOperationV1::Vertex(item) => {
                if item.vertex_labels.iter().any(String::is_empty) {
                    return Err(format!(
                        "atomic insert operation {ordinal} contains an empty vertex label"
                    ));
                }
                validate_batch_properties(ordinal, &item.initial_properties)?;
            }
            AtomicInsertOperationV1::Edge(item) => {
                validate_batch_endpoint(ordinal, "source", &item.source, vertex_count)?;
                validate_batch_endpoint(ordinal, "target", &item.target, vertex_count)?;
                if item.edge_label_name.as_deref() == Some("") {
                    return Err(format!(
                        "atomic insert operation {ordinal} contains an empty edge label"
                    ));
                }
                if let Some(inline) = &item.inline_property
                    && inline.len() > gleaph_graph_kernel::entry::MAX_EDGE_INLINE_PROPERTY_BYTES
                {
                    return Err(format!(
                        "atomic insert operation {ordinal} inline property exceeds the byte bound"
                    ));
                }
                validate_batch_properties(ordinal, &item.initial_edge_properties)?;
            }
        }
    }
    Ok(())
}

fn validate_batch_endpoint(
    ordinal: usize,
    name: &str,
    endpoint: &AtomicInsertEndpointV1,
    vertex_count: u32,
) -> Result<(), String> {
    match endpoint {
        AtomicInsertEndpointV1::Existing(bytes) if bytes.len() != ENCODED_VERTEX_ID_BYTES => {
            Err(format!(
                "atomic insert operation {ordinal} {name} must be exactly {ENCODED_VERTEX_ID_BYTES} bytes"
            ))
        }
        AtomicInsertEndpointV1::NewVertexOrdinal(vertex_ordinal)
            if *vertex_ordinal >= vertex_count =>
        {
            Err(format!(
                "atomic insert operation {ordinal} {name} references unknown vertex ordinal {vertex_ordinal}"
            ))
        }
        AtomicInsertEndpointV1::Existing(_) | AtomicInsertEndpointV1::NewVertexOrdinal(_) => Ok(()),
    }
}

fn validate_batch_properties(
    ordinal: usize,
    properties: &[AtomicInsertPropertyV1],
) -> Result<(), String> {
    let mut names = BTreeSet::new();
    for property in properties {
        if property.property_name.is_empty() {
            return Err(format!(
                "atomic insert operation {ordinal} contains an empty property name"
            ));
        }
        if !names.insert(&property.property_name) {
            return Err(format!(
                "atomic insert operation {ordinal} repeats property name {}",
                property.property_name
            ));
        }
        if property.value.len() > MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err(format!(
                "atomic insert operation {ordinal} property value exceeds the payload bound"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use candid::Decode;

    #[test]
    fn bulk_load_command_round_trips_candid() {
        let command = BulkLoadCommand::Append {
            graph_name: Some("tenant.main".into()),
            job: BulkLoadJobId { session: 1, seq: 0 },
            chunk_index: 3,
            chunk: BulkLoadChunkV1::Vertices(vec![AtomicInsertVertexV1 {
                vertex_labels: vec!["Person".into()],
                initial_properties: Vec::new(),
            }]),
        };
        command.validate().expect("valid command");
        let bytes = Encode!(&command).expect("encode");
        let decoded: BulkLoadCommand = candid::Decode!(&bytes, BulkLoadCommand).expect("decode");
        assert_eq!(decoded, command);
    }

    #[test]
    fn chunk_fingerprint_normalizes_property_order() {
        let mut chunk = BulkLoadChunkV1::Vertices(vec![AtomicInsertVertexV1 {
            vertex_labels: vec!["Person".into()],
            initial_properties: vec![
                AtomicInsertPropertyV1 {
                    property_name: "zeta".into(),
                    value: vec![1],
                },
                AtomicInsertPropertyV1 {
                    property_name: "alpha".into(),
                    value: vec![2],
                },
            ],
        }]);
        let first = chunk.fingerprint().expect("fingerprint");
        let BulkLoadChunkV1::Vertices(items) = &mut chunk else {
            panic!("vertex chunk");
        };
        items[0].initial_properties.swap(0, 1);
        assert_eq!(chunk.fingerprint().expect("fingerprint"), first);
    }

    #[test]
    fn edge_chunk_validates_existing_width_and_by_property_endpoints() {
        let by_property = BulkLoadEndpointV1::ByProperty(BulkLoadPropertyEndpointV1 {
            vertex_label: "Person".into(),
            property_name: "email".into(),
            value: b"a@b.c".to_vec(),
        });
        let chunk = BulkLoadChunkV1::Edges(vec![BulkLoadEdgeV1 {
            source: BulkLoadEndpointV1::Existing(vec![0; ENCODED_VERTEX_ID_BYTES]),
            target: by_property,
            directed: true,
            edge_label_name: Some("Knows".into()),
            inline_property: None,
            initial_edge_properties: Vec::new(),
        }]);
        chunk
            .validate()
            .expect("existing + by-property endpoints must validate");

        let wrong_width = BulkLoadChunkV1::Edges(vec![BulkLoadEdgeV1 {
            source: BulkLoadEndpointV1::Existing(vec![0; ENCODED_VERTEX_ID_BYTES - 1]),
            target: BulkLoadEndpointV1::Existing(vec![0; ENCODED_VERTEX_ID_BYTES]),
            directed: true,
            edge_label_name: None,
            inline_property: None,
            initial_edge_properties: Vec::new(),
        }]);
        assert!(
            wrong_width.validate().is_err(),
            "short Existing endpoint must reject"
        );

        let empty_label = BulkLoadChunkV1::Edges(vec![BulkLoadEdgeV1 {
            source: BulkLoadEndpointV1::ByProperty(BulkLoadPropertyEndpointV1 {
                vertex_label: String::new(),
                property_name: "email".into(),
                value: vec![1],
            }),
            target: BulkLoadEndpointV1::Existing(vec![0; ENCODED_VERTEX_ID_BYTES]),
            directed: true,
            edge_label_name: None,
            inline_property: None,
            initial_edge_properties: Vec::new(),
        }]);
        assert!(
            empty_label.validate().is_err(),
            "empty ByProperty vertex label must reject"
        );
    }

    #[test]
    fn edge_chunk_rejects_by_property_value_beyond_index_key_bound() {
        let oversized = vec![0; gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES + 1];
        let chunk = BulkLoadChunkV1::Edges(vec![BulkLoadEdgeV1 {
            source: BulkLoadEndpointV1::ByProperty(BulkLoadPropertyEndpointV1 {
                vertex_label: "Person".into(),
                property_name: "email".into(),
                value: oversized,
            }),
            target: BulkLoadEndpointV1::Existing(vec![0; ENCODED_VERTEX_ID_BYTES]),
            directed: true,
            edge_label_name: None,
            inline_property: None,
            initial_edge_properties: Vec::new(),
        }]);
        let error = chunk
            .validate()
            .expect_err("oversized ByProperty value must reject");
        assert!(error.contains("index value key"), "{error}");
    }

    #[test]
    fn receipt_validate_enforces_id_count_and_width() {
        let receipt = AtomicInsertReceiptV1 {
            logical_operation_count: 1,
            logical_vertex_count: 1,
            logical_edge_count: 0,
            allocated_vertex_ids: vec![vec![0; ENCODED_VERTEX_ID_BYTES]],
        };
        receipt.validate().expect("valid receipt");
        let bad = AtomicInsertReceiptV1 {
            allocated_vertex_ids: vec![vec![0; ENCODED_VERTEX_ID_BYTES - 1]],
            ..receipt.clone()
        };
        assert!(bad.validate().is_err());
    }
}
