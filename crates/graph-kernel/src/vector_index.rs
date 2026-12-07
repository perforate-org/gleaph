//! Shared vector-index types.
//!
//! Per [ADR 0064](design/adr/0064-vector-canister-redesign-ownership-layout-fencing-ingest.md), this
//! module is the home for vector-index wire types. The graph no longer stores embedding bytes; the
//! vector canister is the sole owner. The wire carries `VectorEmbeddingSyncOp` (bytes + `mutation_id`
//! stamp), `IndexedEmbeddingCatalog`, and `VectorCanisterError`.
//!
//! # Version naming glossary
//!
//! Distinct concepts that are never conflated in code or wire:
//!
//! - `mutation_id` (graph per-shard sequence, Router-allocated): the single ordering fence for ingest
//!   and DML-driven removes (ADR 0064). Older stamps are ignored; same-stamp upserts are
//!   idempotent only when their canonical payload matches, while a different payload is rejected;
//!   a remove writes a tombstone clock even when the subject was absent.
//! - `index_version` (vector canister): physical index generation; page/partition head keys.
//! - `generation` (vector canister): slot/entity handle incarnation for append-and-tombstone.

use crate::entry::VertexLabelId;
use crate::federation::ShardId;
use candid::CandidType;
use serde::{Deserialize, Serialize};

/// Wire version of the vector canister's contract with the Router and graph shards.
///
/// The types in this module and the vector canister's endpoints (pinned by its committed
/// `vector.did`) form the contract. Changing them is a contract change: pre-launch this stays at 1
/// and requires a fresh install; after launch it bumps. The vector canister serves it from
/// `wire_version()`, and the Router refuses to attach a shard to a vector canister that serves a
/// different one.
pub const VECTOR_WIRE_VERSION: u32 = 2;

/// Encoding of a stored vertex embedding.
///
/// Only fixed-dimension encodings are supported. All variants are implemented
/// (`F32`/`I8`/`F16`/`Bf16`/`U8`/`Binary`); adding a variant must update every exhaustive
/// `match` on this enum, which is the intended compile-time gate before an
/// `UnsupportedEncoding`-style runtime branch is introduced.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub enum VectorEncoding {
    /// IEEE-754 little-endian `f32` components; byte width is `dims * 4`.
    F32,
    /// Signed `i8` components quantized with a per-row scale (`x_i ≈ i8_i * scale / 127`); the
    /// scale is stored in row-meta aux. Byte width is `dims`.
    I8,
    /// IEEE-754 little-endian `f16` components; byte width is `dims * 2`. No per-row aux.
    F16,
    /// Brain-float `bf16` components; byte width is `dims * 2`. No per-row aux.
    Bf16,
    /// Unsigned `u8` components quantized with a per-row scale (`x_i ≈ (u8_i - 128) * scale / 127`);
    /// symmetric offset twin of `I8` so signed embeddings round-trip without a zero-point.
    /// The scale is stored in row-meta aux. Byte width is `dims`.
    U8,
    /// 1-bit sign sketch (`Signs` convention): bit `i` (LSB-first) is set iff `x_i >= 0.0`.
    /// Byte width is `ceil(dims / 8)`; trailing bits of the last byte are always zero.
    /// No per-row aux. Both metrics score Hamming order (`L2² = 4·H`, cosine distance `= 2·H/d`).
    Binary,
}

impl VectorEncoding {
    /// Byte width of one component for this encoding (`Binary` is bit-packed and has no
    /// meaningful per-component byte width; returns 1 so the value stays a valid byte count
    /// — use [`Self::stride_bytes`] for the stored width).
    #[must_use]
    pub const fn component_bytes(self) -> u32 {
        match self {
            Self::F32 => 4,
            Self::I8 | Self::U8 | Self::Binary => 1,
            Self::F16 | Self::Bf16 => 2,
        }
    }

    /// Byte width (`stride`) of a full vector with `dims` components (`ceil(dims / 8)` for
    /// bit-packed `Binary`, `component_bytes × dims` otherwise).
    #[must_use]
    pub const fn stride_bytes(self, dims: u16) -> u32 {
        match self {
            Self::Binary => (dims as u32).div_ceil(8),
            Self::F32 | Self::I8 | Self::F16 | Self::Bf16 | Self::U8 => {
                self.component_bytes() * dims as u32
            }
        }
    }

    /// Stable-storage discriminant.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::F32 => 0,
            Self::I8 => 1,
            Self::F16 => 2,
            Self::Bf16 => 3,
            Self::U8 => 4,
            Self::Binary => 5,
        }
    }

    /// Inverse of [`Self::as_u8`].
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::F32),
            1 => Some(Self::I8),
            2 => Some(Self::F16),
            3 => Some(Self::Bf16),
            4 => Some(Self::U8),
            5 => Some(Self::Binary),
            _ => None,
        }
    }
}

/// A vector quantized to `I8` with a per-row scale. `bytes` holds `dims` signed-`i8` bit patterns;
/// `scale` is `max_i |x_i|` so decoding recovers `x_i ≈ bytes[i] as i8 as f32 * scale / 127`.
#[derive(Clone, Debug, PartialEq)]
pub struct QuantizedI8Vector {
    /// `dims` signed-`i8` bit patterns (the stored payload).
    pub bytes: Vec<u8>,
    /// Per-row quantization scale (`max_i |x_i|`).
    pub scale: f32,
}

/// Quantizes an f32 vector (contiguous little-endian bytes) to `I8` with a per-row scale:
/// `s = max_i |x_i|`, `i8_i = clamp(round(127 * x_i / s), -127, 127)`. Returns `Err` on non-finite
/// components or a byte-length mismatch. A zero vector (scale 0) is valid: all-zero i8 and scale 0,
/// which decodes back to the zero vector (valid for an L2 index; cosine zero-norm is rejected
/// upstream by the caller).
pub fn quantize_f32_to_i8(
    bytes: &[u8],
    dims: usize,
) -> Result<QuantizedI8Vector, VectorCanisterError> {
    if bytes.len() != dims * 4 {
        return Err(VectorCanisterError::ByteWidthMismatch);
    }
    let chunks = bytes.as_chunks::<4>().0;
    let mut scale = 0.0f32;
    for chunk in chunks {
        let x = f32::from_le_bytes(*chunk);
        if !x.is_finite() {
            return Err(VectorCanisterError::InvalidQueryVector);
        }
        scale = scale.max(x.abs());
    }
    let mut out = Vec::with_capacity(dims);
    for chunk in chunks {
        let x = f32::from_le_bytes(*chunk);
        // scale == 0 (a zero vector) makes `127 * x / scale` NaN; guard it so a zero vector maps to
        // all-zero i8 (decoding recovers the zero vector).
        let q = if scale == 0.0 {
            0i32
        } else {
            (127.0 * x / scale).round() as i32
        };
        out.push(q.clamp(-127, 127) as i8 as u8);
    }
    Ok(QuantizedI8Vector { bytes: out, scale })
}

/// Encodes `f32` components to little-endian `f16` bytes (`dims * 2` bytes). Caller must have
/// validated finiteness; non-finite inputs encode to inf/NaN bits and are rejected upstream.
#[must_use]
pub fn encode_f32_to_f16_bytes(vector: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vector.len() * 2);
    for v in vector {
        out.extend_from_slice(&half::f16::from_f32(*v).to_bits().to_le_bytes());
    }
    out
}

/// Encodes contiguous little-endian `f32` bytes to little-endian `f16` bytes. Returns `Err` on
/// non-finite components or a byte-length mismatch.
pub fn encode_f32_bytes_to_f16_bytes(
    bytes: &[u8],
    dims: usize,
) -> Result<Vec<u8>, VectorCanisterError> {
    if bytes.len() != dims * 4 {
        return Err(VectorCanisterError::ByteWidthMismatch);
    }
    let mut out = Vec::with_capacity(dims * 2);
    for chunk in bytes.as_chunks::<4>().0 {
        let x = f32::from_le_bytes(*chunk);
        if !x.is_finite() {
            return Err(VectorCanisterError::InvalidQueryVector);
        }
        out.extend_from_slice(&half::f16::from_f32(x).to_bits().to_le_bytes());
    }
    Ok(out)
}

/// Decodes little-endian `f16` bytes back to `f32` components. Reads the first `dims` components.
#[must_use]
pub fn decode_f16_to_f32(bytes: &[u8], dims: usize) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .take(dims)
        .map(|c| half::f16::from_bits(u16::from_le_bytes(*c)).to_f32())
        .collect()
}

