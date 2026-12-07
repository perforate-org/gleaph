//! `gleaph embed text` — embed vertex text with the deployment's own model (ADR 0148).
//!
//! The model image is the one the active release carries: downloaded from Provision (and cached
//! by its SHA-256) and run with glev-infer, the code the inference canister embeds query text
//! with. Text is embedded whole, as overlapping passages (ADR 0152); a vertex whose text fits
//! one passage gets one vector.
//!
//! The vertices come from a bulk load's vertices NDJSON (`--vertices`, lines name them by
//! `source_id`) or from the graph itself (`--query`, a read query whose first column is
//! `ELEMENT_ID(v)` and whose other columns are the text; lines name them by element id), so
//! vertices inserted with GQL are embedded too. The output is the embeddings NDJSON
//! `gleaph embed ingest` reads, starting with an `embedded_with` line naming the model and image
//! (ADR 0155), so the two steps can be checked and rerun separately; `--ingest` runs the second
//! step at once.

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

use gleaph_gql_ic_wire::{GqlWireRows, GqlWireValue};

use super::{EmbedError, EmbeddedWithFields, EmbeddedWithLine, EmbeddingLine, EmbeddingSubject};
use crate::remote::RemoteTransport;

/// `gleaph embed text` command-line arguments.
#[derive(Debug, Args)]
pub struct EmbedTextArgs {
    /// NDJSON vertices file, in the `gleaph load` format.
    #[arg(
        long,
        value_name = "FILE",
        required_unless_present = "query",
        conflicts_with = "query"
    )]
    pub vertices: Option<PathBuf>,
    /// Text property to embed; repeat to join several, in order, with a blank line.
    #[arg(
        long = "property",
        value_name = "NAME",
        required_unless_present = "query",
        conflicts_with = "query"
    )]
    pub properties: Vec<String>,
    /// Read query choosing the vertices instead of `--vertices`: its first column is
    /// `ELEMENT_ID(v)` and its other columns the text, joined in order with a blank line
    /// (`MATCH (d:Doc) RETURN ELEMENT_ID(d) AS id, d.title AS title, d.body AS body`). Leave out
    /// `LIMIT`: the command reads pages of `--page-rows` rows, each resuming the query's vertex
    /// scan where the last ended.
    #[arg(long, value_name = "GQL")]
    pub query: Option<String>,
    /// Parameter of `--query`, `NAME=VALUE` with VALUE a JSON scalar or array; repeatable.
    #[arg(long = "param", value_name = "NAME=VALUE", requires = "query")]
    pub params: Vec<String>,
    /// Rows `--query` reads per call; lower it when the text is long.
    #[arg(long, value_name = "ROWS", default_value_t = DEFAULT_PAGE_ROWS)]
    pub page_rows: NonZeroUsize,
    /// Router canister principal, for `--query` and `--ingest` (or `GLEAPH_CANISTER` /
    /// `gleaph.toml`).
    #[arg(long, value_name = "PRINCIPAL")]
    pub canister: Option<String>,
    /// PEM file containing a Secp256k1 identity, for `--query` and `--ingest`.
    #[arg(long, value_name = "PATH")]
    pub identity: Option<PathBuf>,
    /// Ingest the embeddings into this vector index (its embedding name) once they are written,
    /// as `gleaph embed ingest` does.
    #[arg(long, value_name = "EMBEDDING_NAME")]
    pub ingest: Option<String>,
    /// Logical graph holding the index, for `--ingest`.
    #[arg(long, value_name = "NAME", requires = "ingest")]
    pub graph: Option<String>,
    /// The completed bulk load `--vertices` came from, for `--ingest`; defaults to the job
    /// `--state-file` records.
    #[arg(
        long,
        value_name = "SESSION:SEQ",
        value_parser = crate::load::parse_job,
        requires = "ingest",
        conflicts_with = "query"
    )]
    pub job: Option<gleaph_bulk_load_api::BulkLoadJobId>,
    /// Load state file recording the job, for `--ingest` with `--vertices`.
    #[arg(
        long,
        value_name = "PATH",
        requires = "ingest",
        conflicts_with = "query"
    )]
    pub state_file: Option<PathBuf>,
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

