//! Router data-plane wire contract shared by the client and canister SDKs.
//!
//! Owns the query/mutation response envelope, read freshness contracts, mutation tokens, the
//! Router error type, and the durable bulk-load command family. Mirror contracts in
//! `gleaph_graph_kernel` stay in lockstep with these Candid shapes; variant and field order are
//! part of the wire contract.

use candid::{CandidType, Deserialize};

/// The digits after the point that a column of decimals is written with.
pub use gleaph_gql_ic_wire::DecimalScale;
/// Decode error for the Router rows blob.
pub use gleaph_gql_ic_wire::GqlWireDecodeError;
use gleaph_gql_ic_wire::GqlWirePathElement;
/// One row in the wire rows blob.
pub use gleaph_gql_ic_wire::GqlWireRow;
/// Materialized rows returned in a Router response blob.
pub use gleaph_gql_ic_wire::GqlWireRows;
/// One wire value in a materialized row.
pub use gleaph_gql_ic_wire::GqlWireValue;
/// Principal extension used when projecting IC wire values into logical GQL values.
pub use gleaph_gql_ic_wire::PrincipalValue;
use gleaph_gql_ic_wire::decode_rows_blob;
use gleaph_gql_params::GqlParams;
use gleaph_gql_params::GqlPathElement;
/// Logical GQL value shared by dynamic GQL, prepared operations, and procedures.
pub use gleaph_gql_params::GqlValue;

/// Typed path element binding used by generated bindings.
///
/// Path element ids are fixed-length opaque bytes on the Router wire (vertex 8 bytes,
/// edge 12 bytes), enforced by [`VertexPathElementId`] / [`EdgePathElementId`].
pub use gleaph_gql_params::{EdgePathElementId, PathElement, VertexPathElementId};

/// Upstream binary256 value used by generated parameter bindings; serde is unavailable upstream,
/// so params use the raw primitive and rows decode through [`Float256`].
#[cfg(feature = "f256")]
pub use f256::f256 as GqlFloat256;
/// Binary128 row binding carrying the canonical little-endian wire form.
#[cfg(feature = "nightly-f128")]
pub use gleaph_gql_ic_wire::Float128;
/// Binary256 row binding carrying the canonical little-endian wire form.
#[cfg(feature = "f256")]
pub use gleaph_gql_ic_wire::Float256;
/// Decimal row binding used by generated bindings.
///
/// Serde and Candid use the textual form; the Router wire form is the packed 16-byte form
/// ([`GqlWireValue::Decimal`]).
#[cfg(feature = "decimal")]
pub use gleaph_gql_ic_wire::GqlDecimal;
/// Half-precision float row binding used by generated bindings.
///
/// Serde and Candid use the raw `u16` bit pattern ([`GqlWireValue::Float16`]).
#[cfg(feature = "f16")]
pub use gleaph_gql_ic_wire::GqlFloat16;
/// Signed 256-bit integer row binding used by generated bindings.
///
/// Serde and Candid use the decimal textual form; the Router wire form is 32 little-endian
/// bytes ([`GqlWireValue::Int256`]).
#[cfg(feature = "i256")]
pub use gleaph_gql_ic_wire::GqlInt256;
/// Unsigned 256-bit integer row binding used by generated bindings.
#[cfg(feature = "u256")]
pub use gleaph_gql_ic_wire::GqlUint256;
/// GQL `ZonedTime` row binding used by generated bindings.
///
/// Time of day with a fixed UTC offset; the binding keeps the `{nanos, offset_seconds}` wire
/// record form.
pub use gleaph_gql_ic_wire::GqlZonedTime;

/// Ordered GQL record representation.
///
/// GQL record order is retained because the compact wire representation preserves field order.
pub type GqlRecord = GqlParams;

/// One GQL result row.
pub type GqlRow = GqlParams;

