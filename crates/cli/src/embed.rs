//! `gleaph embed ingest` — push deterministic vertex embeddings into a registered vector index
//! through Router's existing admin batch API (the ingestion path; the B案 decision keeps
//! the durable bulk-load wire free of embedding bytes).
//!
//! A line names its vertex one of two ways. `vertex` is the vertex's encoded element id
//! (`ELEMENT_ID(v)`, as `gleaph embed text --query` writes it) and goes to the Router as it is.
//! `source_id` is a row of a bulk load's vertices NDJSON: the command then runs strictly after
//! that Completed job, re-reads the vertices NDJSON for the `source_id` order, pages the job's
//! chunk receipts, and reconstructs the `source_id -> encoded vertex id` mapping by consuming
//! `len(allocated_vertex_ids)` rows per receipt in `chunk_index` order — receipts are the only
//! ground truth because Router commits budget-fitting prefixes. A file `embed text` wrote starts
//! with an `embedded_with` line naming the model and image, so `--model` and `--model-image` are
//! only needed for files from elsewhere. Every input is validated and digested before any remote
//! call.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, IsTerminal};
use std::path::{Path, PathBuf};
use std::time::Duration;

use candid::{CandidType, Encode};
use clap::Args;
use gleaph_bulk_load_api::{
    BulkLoadChunkReceiptV1, BulkLoadJobId, BulkLoadPublicStateV1, BulkLoadStatusPage,
};
use gleaph_graph_kernel::federation::RouterError;
use gleaph_graph_kernel::vector_index::{
    VertexEmbeddingIngestionResult, VertexEmbeddingProjectionOutcome,
};
use gleaph_message_sizing::{FitError, SizeHint, SizingPolicy, adaptive_fitting_prefix};
use gleaph_routing_wire::EmbeddingModelId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::progress::ProgressLine;

pub mod text;
use crate::remote::RemoteTransport;

/// Bounded status paging, mirroring `load`.
const STATUS_PAGE_SIZE: u32 = 64;

/// `gleaph embed ingest` command-line arguments (mirrors the `load` remote conventions).
#[derive(Debug, Args)]
pub struct EmbedIngestArgs {
    /// NDJSON vertices file in the same row order used for the completed bulk load; needed only
    /// for lines that name their vertex by `source_id`.
    #[arg(long, value_name = "FILE")]
    pub vertices: Option<PathBuf>,
    /// NDJSON embeddings rows: `{"source_id": "...", "values": [<number>...]}`, or `vertex` (the
    /// element id in hex) in place of `source_id`.
    #[arg(long, value_name = "FILE")]
    pub embeddings: PathBuf,
    /// Router canister principal (required unless supplied by `GLEAPH_CANISTER` or `gleaph.toml`).
    #[arg(long, value_name = "PRINCIPAL")]
    pub canister: Option<String>,
    /// Logical graph name holding the registered vector index.
    #[arg(long, value_name = "NAME")]
    pub graph: Option<String>,
    /// Registered embedding (property) name; defaults to `embedding` (the DDL-interned name).
    #[arg(long, value_name = "NAME", default_value = "embedding")]
    pub embedding_name: String,
    /// The model the embeddings come from, when the index names one (`OPTIONS { model: ... }`)
    /// and the file has no `embedded_with` line; the Router rejects vectors whose model is not
    /// the index's.
    #[arg(long, value_name = "MODEL", value_parser = parse_model, requires = "model_image")]
    pub model: Option<EmbeddingModelId>,
    /// SHA-256 (hex) of the model image the embeddings come from, as `embed text` prints it. The
    /// index records it on the first ingest and embeds text queries with it (ADR 0155).
    #[arg(long, value_name = "SHA256", value_parser = parse_sha256, requires = "model")]
    pub model_image: Option<[u8; 32]>,
    /// Completed durable bulk-load job, as `SESSION:SEQ` (printed by `gleaph load`), whose
    /// receipts define the id mapping of `source_id` lines. Defaults to the job the
    /// `--state-file` records.
    #[arg(long, value_name = "SESSION:SEQ", value_parser = crate::load::parse_job)]
    pub job: Option<BulkLoadJobId>,
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(short = 'n', long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// PEM file containing a Secp256k1 identity.
    #[arg(long, value_name = "PATH")]
    pub identity: Option<PathBuf>,
    /// Fetch the network root key before querying a custom endpoint.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub fetch_root_key: Option<bool>,
    /// Load state file recording the job (`[load] state_file`).
    #[arg(long, value_name = "PATH")]
    pub state_file: Option<PathBuf>,
}

/// Parse a model image SHA-256 written as 64 hex digits.
///
/// # Errors
///
/// Says what is wrong when `text` is not 64 hex digits.
pub fn parse_sha256(text: &str) -> Result<[u8; 32], String> {
    let digits = text.as_bytes();
    if digits.len() != 64 {
        return Err(format!(
            "a SHA-256 is 64 hex digits, not {} characters",
            digits.len()
        ));
    }
    let mut sha = [0u8; 32];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, pair) in sha.iter_mut().zip(pairs) {
        let pair = std::str::from_utf8(pair).map_err(|_| "not hex".to_owned())?;
        *byte = u8::from_str_radix(pair, 16).map_err(|_| format!("{text:?} is not hex"))?;
    }
    Ok(sha)
}

/// Parse a `--model` name as DDL writes it.
///
/// # Errors
///
/// Names the known models when `name` is none of them.
pub fn parse_model(name: &str) -> Result<EmbeddingModelId, String> {
    EmbeddingModelId::from_name(name).ok_or_else(|| {
        let known: Vec<&str> = EmbeddingModelId::ALL
            .iter()
            .map(|model| model.name())
            .collect();
        format!(
            "unknown model {name:?}; expected one of {}",
            known.join(", ")
        )
    })
}

/// Failures raised by `gleaph embed ingest`, mapped to the documented exit codes:
/// 1 operator action, 2 input validation, 3 remote/auth.
#[derive(Debug, Error)]
pub enum EmbedError {
    /// Missing or invalid command-line arguments or state file (exit code 2).
    #[error("{0}")]
    Usage(String),
    /// An input file cannot be read or validated, or a batch cannot be encoded (exit code 2).
    #[error("{0}")]
    Artifact(String),
    /// Connection or wire-call failure, or an inconsistent Router response (exit code 3).
    #[error("{0}")]
    Remote(String),
    /// The Router rejected a call, the job is not Completed, or the inputs do not match the job's
    /// receipts (exit code 1).
    #[error("{0}")]
    Operator(String),
}

impl EmbedError {
    /// The process exit code for this failure: 1 operator action, 2 input validation, 3
    /// remote/auth.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            EmbedError::Usage(_) | EmbedError::Artifact(_) => 2,
            EmbedError::Remote(_) => 3,
            EmbedError::Operator(_) => 1,
        }
    }
}