/// Rows `--query` reads per call by default: 64 rows of 8 KiB of text stay well inside a query
/// reply.
const DEFAULT_PAGE_ROWS: NonZeroUsize = NonZeroUsize::new(64).expect("non-zero");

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
/// [`EmbedError::Usage`] without a Provision principal (or a Router one for `--query`), with a
/// passage shape the model cannot take or a bad `--param`, [`EmbedError::Remote`] when the model
/// cannot be fetched or loaded or the query fails, and [`EmbedError::Artifact`] for unreadable
/// input or output or query rows of the wrong shape.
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

    let embedded_with = EmbeddedWith {
        model: embedder.model().name(),
        image: embedder.image_sha256(),
    };
    let output = fs::File::create(&args.out)
        .map_err(|error| EmbedError::Artifact(format!("write {:?}: {error}", args.out)))?;
    let mut output = BufWriter::new(output);
    write_line(
        &mut output,
        &EmbeddedWithLine {
            embedded_with: EmbeddedWithFields {
                model: embedded_with.model.to_owned(),
                model_image: gleaph_sdk::embedding::glev::hex(&embedded_with.image),
            },
        },
    )?;
    let embed = |texts: &[&str]| passages.embed_batch(texts);
    let summary = match (&args.query, &args.vertices) {
        (Some(query), _) => {
            let router = args.canister.as_deref().ok_or_else(|| {
                EmbedError::Usage("--query needs the Router: pass --canister".into())
            })?;
            let router = RemoteTransport::connect(
                router,
                args.network
                    .as_deref()
                    .unwrap_or(crate::config::DEFAULT_NETWORK),
                args.identity.as_deref(),
                args.fetch_root_key.unwrap_or(false),
                project_root,
            )
            .map_err(EmbedError::Remote)?;
            let params = crate::prepared::parse_run_params(&args.params)
                .and_then(crate::prepared::encode_run_params)
                .map_err(|error| EmbedError::Usage(error.to_string()))?;
            let text = paged_query(query, args.page_rows);
            embed_query_rows(
                |after| {
                    let result = crate::gql::execute_page(&router, &text, params.clone(), after)
                        .map_err(EmbedError::Remote)?;
                    let rows = match result.rows_blob {
                        Some(blob) => GqlWireRows::decode_blob(&blob).map_err(|error| {
                            EmbedError::Remote(format!("decode query rows: {error}"))
                        })?,
                        None => GqlWireRows::default(),
                    };
                    Ok(QueryPage {
                        rows,
                        next: result.next_page,
                    })
                },
                &mut output,
                embed,
            )?
        }
        (None, Some(vertices)) => {
            let input = fs::File::open(vertices)
                .map_err(|error| EmbedError::Artifact(format!("read {vertices:?}: {error}")))?;
            embed_rows(BufReader::new(input), &mut output, &args.properties, embed)?
        }
        (None, None) => return Err(EmbedError::Usage("pass --vertices or --query".into())),
    };
    output
        .flush()
        .map_err(|error| EmbedError::Artifact(format!("write {:?}: {error}", args.out)))?;
    Ok((embedded_with, summary))
}

/// Writes `line` as one NDJSON line.
fn write_line(output: &mut impl Write, line: &impl serde::Serialize) -> Result<(), EmbedError> {
    serde_json::to_writer(&mut *output, line)
        .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))?;
    output
        .write_all(b"\n")
        .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))
}