/// Encodes `f32` components to little-endian `bf16` bytes (`dims * 2` bytes). Caller must have
/// validated finiteness; non-finite inputs encode to inf/NaN bits and are rejected upstream.
#[must_use]
pub fn encode_f32_to_bf16_bytes(vector: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vector.len() * 2);
    for v in vector {
        out.extend_from_slice(&half::bf16::from_f32(*v).to_bits().to_le_bytes());
    }
    out
}

/// Encodes contiguous little-endian `f32` bytes to little-endian `bf16` bytes. Returns `Err` on
/// non-finite components or a byte-length mismatch.
pub fn encode_f32_bytes_to_bf16_bytes(
    bytes: &[u8],
    dims: usize,
) -> Result<Vec<u8>, VectorCanisterError> {
    if bytes.len() != dims * 4 {
        return Err(VectorCanisterError::ByteWidthMismatch);
    }
    let mut out = Vec::with_capacity(dims * 2);
    for chunk in bytes.as_chunks::<4>().0 {
        let x = f32::from_le_bytes(*chunk);
        if !x.is_finite() {
            return Err(VectorCanisterError::InvalidQueryVector);
        }
        out.extend_from_slice(&half::bf16::from_f32(x).to_bits().to_le_bytes());
    }
    Ok(out)
}

/// Decodes little-endian `bf16` bytes back to `f32` components. Reads the first `dims` components.
#[must_use]
pub fn decode_bf16_to_f32(bytes: &[u8], dims: usize) -> Vec<f32> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .take(dims)
        .map(|c| half::bf16::from_bits(u16::from_le_bytes(*c)).to_f32())
        .collect()
}

/// Decodes an `I8`-quantized vector back to `f32` components: `x_i ≈ bytes[i] as i8 as f32 * scale / 127`.
/// Reads the first `dims` bytes. A zero scale (zero vector) decodes to all-zero components.
#[must_use]
pub fn decode_i8_to_f32(bytes: &[u8], scale: f32, dims: usize) -> Vec<f32> {
    bytes
        .iter()
        .take(dims)
        .map(|b| f32::from(*b as i8) * scale / 127.0)
        .collect()
}

/// A vector quantized to `U8` with a per-row scale. `bytes` holds `dims` offset-`u8` patterns
/// (`u8_i = clamp(round(127 * x_i / s) + 128)`); `scale` is `max_i |x_i|` so decoding recovers
/// `x_i ≈ (bytes[i] as i16 - 128) as f32 * scale / 127`.
#[derive(Clone, Debug, PartialEq)]
pub struct QuantizedU8Vector {
    /// `dims` offset-`u8` patterns (the stored payload).
    pub bytes: Vec<u8>,
    /// Per-row quantization scale (`max_i |x_i|`).
    pub scale: f32,
}

/// Quantizes an f32 vector (contiguous little-endian bytes) to `U8` with a per-row scale:
/// `s = max_i |x_i|`, `u8_i = clamp(round(127 * x_i / s) + 128, 0, 255)`. Returns `Err` on
/// non-finite components or a byte-length mismatch. A zero vector (scale 0) maps to all-`128`
/// (decoding recovers the zero vector).
pub fn quantize_f32_to_u8(
    bytes: &[u8],
    dims: usize,
) -> Result<QuantizedU8Vector, VectorCanisterError> {
    if bytes.len() != dims * 4 {
        return Err(VectorCanisterError::ByteWidthMismatch);
    }
    let chunks = bytes.as_chunks::<4>().0;
    let mut scale = 0.0f32;
    for chunk in chunks {
        let x = f32::from_le_bytes(*chunk);
        if !x.is_finite() {
            return Err(VectorCanisterError::InvalidQueryVector);
        }
        scale = scale.max(x.abs());
    }
    let mut out = Vec::with_capacity(dims);
    for chunk in chunks {
        let x = f32::from_le_bytes(*chunk);
        let q = if scale == 0.0 {
            128i32
        } else {
            (127.0 * x / scale).round() as i32 + 128
        };
        out.push(q.clamp(0, 255) as u8);
    }
    Ok(QuantizedU8Vector { bytes: out, scale })
}

/// Encodes contiguous little-endian `f32` bytes to offset-`u8` bytes. Returns `Err` on non-finite
/// components or a byte-length mismatch.
pub fn encode_f32_bytes_to_u8_bytes(
    bytes: &[u8],
    dims: usize,
) -> Result<Vec<u8>, VectorCanisterError> {
    Ok(quantize_f32_to_u8(bytes, dims)?.bytes)
}

/// Decodes an `U8`-quantized vector back to `f32` components:
/// `x_i ≈ (bytes[i] as i16 - 128) as f32 * scale / 127`. Reads the first `dims` bytes.
#[must_use]
pub fn decode_u8_to_f32(bytes: &[u8], scale: f32, dims: usize) -> Vec<f32> {
    bytes
        .iter()
        .take(dims)
        .map(|b| f32::from(i16::from(*b) - 128) * scale / 127.0)
        .collect()
}

/// Binarizes an f32 vector (contiguous little-endian bytes) to `Binary` sign bits (`Signs`
/// convention): bit `i` (LSB-first) is set iff `x_i >= 0.0`. Returns `ceil(dims / 8)` bytes with
/// trailing bits zeroed. Returns `Err` on non-finite components or a byte-length mismatch.
pub fn binarize_f32_bytes_to_binary_bytes(
    bytes: &[u8],
    dims: usize,
) -> Result<Vec<u8>, VectorCanisterError> {
    if bytes.len() != dims * 4 {
        return Err(VectorCanisterError::ByteWidthMismatch);
    }
    let mut out = vec![0u8; dims.div_ceil(8)];
    for (i, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let x = f32::from_le_bytes(*chunk);
        if !x.is_finite() {
            return Err(VectorCanisterError::InvalidQueryVector);
        }
        if x >= 0.0 {
            out[i / 8] |= 1 << (i % 8);
        }
    }
    Ok(out)
}

/// Decodes `Binary` sign bits back to `f32` components (bit set → `+1.0`, clear → `-1.0`).
/// Reads the first `dims` bits; trailing bits are ignored.
#[must_use]
pub fn decode_binary_to_f32(bytes: &[u8], dims: usize) -> Vec<f32> {
    (0..dims)
        .map(|i| {
            if bytes.get(i / 8).unwrap_or(&0) >> (i % 8) & 1 == 1 {
                1.0
            } else {
                -1.0
            }
        })
        .collect()
}

/// Hamming distance between an f32 query slice and `Binary` stored bits: counts dims where
/// `sign(query[i]) != stored bit i` (`query bit = query[i] >= 0.0`). Reads the first `dims` bits.
/// Non-finite query components count as mismatches against either stored value is wrong — callers
/// must reject non-finite queries before scoring (the search path does); this helper treats them
/// by their sign bit so the result stays total without masking a scoring-side defect.
#[must_use]
pub fn hamming_f32_vs_binary(query: &[f32], stored: &[u8], dims: usize) -> u32 {
    query
        .iter()
        .take(dims)
        .enumerate()
        .filter(|(i, x)| {
            let qbit = **x >= 0.0;
            let vbit = stored.get(i / 8).unwrap_or(&0) >> (i % 8) & 1 == 1;
            qbit != vbit
        })
        .count() as u32
}

/// Physical index structure for a derived vector index.
///
/// Slice 2 standardizes on `IvfFlat` operated in its degenerate form (`nlist = 1`,
/// `partition_id = 0`, no centroids). There is intentionally no separate `Flat` kind: the
/// baseline exact scan landed in Slice 4+ is `IvfFlat` with one partition.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub enum VectorIndexKind {
    /// Inverted-file flat: centroid-pruned exact rerank. Degenerate `nlist = 1` in Slice 2.
    IvfFlat,
}

impl VectorIndexKind {
    /// Stable-storage discriminant.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::IvfFlat => 0,
        }
    }

    /// Inverse of [`Self::as_u8`].
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::IvfFlat),
            _ => None,
        }
    }
}

/// Distance/similarity metric for vector scoring.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub enum VectorMetric {
    /// Squared Euclidean distance (no square root); smaller is nearer.
    L2Squared,
    /// Cosine similarity expressed internally as `1 - similarity`; smaller is nearer.
    /// User-facing score is `1 - raw`; this metric has no natural distance.
    Cosine,
}