// ──── input model ────

/// Which vertex an embeddings line belongs to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EmbeddingSubject {
    /// A row of the bulk load's vertices NDJSON, resolved through the job's receipts.
    Source(String),
    /// The vertex's encoded element id, as `ELEMENT_ID(v)` returns it.
    Vertex(Vec<u8>),
}

impl EmbeddingSubject {
    /// How the vertex is named in messages: its `source_id`, or its element id in hex.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Source(source_id) => source_id.clone(),
            Self::Vertex(id) => hex_digest(id),
        }
    }
}

/// The first line of an embeddings file `gleaph embed text` wrote: what the vectors were
/// embedded with, so `ingest` needs no `--model` and `--model-image`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmbeddedWithLine {
    pub(crate) embedded_with: EmbeddedWithFields,
}

/// The fields of [`EmbeddedWithLine`].
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmbeddedWithFields {
    /// The model, as DDL names it.
    pub(crate) model: String,
    /// The image's SHA-256 in hex.
    pub(crate) model_image: String,
}

/// One line of the embeddings NDJSON, as `gleaph embed text` writes it and `ingest` reads it:
/// the vertex (`source_id` or `vertex`, exactly one) and one vector (`values`) or the vertex's
/// passage vectors in order (`passages`), never both. The index ranks a vertex by its nearest
/// passage (ADR 0152). `late` carries each passage's token vectors for `RERANK`, in the index's
/// `late_interaction` format, concatenated in passage order (ADR 0157).
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EmbeddingLine {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) vertex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) values: Option<Vec<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) passages: Option<Vec<Vec<f64>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) late: Option<Vec<u32>>,
}

impl EmbeddingLine {
    /// A line for one vertex's vectors: `values` for one, `passages` for several.
    pub(crate) fn new(subject: EmbeddingSubject, mut vectors: Vec<Vec<f64>>) -> Self {
        let (source_id, vertex) = match subject {
            EmbeddingSubject::Source(source_id) => (Some(source_id), None),
            EmbeddingSubject::Vertex(id) => (None, Some(hex_digest(&id))),
        };
        let (values, passages) = if vectors.len() == 1 {
            (vectors.pop(), None)
        } else {
            (None, Some(vectors))
        };
        Self {
            source_id,
            vertex,
            values,
            passages,
            late: None,
        }
    }

    /// The line's vertex, or why it names none or two.
    fn subject(&self) -> Result<EmbeddingSubject, String> {
        match (&self.source_id, &self.vertex) {
            (Some(source_id), None) if !source_id.is_empty() => {
                Ok(EmbeddingSubject::Source(source_id.clone()))
            }
            (Some(_), None) => Err("source_id must not be empty".into()),
            (None, Some(vertex)) => parse_hex(vertex)
                .filter(|id| !id.is_empty())
                .map(EmbeddingSubject::Vertex)
                .ok_or_else(|| format!("vertex {vertex:?} is not a hex element id")),
            _ => Err("give exactly one of source_id and vertex".into()),
        }
    }

    /// The same line carrying the passages' token vectors for `RERANK`.
    pub(crate) fn with_late(self, late: Vec<u32>) -> Self {
        Self {
            late: Some(late),
            ..self
        }
    }

    /// The line's vectors, or `None` when it has both fields or neither.
    fn vectors(&self) -> Option<Vec<Vec<f64>>> {
        match (&self.values, &self.passages) {
            (Some(values), None) => Some(vec![values.clone()]),
            (None, Some(passages)) => Some(passages.clone()),
            _ => None,
        }
    }
}

/// One validated NDJSON embedding row.
#[derive(Clone, Debug)]
pub struct EmbeddingRow {
    /// The vertex the row belongs to.
    pub subject: EmbeddingSubject,
    /// The embedding vector components: one vector, or the vertex's passage vectors
    /// concatenated in order.
    pub values: Vec<f32>,
    /// Each passage's token vectors for `RERANK`, concatenated in passage order; the Router checks
    /// the width against the index's format.
    pub late: Option<Vec<u32>>,
}

/// Most passage vectors one vertex may carry, as the vector index takes them.
const MAX_PASSAGES: usize = 1024;

/// Candid wire mirror of the Router's `AdminIngestVertexEmbeddingBatchArgs` record
/// (`crates/router/src/types.rs`): field names and order are the wire contract. Kept local so
/// the CLI client does not depend on the Router server crate; the PocketIC flow test proves the
/// shape against the live endpoint.
#[derive(CandidType, Serialize, Clone, Debug)]
pub struct AdminIngestVertexEmbeddingBatchArgs {
    /// Logical graph holding the registered vector index.
    pub logical_graph_name: String,
    /// Registered embedding (property) name.
    pub embedding_name: String,
    /// The model the vectors were embedded with; the Router requires the index's model.
    pub model: Option<EmbeddingModelId>,
    /// SHA-256 of the model image the vectors were embedded with (ADR 0155).
    pub model_image: Option<[u8; 32]>,
    /// The embeddings of this batch.
    pub items: Vec<AdminIngestVertexEmbeddingBatchItem>,
}

/// One embedding of [`AdminIngestVertexEmbeddingBatchArgs`]; field order is the wire contract.
#[derive(CandidType, Serialize, Clone, Debug)]
pub struct AdminIngestVertexEmbeddingBatchItem {
    /// The target vertex's opaque encoded id, from the load receipts.
    pub encoded_vertex_id: Vec<u8>,
    /// The embedding vector components.
    pub values: Vec<f32>,
    /// Each passage's token vectors for `RERANK` (ADR 0157).
    pub late: Option<Vec<u32>>,
}

// ──── transport ────

/// Router endpoints consumed by one ingest run. The outer `Result` is a transport failure; the
/// inner `Result` is the decoded Router envelope.
pub trait EmbedIngestTransport {
    /// Read one page of the bulk-load job's status and chunk receipts (`bulk_load_status`),
    /// starting after `cursor` with at most `max_receipts` receipts.
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn status(
        &mut self,
        graph: Option<&str>,
        job: BulkLoadJobId,
        cursor: Option<u32>,
        max_receipts: u32,
    ) -> Result<Result<BulkLoadStatusPage, RouterError>, String>;

    /// Send one embedding batch (`ingest_vertex_embeddings`); the inner list holds one verdict
    /// per item, in order.
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn ingest_batch(
        &mut self,
        args: &AdminIngestVertexEmbeddingBatchArgs,
    ) -> Result<Result<Vec<Result<VertexEmbeddingIngestionResult, String>>, RouterError>, String>;
}

struct RouterEmbedTransport {
    remote: RemoteTransport,
}

