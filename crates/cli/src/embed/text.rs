//! `gleaph embed text` — embed vertex text with the deployment's own model (ADR 0148).
//!
//! The model image is the one the active release carries: downloaded from Provision (and cached
//! by its SHA-256) and run with glev-infer, the code the inference canister embeds query text
//! with. Text is embedded whole, as overlapping passages (ADR 0152); a vertex whose text fits
//! one passage gets one vector. The output is the embeddings NDJSON `gleaph embed ingest` reads,
//! so the two steps can be checked and rerun separately; ingest with `--model` set to the model
//! this command prints.

use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::Args;
use gleaph_sdk::embedding::EmbeddingError;
use gleaph_sdk::embedding::glev::{
    DEFAULT_PASSAGE_OVERLAP, DEFAULT_PASSAGE_TOKENS, EmbeddedPassage, GlevEmbedder,
    fetch_model_image,
};
use serde::Deserialize;

use super::{EmbedError, EmbeddingLine};
use crate::remote::RemoteTransport;

/// `gleaph embed text` command-line arguments.
#[derive(Debug, Args)]
pub struct EmbedTextArgs {
    /// NDJSON vertices file, in the `gleaph load` format.
    #[arg(long, value_name = "FILE")]
    pub vertices: PathBuf,
    /// Text property to embed; repeat to join several, in order, with a blank line.
    #[arg(long = "property", value_name = "NAME", required = true)]
    pub properties: Vec<String>,
    /// Where to write the embeddings NDJSON (one line per vertex: `values`, or `passages` for
    /// text longer than one passage).
    #[arg(long, value_name = "FILE")]
    pub out: PathBuf,
    /// Provision canister principal; defaults to the network's mapping (`gleaph network start`).
    #[arg(long, value_name = "PRINCIPAL")]
    pub provision: Option<String>,
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(short = 'n', long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// Fetch the network root key before querying a custom endpoint.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub fetch_root_key: Option<bool>,
    /// Directory holding downloaded model images; defaults to `~/.cache/gleaph/models`.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,
    /// Passage length in content tokens (the model's special tokens come on top).
    #[arg(long, value_name = "TOKENS", default_value_t = DEFAULT_PASSAGE_TOKENS)]
    pub passage_tokens: usize,
    /// Tokens shared by consecutive passages.
    #[arg(long, value_name = "TOKENS", default_value_t = DEFAULT_PASSAGE_OVERLAP)]
    pub passage_overlap: usize,
}

/// What one `gleaph embed text` run wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EmbedTextSummary {
    /// Vertices embedded.
    pub embedded: usize,
    /// Passage vectors written, over all vertices.
    pub passages: usize,
    /// Vertices with none of the requested properties, left out of the output.
    pub skipped: usize,
}

/// Downloads the model and embeds every vertex of `args.vertices`. Returns the model's name (for
/// `embed ingest --model`) and the summary.
///
/// # Errors
///
/// [`EmbedError::Usage`] without a Provision principal or with a passage shape the model cannot
/// take, [`EmbedError::Remote`] when the model cannot be fetched or loaded, and
/// [`EmbedError::Artifact`] for unreadable input or output.
pub fn execute(
    args: &EmbedTextArgs,
    project_root: Option<&Path>,
) -> Result<(&'static str, EmbedTextSummary), EmbedError> {
    let provision = args.provision.as_deref().ok_or_else(|| {
        EmbedError::Usage(
            "--provision is required when the network has no Provision mapping".into(),
        )
    })?;
    let cache_dir = match &args.cache_dir {
        Some(dir) => dir.clone(),
        None => default_cache_dir()?,
    };
    let transport = RemoteTransport::connect(
        provision,
        args.network
            .as_deref()
            .unwrap_or(crate::config::DEFAULT_NETWORK),
        None,
        args.fetch_root_key.unwrap_or(false),
        project_root,
    )
    .map_err(EmbedError::Remote)?;
    let principal = candid::Principal::from_text(provision)
        .map_err(|error| EmbedError::Usage(format!("invalid Provision principal: {error}")))?;
    let image = transport
        .block_on(fetch_model_image(&transport.agent(), principal, &cache_dir))
        .map_err(|error| EmbedError::Remote(error.to_string()))?;
    let embedder = GlevEmbedder::load(&image, args.passage_tokens.saturating_add(2))
        .map_err(|error| EmbedError::Remote(error.to_string()))?;
    let passages = embedder
        .passages(args.passage_tokens, args.passage_overlap)
        .map_err(|error| EmbedError::Usage(error.to_string()))?;

    let input = fs::File::open(&args.vertices)
        .map_err(|error| EmbedError::Artifact(format!("read {:?}: {error}", args.vertices)))?;
    let output = fs::File::create(&args.out)
        .map_err(|error| EmbedError::Artifact(format!("write {:?}: {error}", args.out)))?;
    let mut output = BufWriter::new(output);
    let summary = embed_rows(
        BufReader::new(input),
        &mut output,
        &args.properties,
        |text| passages.embed(text),
    )?;
    output
        .flush()
        .map_err(|error| EmbedError::Artifact(format!("write {:?}: {error}", args.out)))?;
    Ok((embedder.model().name(), summary))
}