/// Federated mutation lifecycle phase for idempotent mutations.
///
/// Mirrors `gleaph_graph_kernel::plan_exec::MutationLifecyclePhase`; variant order is part of
/// the Candid wire contract and must stay in lockstep.
#[derive(CandidType, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationLifecyclePhase {
    /// Router is resolving and durably recording the immutable dispatch envelope.
    Routing,
    /// At least one required canonical shard outcome is not yet known.
    CanonicalPending,
    /// All required canonical shard writes are durable; no projection has advanced yet.
    CanonicalCommitted,
    /// Canonical writes are durable; one or more required derived projections still lag.
    ProjectionPending,
    /// Canonical writes and every projection required by the mutation contract converged.
    Completed,
    /// Validation or execution failed before any canonical write committed.
    Failed,
}

/// Router query/mutation response envelope.
///
/// Mirrors `gleaph_graph_kernel::plan_exec::GqlQueryResult` (Candid variant order and field
/// names are the wire contract). `phase`/`token` are only populated for idempotent mutations;
/// reads always yield `None`.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GqlQueryResult {
    /// Number of rows returned by the Router.
    pub row_count: u64,
    /// Optional compact Candid rows blob.
    pub rows_blob: Option<Vec<u8>>,
    /// Federated mutation lifecycle phase for idempotent mutations.
    pub phase: Option<MutationLifecyclePhase>,
    /// Read-your-writes token for idempotent mutations (Phase 2). `None`
    /// for reads and untracked escape-hatch writes.
    pub token: Option<MutationToken>,
    /// Explicit truncation indicator for authz-aware vector search:
    /// `Some(true)` when iterative deepening stopped before finding `k` authorized rows;
    /// `Some(false)` when the search converged; `None` for every non-search result.
    pub truncated: Option<bool>,
    /// `gql_query_page` (ADR 0158): the cursor for the next page, `None` once the rows run out.
    /// `None` for every other call.
    pub next_page: Option<Vec<u8>>,
    /// How many digits after the point each column of decimals is written with, where the
    /// column's type declares it (`DECIMAL(10, 2)` and sums and products of such). `None` when
    /// no column has one or there are no rows.
    pub decimal_scales: Option<Vec<DecimalScale>>,
}

impl GqlQueryResult {
    /// Return the materialized rows blob, if the query produced one.
    #[must_use]
    pub fn rows_blob(&self) -> Option<&[u8]> {
        self.rows_blob.as_deref()
    }

    /// The digits after the point that each column of decimals is written with, where its type
    /// declares them.
    #[must_use]
    pub fn decimal_scales(&self) -> &[DecimalScale] {
        self.decimal_scales.as_deref().unwrap_or_default()
    }

    /// Decode the materialized rows using the lightweight public IC wire codec.
    ///
    /// Returns `Ok(None)` when the result carries no rows blob.
    ///
    /// # Errors
    ///
    /// Returns [`GqlWireDecodeError::Candid`] when the rows blob is not a valid rows envelope.
    pub fn decode_rows(&self) -> Result<Option<GqlWireRows>, GqlWireDecodeError> {
        self.rows_blob.as_deref().map(decode_rows_blob).transpose()
    }

    /// Decode materialized rows directly into generated Rust row types.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Self::decode_rows`], from projecting a wire value to a GQL
    /// value, or from [`FromGqlRow::from_gql_row`].
    pub fn decode_typed_rows<Row: FromGqlRow>(
        &self,
    ) -> Result<Option<Vec<Row>>, GqlWireDecodeError> {
        self.decode_rows()?
            .map(|rows| {
                rows.rows
                    .into_iter()
                    .map(|row| Row::from_gql_row(row.try_into_gql_row()?))
                    .collect()
            })
            .transpose()
    }

    /// Decode materialized rows into any serde-deserializable row type.
    ///
    /// This is the path used by generated bindings: each wire value is projected to JSON (see
    /// [`gql_wire_value_to_json`]) and deserialized with the row type's serde derives and renames.
    ///
    /// # Errors
    ///
    /// Returns the error from [`Self::decode_rows`] or [`gql_wire_value_to_json`], or
    /// [`GqlWireDecodeError::Json`] when a row does not deserialize into `Row`.
    pub fn decode_serde_rows<Row>(&self) -> Result<Option<Vec<Row>>, GqlWireDecodeError>
    where
        Row: serde::de::DeserializeOwned,
    {
        self.decode_rows()?
            .map(|rows| {
                rows.rows
                    .into_iter()
                    .map(|row| {
                        let mut object = serde_json::Map::new();
                        for (name, value) in row.columns {
                            object.insert(name, gql_wire_value_to_json(value)?);
                        }
                        serde_json::from_value(serde_json::Value::Object(object))
                            .map_err(|error| GqlWireDecodeError::Json(error.to_string()))
                    })
                    .collect()
            })
            .transpose()
    }
}