impl RouterEmbedTransport {
    fn connect(
        canister: &str,
        network: &str,
        identity: Option<&Path>,
        fetch_root_key: bool,
        project_root: Option<&Path>,
    ) -> Result<Self, EmbedError> {
        let remote =
            RemoteTransport::connect(canister, network, identity, fetch_root_key, project_root)
                .map_err(EmbedError::Remote)?;
        Ok(Self { remote })
    }
}

impl EmbedIngestTransport for RouterEmbedTransport {
    fn status(
        &mut self,
        graph: Option<&str>,
        job: BulkLoadJobId,
        cursor: Option<u32>,
        max_receipts: u32,
    ) -> Result<Result<BulkLoadStatusPage, RouterError>, String> {
        // Multi-argument method: a tuple passed as one value would encode as a single record.
        self.remote.query_args(
            "bulk_load_status",
            (&graph.map(str::to_owned), &job, &cursor, &max_receipts),
        )
    }

    fn ingest_batch(
        &mut self,
        args: &AdminIngestVertexEmbeddingBatchArgs,
    ) -> Result<Result<Vec<Result<VertexEmbeddingIngestionResult, String>>, RouterError>, String>
    {
        self.remote.update("ingest_vertex_embeddings", args)
    }
}

// ──── input reading and validation ────

/// Bytes written as pairs of hex digits; `None` for anything else.
fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// A validated embeddings file.
#[derive(Debug)]
struct ScannedEmbeddings {
    rows: Vec<EmbeddingRow>,
    /// What the file's `embedded_with` line says the vectors were embedded with.
    embedded_with: Option<(EmbeddingModelId, [u8; 32])>,
}

/// The `embedded_with` line `line` holds, if it is one.
fn embedded_with_line(line: &str) -> Option<Result<(EmbeddingModelId, [u8; 32]), EmbedError>> {
    let header: EmbeddedWithLine = serde_json::from_str(line).ok()?;
    let fields = header.embedded_with;
    Some(
        parse_model(&fields.model)
            .and_then(|model| Ok((model, parse_sha256(&fields.model_image)?)))
            .map_err(|error| EmbedError::Artifact(format!("embedded_with line: {error}"))),
    )
}

/// Read every NDJSON embedding row, validate structural rules, and digest the raw bytes.
/// No remote call may happen before this succeeds.
fn scan_embeddings(path: &Path) -> Result<(ScannedEmbeddings, String), EmbedError> {
    let file = fs::File::open(path)
        .map_err(|error| EmbedError::Artifact(format!("read {path:?}: {error}")))?;
    let mut hasher = Sha256::new();
    let mut reader = BufReader::new(file);
    let mut rows: Vec<EmbeddingRow> = Vec::new();
    let mut embedded_with = None;
    let mut subjects: HashSet<EmbeddingSubject> = HashSet::new();
    let mut dimension: Option<usize> = None;
    let mut raw = String::new();
    let mut line_index = 0usize;
    loop {
        raw.clear();
        let n = reader
            .read_line(&mut raw)
            .map_err(|error| EmbedError::Artifact(format!("read {path:?}: {error}")))?;
        if n == 0 {
            break;
        }
        hasher.update(raw.as_bytes());
        line_index += 1;
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        if rows.is_empty()
            && embedded_with.is_none()
            && let Some(header) = embedded_with_line(line)
        {
            embedded_with = Some(header?);
            continue;
        }
        let row: EmbeddingLine = serde_json::from_str(line).map_err(|error| {
            EmbedError::Artifact(format!("parse {path:?} line {line_index}: {error}"))
        })?;
        let subject = row.subject().map_err(|error| {
            EmbedError::Artifact(format!("embeddings line {line_index}: {error}"))
        })?;
        if rows.first().is_some_and(|first| {
            std::mem::discriminant(&first.subject) != std::mem::discriminant(&subject)
        }) {
            return Err(EmbedError::Artifact(format!(
                "embeddings line {line_index}: every line must name its vertex the same way \
                 (source_id or vertex)"
            )));
        }
        if !subjects.insert(subject.clone()) {
            let field = match subject {
                EmbeddingSubject::Source(_) => "source_id",
                EmbeddingSubject::Vertex(_) => "vertex",
            };
            return Err(EmbedError::Artifact(format!(
                "duplicate embedding {field} {:?}",
                subject.label()
            )));
        }
        let vectors = row.vectors().ok_or_else(|| {
            EmbedError::Artifact(format!(
                "embeddings line {line_index}: give exactly one of values and passages"
            ))
        })?;
        if vectors.is_empty() || vectors.len() > MAX_PASSAGES {
            return Err(EmbedError::Artifact(format!(
                "embeddings line {line_index}: 1 to {MAX_PASSAGES} vectors expected, got {}",
                vectors.len()
            )));
        }
        let mut values = Vec::new();
        for vector in &vectors {
            if vector.is_empty() {
                return Err(EmbedError::Artifact(format!(
                    "embeddings line {line_index}: values must not be empty"
                )));
            }
            if let Some(expected) = dimension {
                if vector.len() != expected {
                    return Err(EmbedError::Artifact(format!(
                        "embeddings line {} carries a vector of {} values; earlier vectors carry {expected}",
                        line_index,
                        vector.len()
                    )));
                }
            } else {
                dimension = Some(vector.len());
            }
            for (index, value) in vector.iter().enumerate() {
                let converted = *value as f32;
                // Reject non-finite input and values that overflow the canonical F32 wire form.
                if !value.is_finite() || !converted.is_finite() {
                    return Err(EmbedError::Artifact(format!(
                        "embeddings line {line_index} value {index} is not finite"
                    )));
                }
                values.push(converted);
            }
        }
        let late = row.late;
        if late
            .as_ref()
            .is_some_and(|late| !late.len().is_multiple_of(vectors.len()))
        {
            return Err(EmbedError::Artifact(format!(
                "embeddings line {line_index}: late must hold the same number of words for each \
                 of its {} passages",
                vectors.len()
            )));
        }
        rows.push(EmbeddingRow {
            subject,
            values,
            late,
        });
    }
    if rows.is_empty() {
        return Err(EmbedError::Artifact("no embedding rows found".to_owned()));
    }
    Ok((
        ScannedEmbeddings {
            rows,
            embedded_with,
        },
        hex_digest(&hasher.finalize()),
    ))
}