/// Whether a metric exposes a distance or a score to the user-facing GQL surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VectorOutputShape {
    /// Smaller values are nearer; e.g. `L2Squared`.
    Distance,
    /// Larger values are better; e.g. `Cosine`.
    Score,
}

impl VectorMetric {
    /// Classification of this metric on the GQL `SEARCH` output surface.
    #[must_use]
    pub const fn output_shape(self) -> VectorOutputShape {
        match self {
            Self::L2Squared => VectorOutputShape::Distance,
            Self::Cosine => VectorOutputShape::Score,
        }
    }

    /// Stable-storage discriminant.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::L2Squared => 0,
            Self::Cosine => 1,
        }
    }

    /// Inverse of [`Self::as_u8`].
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::L2Squared),
            1 => Some(Self::Cosine),
            _ => None,
        }
    }

    /// Convert an internal raw value (smaller is nearer) to a user-facing distance, if this metric
    /// has one. Returns `None` for non-finite `raw` or for metrics that do not expose distance.
    #[must_use]
    pub fn to_user_distance(self, raw: f32) -> Option<f32> {
        if !raw.is_finite() {
            return None;
        }
        match self {
            Self::L2Squared => Some(raw),
            Self::Cosine => None,
        }
    }

    /// Convert an internal raw value (smaller is nearer) to a user-facing score, if this metric
    /// has one. Returns `None` for non-finite `raw` or for metrics that do not expose score.
    #[must_use]
    pub fn to_user_score(self, raw: f32) -> Option<f32> {
        if !raw.is_finite() {
            return None;
        }
        match self {
            Self::L2Squared => None,
            // internal raw = 1 - similarity; user score = similarity.
            Self::Cosine => Some(1.0 - raw),
        }
    }
}

/// What a stored vector refers to.
///
/// Slice 2 supports only graph vertices. `shard_id` is carried inside the subject so the
/// subject-map key is `(index_id, subject)` with no separate `shard_id` field; the canister
/// validates `shard_id` against the caller's attached shard. `VectorSubject::Edge` is deferred.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub enum VectorSubject {
    /// A graph vertex identified by its owning shard and shard-local id.
    Vertex { shard_id: ShardId, vertex_id: u32 },
}

impl VectorSubject {
    /// The owning shard of this subject.
    #[must_use]
    pub const fn shard_id(self) -> ShardId {
        match self {
            Self::Vertex { shard_id, .. } => shard_id,
        }
    }
}

/// Graph shard → vector canister: one derived embedding mutation.
///
/// `bytes` is REQUIRED for an upsert (`remove = false`) and EMPTY for a remove (`remove = true`);
/// an exact-stamp upsert is idempotent only when its canonical payload matches the retained live
/// payload; a different payload is rejected with [`VectorCanisterError::MutationStampConflict`].
/// `encoding`/`dims` on a remove op are ignored by the canister.
///
/// Contract (ADR 0064): `mutation_id` is the graph's per-shard mutation sequence (Router-allocated);
/// an older stamp is a no-op; a same-stamp upsert with the same canonical payload is a no-op and a
/// different payload is rejected; a remove on a missing row writes a deleted subject clock.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct VectorEmbeddingSyncOp {
    pub index_id: u32,
    /// Routing filter; resolved against the Router catalog at activation (Slice 3+).
    pub embedding_name_id: u16,
    pub subject: VectorSubject,
    /// Graph per-shard mutation sequence (Router-allocated). Orders ingest and DML-driven removes by
    /// a single comparable stamp (ADR 0064).
    pub mutation_id: u64,
    pub encoding: VectorEncoding,
    pub dims: u16,
    /// Metric of the target index definition.
    pub metric: VectorMetric,
    /// REQUIRED for upsert; EMPTY for remove: the vertex's passage vectors, `dims * 4` bytes
    /// each, concatenated in passage order (one passage for a vertex embedded whole; at most
    /// [`MAX_EMBEDDING_PASSAGES`]). An upsert replaces every passage the subject had. Same-stamp
    /// payload bytes are compared for idempotency versus conflict.
    pub bytes: Vec<u8>,
    pub remove: bool,
    /// The index's token-vector format (its spec's `late`), on removes too, so the index a first
    /// operation creates has its rows' shape.
    pub late: Option<LateFormat>,
    /// With `late` on an upsert: each passage's token vectors, [`LateFormat::tail_bytes`] each,
    /// in passage order. Empty otherwise.
    pub late_bytes: Vec<u8>,
}

/// Most passage vectors one vertex may hold in a vector index; the index ranks a vertex by its
/// nearest passage.
pub const MAX_EMBEDDING_PASSAGES: u32 = 1024;

/// How many passage vectors of `dims` components `byte_len` bytes hold: `None` unless it is a
/// whole number from 1 to [`MAX_EMBEDDING_PASSAGES`].
#[must_use]
pub fn embedding_passage_count(byte_len: usize, dims: u16) -> Option<usize> {
    let width = usize::from(dims).checked_mul(4).filter(|w| *w > 0)?;
    let count = byte_len / width;
    (byte_len.is_multiple_of(width) && (1..=MAX_EMBEDDING_PASSAGES as usize).contains(&count))
        .then_some(count)
}

/// Terminal admission result for a vector index-definition table that cannot accept another row.
///
/// This marker is intentionally distinct from allocation and transport failures: a caller can
/// classify it as a terminal item outcome without parsing storage diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct IndexDefinitionTablePressure;

/// Terminal admission source for one vector synchronization item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum VectorSyncTerminalError {
    IndexDefinitionTablePressure,
    SubjectTablePressure,
}

/// Vector's definition store could not be opened or safely served.
///
/// This marker represents the availability boundary of the typed synchronization endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct IndexDefinitionStoreUnavailable;

/// Out-of-band availability source for the additive vector synchronization endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum VectorSyncBatchUnavailable {
    IndexDefinitionStoreUnavailable,
    SubjectStoreUnavailable,
}

/// A bounded vector-index synchronization result with either a committed prefix or one terminal
/// definition-table admission failure.
///
/// The caller must validate this decoded wire value against the submitted operation count before
/// changing its outbox. `Terminal` acknowledges exactly the prefix before `failed_index`; it does
/// not acknowledge the failed item or any suffix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum VectorSyncBatchOutcome {
    /// A non-terminal committed prefix. `applied` may equal the submitted operation count.
    Progress { applied: u32 },
    /// One terminal definition-table admission failure after an exact committed prefix.
    Terminal {
        applied: u32,
        failed_index: u32,
        error: VectorSyncTerminalError,
    },
}

impl VectorSyncBatchOutcome {
    /// Checks the decoded outcome against the operation slice that produced it.
    ///
    /// Candid decoding admits all `u32` values, so the consuming boundary must call this before
    /// removing an acknowledged prefix or acting on a terminal item.
    pub fn validate(&self, operation_count: usize) -> Result<(), &'static str> {
        let operation_count = u32::try_from(operation_count)
            .map_err(|_| "vector sync batch operation count exceeds u32")?;
        match *self {
            Self::Progress { applied } if applied <= operation_count => Ok(()),
            Self::Progress { .. } => Err("vector sync batch progress exceeds operation count"),
            Self::Terminal {
                applied,
                failed_index,
                ..
            } if applied == failed_index && applied < operation_count => Ok(()),
            Self::Terminal { .. } => {
                Err("vector sync batch terminal requires failed_index == applied < operation_count")
            }
        }
    }
}

/// One indexed embedding definition supplied ephemerally by the Router (Slice 3).
///
/// Slice 2 defines the type only; the graph never persists an indexed-embedding registry. A
/// dispatch with no installed catalog skips vector sync entirely (production), while tests inject
/// One indexed embedding name resolved against the Router catalog (ADR 0064).
///
/// `labels` is the creation-fixed label set the index is scoped to; the graph uses it as the
/// label-membership upper bound for vector presence (the vector canister's subject map is the exact
/// authority).
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub struct IndexedEmbeddingSpec {
    pub embedding_name_id: u16,
    pub index_id: u32,
    pub kind: VectorIndexKind,
    pub metric: VectorMetric,
    pub encoding: VectorEncoding,
    pub dims: u16,
    /// Creation-fixed label set the index is scoped to (ADR 0064).
    pub labels: Vec<VertexLabelId>,
    /// The token-vector format each passage row carries for `RERANK`, fixed at creation; `None`
    /// for an index without late interaction.
    pub late: Option<LateFormat>,
}

