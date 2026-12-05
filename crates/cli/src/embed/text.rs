//! `gleaph embed text` — embed vertex text with the deployment's own model (ADR 0148).
//!
//! The model image is the one the active release carries: downloaded from Provision (and cached
//! by its SHA-256) and run with glev-infer, the code the inference canister embeds query text
//! with. The output is the embeddings NDJSON `gleaph embed ingest` reads, so the two steps can be
//! checked and rerun separately; ingest with `--model` set to the model this command prints.

use std::collections::HashSet;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

use clap::Args;
use gleaph_sdk::embedding::EmbeddingError;
use gleaph_sdk::embedding::glev::{
    DEFAULT_MAX_DOCUMENT_TOKENS, DEFAULT_PASSAGE_OVERLAP, DEFAULT_PASSAGE_TOKENS, Embedded,
    EmbeddedPassage, GlevEmbedder, fetch_model_image,
};
use serde::{Deserialize, Serialize};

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
    /// Where to write the embeddings NDJSON (`{"source_id": ..., "values": [...]}` per vertex).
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
    /// Token limit per vertex, special tokens included; longer text is cut at the end. With
    /// `--passages`, the limit for one passage.
    #[arg(long, value_name = "TOKENS", default_value_t = DEFAULT_MAX_DOCUMENT_TOKENS)]
    pub max_tokens: usize,
    /// Embed each vertex as overlapping passages instead of cutting it: write the load files
    /// for passage vertices (linked to their vertex) into this directory, and the passages'
    /// vectors to `--out`.
    #[arg(long, value_name = "DIR")]
    pub passages: Option<PathBuf>,
    /// Edges NDJSON of the same load, copied into the passages directory's edges file.
    #[arg(long, value_name = "FILE", requires = "passages")]
    pub edges: Option<PathBuf>,
    /// Label of the passage vertices.
    #[arg(
        long,
        value_name = "LABEL",
        default_value = "Passage",
        requires = "passages"
    )]
    pub passage_label: String,
    /// Label of the edge from each passage to its vertex.
    #[arg(
        long,
        value_name = "LABEL",
        default_value = "PASSAGE_OF",
        requires = "passages"
    )]
    pub passage_edge_label: String,
    /// Passage length in content tokens (special tokens come on top).
    #[arg(long, value_name = "TOKENS", default_value_t = DEFAULT_PASSAGE_TOKENS, requires = "passages")]
    pub passage_tokens: usize,
    /// Tokens shared by consecutive passages.
    #[arg(long, value_name = "TOKENS", default_value_t = DEFAULT_PASSAGE_OVERLAP, requires = "passages")]
    pub passage_overlap: usize,
}

/// Where `--passages` writes and how passages are named.
#[derive(Debug)]
pub struct PassageLayout {
    /// Label of the passage vertices.
    pub label: String,
    /// Label of the passage-to-vertex edges.
    pub edge_label: String,
}

impl PassageLayout {
    /// The `source_id` of passage `ordinal` of `vertex`.
    fn source_id(vertex: &str, ordinal: usize) -> String {
        format!("{vertex}#p{ordinal}")
    }
}

/// What a `--passages` run wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PassageSummary {
    /// Vertices split into passages.
    pub vertices: usize,
    /// Passages written (vertices, edges and vectors).
    pub passages: usize,
    /// Vertices with none of the requested properties.
    pub skipped: usize,
}

/// The passage files `--passages DIR` writes.
#[must_use]
pub fn passage_files(dir: &Path) -> (PathBuf, PathBuf) {
    (dir.join("vertices.jsonl"), dir.join("edges.jsonl"))
}

/// What one `gleaph embed text` run wrote.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EmbedTextSummary {
    /// Vertices embedded.
    pub embedded: usize,
    /// Vertices whose text was cut to the token limit.
    pub truncated: usize,
    /// Vertices with none of the requested properties, left out of the output.
    pub skipped: usize,
}