/// Read the ordered `source_id` stream from the load's vertices NDJSON. Duplicates are
/// rejected: the ordinal-to-row mapping would otherwise be ambiguous.
fn read_vertex_source_ids(path: &Path) -> Result<Vec<String>, EmbedError> {
    let file = fs::File::open(path)
        .map_err(|error| EmbedError::Artifact(format!("read {path:?}: {error}")))?;
    let mut reader = BufReader::new(file);
    let mut ids = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut raw = String::new();
    let mut line_index = 0usize;
    loop {
        raw.clear();
        let n = reader
            .read_line(&mut raw)
            .map_err(|error| EmbedError::Artifact(format!("read {path:?}: {error}")))?;
        if n == 0 {
            break;
        }
        line_index += 1;
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }

        #[derive(Deserialize)]
        struct VertexSourceId {
            #[serde(rename = "source_id")]
            source_id: String,
        }
        let row: VertexSourceId = serde_json::from_str(line).map_err(|error| {
            EmbedError::Artifact(format!("parse {path:?} line {line_index}: {error}"))
        })?;
        if row.source_id.is_empty() {
            return Err(EmbedError::Artifact(format!(
                "vertices line {line_index}: source_id must not be empty"
            )));
        }
        if !seen.insert(row.source_id.clone()) {
            return Err(EmbedError::Artifact(format!(
                "duplicate vertex source_id {:?}",
                row.source_id
            )));
        }
        ids.push(row.source_id);
    }
    Ok(ids)
}

// ──── receipt walk (mapping reconstruction) ────

/// Reconstruct `source_id -> encoded vertex id` from the completed job's receipts.
///
/// Walk receipts in `chunk_index` order and consume exactly `len(allocated_vertex_ids)` rows
/// of the concatenated vertex-row stream per receipt. Edge-only chunks allocate nothing and
/// consume no rows. Fails closed when receipts and the vertex stream disagree (stale or
/// mismatched seeds), or when an embedding names a vertex that received no allocated id.
///
/// # Errors
///
/// Returns [`EmbedError::Remote`] when receipts are out of `chunk_index` order, and
/// [`EmbedError::Operator`] when the allocated id count differs from the vertex rows or an
/// embedding's `source_id` has no allocated id.
pub fn resolve_embedding_ids(
    vertex_source_ids: &[String],
    receipts: &[BulkLoadChunkReceiptV1],
    embeddings: &[EmbeddingRow],
) -> Result<Vec<ResolvedEmbedding>, EmbedError> {
    if receipts
        .windows(2)
        .any(|pair| pair[0].chunk_index >= pair[1].chunk_index)
    {
        return Err(EmbedError::Remote(
            "bulk-load receipts arrived out of chunk_index order".into(),
        ));
    }
    let allocated_total: usize = receipts
        .iter()
        .map(|row| row.receipt.allocated_vertex_ids.len())
        .sum();
    if allocated_total != vertex_source_ids.len() {
        return Err(EmbedError::Operator(format!(
            "receipts allocate {allocated_total} vertex ids but the vertices file holds {} rows; \
             the seeds and the load job do not match",
            vertex_source_ids.len(),
        )));
    }

    let mut id_by_source: HashMap<String, Vec<u8>> =
        HashMap::with_capacity(vertex_source_ids.len());
    let mut cursor = 0usize;
    for receipt in receipts {
        for encoded in &receipt.receipt.allocated_vertex_ids {
            let source_id = &vertex_source_ids[cursor];
            id_by_source.insert(source_id.clone(), encoded.clone());
            cursor += 1;
        }
    }

    embeddings
        .iter()
        .map(|row| {
            let label = row.subject.label();
            let encoded = match &row.subject {
                EmbeddingSubject::Source(source_id) => id_by_source.get(source_id),
                EmbeddingSubject::Vertex(_) => None,
            }
            .ok_or_else(|| {
                EmbedError::Operator(format!(
                    "embedding source_id {label:?} has no allocated vertex id in the completed load"
                ))
            })?;
            Ok(ResolvedEmbedding {
                label,
                encoded_vertex_id: encoded.clone(),
                values: row.values.clone(),
                late: row.late.clone(),
            })
        })
        .collect()
}

/// The rows of a file that names vertices by element id, as they go to the Router.
fn direct_embeddings(embeddings: &[EmbeddingRow]) -> Vec<ResolvedEmbedding> {
    embeddings
        .iter()
        .filter_map(|row| match &row.subject {
            EmbeddingSubject::Vertex(id) => Some(ResolvedEmbedding {
                label: row.subject.label(),
                encoded_vertex_id: id.clone(),
                values: row.values.clone(),
                late: row.late.clone(),
            }),
            EmbeddingSubject::Source(_) => None,
        })
        .collect()
}

/// One embedding resolved to its vertex's opaque 8-byte encoded id.
#[derive(Clone, Debug)]
pub struct ResolvedEmbedding {
    /// The vertex as messages name it: its `source_id`, or its element id in hex.
    pub label: String,
    /// The vertex's encoded id, from the job's receipts.
    pub encoded_vertex_id: Vec<u8>,
    /// The embedding vector components.
    pub values: Vec<f32>,
    /// Each passage's token vectors for `RERANK`.
    pub late: Option<Vec<u32>>,
}

// ──── batching ────

/// Router's vector-ingest outbox accepts at most this many rows before it has to drain.
/// The outbox drains asynchronously, so batches stay well under it and a batch that still
/// arrives early is retried instead of failing the whole ingest.
const MAX_OUTBOX_ROWS_PER_BATCH: usize = 512;
const OUTBOX_DRAIN_RETRY_ATTEMPTS: u32 = 12;
const OUTBOX_DRAIN_RETRY_DELAY: Duration = Duration::from_secs(5);

/// Fit the next candidate batch to the inter-canister payload bound using measured encoded
/// sizes (same policy family as `load`).
fn fitted_batch_sizes(
    total: usize,
    mut measure: impl FnMut(usize) -> Result<usize, EmbedError>,
) -> Result<Vec<usize>, EmbedError> {
    let mut sizes = Vec::new();
    let mut remaining = total;
    let mut hint: Option<SizeHint> = None;
    while remaining > 0 {
        let candidate_window = remaining;
        let fitted = adaptive_fitting_prefix(
            candidate_window,
            hint,
            SizingPolicy::inter_canister(),
            &mut measure,
        )
        .map_err(|error| match error {
            FitError::Measure(error) => error,
            FitError::NoEntryFits { .. } => EmbedError::Artifact(
                "an embedding batch does not fit the payload bound even with one item".into(),
            ),
        })?
        .expect("non-empty candidate window");
        sizes.push(fitted.entry_count);
        hint = Some(SizeHint::new(fitted.entry_count));
        remaining -= fitted.entry_count;
    }
    Ok(sizes)
}

/// The Router call that ingests `items` for `plan`.
fn batch_args(
    plan: &IngestPlan<'_>,
    items: &[ResolvedEmbedding],
) -> AdminIngestVertexEmbeddingBatchArgs {
    AdminIngestVertexEmbeddingBatchArgs {
        logical_graph_name: plan.graph_name.to_owned(),
        embedding_name: plan.embedding_name.to_owned(),
        model: plan.model,
        model_image: plan.model_image,
        items: items
            .iter()
            .map(|item| AdminIngestVertexEmbeddingBatchItem {
                encoded_vertex_id: item.encoded_vertex_id.clone(),
                values: item.values.clone(),
                late: item.late.clone(),
            })
            .collect(),
    }
}