/// How an index stores each passage's token vectors for `RERANK` (late interaction), as a fixed
/// number of words after the passage vector. The encoder that writes them and the scorer that
/// reads them (`glev_infer::late`) must use the same format; an embedding model image names the
/// format it produces.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub enum LateFormat {
    /// 64 dimensions, at most 128 vectors per passage, each a `u16` centroid id (of 1024) and two
    /// bits per dimension of the residual: `1 + 64 + 128 * 4` words.
    Residual2Dims64Cap128,
}

impl LateFormat {
    /// Words one passage's token vectors take.
    #[must_use]
    pub const fn tail_words(self) -> u32 {
        match self {
            Self::Residual2Dims64Cap128 => 1 + 64 + 128 * 4,
        }
    }

    /// Bytes one passage's token vectors take on the wire (little-endian words).
    #[must_use]
    pub const fn tail_bytes(self) -> usize {
        self.tail_words() as usize * 4
    }
}

/// Router-sourced snapshot of which embedding names are indexed (mirrors `IndexedPropertyCatalog`).
#[derive(Clone, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct IndexedEmbeddingCatalog {
    pub embeddings: Vec<IndexedEmbeddingSpec>,
}

impl IndexedEmbeddingCatalog {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.embeddings.is_empty()
    }

    /// The indexed spec for an embedding name, if registered.
    #[must_use]
    pub fn spec_for(&self, embedding_name_id: u16) -> Option<IndexedEmbeddingSpec> {
        self.embeddings
            .iter()
            .find(|spec| spec.embedding_name_id == embedding_name_id)
            .cloned()
    }

    /// Derived `label → [spec]` projection (ADR 0064): the specs whose creation-fixed
    /// label set includes `label_id`. The graph uses it to determine locally whether a vertex's label
    /// change/delete needs vector notification, and to read each candidate's label set in one pass.
    #[must_use]
    pub fn specs_for_label(&self, label_id: VertexLabelId) -> Vec<IndexedEmbeddingSpec> {
        self.embeddings
            .iter()
            .filter(|spec| spec.labels.contains(&label_id))
            .cloned()
            .collect()
    }
}

/// Router → graph shard: one bounded vertex-embedding validation stamp request.
///
/// The Router resolves the opaque graph-scoped vertex id and embedding definition, and validates
/// the caller-provided values before dispatching. The graph shard sees only the local vertex id,
/// authoritative `IndexedEmbeddingSpec`, and Router-issued stamp; embedding bytes never cross
/// this boundary. `mutation_id` is the Router-issued per-shard mutation sequence (ADR 0064):
/// Graph validates and returns it without a DML mutation.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VertexEmbeddingIngestionArgs {
    pub local_vertex_id: crate::federation::LocalVertexId,
    pub spec: IndexedEmbeddingSpec,
    /// Router-issued per-shard mutation sequence validated by Graph and used to order Vector writes.
    pub mutation_id: u64,
}

/// Outcome of Router delivery to the vector canister after Graph metadata validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum VertexEmbeddingProjectionOutcome {
    /// The derived vector canister accepted the upsert in this message.
    Applied,
    /// The Router durably owns a non-terminal intent that still awaits Graph validation or Vector
    /// acknowledgement. The exact request will be retried automatically.
    Pending,
}

/// Result of [`VertexEmbeddingIngestionArgs`].
///
/// `embedding_version` is the Router-issued `mutation_id` validated by the graph; the graph does not
/// store embedding values or versions. `Applied` means the vector canister committed the operation.
/// `Pending` means the Router durably owns the request, not that Graph validation has completed or
/// the vector value is already present.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct VertexEmbeddingIngestionResult {
    pub embedding_version: u64,
    pub projection_outcome: VertexEmbeddingProjectionOutcome,
}

/// Size and shape of one vector index on its canister.
///
/// Rows are grouped in partitions around centroids; a partition that reaches `split_at` rows
/// (dead ones included) is oversized until maintenance splits it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct VectorIndexStatus {
    pub live_rows: u64,
    pub partitions: u64,
    pub largest_partition_rows: u64,
    pub split_at: u64,
    pub oversized_partitions: u64,
    /// The index was retired; it holds nothing and accepts no upsert.
    pub retired: bool,
}

/// What one maintenance step did: the partitions it split, and how many stay oversized.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct VectorMaintenanceProgress {
    pub splits: u32,
    pub oversized_partitions: u64,
}

/// Upper bound on `top_k` accepted by a single vector search. Bounds the in-heap candidate set
/// and result size so one query stays within the canister instruction budget.
pub const MAX_VECTOR_SEARCH_TOP_K: u32 = 1024;

/// Upper bound on the number of distinct candidate subjects supplied to a filtered vector search
/// (ADR 0034). The Router collects at most this many subjects from Property Index before
/// failing closed; the Vector Index receiving boundary revalidates the count.
pub const MAX_VECTOR_SEARCH_FILTER_CANDIDATES: usize = 4096;

/// Read-only exact top-k vector search over a derived `ivf_flat` index.
///
/// `query` carries canonical F32 components (`dims * 4` bytes), independent of the stored index
/// `encoding`; the vector canister applies any required quantization internally.
/// This is the degenerate exact baseline: `encoding == F32`, `metric == L2Squared`, single
/// partition, exact scoring; centroid pruning / `nprobe` come later.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VectorSearchRequest {
    pub index_id: u32,
    /// `dims * 4` bytes of a canonical F32 query vector, independent of the stored `encoding`.
    pub query: Vec<u8>,
    pub encoding: VectorEncoding,
    pub dims: u16,
    pub metric: VectorMetric,
    /// Number of nearest neighbors to return; `0 < top_k <= MAX_VECTOR_SEARCH_TOP_K`.
    pub top_k: u32,
    /// Optional bounded candidate allowlist (ADR 0034). When `Some`, the result is the
    /// exact top-k over only these subjects resolved against current live vector slots. `None`
    /// keeps the existing unrestricted search semantics. `Some([])` returns no hits.
    pub candidate_subjects: Option<Vec<VectorSubject>>,
}

/// One scored search result. `distance` is the metric-specific internal raw value (smaller is
/// nearer), not necessarily a public distance. For `L2Squared` it is the squared Euclidean distance;
/// for `Cosine` it is `1 - cosine_similarity`. The Router converts this raw value to the
/// user-facing scalar requested by `SCORE AS` or `DISTANCE AS`.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VectorSearchHit {
    pub subject: VectorSubject,
    pub distance: f32,
    /// The subject's passage that scored `distance`, its nearest (0 for a vertex embedded whole).
    pub passage: u32,
}

/// Router → vector canister: the token vectors `RERANK` scores, for each of `subjects`, of its
/// `passages` passages nearest to `query` (little-endian `f32` bytes, as in
/// [`VectorSearchRequest`]).
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VectorLateRequest {
    pub index_id: u32,
    pub query: Vec<u8>,
    pub subjects: Vec<VectorSubject>,
    /// How many of each subject's passages, nearest first; at most
    /// [`MAX_LATE_PASSAGES_PER_SUBJECT`].
    pub passages: u32,
}

/// Most passages per subject one [`VectorLateRequest`] may ask for.
pub const MAX_LATE_PASSAGES_PER_SUBJECT: u32 = 8;

/// One passage's token vectors in the index's [`LateFormat`].
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VectorLatePassage {
    pub subject: VectorSubject,
    pub passage: u32,
    /// [`LateFormat::tail_words`] words.
    pub tail: Vec<u32>,
}

/// Answer to [`VectorLateRequest`]: the index's format and the passages found, grouped by subject
/// in request order, nearest first within a subject. A subject without live passages has none.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VectorLateResult {
    pub format: LateFormat,
    pub passages: Vec<VectorLatePassage>,
}

/// Top-k search result, ordered by `(distance ascending, subject ascending)` as a deterministic
/// tie-breaker.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VectorSearchResult {
    pub hits: Vec<VectorSearchHit>,
}

/// Merge hits from multiple vector targets into a global deterministic top-k (ADR 0064). All
/// targets share the same metric/dims/encoding, so `distance` values are comparable. Deduplicates
/// by subject (keeping the best/lowest distance), orders by `(distance, subject)`, and truncates
/// to `top_k`. Uses the standard `RandomState` hasher.
#[must_use]
pub fn merge_vector_search_results(
    results: Vec<VectorSearchResult>,
    top_k: u32,
) -> VectorSearchResult {
    merge_vector_search_results_with_hasher(
        results,
        top_k,
        std::collections::hash_map::RandomState::new(),
    )
}