/// Downloads the model and embeds every vertex of `args.vertices`. Returns the model's name (for
/// `embed ingest --model`) and the summary.
///
/// # Errors
///
/// [`EmbedError::Usage`] without a Provision principal, [`EmbedError::Remote`] when the model
/// cannot be fetched or loaded, and [`EmbedError::Artifact`] for unreadable input or output.
pub fn execute(
    args: &EmbedTextArgs,
    project_root: Option<&Path>,
) -> Result<(&'static str, Written), EmbedError> {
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
    let embedder = GlevEmbedder::load(&image, args.max_tokens)
        .map_err(|error| EmbedError::Remote(error.to_string()))?;
    if let Some(dir) = &args.passages {
        let summary = execute_passages(args, dir, &embedder)?;
        return Ok((embedder.model().name(), Written::Passages(summary)));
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
        |text| embedder.embed_document(text),
    )?;
    output
        .flush()
        .map_err(|error| EmbedError::Artifact(format!("write {:?}: {error}", args.out)))?;
    Ok((embedder.model().name(), Written::Whole(summary)))
}

/// What `gleaph embed text` wrote.
#[derive(Debug, PartialEq, Eq)]
pub enum Written {
    /// One vector per vertex.
    Whole(EmbedTextSummary),
    /// Passage vertices, edges and vectors.
    Passages(PassageSummary),
}

fn execute_passages(
    args: &EmbedTextArgs,
    dir: &Path,
    embedder: &GlevEmbedder,
) -> Result<PassageSummary, EmbedError> {
    let passages = embedder
        .passages(args.passage_tokens, args.passage_overlap)
        .map_err(|error| EmbedError::Usage(error.to_string()))?;
    fs::create_dir_all(dir)
        .map_err(|error| EmbedError::Artifact(format!("create {dir:?}: {error}")))?;
    let (vertices_path, edges_path) = passage_files(dir);
    let open = |path: &Path| {
        fs::File::open(path)
            .map(BufReader::new)
            .map_err(|error| EmbedError::Artifact(format!("read {path:?}: {error}")))
    };
    let create = |path: &Path| {
        fs::File::create(path)
            .map(BufWriter::new)
            .map_err(|error| EmbedError::Artifact(format!("write {path:?}: {error}")))
    };
    let mut files = PassageOutput {
        vertices: create(&vertices_path)?,
        edges: create(&edges_path)?,
        embeddings: create(&args.out)?,
    };
    let layout = PassageLayout {
        label: args.passage_label.clone(),
        edge_label: args.passage_edge_label.clone(),
    };
    let edges = args.edges.as_deref().map(open).transpose()?;
    let summary = passage_rows(
        open(&args.vertices)?,
        open(&args.vertices)?,
        edges,
        &mut files,
        &args.properties,
        &layout,
        |text| passages.embed(text),
    )?;
    for (path, file) in [
        (&vertices_path, &mut files.vertices),
        (&edges_path, &mut files.edges),
        (&args.out, &mut files.embeddings),
    ] {
        file.flush()
            .map_err(|error| EmbedError::Artifact(format!("write {path:?}: {error}")))?;
    }
    Ok(summary)
}

/// The non-blank lines of a vertices NDJSON with their parsed rows.
fn vertex_lines(
    input: impl BufRead,
) -> impl Iterator<Item = Result<(String, VertexRow), EmbedError>> {
    input.lines().enumerate().filter_map(|(index, line)| {
        let line_number = index + 1;
        let parsed = line
            .map_err(|error| EmbedError::Artifact(format!("line {line_number}: {error}")))
            .and_then(|line| {
                if line.trim().is_empty() {
                    return Ok(None);
                }
                let row = serde_json::from_str(&line).map_err(|error| {
                    EmbedError::Artifact(format!("line {line_number}: {error}"))
                })?;
                Ok(Some((line, row)))
            });
        parsed.transpose()
    })
}

/// The three files a `--passages` run writes.
struct PassageOutput<W> {
    vertices: W,
    edges: W,
    embeddings: W,
}

#[derive(Serialize)]
struct PassageVertex<'a> {
    source_id: &'a str,
    labels: [&'a str; 1],
    properties: PassageProperties<'a>,
}

#[derive(Serialize)]
struct PassageProperties<'a> {
    text: TextValue<'a>,
    ordinal: IntValue,
}

#[derive(Serialize)]
struct TextValue<'a> {
    #[serde(rename = "Text")]
    text: &'a str,
}

#[derive(Serialize)]
struct IntValue {
    #[serde(rename = "Int64")]
    value: i64,
}

#[derive(Serialize)]
struct PassageEdge<'a> {
    source: &'a str,
    target: &'a str,
    label: &'a str,
}