fn encode_batch_measure(
    plan: &IngestPlan<'_>,
    items: &[ResolvedEmbedding],
) -> Result<usize, EmbedError> {
    Encode!(&batch_args(plan, items))
        .map(|bytes| bytes.len())
        .map_err(|error| EmbedError::Artifact(format!("encode ingest batch: {error}")))
}

/// Outcome of one ingest run over all batches.
#[derive(Debug, Default)]
pub struct IngestSummary {
    /// Embeddings sent to the Router.
    pub attempted: usize,
    /// Embeddings the Router projected into the index immediately.
    pub applied: usize,
    /// Embeddings accepted but whose projection is still pending.
    pub pending: usize,
    /// Rejected embeddings as `(vertex label, Router reason)`.
    pub failures: Vec<(String, String)>,
}

/// Dispatch every resolved embedding in payload-fitted sequential batches, collecting per-item
/// outcomes. A transport failure aborts immediately; per-item Router verdicts accumulate.
fn ingest_resolved<T: EmbedIngestTransport>(
    resolved: &[ResolvedEmbedding],
    transport: &mut T,
    plan: &IngestPlan<'_>,
    progress: &mut ProgressLine,
) -> Result<IngestSummary, EmbedError> {
    // Precompute the batch plan once so the progress denominator is exact.
    let measure = |count: usize| -> Result<usize, EmbedError> {
        encode_batch_measure(plan, &resolved[..count])
    };
    let sizes = fitted_batch_sizes(resolved.len(), measure)?;
    // Payload fitting bounds bytes, not rows; the Router's outbox bounds rows.
    let mut capped_sizes = Vec::with_capacity(sizes.len());
    for size in sizes {
        let mut left = size;
        while left > 0 {
            let step = left.min(MAX_OUTBOX_ROWS_PER_BATCH);
            capped_sizes.push(step);
            left -= step;
        }
    }
    let sizes = capped_sizes;

    let mut summary = IngestSummary::default();
    let mut offset = 0usize;
    for size in sizes {
        let batch = &resolved[offset..offset + size];
        offset += size;
        let args = batch_args(plan, batch);
        let mut attempt = 0;
        let results = loop {
            match transport.ingest_batch(&args).map_err(EmbedError::Remote)? {
                Ok(results) => break results,
                Err(error)
                    if error.to_string().contains("outbox capacity")
                        && attempt < OUTBOX_DRAIN_RETRY_ATTEMPTS =>
                {
                    attempt += 1;
                    std::thread::sleep(OUTBOX_DRAIN_RETRY_DELAY);
                }
                Err(error) => {
                    return Err(EmbedError::Remote(format!(
                        "Router rejected ingest_vertex_embeddings: {error}"
                    )));
                }
            }
        };
        if results.len() != batch.len() {
            return Err(EmbedError::Remote(format!(
                "ingest_vertex_embeddings returned {} results for {} items",
                results.len(),
                batch.len()
            )));
        }
        for (item, outcome) in batch.iter().zip(results) {
            summary.attempted += 1;
            match outcome {
                Ok(result) => match result.projection_outcome {
                    VertexEmbeddingProjectionOutcome::Applied => summary.applied += 1,
                    VertexEmbeddingProjectionOutcome::Pending => summary.pending += 1,
                },
                Err(reason) => summary.failures.push((item.label.clone(), reason)),
            }
        }
        let percent = (summary.attempted.saturating_mul(100) / resolved.len()) as u8;
        progress.render(
            percent,
            &format!("embedding {} / {}", summary.attempted, resolved.len()),
        );
    }
    Ok(summary)
}

// ──── entry point ────

/// Page the full receipt list of `job`, requiring a terminal Completed state.
fn completed_receipts<T: EmbedIngestTransport>(
    transport: &mut T,
    graph: Option<&str>,
    job: BulkLoadJobId,
) -> Result<Vec<BulkLoadChunkReceiptV1>, EmbedError> {
    let shown = crate::load::format_job(job);
    let mut receipts = Vec::new();
    let mut cursor: Option<u32> = None;
    let page: BulkLoadStatusPage = loop {
        let result = transport
            .status(graph, job, cursor, STATUS_PAGE_SIZE)
            .map_err(EmbedError::Remote)?;
        let next = match result {
            Ok(page) => page,
            Err(RouterError::NotFound(_)) => {
                return Err(EmbedError::Operator(format!(
                    "no bulk-load job {shown} is held; run `gleaph load` first"
                )));
            }
            Err(error) => {
                return Err(EmbedError::Remote(format!(
                    "bulk_load_status rejected: {error}"
                )));
            }
        };
        receipts.extend(next.receipts.iter().cloned());
        match next.next_receipt_cursor {
            Some(next_cursor) => cursor = Some(next_cursor),
            None => break next,
        }
    };
    match page.state {
        BulkLoadPublicStateV1::Completed => Ok(receipts),
        BulkLoadPublicStateV1::Failed { reason } => Err(EmbedError::Operator(format!(
            "bulk-load job {shown} failed: {reason}"
        ))),
        BulkLoadPublicStateV1::Aborted => Err(EmbedError::Operator(format!(
            "bulk-load job {shown} was aborted"
        ))),
        other => Err(EmbedError::Operator(format!(
            "bulk-load job {shown} is still {other:?}; embeddings require a Completed job"
        ))),
    }
}

/// Everything one ingest run needs besides the transport.
pub struct IngestPlan<'a> {
    /// Logical graph holding the registered vector index.
    pub graph_name: &'a str,
    /// Registered embedding (property) name.
    pub embedding_name: &'a str,
    /// The model the embeddings come from; must be the index's model. The file's
    /// `embedded_with` line supplies it when this is `None`.
    pub model: Option<EmbeddingModelId>,
    /// SHA-256 of the model image the embeddings come from; must be the index's, once recorded.
    pub model_image: Option<[u8; 32]>,
    /// Where `source_id` lines find their vertices: the Completed bulk-load job whose receipts
    /// define the id mapping, and its vertices NDJSON. `None` when the lines name element ids.
    pub load: Option<LoadedVertices<'a>>,
    /// NDJSON embeddings file.
    pub embeddings_path: &'a Path,
}

/// A completed bulk load whose vertices `source_id` lines name.
#[derive(Clone, Copy)]
pub struct LoadedVertices<'a> {
    /// The Completed bulk-load job whose receipts define the id mapping.
    pub job: BulkLoadJobId,
    /// NDJSON vertices file, in the row order of the completed load.
    pub vertices_path: &'a Path,
}