/// [`merge_vector_search_results`] with a caller-supplied `BuildHasher`, so a caller that depends on a
/// fast hasher (e.g. `rapidhash`) can deduplicate without `gleaph-graph-kernel` depending on it.
pub fn merge_vector_search_results_with_hasher<S: std::hash::BuildHasher>(
    results: Vec<VectorSearchResult>,
    top_k: u32,
    hasher: S,
) -> VectorSearchResult {
    let mut hits: Vec<VectorSearchHit> = results.into_iter().flat_map(|r| r.hits).collect();
    // Sort by (distance, subject) so the first occurrence of each subject is the best.
    hits.sort_by(|a, b| {
        a.distance
            .partial_cmp(&b.distance)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.subject.cmp(&b.subject))
    });
    // Dedupe by subject, keeping the best (first, since sorted).
    let mut seen: std::collections::HashSet<VectorSubject, S> =
        std::collections::HashSet::with_hasher(hasher);
    hits.retain(|hit| seen.insert(hit.subject));
    // Truncate to top_k.
    hits.truncate(top_k as usize);
    VectorSearchResult { hits }
}

/// Vector-index canister mutation/sync/admin/search failure.
///
/// Single error type for the canister: mutation endpoints return it over the wire; admin endpoints
/// map it to a `String` at the canister boundary (mirroring `graph-index`).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub enum VectorCanisterError {
    /// Caller is not the authorized router (admin endpoints).
    Unauthorized,
    /// The configured router principal is the anonymous principal.
    AnonymousRouter,
    /// A shard-canister principal supplied to attach is anonymous/invalid.
    InvalidPrincipalInRegistry,
    /// `shard_id` or principal is already attached to a different counterpart.
    ShardCanisterAlreadyAttached,
    /// The shard cannot be attached while its durable detach session is active.
    DetachInProgress,
    /// The global detach generation cannot advance without wrapping.
    DetachGenerationExhausted,
    /// The bounded active-detach control set is full.
    TooManyActiveDetaches,
    /// The cursor belongs to another or a completed detach session.
    StaleDetachCursor,
    /// The vector canister is already bound to a different graph (a vector target owns the whole
    /// graph, so attaching a shard of another graph is rejected).
    GraphOwnershipMismatch,
    /// Caller is not an attached graph shard for the requested `shard_id`.
    ShardNotAttached,
    /// Caller is not the attached canister for `shard_id`.
    WrongShardCanister,
    /// `subject.shard_id` does not match the caller's attached shard.
    ShardMismatch,
    /// No index definition for `index_id`.
    UnknownIndex,
    /// `encoding`/`dims` on an upsert disagree with the index definition.
    DimensionMismatch,
    /// `bytes.len()` does not equal `dims * stride` for an upsert.
    ByteWidthMismatch,
    /// A same-`mutation_id` upsert arrived with a different payload on a live subject.
    MutationStampConflict,
    /// The op's `remove` flag disagrees with the invoked mutation endpoint (e.g. `vector_upsert`
    /// received `remove = true`).
    MutationKindMismatch,
    /// `top_k` on a vector search is `0` or exceeds [`MAX_VECTOR_SEARCH_TOP_K`].
    InvalidSearchTopK,
    /// The supplied candidate allowlist is malformed, contains a non-vertex subject, contains
    /// duplicates, or exceeds [`MAX_VECTOR_SEARCH_FILTER_CANDIDATES`] (ADR 0034).
    InvalidSearchCandidates,
    /// A sync op's metric disagrees with the stored lazy `VectorIndexDef.metric`.
    MetricMismatch,
    /// The query vector is non-finite or has zero norm where the metric requires a finite,
    /// non-zero vector.
    InvalidQueryVector,
    /// Stable memory could not grow, or the canister state outgrew its block.
    StableGrowFailed,
    /// The index was retired by `admin_retire_vector_index` (ADR 0138): its
    /// rows are purged or being purged, and no upsert may recreate it.
    IndexRetired,
    /// A retirement resume cursor was supplied for an index that is not being retired.
    StaleRetireCursor,
    /// `RERANK` asked for token vectors from an index that keeps none (no `late_interaction`).
    LateInteractionMissing,
}

/// Resume point of one index's bounded retirement purge on its shared vector canister (ADR 0138).
/// The purge removes the index's subjects first, then its pages; a lost cursor restarts from
/// `None`, which repeats only idempotent removals.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum VectorIndexRetireCursor {
    /// Encoded subject-map scan cursor of the subject sub-stage.
    Subjects { resume_key: Vec<u8> },
    /// Page-store cursor of the page sub-stage (`None` starts it).
    Pages { resume_key: Option<Vec<u8>> },
}

/// Progress from one bounded retirement step: `next` is `None` once the index is fully retired.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct VectorIndexRetireStep {
    pub next: Option<VectorIndexRetireCursor>,
}

impl std::fmt::Display for VectorCanisterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::Unauthorized => "caller is not the authorized router",
            Self::AnonymousRouter => "router principal must not be the anonymous principal",
            Self::InvalidPrincipalInRegistry => "invalid principal in shard registry",
            Self::ShardCanisterAlreadyAttached => {
                "shard/canister attachment already exists with a different counterpart"
            }
            Self::DetachInProgress => "shard detach is still in progress",
            Self::DetachGenerationExhausted => "shard detach generation is exhausted",
            Self::TooManyActiveDetaches => "too many shard detaches are active",
            Self::StaleDetachCursor => "shard detach cursor is stale",
            Self::GraphOwnershipMismatch => {
                "vector index canister is already bound to a different graph"
            }
            Self::ShardNotAttached => "caller is not an attached graph shard",
            Self::WrongShardCanister => "caller is not the attached canister for this shard",
            Self::ShardMismatch => "subject shard does not match attached shard",
            Self::UnknownIndex => "unknown vector index id",
            Self::DimensionMismatch => "embedding encoding/dims disagree with the index definition",
            Self::ByteWidthMismatch => "embedding byte width does not match dims * stride",
            Self::MutationStampConflict => "same mutation_id upsert with a different payload",
            Self::MutationKindMismatch => {
                "sync op remove flag disagrees with the mutation endpoint"
            }
            Self::InvalidSearchTopK => "search top_k must be in 1..=MAX_VECTOR_SEARCH_TOP_K",
            Self::InvalidSearchCandidates => {
                "search candidate allowlist is malformed or exceeds the supported bound"
            }
            Self::MetricMismatch => "sync op metric disagrees with the index definition",
            Self::InvalidQueryVector => "query vector is non-finite or has zero norm",
            Self::StableGrowFailed => "stable memory is full",
            Self::IndexRetired => "the vector index is retired",
            Self::StaleRetireCursor => "vector index retirement cursor is stale",
            Self::LateInteractionMissing => {
                "vector index keeps no token vectors (create it with late_interaction for RERANK)"
            }
        };
        f.write_str(text)
    }
}

impl std::error::Error for VectorCanisterError {}

#[cfg(test)]
mod tests {
    use super::*;
    use candid::{Decode, Encode};

    #[test]
    fn encoding_stride_bytes() {
        assert_eq!(VectorEncoding::F32.component_bytes(), 4);
        assert_eq!(VectorEncoding::F32.stride_bytes(8), 32);
        assert_eq!(VectorEncoding::I8.component_bytes(), 1);
        assert_eq!(VectorEncoding::I8.stride_bytes(8), 8);
    }

    #[test]
    fn quantize_i8_round_trip_preserves_relative_order() {
        // Round-trip must preserve the nearest-neighbor order of a monotone query over the same
        // vectors when compared to the original f32 (the search-parity contract).
        let a = vec![1.0f32, 0.5, -2.0, 3.0];
        let b = vec![1.0f32, 0.5, -2.0, 2.9];
        let (qa, qb) = (quantize_i8(&a), quantize_i8(&b));
        let (da, db) = (decode_i8(&qa), decode_i8(&qb));
        let q = vec![1.0f32, 0.5, -2.0, 3.1];
        let l2 = |v: &Vec<f32>| v.iter().zip(&q).map(|(x, y)| (x - y).powi(2)).sum::<f32>();
        assert_eq!(l2(&a) < l2(&b), l2(&da) < l2(&db), "I8 preserves L2 order");
    }