/// The vertex and text of one `--query` row: the first column's element id, and the other
/// columns' non-blank text joined by a blank line (`None` when there is none).
fn query_row(
    row: &gleaph_gql_ic_wire::GqlWireRow,
    number: usize,
) -> Result<(Vec<u8>, Option<String>), EmbedError> {
    let mut columns = row.columns.iter();
    let id = match columns.next() {
        Some((_, GqlWireValue::Bytes(id))) if !id.is_empty() => id.clone(),
        Some((name, _)) => {
            return Err(EmbedError::Artifact(format!(
                "query row {number}: the first column ({name}) must be ELEMENT_ID(v)"
            )));
        }
        None => {
            return Err(EmbedError::Artifact(format!(
                "query row {number} has no columns"
            )));
        }
    };
    let mut parts = Vec::new();
    for (name, value) in columns {
        match value {
            GqlWireValue::Text(text) if !text.trim().is_empty() => parts.push(text.as_str()),
            GqlWireValue::Text(_) | GqlWireValue::Null => {}
            _ => {
                return Err(EmbedError::Artifact(format!(
                    "query row {number}: column {name} is not text"
                )));
            }
        }
    }
    Ok((id, (!parts.is_empty()).then(|| parts.join("\n\n"))))
}

/// The `--query` text that reads pages of `page_rows` rows: the page size is the query's `LIMIT`,
/// and `gql_query_page` resumes each page after the previous one (ADR 0158).
#[must_use]
pub fn paged_query(query: &str, page_rows: NonZeroUsize) -> String {
    format!("{query} LIMIT {page_rows}")
}

/// One page of `--query` rows and the cursor of the next page (`None` after the last).
#[derive(Debug, Default)]
pub struct QueryPage {
    /// The page's rows.
    pub rows: GqlWireRows,
    /// What `gql_query_page` returned as `next_page`.
    pub next: Option<Vec<u8>>,
}