/// The model and image the vectors were embedded with: the flags, else the file's
/// `embedded_with` line; both, when they disagree, is an error.
fn embedded_with(
    plan: &IngestPlan<'_>,
    file: Option<(EmbeddingModelId, [u8; 32])>,
) -> Result<(Option<EmbeddingModelId>, Option<[u8; 32]>), EmbedError> {
    match (plan.model.zip(plan.model_image), file) {
        (Some(flags), Some(file)) if flags != file => Err(EmbedError::Usage(format!(
            "--model {} --model-image {} disagree with the file's embedded_with line ({} {})",
            flags.0.name(),
            hex_digest(&flags.1),
            file.0.name(),
            hex_digest(&file.1)
        ))),
        (Some(flags), _) | (None, Some(flags)) => Ok((Some(flags.0), Some(flags.1))),
        (None, None) => Ok((plan.model, plan.model_image)),
    }
}

/// Validate inputs, reconstruct the id mapping from the completed job's receipts, and dispatch
/// every embedding through `transport`. This is the full CLI ingest path minus connection
/// setup, so integration tests can inject a direct-call transport.
///
/// # Errors
///
/// Returns [`EmbedError::Artifact`] when an input file is unreadable or invalid,
/// [`EmbedError::Operator`] when the job is not Completed or its receipts do not match the
/// inputs, and [`EmbedError::Remote`] or [`EmbedError::Operator`] when a Router call fails or is
/// rejected. Per-item rejections are not errors; they land in [`IngestSummary::failures`].
pub fn run_with_transport<T: EmbedIngestTransport>(
    plan: &IngestPlan<'_>,
    transport: &mut T,
) -> Result<IngestSummary, EmbedError> {
    // Everything below happens only after full validation and digestion of both inputs.
    let (scanned, _digest) = scan_embeddings(plan.embeddings_path)?;
    let (model, model_image) = embedded_with(plan, scanned.embedded_with)?;
    let plan = &IngestPlan {
        model,
        model_image,
        ..*plan
    };
    let resolved = match (scanned.rows.first().map(|row| &row.subject), plan.load) {
        (Some(EmbeddingSubject::Source(_)), Some(load)) => {
            let vertex_source_ids = read_vertex_source_ids(load.vertices_path)?;
            let receipts = completed_receipts(transport, Some(plan.graph_name), load.job)?;
            resolve_embedding_ids(&vertex_source_ids, &receipts, &scanned.rows)?
        }
        (Some(EmbeddingSubject::Source(_)), None) => {
            return Err(EmbedError::Usage(
                "the embeddings name vertices by source_id: pass the load's --vertices and its \
                 --job (or --state-file)"
                    .into(),
            ));
        }
        _ => direct_embeddings(&scanned.rows),
    };
    let tty = std::io::stdout().is_terminal();
    let mut progress = ProgressLine::new(tty);
    let summary = ingest_resolved(&resolved, transport, plan, &mut progress)?;
    progress.close();
    Ok(summary)
}

/// Validate and run one `gleaph embed ingest` invocation. `project_root` is the `gleaph.toml`
/// directory, used to detect an icp-cli-managed network (dynamic gateway port).
///
/// # Errors
///
/// Returns [`EmbedError::Usage`] for a missing canister, graph or embedding name (or an
/// unreadable state file), [`EmbedError::Remote`] when the connection fails, and otherwise fails
/// as [`run_with_transport`] does.
pub fn execute(
    args: &EmbedIngestArgs,
    project_root: Option<&Path>,
) -> Result<IngestSummary, EmbedError> {
    let canister = args
        .canister
        .as_deref()
        .ok_or_else(|| EmbedError::Usage("--canister is required".into()))?;
    if args.embedding_name.is_empty() {
        return Err(EmbedError::Usage(
            "--embedding-name must not be empty".into(),
        ));
    }
    let graph_name = args.graph.as_deref().ok_or_else(|| {
        EmbedError::Usage(
            "--graph is required: the vector index resolves through the logical graph name".into(),
        )
    })?;
    let load = match &args.vertices {
        Some(vertices_path) => Some(LoadedVertices {
            job: requested_job(args)?,
            vertices_path,
        }),
        None => None,
    };

    let mut transport = RouterEmbedTransport::connect(
        canister,
        args.network
            .as_deref()
            .unwrap_or(crate::config::DEFAULT_NETWORK),
        args.identity.as_deref(),
        args.fetch_root_key.unwrap_or(false),
        project_root,
    )?;

    let plan = IngestPlan {
        graph_name,
        embedding_name: &args.embedding_name,
        model: args.model,
        model_image: args.model_image,
        load,
        embeddings_path: &args.embeddings,
    };
    run_with_transport(&plan, &mut transport)
}

