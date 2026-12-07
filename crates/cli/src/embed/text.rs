//! `gleaph embed text` — embed vertex text with the deployment's own model (ADR 0148).
//!
//! The model image is the one the active release carries: downloaded from Provision (and cached
//! by its SHA-256) and run with glev-infer, the code the inference canister embeds query text
//! with. Text is embedded whole, as overlapping passages (ADR 0152); a vertex whose text fits
//! one passage gets one vector. The output is the embeddings NDJSON `gleaph embed ingest` reads,
//! so the two steps can be checked and rerun separately; ingest with `--model` and
//! `--model-image` set to the model and image this command prints (ADR 0155).

use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use clap::Args;
use gleaph_sdk::embedding::EmbeddingError;
use gleaph_sdk::embedding::glev::{
    DEFAULT_PASSAGE_OVERLAP, DEFAULT_PASSAGE_TOKENS, EmbeddedPassage, GlevEmbedder, ImageChoice,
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
    /// SHA-256 (hex) of the model image to embed with, such as the one an existing index
    /// recorded; defaults to the active release's image (ADR 0155).
    #[arg(long, value_name = "SHA256", value_parser = super::parse_sha256)]
    pub image: Option<[u8; 32]>,
    /// Directory holding downloaded model images; defaults to `~/.cache/gleaph/models`.
    #[arg(long, value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,
    /// Passage length in content tokens (the model's special tokens come on top).
    #[arg(long, value_name = "TOKENS", default_value_t = DEFAULT_PASSAGE_TOKENS)]
    pub passage_tokens: usize,
    /// Tokens shared by consecutive passages.
    #[arg(long, value_name = "TOKENS", default_value_t = DEFAULT_PASSAGE_OVERLAP)]
    pub passage_overlap: usize,
    /// Threads for the forward passes; defaults to every available core. The vectors do not
    /// depend on it.
    #[arg(long, value_name = "N")]
    pub threads: Option<NonZeroUsize>,
    /// Also write each passage's token vectors (`late`), for an index created with
    /// `late_interaction` that `SEARCH … RERANK` reads (ADR 0157). About 2.3 KB per passage.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    pub late_interaction: Option<bool>,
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

/// What the vectors of one `gleaph embed text` run were embedded with: `embed ingest --model`
/// and `--model-image` take these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddedWith {
    /// The model, as DDL names it.
    pub model: &'static str,
    /// SHA-256 of the image.
    pub image: [u8; 32],
}

/// Downloads the model and embeds every vertex of `args.vertices`. Returns what the vectors were
/// embedded with and the summary.
///
/// # Errors
///
/// [`EmbedError::Usage`] without a Provision principal or with a passage shape the model cannot
/// take, [`EmbedError::Remote`] when the model cannot be fetched or loaded, and
/// [`EmbedError::Artifact`] for unreadable input or output.
pub fn execute(
    args: &EmbedTextArgs,
    project_root: Option<&Path>,
) -> Result<(EmbeddedWith, EmbedTextSummary), EmbedError> {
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
        .block_on(fetch_model_image(
            &transport.agent(),
            principal,
            &cache_dir,
            args.image.map_or(ImageChoice::Active, ImageChoice::Sha256),
        ))
        .map_err(|error| EmbedError::Remote(error.to_string()))?;
    let embedder = GlevEmbedder::load(&image, args.passage_tokens.saturating_add(2))
        .map_err(|error| EmbedError::Remote(error.to_string()))?;
    let mut passages = embedder
        .passages(args.passage_tokens, args.passage_overlap)
        .map_err(|error| EmbedError::Usage(error.to_string()))?;
    if let Some(threads) = args.threads {
        passages = passages.with_threads(threads);
    }
    if args.late_interaction.unwrap_or(false) {
        passages = passages
            .with_late_interaction()
            .map_err(|error| EmbedError::Usage(error.to_string()))?;
    }

    let input = fs::File::open(&args.vertices)
        .map_err(|error| EmbedError::Artifact(format!("read {:?}: {error}", args.vertices)))?;
    let output = fs::File::create(&args.out)
        .map_err(|error| EmbedError::Artifact(format!("write {:?}: {error}", args.out)))?;
    let mut output = BufWriter::new(output);
    let summary = embed_rows(
        BufReader::new(input),
        &mut output,
        &args.properties,
        |texts| passages.embed_batch(texts),
    )?;
    output
        .flush()
        .map_err(|error| EmbedError::Artifact(format!("write {:?}: {error}", args.out)))?;
    let embedded_with = EmbeddedWith {
        model: embedder.model().name(),
        image: embedder.image_sha256(),
    };
    Ok((embedded_with, summary))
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

/// Vertices embedded together, so the passages of short texts still fill every thread.
const BATCH_ROWS: usize = 64;

/// Embeds every vertex of the NDJSON `input` that has text and writes one embeddings row each,
/// holding its passages' vectors, in input order. `embed` takes a batch of texts and returns one
/// result per text, in order.
fn embed_rows(
    input: impl BufRead,
    output: &mut impl Write,
    properties: &[String],
    embed: impl Fn(&[&str]) -> Vec<Result<Vec<EmbeddedPassage>, EmbeddingError>>,
) -> Result<EmbedTextSummary, EmbedError> {
    let mut summary = EmbedTextSummary::default();
    let mut batch: Vec<(String, String)> = Vec::with_capacity(BATCH_ROWS);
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
        batch.push((row.source_id, text));
        if batch.len() == BATCH_ROWS {
            write_batch(&mut batch, output, &embed, &mut summary)?;
        }
    }
    write_batch(&mut batch, output, &embed, &mut summary)?;
    Ok(summary)
}