/// Embeds every vertex the pages of a `--query` return and writes one embeddings row each, in
/// query order. `page(after)` reads the page after the cursor `after` (`None` for the first) with
/// [`paged_query`]'s text; a page without a next cursor ends the query. `embed` takes a batch of
/// texts and returns one result per text, in order.
///
/// # Errors
///
/// What `page` returns, and [`EmbedError::Artifact`] for a row whose first column is not an
/// element id or whose other columns are not text, a failed embedding or a failed write.
pub fn embed_query_rows(
    mut page: impl FnMut(Option<Vec<u8>>) -> Result<QueryPage, EmbedError>,
    output: &mut impl Write,
    embed: impl Fn(&[&str]) -> Vec<Result<Vec<EmbeddedPassage>, EmbeddingError>>,
) -> Result<EmbedTextSummary, EmbedError> {
    let mut summary = EmbedTextSummary::default();
    let mut batch: Vec<(EmbeddingSubject, String)> = Vec::with_capacity(BATCH_ROWS);
    let mut read = 0usize;
    let mut after = None;
    loop {
        let QueryPage { rows, next } = page(after)?;
        for row in &rows.rows {
            read = read.saturating_add(1);
            let (id, text) = query_row(row, read)?;
            let Some(text) = text else {
                summary.skipped += 1;
                continue;
            };
            batch.push((EmbeddingSubject::Vertex(id), text));
            if batch.len() == BATCH_ROWS {
                write_batch(&mut batch, output, &embed, &mut summary)?;
            }
        }
        match next {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    write_batch(&mut batch, output, &embed, &mut summary)?;
    Ok(summary)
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
    let mut batch: Vec<(EmbeddingSubject, String)> = Vec::with_capacity(BATCH_ROWS);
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
        batch.push((EmbeddingSubject::Source(row.source_id), text));
        if batch.len() == BATCH_ROWS {
            write_batch(&mut batch, output, &embed, &mut summary)?;
        }
    }
    write_batch(&mut batch, output, &embed, &mut summary)?;
    Ok(summary)
}

/// Embeds the `(vertex, text)` rows of `batch`, writes them, and empties the batch.
fn write_batch(
    batch: &mut Vec<(EmbeddingSubject, String)>,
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
    for ((subject, _), passages) in batch.drain(..).zip(results) {
        let passages = passages.map_err(|error| {
            EmbedError::Artifact(format!("embed {:?}: {error}", subject.label()))
        })?;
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
        let line = EmbeddingLine::new(subject, vectors);
        let line = match late {
            Some(late) => line.with_late(late),
            None => line,
        };
        write_line(output, &line)?;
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

    fn query_page(rows: &[(u8, Option<&str>)]) -> GqlWireRows {
        GqlWireRows {
            rows: rows
                .iter()
                .map(|(id, body)| gleaph_gql_ic_wire::GqlWireRow {
                    columns: vec![
                        ("id".to_owned(), GqlWireValue::Bytes(vec![*id; 8])),
                        (
                            "body".to_owned(),
                            body.map_or(GqlWireValue::Null, |body| {
                                GqlWireValue::Text(body.to_owned())
                            }),
                        ),
                    ],
                })
                .collect(),
        }
    }

    #[test]
    fn query_rows_are_read_page_by_page_and_named_by_element_id() {
        let all = [
            (1, Some("Cats")),
            (2, None),
            (3, Some("Dogs and")),
            (4, Some("Owls")),
            (5, Some("  ")),
        ];
        let mut cursors = Vec::new();
        let mut output = Vec::new();
        let summary = embed_query_rows(
            |after: Option<Vec<u8>>| {
                cursors.push(after.clone());
                // The fake cursor is the index of the page's first row.
                let start = after.map_or(0, |cursor| usize::from(cursor[0]));
                let end = (start + 2).min(all.len());
                Ok(QueryPage {
                    rows: query_page(all.get(start..end).unwrap_or_default()),
                    next: (end < all.len()).then(|| vec![u8::try_from(end).unwrap()]),
                })
            },
            &mut output,
            fake,
        )
        .unwrap();
        assert_eq!(cursors, [None, Some(vec![2]), Some(vec![4])]);
        assert_eq!(
            summary,
            EmbedTextSummary {
                embedded: 3,
                passages: 4,
                skipped: 2
            }
        );
        let rows: Vec<serde_json::Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows[0],
            serde_json::json!({"vertex": "0101010101010101", "values": [4.0]})
        );
        assert_eq!(rows[1]["vertex"], "0303030303030303");
        assert_eq!(rows[2]["vertex"], "0404040404040404");
    }

    #[test]
    fn a_query_must_return_the_element_id_first_and_text_after() {
        let row = |columns: Vec<(&str, GqlWireValue)>| gleaph_gql_ic_wire::GqlWireRow {
            columns: columns
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
        };
        let error = query_row(&row(vec![("body", GqlWireValue::Text("x".into()))]), 1)
            .expect_err("text first");
        assert!(error.to_string().contains("ELEMENT_ID"), "{error}");
        let error = query_row(
            &row(vec![
                ("id", GqlWireValue::Bytes(vec![1])),
                ("year", GqlWireValue::Int64(3)),
            ]),
            1,
        )
        .expect_err("not text");
        assert!(error.to_string().contains("year"), "{error}");
        let (id, text) = query_row(
            &row(vec![
                ("id", GqlWireValue::Bytes(vec![1])),
                ("title", GqlWireValue::Text("A".into())),
                ("body", GqlWireValue::Text("B".into())),
            ]),
            1,
        )
        .unwrap();
        assert_eq!((id, text.as_deref()), (vec![1], Some("A\n\nB")));
    }

    #[test]
    fn a_malformed_row_names_its_line() {
        let error = embed_rows("{}\n".as_bytes(), &mut Vec::new(), &["t".to_owned()], fake)
            .expect_err("missing source_id");
        assert!(error.to_string().contains("line 1"), "{error}");
    }
}