    #[test]
    fn quantize_i8_clamps_and_zero_vector() {
        // Boundary: a value that rounds past 127 clamps to 127 (not an i8 overflow/wrap).
        let v = vec![1.0f32, 2.0, 4.0]; // scale 4; 127*2/4 = 63.5 -> 64; 127*4/4 = 127
        let q = quantize_f32_to_i8(&encode_f32_test(&v), 3).expect("quantize");
        assert_eq!(q.bytes, vec![32u8, 64u8, 127u8]);
        assert_eq!(q.scale, 4.0);
        // Zero vector: scale 0, all-zero i8, decodes to zero.
        let zero = vec![0.0f32, 0.0, 0.0];
        let qz = quantize_f32_to_i8(&encode_f32_test(&zero), 3).expect("zero quantize");
        assert_eq!(qz.scale, 0.0);
        assert_eq!(qz.bytes, vec![0, 0, 0]);
        assert_eq!(decode_i8_to_f32(&qz.bytes, qz.scale, 3), vec![0.0; 3]);
    }

    #[test]
    fn f16_roundtrip_preserves_values_within_half_precision() {
        let v = vec![1.0f32, -2.5, 0.0, 3.25];
        let bytes = encode_f32_bytes_to_f16_bytes(&encode_f32_test(&v), v.len()).expect("encode");
        assert_eq!(bytes.len(), v.len() * 2);
        let back = decode_f16_to_f32(&bytes, v.len());
        for (got, want) in back.iter().zip(&v) {
            assert!((got - want).abs() < 0.001, "f16 {got} vs f32 {want}");
        }
        // from_u8/as_u8 stable discriminant: F16 is 2, F32/I8 unchanged.
        assert_eq!(VectorEncoding::F16.as_u8(), 2);
        assert_eq!(VectorEncoding::from_u8(2), Some(VectorEncoding::F16));
        assert_eq!(VectorEncoding::from_u8(0), Some(VectorEncoding::F32));
        assert_eq!(VectorEncoding::from_u8(1), Some(VectorEncoding::I8));
        assert_eq!(VectorEncoding::F16.component_bytes(), 2);
        assert_eq!(VectorEncoding::F16.stride_bytes(1536), 3072);
    }

    #[test]
    fn bf16_roundtrip_preserves_values_within_brain_float_precision() {
        let v = vec![1.0f32, -2.5, 0.0, 3.25];
        let bytes = encode_f32_bytes_to_bf16_bytes(&encode_f32_test(&v), v.len()).expect("encode");
        assert_eq!(bytes.len(), v.len() * 2);
        let back = decode_bf16_to_f32(&bytes, v.len());
        for (got, want) in back.iter().zip(&v) {
            assert!((got - want).abs() < 0.02, "bf16 {got} vs f32 {want}");
        }
        assert_eq!(VectorEncoding::Bf16.as_u8(), 3);
        assert_eq!(VectorEncoding::from_u8(3), Some(VectorEncoding::Bf16));
        assert_eq!(VectorEncoding::Bf16.component_bytes(), 2);
        assert_eq!(VectorEncoding::Bf16.stride_bytes(1536), 3072);
    }

    #[test]
    fn bf16_rejects_non_finite_and_wrong_width() {
        let nan = vec![f32::NAN, 1.0];
        assert_eq!(
            encode_f32_bytes_to_bf16_bytes(&encode_f32_test(&nan), 2),
            Err(VectorCanisterError::InvalidQueryVector)
        );
        assert_eq!(
            encode_f32_bytes_to_bf16_bytes(&encode_f32_test(&[1.0f32]), 2),
            Err(VectorCanisterError::ByteWidthMismatch)
        );
    }

    #[test]
    fn f16_rejects_non_finite_and_wrong_width() {
        let nan = vec![f32::NAN, 1.0];
        assert_eq!(
            encode_f32_bytes_to_f16_bytes(&encode_f32_test(&nan), 2),
            Err(VectorCanisterError::InvalidQueryVector)
        );
        assert_eq!(
            encode_f32_bytes_to_f16_bytes(&encode_f32_test(&[1.0f32]), 2),
            Err(VectorCanisterError::ByteWidthMismatch)
        );
    }

    #[test]
    fn quantize_u8_symmetric_offset_roundtrip_and_zero_vector() {
        let v = vec![1.0f32, -2.0, 4.0];
        let q = quantize_f32_to_u8(&encode_f32_test(&v), 3).expect("quantize");
        assert_eq!(q.scale, 4.0);
        assert_eq!(q.bytes, vec![160u8, 64u8, 255u8]);
        let back = decode_u8_to_f32(&q.bytes, q.scale, 3);
        for (got, want) in back.iter().zip(&v) {
            assert!((got - want).abs() < 0.05, "u8 {got} vs f32 {want}");
        }
        let zero = vec![0.0f32, 0.0, 0.0];
        let qz = quantize_f32_to_u8(&encode_f32_test(&zero), 3).expect("zero quantize");
        assert_eq!(qz.scale, 0.0);
        assert_eq!(qz.bytes, vec![128, 128, 128]);
        assert_eq!(decode_u8_to_f32(&qz.bytes, qz.scale, 3), vec![0.0; 3]);
        assert_eq!(VectorEncoding::U8.as_u8(), 4);
        assert_eq!(VectorEncoding::from_u8(4), Some(VectorEncoding::U8));
        assert_eq!(VectorEncoding::U8.component_bytes(), 1);
        assert_eq!(VectorEncoding::U8.stride_bytes(1536), 1536);
    }

    #[test]
    fn quantize_u8_rejects_non_finite_and_wrong_width() {
        let nan = vec![f32::NAN, 1.0, 2.0];
        assert_eq!(
            quantize_f32_to_u8(&encode_f32_test(&nan), 3),
            Err(VectorCanisterError::InvalidQueryVector)
        );
        assert_eq!(
            quantize_f32_to_u8(&encode_f32_test(&[1.0f32, 2.0]), 3),
            Err(VectorCanisterError::ByteWidthMismatch)
        );
    }

    #[test]
    fn binary_sign_binarize_hamming_and_stride() {
        // dims=4: [1.0, -2.0, 0.0, -0.5] -> bits 0 and 2 set (0.0 counts positive) = 0b0101.
        let v = vec![1.0f32, -2.0, 0.0, -0.5];
        let bits = binarize_f32_bytes_to_binary_bytes(&encode_f32_test(&v), 4).expect("binarize");
        assert_eq!(bits, vec![0b0101u8]);
        // Trailing bits zeroed: dims=10 uses 2 bytes, upper 6 bits of byte 1 are zero.
        let v10 = vec![1.0f32; 10];
        let bits10 =
            binarize_f32_bytes_to_binary_bytes(&encode_f32_test(&v10), 10).expect("binarize10");
        assert_eq!(bits10.len(), 2);
        assert_eq!(bits10[0], 0xFF);
        assert_eq!(bits10[1] & 0b1111_1100, 0);
        // Decode maps set -> +1, clear -> -1.
        assert_eq!(
            decode_binary_to_f32(&[0b0101u8], 4),
            vec![1.0, -1.0, 1.0, -1.0]
        );
        // Hamming: query [1,-1,1,-1] vs stored 0b0101 is distance 0; vs 0b0000 is 2.
        let q = vec![1.0f32, -1.0, 1.0, -1.0];
        assert_eq!(hamming_f32_vs_binary(&q, &[0b0101u8], 4), 0);
        assert_eq!(hamming_f32_vs_binary(&q, &[0b0000u8], 4), 2);
        // Stride/discriminant: Binary is 5, stride is ceil(dims/8).
        assert_eq!(VectorEncoding::Binary.as_u8(), 5);
        assert_eq!(VectorEncoding::from_u8(5), Some(VectorEncoding::Binary));
        assert_eq!(VectorEncoding::Binary.stride_bytes(1536), 192);
        assert_eq!(VectorEncoding::Binary.stride_bytes(10), 2);
        // Rejects.
        let nan = vec![f32::NAN, 1.0];
        assert_eq!(
            binarize_f32_bytes_to_binary_bytes(&encode_f32_test(&nan), 2),
            Err(VectorCanisterError::InvalidQueryVector)
        );
        assert_eq!(
            binarize_f32_bytes_to_binary_bytes(&encode_f32_test(&[1.0f32]), 2),
            Err(VectorCanisterError::ByteWidthMismatch)
        );
    }