/// The job to ingest against: `--job`, else the one the load state file records.
fn requested_job(args: &EmbedIngestArgs) -> Result<BulkLoadJobId, EmbedError> {
    if let Some(job) = args.job {
        return Ok(job);
    }
    let missing = || {
        EmbedError::Usage(
            "name the completed bulk-load job with --job SESSION:SEQ (printed by `gleaph load`) \
             or point --state-file at the load's state file"
                .into(),
        )
    };
    let Some(path) = &args.state_file else {
        return Err(missing());
    };
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(missing()),
        Err(error) => {
            return Err(EmbedError::Usage(format!(
                "state file {path:?} is unreadable: {error}"
            )));
        }
    };
    #[derive(Deserialize)]
    struct StateJobOnly {
        job: BulkLoadJobId,
    }
    let state: StateJobOnly = serde_json::from_slice(&bytes)
        .map_err(|error| EmbedError::Usage(format!("state file {path:?} is invalid: {error}")))?;
    Ok(state.job)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_bulk_load_api::AtomicInsertReceiptV1;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn model_image_shas_are_64_hex_digits() {
        let text = "00ff".repeat(16);
        let sha = parse_sha256(&text).unwrap();
        assert_eq!(sha[0], 0x00);
        assert_eq!(sha[1], 0xff);
        assert!(parse_sha256("00ff").is_err());
        assert!(parse_sha256(&"zz".repeat(32)).is_err());
    }

    fn temp_path(tag: &str) -> PathBuf {
        let nonce = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "gleaph-cli-embed-{}-{nonce}-{tag}",
            std::process::id()
        ))
    }

    fn embedding_row(source_id: &str, values: &[f32]) -> EmbeddingRow {
        EmbeddingRow {
            subject: EmbeddingSubject::Source(source_id.to_owned()),
            values: values.to_vec(),
            late: None,
        }
    }

    /// One vertex-allocating receipt committing `ids` (each id one distinct byte vector).
    fn vertex_receipt(chunk_index: u32, ids: &[[u8; 8]]) -> BulkLoadChunkReceiptV1 {
        BulkLoadChunkReceiptV1 {
            chunk_index,
            receipt: AtomicInsertReceiptV1 {
                logical_operation_count: ids.len() as u64,
                logical_vertex_count: ids.len() as u64,
                logical_edge_count: 0,
                allocated_vertex_ids: ids.iter().map(|id| id.to_vec()).collect(),
            },
            updated_row_count: 0,
        }
    }

    /// One edge-only receipt: it allocates nothing and consumes no vertex rows.
    fn edge_receipt(chunk_index: u32) -> BulkLoadChunkReceiptV1 {
        BulkLoadChunkReceiptV1 {
            chunk_index,
            receipt: AtomicInsertReceiptV1 {
                logical_operation_count: 1,
                logical_vertex_count: 0,
                logical_edge_count: 1,
                allocated_vertex_ids: Vec::new(),
            },
            updated_row_count: 0,
        }
    }

    fn vertices() -> Vec<String> {
        ["a", "b", "c", "d"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn sample_embeddings() -> Vec<EmbeddingRow> {
        vec![
            embedding_row("a", &[0.25, -0.5]),
            embedding_row("d", &[1.0, 2.0]),
        ]
    }

    #[test]
    fn mapping_reconstruction_survives_prefix_committed_and_edge_only_chunks() {
        // Router committed a budget-fitting *prefix* of chunk 0 (2 of 3 proposed rows), then an
        // edge-only chunk, then the remaining two vertex rows. Receipts are the ground truth,
        // so ordinal order — not proposal order — must drive the mapping.
        let id = |seed: u8| [seed; 8];
        let receipts = vec![
            vertex_receipt(0, &[id(1), id(2)]),
            edge_receipt(1),
            vertex_receipt(2, &[id(3), id(4)]),
        ];
        let resolved =
            resolve_embedding_ids(&vertices(), &receipts, &sample_embeddings()).expect("resolve");
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].label, "a");
        assert_eq!(resolved[0].encoded_vertex_id, id(1).to_vec());
        assert_eq!(resolved[1].label, "d");
        assert_eq!(resolved[1].encoded_vertex_id, id(4).to_vec());
        assert_eq!(resolved[0].values, vec![0.25, -0.5]);
    }

    #[test]
    fn allocation_count_mismatch_fails_closed() {
        // Only three of four rows received ids: a stale/mismatched seed set must be rejected
        // before any remote call rather than silently dropping the tail row.
        let receipts = vec![vertex_receipt(0, &[[1; 8], [2; 8], [3; 8]])];
        let error = resolve_embedding_ids(&vertices(), &receipts, &sample_embeddings())
            .expect_err("mismatched totals must fail");
        assert!(
            error.to_string().contains("do not match"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn out_of_order_receipts_fail_closed() {
        let receipts = vec![vertex_receipt(2, &[[1; 8]]), vertex_receipt(0, &[[2; 8]])];
        let error = resolve_embedding_ids(&["a".to_owned()], &receipts, &[])
            .expect_err("unordered receipts must fail");
        assert!(
            error.to_string().contains("chunk_index order"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn missing_embedding_source_id_fails_closed() {
        let receipts = vec![vertex_receipt(0, &[[1; 8], [2; 8], [3; 8], [4; 8]])];
        let embeddings = vec![embedding_row("not-loaded", &[1.0])];
        let error = resolve_embedding_ids(&vertices(), &receipts, &embeddings)
            .expect_err("unknown embedding source must fail");
        assert!(
            error
                .to_string()
                .contains(r#""not-loaded" has no allocated vertex id"#),
            "unexpected error: {error}"
        );
    }

    fn write_embeddings(path: &Path, body: &str) -> PathBuf {
        fs::write(path, body).expect("write embeddings fixture");
        path.to_owned()
    }

    #[test]
    fn scan_rejects_duplicate_source_ids_ragged_rows_and_non_finite_values() {
        // Duplicate source_id.
        let path = write_embeddings(
            &temp_path("dup"),
            r#"{"source_id":"a","values":[1.0]}
{"source_id":"a","values":[2.0]}
"#,
        );
        let error = scan_embeddings(&path).expect_err("duplicate must fail");
        assert!(error.to_string().contains("duplicate embedding source_id"));

        // Ragged row lengths across rows.
        let path = write_embeddings(
            &temp_path("ragged"),
            r#"{"source_id":"a","values":[1.0,2.0]}
{"source_id":"b","values":[1.0]}
"#,
        );
        let error = scan_embeddings(&path).expect_err("ragged lengths must fail");
        assert!(
            error.to_string().contains("earlier vectors carry 2"),
            "unexpected error: {error}"
        );

        // NaN is not valid JSON, so it fails at parse time; f64-parsed infinities fail the
        // finite check.
        let path = write_embeddings(&temp_path("nan"), r#"{"source_id":"a","values":[NaN]}"#);
        let error = scan_embeddings(&path).expect_err("NaN must fail");
        assert!(
            error.to_string().contains("parse"),
            "NaN must be rejected as unparsable input, got: {error}"
        );

        // Overflow beyond canonical F32 range.
        let path = write_embeddings(
            &temp_path("overflow"),
            r#"{"source_id":"a","values":[1e40]}"#,
        );
        let error = scan_embeddings(&path).expect_err("f64 overflow into f32 must fail");
        assert!(error.to_string().contains("not finite"));

        // f64 exponent overflow is rejected by the strict JSON number grammar itself.
        let path = write_embeddings(&temp_path("inf"), r#"{"source_id":"a","values":[1e400]}"#);
        let error = scan_embeddings(&path).expect_err("out-of-range value must fail");
        assert!(
            error.to_string().contains("out of range"),
            "unexpected error: {error}"
        );

        // Empty values list.
        let path = write_embeddings(&temp_path("empty"), r#"{"source_id":"a","values":[]}"#);
        let error = scan_embeddings(&path).expect_err("empty values must fail");
        assert!(error.to_string().contains("must not be empty"));
        // Passages: each must have the index's width; a line holds values or passages.
        let path = write_embeddings(
            &temp_path("passages"),
            r#"{"source_id":"a","values":[1.0,2.0]}
{"source_id":"b","passages":[[3.0,4.0],[5.0,6.0]]}
"#,
        );
        let (scanned, _) = scan_embeddings(&path).expect("passages");
        assert_eq!(scanned.rows[1].values, vec![3.0, 4.0, 5.0, 6.0]);
        let path = write_embeddings(
            &temp_path("ragged_passage"),
            r#"{"source_id":"b","passages":[[3.0,4.0],[5.0]]}"#,
        );
        let error = scan_embeddings(&path).expect_err("ragged passage must fail");
        assert!(
            error.to_string().contains("earlier vectors carry 2"),
            "{error}"
        );
        let path = write_embeddings(
            &temp_path("both"),
            r#"{"source_id":"b","values":[1.0],"passages":[[1.0]]}"#,
        );
        let error = scan_embeddings(&path).expect_err("both fields must fail");
        assert!(error.to_string().contains("exactly one"), "{error}");
    }

    #[test]
    fn scan_reads_the_embedded_with_line_and_element_id_lines() {
        let sha = "ab".repeat(32);
        let path = write_embeddings(
            &temp_path("vertex"),
            &format!(
                "{{\"embedded_with\":{{\"model\":\"bekko-embedding-v1-a8m\",\"model_image\":\"{sha}\"}}}}\n\
                 {{\"vertex\":\"0102030405060708\",\"values\":[1.0]}}\n"
            ),
        );
        let (scanned, _) = scan_embeddings(&path).expect("scan");
        let (model, image) = scanned.embedded_with.expect("embedded_with");
        assert_eq!(model.name(), "bekko-embedding-v1-a8m");
        assert_eq!(image, [0xab; 32]);
        let resolved = direct_embeddings(&scanned.rows);
        assert_eq!(resolved[0].encoded_vertex_id, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(resolved[0].label, "0102030405060708");

        // Lines naming vertices both ways, a line naming both, and a bad id are refused.
        for (tag, body, expected) in [
            (
                "mixed",
                "{\"vertex\":\"01\",\"values\":[1.0]}\n{\"source_id\":\"a\",\"values\":[1.0]}\n",
                "the same way",
            ),
            (
                "both",
                "{\"vertex\":\"01\",\"source_id\":\"a\",\"values\":[1.0]}\n",
                "exactly one of source_id and vertex",
            ),
            (
                "bad",
                "{\"vertex\":\"0g\",\"values\":[1.0]}\n",
                "not a hex element id",
            ),
        ] {
            let path = write_embeddings(&temp_path(tag), body);
            let error = scan_embeddings(&path).expect_err(tag).to_string();
            assert!(error.contains(expected), "{tag}: {error}");
        }
    }

    #[test]
    fn flags_and_the_embedded_with_line_must_agree() {
        let model = EmbeddingModelId::ALL[0];
        let plan = |image: Option<[u8; 32]>| IngestPlan {
            graph_name: "g",
            embedding_name: "e",
            model: image.map(|_| model),
            model_image: image,
            load: None,
            embeddings_path: Path::new("e.jsonl"),
        };
        let file = Some((model, [1; 32]));
        assert_eq!(
            embedded_with(&plan(None), file).unwrap(),
            (Some(model), Some([1; 32]))
        );
        assert_eq!(
            embedded_with(&plan(Some([1; 32])), file).unwrap(),
            (Some(model), Some([1; 32]))
        );
        assert!(embedded_with(&plan(Some([2; 32])), file).is_err());
        assert_eq!(embedded_with(&plan(None), None).unwrap(), (None, None));
    }

    #[test]
    fn scan_digests_the_raw_bytes_for_state_identity() {
        let path = write_embeddings(
            &temp_path("digest"),
            "{\"source_id\":\"a\",\"values\":[1.0]}\n",
        );
        let (scanned, digest) = scan_embeddings(&path).expect("scan");
        let rows = scanned.rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].values, vec![1.0f32]);
        assert_eq!(digest.len(), 64, "digest must be sha256 hex");
    }

    #[test]
    fn batch_plan_splits_under_a_tiny_payload_bound() {
        // A bound where two items never fit forces single-item batches; a roomy bound keeps
        // everything in one call.
        let tiny = |_count: usize| -> Result<usize, EmbedError> {
            Ok(if _count >= 2 { usize::MAX / 2 } else { 128 })
        };
        assert_eq!(
            fitted_batch_sizes(4, tiny).expect("tiny plan"),
            vec![1, 1, 1, 1],
            "the wrong implementation that ignores the measured bound would emit one batch"
        );

        let roomy = |count: usize| -> Result<usize, EmbedError> { Ok(count * 64) };
        assert_eq!(fitted_batch_sizes(4, roomy).expect("roomy plan"), vec![4]);
    }

    struct FakeEmbedTransport {
        status_pages: std::collections::VecDeque<Result<BulkLoadStatusPage, RouterError>>,
        ingest_verdicts: std::collections::VecDeque<
            Result<Vec<Result<VertexEmbeddingIngestionResult, String>>, RouterError>,
        >,
        status_calls: Vec<String>,
        ingested_batches: Vec<Vec<String>>,
    }

    impl FakeEmbedTransport {
        fn completed_page(receipts: Vec<BulkLoadChunkReceiptV1>) -> BulkLoadStatusPage {
            BulkLoadStatusPage {
                state: BulkLoadPublicStateV1::Completed,
                next_chunk_index: receipts.len() as u32,
                committed_chunk_count: receipts.len() as u32,
                completed_chunk_count: receipts.len() as u32,
                terminal_at_ns: Some(1),
                expires_at_ns: None,
                next_receipt_cursor: None,
                receipts,
            }
        }
    }

    impl EmbedIngestTransport for FakeEmbedTransport {
        fn status(
            &mut self,
            graph: Option<&str>,
            job: BulkLoadJobId,
            cursor: Option<u32>,
            max_receipts: u32,
        ) -> Result<Result<BulkLoadStatusPage, RouterError>, String> {
            self.status_calls.push(format!(
                "status:{graph:?}:{}:{cursor:?}:{max_receipts}",
                crate::load::format_job(job)
            ));
            Ok(self.status_pages.pop_front().expect("queue a status page"))
        }

        fn ingest_batch(
            &mut self,
            args: &AdminIngestVertexEmbeddingBatchArgs,
        ) -> Result<Result<Vec<Result<VertexEmbeddingIngestionResult, String>>, RouterError>, String>
        {
            self.ingested_batches.push(
                args.items
                    .iter()
                    .map(|item| String::from_utf8_lossy(&item.encoded_vertex_id).into_owned())
                    .collect(),
            );
            Ok(self
                .ingest_verdicts
                .pop_front()
                .expect("queue an ingest verdict"))
        }
    }

    #[test]
    fn non_terminal_job_fails_closed_before_any_ingest_call() {
        let mut transport = FakeEmbedTransport {
            status_pages: std::collections::VecDeque::from([Ok(BulkLoadStatusPage {
                state: BulkLoadPublicStateV1::FinalizePending,
                ..FakeEmbedTransport::completed_page(Vec::new())
            })]),
            ingest_verdicts: std::collections::VecDeque::new(),
            status_calls: Vec::new(),
            ingested_batches: Vec::new(),
        };
        let error = completed_receipts(
            &mut transport,
            Some("knowledge"),
            BulkLoadJobId { session: 1, seq: 0 },
        )
        .expect_err("a running job must not admit ingestion");
        assert!(
            error.to_string().contains("still FinalizePending"),
            "unexpected error: {error}"
        );
        assert!(
            transport.ingested_batches.is_empty(),
            "no embedding may be dispatched against a non-terminal job"
        );
    }
}