fn write_json(output: &mut impl Write, row: &impl Serialize) -> Result<(), EmbedError> {
    serde_json::to_writer(&mut *output, row)
        .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))?;
    output
        .write_all(b"\n")
        .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))
}

fn copy_line(output: &mut impl Write, line: &str) -> Result<(), EmbedError> {
    output
        .write_all(line.as_bytes())
        .and_then(|()| output.write_all(b"\n"))
        .map_err(|error| EmbedError::Artifact(format!("write row: {error}")))
}

/// Copies the load's vertices (and edges) and adds, for every vertex with text, its passage
/// vertices, the edges from each passage to it, and the passages' vectors. The vertices are read
/// twice, `first` to copy them and collect their ids, `second` to embed them one at a time.
fn passage_rows(
    first: impl BufRead,
    second: impl BufRead,
    edges: Option<impl BufRead>,
    output: &mut PassageOutput<impl Write>,
    properties: &[String],
    layout: &PassageLayout,
    embed: impl Fn(&str) -> Result<Vec<EmbeddedPassage>, EmbeddingError>,
) -> Result<PassageSummary, EmbedError> {
    let mut source_ids = HashSet::new();
    for row in vertex_lines(first) {
        let (line, row) = row?;
        copy_line(&mut output.vertices, &line)?;
        source_ids.insert(row.source_id);
    }
    let mut summary = PassageSummary::default();
    for row in vertex_lines(second) {
        let (_, row) = row?;
        let Some(text) = vertex_text(&row, properties) else {
            summary.skipped += 1;
            continue;
        };
        let passages = embed(&text)
            .map_err(|error| EmbedError::Artifact(format!("embed {:?}: {error}", row.source_id)))?;
        for (ordinal, passage) in passages.into_iter().enumerate() {
            let source_id = PassageLayout::source_id(&row.source_id, ordinal);
            if source_ids.contains(&source_id) {
                return Err(EmbedError::Artifact(format!(
                    "passage id {source_id:?} is already a vertex source_id"
                )));
            }
            let span = text.get(passage.start..passage.end).ok_or_else(|| {
                EmbedError::Artifact(format!("passage {source_id:?} is not on a char boundary"))
            })?;
            write_json(
                &mut output.vertices,
                &PassageVertex {
                    source_id: &source_id,
                    labels: [&layout.label],
                    properties: PassageProperties {
                        text: TextValue { text: span },
                        ordinal: IntValue {
                            value: i64::try_from(ordinal).unwrap_or(i64::MAX),
                        },
                    },
                },
            )?;
            write_json(
                &mut output.edges,
                &PassageEdge {
                    source: &source_id,
                    target: &row.source_id,
                    label: &layout.edge_label,
                },
            )?;
            write_json(
                &mut output.embeddings,
                &EmbeddingLine {
                    source_id,
                    values: passage.values.into_iter().map(f64::from).collect(),
                },
            )?;
            summary.passages += 1;
        }
        summary.vertices += 1;
    }
    if let Some(edges) = edges {
        for (index, line) in edges.lines().enumerate() {
            let line = line.map_err(|error| {
                EmbedError::Artifact(format!("edges line {}: {error}", index + 1))
            })?;
            if !line.trim().is_empty() {
                copy_line(&mut output.edges, &line)?;
            }
        }
    }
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

/// Embeds every vertex of the NDJSON `input` that has text and writes one embeddings row each.
fn embed_rows(
    input: impl BufRead,
    output: &mut impl Write,
    properties: &[String],
    embed: impl Fn(&str) -> Result<Embedded, EmbeddingError>,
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
        let embedded = embed(&text)
            .map_err(|error| EmbedError::Artifact(format!("embed {:?}: {error}", row.source_id)))?;
        summary.truncated += usize::from(embedded.truncated);
        let out = EmbeddingLine {
            source_id: row.source_id,
            values: embedded.values.into_iter().map(f64::from).collect(),
        };
        serde_json::to_writer(&mut *output, &out)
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

    fn fake(text: &str) -> Result<Embedded, EmbeddingError> {
        Ok(Embedded {
            values: vec![f32::from(u8::try_from(text.len()).unwrap())],
            truncated: text.len() > 10,
        })
    }

    #[test]
    fn rows_join_the_requested_text_properties_and_skip_vertices_without_text() {
        let input = concat!(
            r#"{"source_id":"a","labels":["Doc"],"properties":{"title":{"Text":"Cats"},"body":{"Text":"They sleep."}}}"#,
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
                truncated: 1,
                skipped: 1
            }
        );
        let rows: Vec<EmbeddingLine> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows[0].source_id, "a");
        assert_eq!(rows[0].values, vec![17.0]);
        assert_eq!(rows[1].source_id, "b");
        assert_eq!(rows[1].values, vec![4.0]);
    }

    /// Splits text into 4-byte passages (overlap 0) with the passage length as the vector.
    fn fake_passages(text: &str) -> Result<Vec<EmbeddedPassage>, EmbeddingError> {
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

    fn lines(bytes: Vec<u8>) -> Vec<serde_json::Value> {
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn passages_become_vertices_linked_to_their_vertex_with_one_vector_each() {
        let vertices = concat!(
            r#"{"source_id":"a","labels":["Doc"],"properties":{"body":{"Text":"abcdefghij"}}}"#,
            "\n",
            r#"{"source_id":"b","labels":["Doc"],"properties":{"year":{"Int64":3}}}"#,
            "\n",
        );
        let edges = concat!(r#"{"source":"a","target":"b","label":"CITES"}"#, "\n");
        let mut output = PassageOutput {
            vertices: Vec::new(),
            edges: Vec::new(),
            embeddings: Vec::new(),
        };
        let layout = PassageLayout {
            label: "Passage".to_owned(),
            edge_label: "PASSAGE_OF".to_owned(),
        };
        let summary = passage_rows(
            vertices.as_bytes(),
            vertices.as_bytes(),
            Some(edges.as_bytes()),
            &mut output,
            &["body".to_owned()],
            &layout,
            fake_passages,
        )
        .unwrap();
        assert_eq!(
            summary,
            PassageSummary {
                vertices: 1,
                passages: 3,
                skipped: 1
            }
        );
        let vertex_rows = lines(output.vertices);
        assert_eq!(vertex_rows.len(), 5);
        assert_eq!(vertex_rows[0]["source_id"], "a");
        assert_eq!(vertex_rows[1]["source_id"], "b");
        assert_eq!(
            vertex_rows[4],
            serde_json::json!({
                "source_id": "a#p2",
                "labels": ["Passage"],
                "properties": {"text": {"Text": "ij"}, "ordinal": {"Int64": 2}}
            })
        );
        let edge_rows = lines(output.edges);
        assert_eq!(
            edge_rows[0],
            serde_json::json!({"source": "a#p0", "target": "a", "label": "PASSAGE_OF"})
        );
        assert_eq!(edge_rows[3]["label"], "CITES");
        let vectors: Vec<EmbeddingLine> = String::from_utf8(output.embeddings)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let ids: Vec<&str> = vectors.iter().map(|row| row.source_id.as_str()).collect();
        assert_eq!(ids, ["a#p0", "a#p1", "a#p2"]);
        assert_eq!(vectors[2].values, vec![2.0]);
    }

    #[test]
    fn a_passage_id_that_is_already_a_vertex_is_rejected() {
        let vertices = concat!(
            r#"{"source_id":"a","labels":["Doc"],"properties":{"body":{"Text":"abc"}}}"#,
            "\n",
            r#"{"source_id":"a#p0","labels":["Doc"]}"#,
            "\n",
        );
        let mut output = PassageOutput {
            vertices: Vec::new(),
            edges: Vec::new(),
            embeddings: Vec::new(),
        };
        let layout = PassageLayout {
            label: "Passage".to_owned(),
            edge_label: "PASSAGE_OF".to_owned(),
        };
        let error = passage_rows(
            vertices.as_bytes(),
            vertices.as_bytes(),
            None::<&[u8]>,
            &mut output,
            &["body".to_owned()],
            &layout,
            fake_passages,
        )
        .expect_err("collision");
        assert!(error.to_string().contains("a#p0"), "{error}");
    }

    #[test]
    fn a_malformed_row_names_its_line() {
        let error = embed_rows("{}\n".as_bytes(), &mut Vec::new(), &["t".to_owned()], fake)
            .expect_err("missing source_id");
        assert!(error.to_string().contains("line 1"), "{error}");
    }
}