/// Embeds the `(source_id, text)` rows of `batch`, writes them, and empties the batch.
fn write_batch(
    batch: &mut Vec<(String, String)>,
    output: &mut impl Write,
    embed: &impl Fn(&[&str]) -> Vec<Result<Vec<EmbeddedPassage>, EmbeddingError>>,
    summary: &mut EmbedTextSummary,
) -> Result<(), EmbedError> {
    if batch.is_empty() {
        return Ok(());
    }
    let texts: Vec<&str> = batch.iter().map(|(_, text)| text.as_str()).collect();
    let results = embed(&texts);
    if results.len() != batch.len() {
        return Err(EmbedError::Artifact(format!(
            "the embedder returned {} results for {} texts",
            results.len(),
            batch.len()
        )));
    }
    for ((source_id, _), passages) in batch.drain(..).zip(results) {
        let passages = passages
            .map_err(|error| EmbedError::Artifact(format!("embed {source_id:?}: {error}")))?;
        if passages.is_empty() {
            summary.skipped += 1;
            continue;
        }
        summary.passages += passages.len();
        let late: Option<Vec<u32>> = passages
            .iter()
            .map(|passage| passage.late.clone())
            .collect::<Option<Vec<Vec<u32>>>>()
            .map(|tails| tails.concat());
        let vectors = passages
            .into_iter()
            .map(|passage| passage.values.into_iter().map(f64::from).collect())
            .collect();
        let line = EmbeddingLine::new(source_id, vectors);
        let line = match late {
            Some(late) => line.with_late(late),
            None => line,
        };
        serde_json::to_writer(&mut *output, &line)
            .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))?;
        output
            .write_all(b"\n")
            .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))?;
        summary.embedded += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`fake_one`] over a batch.
    fn fake(texts: &[&str]) -> Vec<Result<Vec<EmbeddedPassage>, EmbeddingError>> {
        texts.iter().map(|text| fake_one(text)).collect()
    }

    /// Splits text into 4-byte passages with the passage length as the vector.
    fn fake_one(text: &str) -> Result<Vec<EmbeddedPassage>, EmbeddingError> {
        Ok((0..text.len())
            .step_by(4)
            .map(|start| {
                let end = (start + 4).min(text.len());
                EmbeddedPassage {
                    values: vec![f32::from(u8::try_from(end - start).unwrap())],
                    start,
                    end,
                    late: None,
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
    fn token_vectors_ride_with_their_passages_in_order() {
        let with_late = |texts: &[&str]| -> Vec<Result<Vec<EmbeddedPassage>, EmbeddingError>> {
            fake(texts)
                .into_iter()
                .map(|passages| {
                    passages.map(|passages| {
                        passages
                            .into_iter()
                            .map(|passage| EmbeddedPassage {
                                late: Some(vec![u32::try_from(passage.start).unwrap(), 7]),
                                ..passage
                            })
                            .collect()
                    })
                })
                .collect()
        };
        let input =
            r#"{"source_id":"a","labels":["Doc"],"properties":{"title":{"Text":"Cats and"}}}"#;
        let mut output = Vec::new();
        embed_rows(
            input.as_bytes(),
            &mut output,
            &["title".to_owned()],
            with_late,
        )
        .unwrap();
        let row: serde_json::Value =
            serde_json::from_str(String::from_utf8(output).unwrap().trim()).unwrap();
        assert_eq!(
            row,
            serde_json::json!({"source_id": "a", "passages": [[4.0], [4.0]], "late": [0, 7, 4, 7]})
        );
    }

    #[test]
    fn rows_keep_their_order_across_batches() {
        let input: String = (0..BATCH_ROWS * 2 + 3)
            .map(|n| {
                format!(
                    r#"{{"source_id":"v{n}","properties":{{"t":{{"Text":"{}"}}}}}}"#,
                    "x".repeat(n % 7 + 1)
                ) + "\n"
            })
            .collect();
        let mut output = Vec::new();
        let summary = embed_rows(input.as_bytes(), &mut output, &["t".to_owned()], fake).unwrap();
        assert_eq!(summary.embedded, BATCH_ROWS * 2 + 3);
        let ids: Vec<String> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["source_id"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        let expected: Vec<String> = (0..BATCH_ROWS * 2 + 3).map(|n| format!("v{n}")).collect();
        assert_eq!(ids, expected);
    }

    #[test]
    fn a_malformed_row_names_its_line() {
        let error = embed_rows("{}\n".as_bytes(), &mut Vec::new(), &["t".to_owned()], fake)
            .expect_err("missing source_id");
        assert!(error.to_string().contains("line 1"), "{error}");
    }
}