/// `$XDG_CACHE_HOME/gleaph/models`, else `~/.cache/gleaph/models`.
fn default_cache_dir() -> Result<PathBuf, EmbedError> {
    std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .map(|base| base.join("gleaph").join("models"))
        .ok_or_else(|| EmbedError::Usage("set HOME or pass --cache-dir".into()))
}

/// One vertex row: its id and the properties that may hold text.
#[derive(Deserialize)]
struct VertexRow {
    source_id: String,
    #[serde(default)]
    properties: serde_json::Map<String, serde_json::Value>,
}

/// The vertex text to embed: each requested `Text` property, in order, joined by a blank line.
fn vertex_text(row: &VertexRow, properties: &[String]) -> Option<String> {
    let parts: Vec<&str> = properties
        .iter()
        .filter_map(|name| row.properties.get(name)?.get("Text")?.as_str())
        .filter(|text| !text.trim().is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Embeds every vertex of the NDJSON `input` that has text and writes one embeddings row each,
/// holding its passages' vectors.
fn embed_rows(
    input: impl BufRead,
    output: &mut impl Write,
    properties: &[String],
    embed: impl Fn(&str) -> Result<Vec<EmbeddedPassage>, EmbeddingError>,
) -> Result<EmbedTextSummary, EmbedError> {
    let mut summary = EmbedTextSummary::default();
    for (index, line) in input.lines().enumerate() {
        let line_number = index + 1;
        let line =
            line.map_err(|error| EmbedError::Artifact(format!("line {line_number}: {error}")))?;
        if line.trim().is_empty() {
            continue;
        }
        let row: VertexRow = serde_json::from_str(&line)
            .map_err(|error| EmbedError::Artifact(format!("line {line_number}: {error}")))?;
        let Some(text) = vertex_text(&row, properties) else {
            summary.skipped += 1;
            continue;
        };
        let passages = embed(&text)
            .map_err(|error| EmbedError::Artifact(format!("embed {:?}: {error}", row.source_id)))?;
        if passages.is_empty() {
            summary.skipped += 1;
            continue;
        }
        summary.passages += passages.len();
        let vectors = passages
            .into_iter()
            .map(|passage| passage.values.into_iter().map(f64::from).collect())
            .collect();
        serde_json::to_writer(&mut *output, &EmbeddingLine::new(row.source_id, vectors))
            .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))?;
        output
            .write_all(b"\n")
            .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))?;
        summary.embedded += 1;
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Splits text into 4-byte passages with the passage length as the vector.
    fn fake(text: &str) -> Result<Vec<EmbeddedPassage>, EmbeddingError> {
        Ok((0..text.len())
            .step_by(4)
            .map(|start| {
                let end = (start + 4).min(text.len());
                EmbeddedPassage {
                    values: vec![f32::from(u8::try_from(end - start).unwrap())],
                    start,
                    end,
                }
            })
            .collect())
    }

    #[test]
    fn rows_hold_one_vector_or_the_passages_and_skip_vertices_without_text() {
        let input = concat!(
            r#"{"source_id":"a","labels":["Doc"],"properties":{"title":{"Text":"Cats"},"body":{"Text":"Purr"}}}"#,
            "\n\n",
            r#"{"source_id":"b","labels":["Doc"],"properties":{"title":{"Text":"Dogs"}}}"#,
            "\n",
            r#"{"source_id":"c","labels":["Doc"],"properties":{"year":{"Int64":3}}}"#,
            "\n",
        );
        let mut output = Vec::new();
        let properties = vec!["title".to_owned(), "body".to_owned()];
        let summary = embed_rows(input.as_bytes(), &mut output, &properties, fake).unwrap();
        assert_eq!(
            summary,
            EmbedTextSummary {
                embedded: 2,
                passages: 4,
                skipped: 1
            }
        );
        let rows: Vec<serde_json::Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        // "Cats\n\nPurr" is 10 bytes: passages of 4, 4 and 2.
        assert_eq!(
            rows[0],
            serde_json::json!({"source_id": "a", "passages": [[4.0], [4.0], [2.0]]})
        );
        assert_eq!(
            rows[1],
            serde_json::json!({"source_id": "b", "values": [4.0]})
        );
    }

    #[test]
    fn a_malformed_row_names_its_line() {
        let error = embed_rows("{}\n".as_bytes(), &mut Vec::new(), &["t".to_owned()], fake)
            .expect_err("missing source_id");
        assert!(error.to_string().contains("line 1"), "{error}");
    }
}