/// Read freshness contract accepted by Router query entry points.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub enum ReadMode {
    /// Non-blocking; may observe documented projection lag.
    #[default]
    Eventual,
    /// Block (retryable) until every shard reaches the token's watermarks.
    AtLeast(MutationToken),
}

/// Read-your-writes token returned by an idempotent Router mutation.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MutationToken {
    /// Router-issued mutation id; `0` is reserved and ids are never reused.
    pub mutation_id: u64,
    /// Per-shard watermarks the read must reach.
    pub shards: Vec<MutationTokenShard>,
}

/// Per-shard watermarks carried by a Router mutation token.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MutationTokenShard {
    /// Shard id.
    pub shard_id: u32,
    /// Highest label-stats delta seq the label-stats projection must reach on this shard.
    pub label_stats_seq: Option<u64>,
}

/// Convert one logical GQL result row into a generated Rust row type.
pub trait FromGqlRow: Sized {
    /// Convert an ordered logical GQL record into this typed row.
    ///
    /// # Errors
    ///
    /// Returns an error when a required field is missing or repeated
    /// ([`GqlWireDecodeError::MissingField`], [`GqlWireDecodeError::DuplicateField`]) or holds
    /// a value of the wrong type ([`GqlWireDecodeError::TypeMismatch`]).
    fn from_gql_row(row: GqlRow) -> Result<Self, GqlWireDecodeError>;
}

/// Remove one named field from an ordered logical GQL row.
///
/// # Errors
///
/// Returns [`GqlWireDecodeError::MissingField`] when no field has that name and
/// [`GqlWireDecodeError::DuplicateField`] when more than one does; the row is left unchanged.
pub fn take_gql_row_field(row: &mut GqlRow, name: &str) -> Result<GqlValue, GqlWireDecodeError> {
    let mut found = None;
    for (index, (field_name, _)) in row.iter().enumerate() {
        if field_name == name {
            if found.is_some() {
                return Err(GqlWireDecodeError::DuplicateField(name.to_string()));
            }
            found = Some(index);
        }
    }
    found
        .map(|index| row.remove(index).1)
        .ok_or_else(|| GqlWireDecodeError::MissingField(name.to_string()))
}