    #[test]
    fn quantize_i8_rejects_non_finite_and_wrong_width() {
        let nan = vec![f32::NAN, 1.0, 2.0];
        assert_eq!(
            quantize_f32_to_i8(&encode_f32_test(&nan), 3),
            Err(VectorCanisterError::InvalidQueryVector)
        );
        assert_eq!(
            quantize_f32_to_i8(&encode_f32_test(&[1.0f32, 2.0]), 3),
            Err(VectorCanisterError::ByteWidthMismatch)
        );
    }

    fn encode_f32_test(v: &[f32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(v.len() * 4);
        for x in v {
            out.extend_from_slice(&x.to_le_bytes());
        }
        out
    }

    fn quantize_i8(v: &[f32]) -> QuantizedI8Vector {
        quantize_f32_to_i8(&encode_f32_test(v), v.len()).expect("quantize")
    }

    fn decode_i8(q: &QuantizedI8Vector) -> Vec<f32> {
        decode_i8_to_f32(&q.bytes, q.scale, q.bytes.len())
    }

    #[test]
    fn sync_op_candid_roundtrip() {
        let op = VectorEmbeddingSyncOp {
            index_id: 7,
            embedding_name_id: 3,
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(2),
                vertex_id: 42,
            },
            mutation_id: 5,
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            bytes: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            remove: false,
            late: None,
            late_bytes: Vec::new(),
        };
        let bytes = Encode!(&op).expect("encode");
        assert_eq!(Decode!(&bytes, VectorEmbeddingSyncOp).expect("decode"), op);
    }