/// Project a logical GQL value into the JSON representation used by generated open records.
///
/// # Errors
///
/// Returns [`GqlWireDecodeError::DuplicateField`] for a record with a repeated field name,
/// [`GqlWireDecodeError::UnsupportedValue`] for an extension other than a principal or a wide
/// numeric value whose crate feature is off, and [`GqlWireDecodeError::Json`] when a float
/// cannot be represented in JSON.
// The workspace can unify `leaph-gql-value/f128` through another dependent crate (e.g.
// `leaph-gql` default features) even when this crate's `nightly-f128` feature is disabled,
// while a standalone build has no Float128 variant.
#[allow(
    unreachable_patterns,
    reason = "Float128 depends on the nightly-f128 feature"
)]
pub fn gql_value_to_json(value: GqlValue) -> Result<serde_json::Value, GqlWireDecodeError> {
    let json = match value {
        GqlValue::Null => serde_json::Value::Null,
        GqlValue::Bool(value) => serde_json::Value::Bool(value),
        GqlValue::Int8(value) => serde_json::json!(value),
        GqlValue::Int16(value) => serde_json::json!(value),
        GqlValue::Int32(value) => serde_json::json!(value),
        GqlValue::Int64(value) => serde_json::json!(value),
        GqlValue::Int128(value) => serde_json::json!(value),
        GqlValue::Int256(value) => serde_json::Value::String(value.to_string()),
        GqlValue::Uint8(value) => serde_json::json!(value),
        GqlValue::Uint16(value) => serde_json::json!(value),
        GqlValue::Uint32(value) => serde_json::json!(value),
        GqlValue::Uint64(value) => serde_json::json!(value),
        GqlValue::Uint128(value) => serde_json::json!(value),
        GqlValue::Uint256(value) => serde_json::Value::String(value.to_string()),
        GqlValue::Float16(value) => serde_json::json!(value.to_bits()),
        GqlValue::Float32(value) => serde_json::to_value(value)
            .map_err(|error| GqlWireDecodeError::Json(error.to_string()))?,
        GqlValue::Float64(value) => serde_json::to_value(value)
            .map_err(|error| GqlWireDecodeError::Json(error.to_string()))?,
        #[cfg(feature = "nightly-f128")]
        GqlValue::Float128(value) => serde_json::json!(value.to_bits().to_le_bytes().to_vec()),
        #[cfg(feature = "f256")]
        GqlValue::Float256(value) => serde_json::json!(value.to_le_bytes().to_vec()),
        #[cfg(feature = "decimal")]
        GqlValue::Decimal(value) => serde_json::Value::String(value.to_string()),
        GqlValue::Text(value) => serde_json::Value::String(value),
        GqlValue::Bytes(value) => serde_json::Value::Array(
            value
                .into_iter()
                .map(|value| serde_json::json!(value))
                .collect(),
        ),
        GqlValue::Date(value) => serde_json::json!(value),
        GqlValue::Time(value) => serde_json::json!(value),
        GqlValue::LocalTime(value) => serde_json::json!(value),
        GqlValue::DateTime(seconds, nanos) | GqlValue::LocalDateTime(seconds, nanos) => {
            serde_json::json!({ "seconds": seconds, "nanos": nanos })
        }
        GqlValue::ZonedDateTime(seconds, nanos, offset_seconds) => {
            serde_json::json!({
                "seconds": seconds,
                "nanos": nanos,
                "offset_seconds": offset_seconds
            })
        }
        GqlValue::ZonedTime(nanos, offset_seconds) => {
            serde_json::json!({ "nanos": nanos, "offset_seconds": offset_seconds })
        }
        GqlValue::Duration(months, nanos) => {
            serde_json::json!({ "months": months, "nanos": nanos })
        }
        GqlValue::List(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(gql_value_to_json)
                .collect::<Result<_, _>>()?,
        ),
        GqlValue::Path(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(|value| match value {
                    GqlPathElement::Vertex(value) => {
                        serde_json::json!({ "Vertex": value.as_ref().to_vec() })
                    }
                    GqlPathElement::Edge(value) => {
                        serde_json::json!({ "Edge": value.as_ref().to_vec() })
                    }
                })
                .collect(),
        ),
        GqlValue::Record(values) => {
            let mut object = serde_json::Map::new();
            for (name, value) in values {
                if object.contains_key(&name) {
                    return Err(GqlWireDecodeError::DuplicateField(name));
                }
                object.insert(name, gql_value_to_json(value)?);
            }
            serde_json::Value::Object(object)
        }
        GqlValue::Extension(value) => value
            .as_any()
            .downcast_ref::<PrincipalValue>()
            .map(|principal| serde_json::Value::String(principal.to_string()))
            .ok_or(GqlWireDecodeError::UnsupportedValue("extension"))?,
        #[cfg(any(
            not(feature = "nightly-f128"),
            not(feature = "f256"),
            not(feature = "decimal")
        ))]
        _ => {
            return Err(GqlWireDecodeError::UnsupportedValue(
                "Float128 or Float256 or Decimal",
            ));
        }
    };
    Ok(json)
}

/// Project one logical GQL record into the generated open-record map shape.
///
/// # Errors
///
/// Returns [`GqlWireDecodeError::TypeMismatch`] when `value` is not a record,
/// [`GqlWireDecodeError::DuplicateField`] for a repeated field name, and any error from
/// [`gql_value_to_json`] on a field value.
pub fn gql_record_to_json_map(
    value: GqlValue,
) -> Result<std::collections::BTreeMap<String, serde_json::Value>, GqlWireDecodeError> {
    match value {
        GqlValue::Record(values) => {
            let mut record = std::collections::BTreeMap::new();
            for (name, value) in values {
                if record.contains_key(&name) {
                    return Err(GqlWireDecodeError::DuplicateField(name));
                }
                record.insert(name, gql_value_to_json(value)?);
            }
            Ok(record)
        }
        _ => Err(GqlWireDecodeError::TypeMismatch("Record")),
    }
}

/// Project one wire value into the JSON representation used by generated row types.
///
/// The projection mirrors the wire representations exactly (big integers and decimals as decimal
/// strings, floats as bit patterns or little-endian bytes, principals as text), so generated row
/// fields deserialize without lossy conversion. It is the row-decode counterpart of
/// [`gql_value_to_json`], which projects the logical value model instead.
///
/// # Errors
///
/// Returns [`GqlWireDecodeError::UnsupportedValue`] for an `ExtensionLeaf`, an undecodable
/// `ValueBinary`, or a wide numeric value whose crate feature is off;
/// [`GqlWireDecodeError::InvalidNumeric`] for a byte-encoded numeric value of the wrong length;
/// [`GqlWireDecodeError::DuplicateField`] for a repeated record field; and
/// [`GqlWireDecodeError::Json`] when a float cannot be represented in JSON.
pub fn gql_wire_value_to_json(
    value: GqlWireValue,
) -> Result<serde_json::Value, GqlWireDecodeError> {
    let json = match value {
        GqlWireValue::Null => serde_json::Value::Null,
        GqlWireValue::Bool(value) => serde_json::Value::Bool(value),
        GqlWireValue::Int8(value) => serde_json::json!(value),
        GqlWireValue::Int16(value) => serde_json::json!(value),
        GqlWireValue::Int32(value) => serde_json::json!(value),
        GqlWireValue::Int64(value) => serde_json::json!(value),
        GqlWireValue::Int128(value) => serde_json::json!(value),
        #[cfg(feature = "i256")]
        GqlWireValue::Int256(value) => {
            let bytes = <[u8; 32]>::try_from(value.as_slice())
                .map_err(|_| GqlWireDecodeError::InvalidNumeric("Int256"))?;
            serde_json::Value::String(ethnum::I256::from_le_bytes(bytes).to_string())
        }
        #[cfg(not(feature = "i256"))]
        GqlWireValue::Int256(_) => {
            return Err(GqlWireDecodeError::UnsupportedValue("Int256"));
        }
        GqlWireValue::Uint8(value) => serde_json::json!(value),
        GqlWireValue::Uint16(value) => serde_json::json!(value),
        GqlWireValue::Uint32(value) => serde_json::json!(value),
        GqlWireValue::Uint64(value) => serde_json::json!(value),
        GqlWireValue::Uint128(value) => serde_json::json!(value),
        #[cfg(feature = "u256")]
        GqlWireValue::Uint256(value) => {
            let bytes = <[u8; 32]>::try_from(value.as_slice())
                .map_err(|_| GqlWireDecodeError::InvalidNumeric("Uint256"))?;
            serde_json::Value::String(ethnum::U256::from_le_bytes(bytes).to_string())
        }
        #[cfg(not(feature = "u256"))]
        GqlWireValue::Uint256(_) => {
            return Err(GqlWireDecodeError::UnsupportedValue("Uint256"));
        }
        GqlWireValue::Float16(value) => serde_json::json!(value),
        GqlWireValue::Float32(value) => serde_json::to_value(value)
            .map_err(|error| GqlWireDecodeError::Json(error.to_string()))?,
        GqlWireValue::Float64(value) => serde_json::to_value(value)
            .map_err(|error| GqlWireDecodeError::Json(error.to_string()))?,
        GqlWireValue::Float128(value) => serde_json::json!(value),
        GqlWireValue::Float256(value) => serde_json::json!(value),
        #[cfg(feature = "decimal")]
        GqlWireValue::Decimal(value) => {
            let (value, rest) = leaph_gql_value::types::Decimal::from_bytes(&value)
                .ok_or(GqlWireDecodeError::InvalidNumeric("Decimal"))?;
            if !rest.is_empty() {
                return Err(GqlWireDecodeError::InvalidNumeric("Decimal"));
            }
            serde_json::Value::String(value.to_string())
        }
        #[cfg(not(feature = "decimal"))]
        GqlWireValue::Decimal(_) => {
            return Err(GqlWireDecodeError::UnsupportedValue("Decimal"));
        }
        GqlWireValue::Text(value) => serde_json::Value::String(value),
        GqlWireValue::Bytes(value) => serde_json::Value::Array(
            value
                .into_iter()
                .map(|value| serde_json::json!(value))
                .collect(),
        ),
        GqlWireValue::Date(value) => serde_json::json!(value),
        GqlWireValue::Time(value) => serde_json::json!(value),
        GqlWireValue::LocalTime(value) => serde_json::json!(value),
        GqlWireValue::DateTime { seconds, nanos } => {
            serde_json::json!({ "seconds": seconds, "nanos": nanos })
        }
        GqlWireValue::LocalDateTime { seconds, nanos } => {
            serde_json::json!({ "seconds": seconds, "nanos": nanos })
        }
        GqlWireValue::ZonedDateTime {
            seconds,
            nanos,
            offset_seconds,
        } => serde_json::json!({
            "seconds": seconds,
            "nanos": nanos,
            "offset_seconds": offset_seconds
        }),
        GqlWireValue::ZonedTime {
            nanos,
            offset_seconds,
        } => serde_json::json!({ "nanos": nanos, "offset_seconds": offset_seconds }),
        GqlWireValue::Duration { months, nanos } => {
            serde_json::json!({ "months": months, "nanos": nanos })
        }
        GqlWireValue::Principal(principal) => serde_json::Value::String(principal.to_text()),
        GqlWireValue::ExtensionLeaf { .. } => {
            return Err(GqlWireDecodeError::UnsupportedValue("ExtensionLeaf"));
        }
        GqlWireValue::ValueBinary(bytes) => {
            let value = GqlValue::from_binary_bytes(&bytes)
                .map_err(|_| GqlWireDecodeError::UnsupportedValue("ValueBinary"))?;
            return gql_value_to_json(value);
        }
        GqlWireValue::List(values) => serde_json::Value::Array(
            values
                .into_iter()
                .map(gql_wire_value_to_json)
                .collect::<Result<_, _>>()?,
        ),
        GqlWireValue::Path(elements) => serde_json::Value::Array(
            elements
                .into_iter()
                .map(|element| match element {
                    GqlWirePathElement::Vertex(id) => serde_json::json!({ "Vertex": id }),
                    GqlWirePathElement::Edge(id) => serde_json::json!({ "Edge": id }),
                })
                .collect(),
        ),
        GqlWireValue::Record(fields) => {
            let mut object = serde_json::Map::new();
            for (name, value) in fields {
                if object.contains_key(&name) {
                    return Err(GqlWireDecodeError::DuplicateField(name));
                }
                object.insert(name, gql_wire_value_to_json(value)?);
            }
            serde_json::Value::Object(object)
        }
    };
    Ok(json)
}