    #[test]
    fn remove_op_carries_empty_bytes() {
        let op = VectorEmbeddingSyncOp {
            index_id: 1,
            embedding_name_id: 0,
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: 1,
            },
            mutation_id: 1,
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::Cosine,
            bytes: Vec::new(),
            remove: true,
            late: None,
            late_bytes: Vec::new(),
        };
        let bytes = Encode!(&op).expect("encode");
        let decoded = Decode!(&bytes, VectorEmbeddingSyncOp).expect("decode");
        assert!(decoded.remove);
        assert!(decoded.bytes.is_empty());
        assert_eq!(decoded.mutation_id, 1);
    }

    #[test]
    fn catalog_lookup_and_candid_roundtrip() {
        let catalog = IndexedEmbeddingCatalog {
            embeddings: vec![IndexedEmbeddingSpec {
                embedding_name_id: 5,
                index_id: 11,
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::L2Squared,
                encoding: VectorEncoding::F32,
                dims: 16,
                labels: vec![VertexLabelId::from_raw(1)],
                late: None,
            }],
        };
        assert!(!catalog.is_empty());
        assert_eq!(catalog.spec_for(5).expect("spec").index_id, 11);
        assert!(catalog.spec_for(6).is_none());
        let bytes = Encode!(&catalog).expect("encode");
        assert_eq!(
            Decode!(&bytes, IndexedEmbeddingCatalog).expect("decode"),
            catalog
        );
        assert!(IndexedEmbeddingCatalog::default().is_empty());
    }

    #[test]
    fn catalog_label_projection_and_spec_for_index() {
        let l1 = VertexLabelId::from_raw(1);
        let l2 = VertexLabelId::from_raw(2);
        let catalog = IndexedEmbeddingCatalog {
            embeddings: vec![
                IndexedEmbeddingSpec {
                    embedding_name_id: 5,
                    index_id: 11,
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    labels: vec![l1],
                    late: None,
                },
                IndexedEmbeddingSpec {
                    embedding_name_id: 6,
                    index_id: 12,
                    kind: VectorIndexKind::IvfFlat,
                    metric: VectorMetric::L2Squared,
                    encoding: VectorEncoding::F32,
                    dims: 16,
                    labels: vec![l1, l2],
                    late: None,
                },
            ],
        };
        // `label → [spec]` projection: both indexes carry label 1, only index 12 carries label 2.
        let l1_specs = catalog.specs_for_label(l1);
        assert_eq!(l1_specs.len(), 2);
        assert!(l1_specs.iter().all(|s| s.labels.contains(&l1)));
        let l2_specs = catalog.specs_for_label(l2);
        assert_eq!(l2_specs.len(), 1);
        assert_eq!(l2_specs[0].index_id, 12);
        assert!(
            catalog
                .specs_for_label(VertexLabelId::from_raw(3))
                .is_empty()
        );
    }

    #[test]
    fn merge_vector_search_results_dedupes_orders_and_truncates() {
        let subject = |shard, vertex| VectorSubject::Vertex {
            shard_id: ShardId::new(shard),
            vertex_id: vertex,
        };
        let hit = |subject, distance| VectorSearchHit {
            subject,
            distance,
            passage: 0,
        };
        let results = vec![
            VectorSearchResult {
                hits: vec![hit(subject(0, 1), 0.5), hit(subject(0, 2), 0.3)],
            },
            VectorSearchResult {
                hits: vec![hit(subject(0, 1), 0.2), hit(subject(0, 3), 0.4)],
            },
        ];
        // Dedupe: subject (0,1) keeps the best distance 0.2. Order by (distance, subject):
        // (0,1)=0.2, (0,2)=0.3, (0,3)=0.4. Truncate to top_k=2.
        let merged = merge_vector_search_results(results, 2);
        assert_eq!(merged.hits.len(), 2);
        assert_eq!(merged.hits[0].subject, subject(0, 1));
        assert_eq!(merged.hits[0].distance, 0.2);
        assert_eq!(merged.hits[1].subject, subject(0, 2));
        assert_eq!(merged.hits[1].distance, 0.3);
    }

    #[test]
    fn merge_vector_search_results_empty_and_truncation() {
        assert!(merge_vector_search_results(vec![], 10).hits.is_empty());
        let s1 = VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id: 1,
        };
        let s2 = VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id: 2,
        };
        let results = vec![VectorSearchResult {
            hits: vec![
                VectorSearchHit {
                    subject: s1,
                    distance: 0.1,
                    passage: 0,
                },
                VectorSearchHit {
                    subject: s2,
                    distance: 0.2,
                    passage: 0,
                },
            ],
        }];
        let merged = merge_vector_search_results(results, 1);
        assert_eq!(merged.hits.len(), 1);
        assert_eq!(merged.hits[0].subject, s1);
    }

    #[test]
    fn merge_vector_search_results_with_custom_hasher() {
        // A caller-supplied hasher (e.g. rapidhash in the Router) deduplicates identically; the
        // `_with_hasher` variant keeps the hasher out of gleaph-graph-kernel's dependencies.
        let subject = VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id: 1,
        };
        let results = vec![
            VectorSearchResult {
                hits: vec![VectorSearchHit {
                    subject,
                    distance: 0.5,
                    passage: 0,
                }],
            },
            VectorSearchResult {
                hits: vec![VectorSearchHit {
                    subject,
                    distance: 0.2,
                    passage: 0,
                }],
            },
        ];
        let merged = merge_vector_search_results_with_hasher(
            results,
            1,
            std::collections::hash_map::RandomState::new(),
        );
        assert_eq!(merged.hits.len(), 1);
        assert_eq!(merged.hits[0].subject, subject);
        assert_eq!(merged.hits[0].distance, 0.2);
    }

    #[test]
    fn error_candid_roundtrip() {
        for err in [
            VectorCanisterError::MutationStampConflict,
            VectorCanisterError::InvalidSearchTopK,
            VectorCanisterError::StableGrowFailed,
        ] {
            let bytes = Encode!(&err).expect("encode");
            assert_eq!(Decode!(&bytes, VectorCanisterError).expect("decode"), err);
        }
    }

    #[test]
    fn search_request_and_result_candid_roundtrip() {
        let req = VectorSearchRequest {
            index_id: 7,
            query: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            top_k: 10,
            candidate_subjects: None,
        };
        let bytes = Encode!(&req).expect("encode request");
        assert_eq!(Decode!(&bytes, VectorSearchRequest).expect("decode"), req);

        let req_with_candidates = VectorSearchRequest {
            index_id: 7,
            query: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            top_k: 10,
            candidate_subjects: Some(vec![VectorSubject::Vertex {
                shard_id: ShardId::new(2),
                vertex_id: 42,
            }]),
        };
        let bytes = Encode!(&req_with_candidates).expect("encode request with candidates");
        assert_eq!(
            Decode!(&bytes, VectorSearchRequest).expect("decode with candidates"),
            req_with_candidates
        );

        let empty_candidates = VectorSearchRequest {
            index_id: 7,
            query: vec![],
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            top_k: 10,
            candidate_subjects: Some(vec![]),
        };
        let bytes = Encode!(&empty_candidates).expect("encode empty candidates");
        assert_eq!(
            Decode!(&bytes, VectorSearchRequest).expect("decode empty candidates"),
            empty_candidates
        );

        let result = VectorSearchResult {
            hits: vec![VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(2),
                    vertex_id: 42,
                },
                distance: 1.5,
                passage: 0,
            }],
        };
        let bytes = Encode!(&result).expect("encode result");
        assert_eq!(Decode!(&bytes, VectorSearchResult).expect("decode"), result);
    }

    #[test]
    fn cosine_search_request_and_result_candid_roundtrip() {
        let req = VectorSearchRequest {
            index_id: 7,
            query: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::Cosine,
            top_k: 10,
            candidate_subjects: None,
        };
        let bytes = Encode!(&req).expect("encode request");
        assert_eq!(Decode!(&bytes, VectorSearchRequest).expect("decode"), req);

        let req_with_candidates = VectorSearchRequest {
            index_id: 7,
            query: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            top_k: 10,
            candidate_subjects: Some(vec![VectorSubject::Vertex {
                shard_id: ShardId::new(2),
                vertex_id: 42,
            }]),
        };
        let bytes = Encode!(&req_with_candidates).expect("encode request with candidates");
        assert_eq!(
            Decode!(&bytes, VectorSearchRequest).expect("decode with candidates"),
            req_with_candidates
        );

        let empty_candidates = VectorSearchRequest {
            index_id: 7,
            query: vec![],
            encoding: VectorEncoding::F32,
            dims: 4,
            metric: VectorMetric::L2Squared,
            top_k: 10,
            candidate_subjects: Some(vec![]),
        };
        let bytes = Encode!(&empty_candidates).expect("encode empty candidates");
        assert_eq!(
            Decode!(&bytes, VectorSearchRequest).expect("decode empty candidates"),
            empty_candidates
        );

        let result = VectorSearchResult {
            hits: vec![VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(2),
                    vertex_id: 42,
                },
                distance: 0.25,
                passage: 0,
            }],
        };
        let bytes = Encode!(&result).expect("encode result");
        assert_eq!(Decode!(&bytes, VectorSearchResult).expect("decode"), result);
    }

    #[test]
    fn vector_metric_output_shape() {
        assert_eq!(
            VectorMetric::L2Squared.output_shape(),
            VectorOutputShape::Distance
        );
        assert_eq!(
            VectorMetric::Cosine.output_shape(),
            VectorOutputShape::Score
        );
    }

    #[test]
    fn l2_squared_user_scalar_conversion() {
        assert_eq!(VectorMetric::L2Squared.to_user_distance(2.5), Some(2.5));
        assert!(VectorMetric::L2Squared.to_user_score(2.5).is_none());
        assert!(VectorMetric::L2Squared.to_user_distance(f32::NAN).is_none());
        assert!(
            VectorMetric::L2Squared
                .to_user_distance(f32::INFINITY)
                .is_none()
        );
        assert!(
            VectorMetric::L2Squared
                .to_user_distance(f32::NEG_INFINITY)
                .is_none()
        );
    }

    #[test]
    fn cosine_user_scalar_conversion() {
        // raw = 1 - similarity; score = 1 - raw = similarity.
        assert_eq!(VectorMetric::Cosine.to_user_score(0.25), Some(0.75));
        assert!(VectorMetric::Cosine.to_user_distance(0.25).is_none());
        assert!(VectorMetric::Cosine.to_user_score(f32::NAN).is_none());
        assert!(VectorMetric::Cosine.to_user_score(f32::INFINITY).is_none());
    }

    #[test]
    fn new_vector_index_errors_candid_roundtrip() {
        for err in [
            VectorCanisterError::MetricMismatch,
            VectorCanisterError::InvalidQueryVector,
            VectorCanisterError::InvalidSearchCandidates,
        ] {
            let bytes = Encode!(&err).expect("encode");
            assert_eq!(Decode!(&bytes, VectorCanisterError).expect("decode"), err);
        }
    }

    #[test]
    fn index_status_and_maintenance_progress_candid_roundtrip() {
        let status = VectorIndexStatus {
            live_rows: 4100,
            partitions: 2,
            largest_partition_rows: 2200,
            split_at: 4000,
            oversized_partitions: 0,
            retired: false,
        };
        let bytes = Encode!(&status).expect("encode status");
        assert_eq!(
            Decode!(&bytes, VectorIndexStatus).expect("decode status"),
            status
        );
        let progress = VectorMaintenanceProgress {
            splits: 1,
            oversized_partitions: 3,
        };
        let bytes = Encode!(&progress).expect("encode progress");
        assert_eq!(
            Decode!(&bytes, VectorMaintenanceProgress).expect("decode progress"),
            progress
        );
    }

    #[test]
    fn subject_shard_accessor() {
        let subject = VectorSubject::Vertex {
            shard_id: ShardId::new(4),
            vertex_id: 9,
        };
        assert_eq!(subject.shard_id(), ShardId::new(4));
    }

    #[test]
    fn vector_sync_batch_outcome_candid_roundtrip_and_validates_progress() {
        let outcome = VectorSyncBatchOutcome::Progress { applied: 3 };
        let bytes = Encode!(&outcome).expect("encode outcome");
        let decoded = Decode!(&bytes, VectorSyncBatchOutcome).expect("decode outcome");
        assert_eq!(decoded, outcome);
        assert_eq!(decoded.validate(3), Ok(()));
    }

    #[test]
    fn vector_sync_batch_outcome_terminal_at_zero_candid_roundtrip_and_validates() {
        let outcome = VectorSyncBatchOutcome::Terminal {
            applied: 0,
            failed_index: 0,
            error: VectorSyncTerminalError::IndexDefinitionTablePressure,
        };
        let bytes = Encode!(&outcome).expect("encode outcome");
        let decoded = Decode!(&bytes, VectorSyncBatchOutcome).expect("decode outcome");
        assert_eq!(decoded, outcome);
        assert_eq!(decoded.validate(1), Ok(()));
    }

    #[test]
    fn vector_sync_batch_outcome_terminal_after_nonempty_prefix_candid_roundtrip_and_validates() {
        let outcome = VectorSyncBatchOutcome::Terminal {
            applied: 2,
            failed_index: 2,
            error: VectorSyncTerminalError::IndexDefinitionTablePressure,
        };
        let bytes = Encode!(&outcome).expect("encode outcome");
        let decoded = Decode!(&bytes, VectorSyncBatchOutcome).expect("decode outcome");
        assert_eq!(decoded, outcome);
        assert_eq!(decoded.validate(3), Ok(()));
    }

    #[test]
    fn vector_sync_batch_outcome_rejects_malformed_decoded_invariants() {
        let malformed_terminal = VectorSyncBatchOutcome::Terminal {
            applied: 1,
            failed_index: 2,
            error: VectorSyncTerminalError::IndexDefinitionTablePressure,
        };
        let bytes = Encode!(&malformed_terminal).expect("encode malformed terminal");
        let decoded = Decode!(&bytes, VectorSyncBatchOutcome).expect("decode malformed terminal");
        assert_eq!(
            decoded.validate(3),
            Err("vector sync batch terminal requires failed_index == applied < operation_count")
        );

        assert_eq!(
            VectorSyncBatchOutcome::Progress { applied: 4 }.validate(3),
            Err("vector sync batch progress exceeds operation count")
        );
        assert_eq!(
            VectorSyncBatchOutcome::Terminal {
                applied: 3,
                failed_index: 3,
                error: VectorSyncTerminalError::IndexDefinitionTablePressure,
            }
            .validate(3),
            Err("vector sync batch terminal requires failed_index == applied < operation_count")
        );
    }

    #[test]
    fn index_definition_store_unavailable_candid_roundtrip() {
        let marker = VectorSyncBatchUnavailable::IndexDefinitionStoreUnavailable;
        let bytes = Encode!(&marker).expect("encode unavailable marker");
        assert_eq!(
            Decode!(&bytes, VectorSyncBatchUnavailable).expect("decode unavailable marker"),
            marker
        );
    }
}