/// Extract an IC Principal extension from a logical GQL value.
///
/// # Errors
///
/// Returns [`GqlWireDecodeError::TypeMismatch`] when `value` is not a principal extension.
pub fn gql_principal_from_value(value: GqlValue) -> Result<PrincipalValue, GqlWireDecodeError> {
    match value {
        GqlValue::Extension(value) => value
            .as_any()
            .downcast_ref::<PrincipalValue>()
            .copied()
            .ok_or(GqlWireDecodeError::TypeMismatch("Principal")),
        _ => Err(GqlWireDecodeError::TypeMismatch("Principal")),
    }
}

/// Why production vector-index dispatch/backfill is fail-closed.
///
/// Mirrors `gleaph_graph_kernel::federation::RouterError::VectorActivationBlockReason`;
/// variant order is part of the Candid wire contract.
#[derive(CandidType, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorActivationBlockReason {
    /// The global vector-dispatch activation flag is off.
    DispatchNotActivated,
    /// Not every live shard of the graph is vector-attached yet.
    ShardsNotVectorAttached,
}

/// Error returned by a Router data-plane entrypoint.
///
/// Mirrors `gleaph_graph_kernel::federation::RouterError`; variant order and field names are
/// the Candid wire contract and must stay in lockstep.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum RouterError {
    /// The caller is not authorized.
    NotAuthorized,
    /// The caller is forbidden.
    Forbidden,
    /// The named resource was not found.
    NotFound(String),
    /// The request conflicts with committed state.
    Conflict(String),
    /// Retryable command contention; the named durable operation must settle first.
    Busy {
        /// The named durable operation that must settle first.
        operation: String,
    },
    /// The request is invalid.
    InvalidArgument(String),
    /// GQL program kind does not match the canister entrypoint (query vs update).
    ExecutionPathMismatch {
        /// The canister entrypoint that was called.
        entrypoint: String,
        /// The GQL program kind that was parsed.
        program_kind: String,
        /// The actual call kind of the message.
        call_kind: String,
        /// Guidance for the caller to correct the mismatch.
        remedy: String,
    },
    /// The graph is unavailable.
    GraphUnavailable,
    /// The API graph context does not match the GQL-resolved graph.
    GraphContextMismatch {
        /// The graph context requested by the API caller.
        api_graph: String,
        /// The graph resolved by the GQL program.
        resolved_graph: String,
    },
    /// The shard is not registered.
    ShardNotRegistered,
    /// A read-your-writes read could not be served because a shard projection lags; retryable.
    ProjectionLag {
        /// Id of the lagging shard.
        shard_id: u32,
        /// The watermark that lags.
        watermark: String,
        /// Watermark level required to serve the read.
        required: u64,
        /// Watermark level currently reached.
        current: u64,
    },
    /// A federated update bundle contained more than one top-level DML statement.
    UnsupportedMultiDmlBundle {
        /// Number of top-level DML statements supplied.
        dml_statements: u32,
        /// Number of shards the bundle would touch.
        shard_count: u32,
    },
    /// The shard is already registered.
    ShardAlreadyRegistered,
    /// An id is exhausted.
    IdExhausted(String),
    /// A uniqueness constraint would be violated (not retryable).
    UniquenessViolation(String),
    /// A uniqueness value is claimed by an in-flight mutation (retryable).
    UniquenessReservationInFlight(String),
    /// A recognized operation whose implementation is intentionally inactive.
    NotImplemented(String),
    /// Vector dispatch/backfill is blocked by the activation fence.
    VectorDispatchActivationBlocked(VectorActivationBlockReason),
    /// A Router -> Provision cross-canister call failed at the transport layer.
    ProvisionCallFailed(String),
    /// Candid encoding/decoding failed for a Router -> Provision call.
    ProvisionEncodingFailed(String),
    /// The Provision canister rejected the envelope because of a conflict.
    ProvisionConflict(String),
    /// The Provision canister rejected the envelope with a structured ingress error.
    ProvisionRejected(String),
    /// The requested deployment is not bound in the Provision canister.
    UnknownDeployment(String),
    /// The target record is not in the expected lifecycle phase.
    InvalidState(String),
    /// The encoded reply would exceed the ICP response-size ceiling of the call kind (3 MiB for
    /// a query, 2 MiB for an update); narrow the result (for example with `LIMIT`) and retry.
    ResponseTooLarge {
        /// The reply ceiling of the call kind, in bytes.
        limit_bytes: u64,
        /// The encoded size of the rejected reply, in bytes.
        actual_bytes: u64,
    },
    /// Internal error.
    Internal(String),
}

// The bulk-load command family is owned by `gleaph-bulk-load-api` (its crate docs claim the
// same contract this module used to mirror by hand). Re-exporting the one definition keeps the
// Router, the CLI and both SDKs on the same Candid shape; a hand-written copy in this crate
// had already drifted (missing the update chunk and its response fields).
pub use gleaph_bulk_load_api::{
    AtomicInsertPropertyV1, AtomicInsertReceiptV1, AtomicInsertVertexV1, BulkLoadChunkReceiptV1,
    BulkLoadChunkV1, BulkLoadCommand, BulkLoadEdgeV1, BulkLoadEndpointV1, BulkLoadJobId,
    BulkLoadPropertyEndpointV1, BulkLoadPublicStateV1, BulkLoadResponse, BulkLoadStatusPage,
    BulkLoadUpdateV1, MAX_BULK_LOAD_RECEIPTS_PER_PAGE, MutationRequest,
};
