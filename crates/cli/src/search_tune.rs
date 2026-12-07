//! `gleaph search tune` — fit a vector index's search weights to labelled questions (ADR 0159).
//!
//! The command runs the user's own `SEARCH` statement once per labelled question through the
//! Router's `search_score_parts`, which returns what the search saw before it weighed anything:
//! both windows with raw scores, each candidate's `MaxSim` per passage and what `EXPAND`
//! reached. It then re-ranks those parts offline under a grid of weights, with the ranking code
//! the Router runs ([`SearchScoreParts::ranking`]), so a value scores here as it will online.
//!
//! Stages follow the search: the hybrid TEXT share, then `RERANK`'s weight and passages; a
//! statement with `EXPAND` tunes `EXPAND`'s page rank and adjacency weights. A stage changes a
//! weight only with at least [`fit::MIN_QUESTIONS`] questions and a held-out gain whose 95%
//! bootstrap interval lies above zero. Without `--apply` the command only reports; with it,
//! it writes the adopted weights with `ALTER VECTOR INDEX … SET OPTIONS`.

pub mod fit;
pub mod labels;
pub mod metric;

use std::collections::BTreeMap;
use std::path::PathBuf;

use clap::Args;
use gleaph_gql_ic_wire::GqlWireRows;
use gleaph_gql_params::{GqlParams, GqlValue, gql_param_value};
use gleaph_graph_kernel::federation::RouterError;
use gleaph_graph_kernel::search_scoring::{PartsVertex, SearchScoreParts};
use gleaph_graph_kernel::search_weights::{
    SearchTuning, SearchWeights, SearchWeightsPatch, TuningNote,
};

use crate::prepared;
use crate::remote::RemoteTransport;
use fit::{Decision, Question, Stage, Tuning};
use labels::{Label, LabelId};
use metric::{Grades, Metric};

/// Arguments for `gleaph search tune`.
#[derive(Debug, Args)]
pub struct SearchTuneArgs {
    /// The `SEARCH` statement to tune, as the application runs it, with the question as a
    /// parameter (`$q` unless `--question-param` names another). Leave out `WEIGHT` and
    /// `WEIGHTS`: tuning chooses them.
    #[arg(long, value_name = "GQL", conflicts_with = "query_file")]
    pub query: Option<String>,
    /// File holding the statement.
    #[arg(long = "file", value_name = "PATH", conflicts_with = "query")]
    pub query_file: Option<PathBuf>,
    /// Labels JSONL: `{"q": "question", "relevant": ["id", …]}` or
    /// `{"q": …, "relevant": {"id": grade, …}}`.
    #[arg(long, value_name = "PATH")]
    pub labels: PathBuf,
    /// The property the label ids are values of, as `Label.property` (`Doc.doc_id`): the
    /// searched label, or `EXPAND`'s target label for a statement with `EXPAND`.
    #[arg(long, value_name = "LABEL.PROPERTY")]
    pub id: String,
    /// The statement's parameter that receives the question.
    #[arg(long, value_name = "NAME", default_value = "q")]
    pub question_param: String,
    /// Another parameter of the statement, `NAME=VALUE` with VALUE a JSON scalar or array;
    /// repeatable.
    #[arg(long = "param", value_name = "NAME=VALUE")]
    pub param: Vec<String>,
    /// The metric to maximize: `ndcg@K`, `mrr@K` or `recall@K`.
    #[arg(long, value_name = "METRIC", default_value = "ndcg@10")]
    pub metric: Metric,
    /// Write the adopted weights to the index (`ALTER VECTOR INDEX … SET OPTIONS`); without it
    /// the command only reports.
    #[arg(long)]
    pub apply: bool,
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
    /// Questions searched at once, each worker on its own connection.
    #[arg(long, value_name = "N", default_value = "8")]
    pub jobs: std::num::NonZeroUsize,
    /// Router canister principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub canister: Option<String>,
    /// Network name (`ic`/`local`) or endpoint.
    #[arg(long, value_name = "NETWORK")]
    pub network: Option<String>,
    /// PEM identity file.
    #[arg(long, value_name = "PATH")]
    pub identity: Option<PathBuf>,
    /// Fetch the network root key before querying a custom endpoint.
    #[arg(long)]
    pub fetch_root_key: bool,
}

/// What `gleaph search tune` did.
#[derive(Debug, serde::Serialize)]
pub struct TuneOutcome {
    /// The vector index the statement searches.
    pub index: String,
    /// Labelled questions none of whose relevant documents the graph holds; they were skipped.
    pub skipped_questions: usize,
    /// Labelled (question, document) pairs whose document the graph does not hold.
    pub missing_ids: usize,
    /// The tuning that chose the index's current weights, if any.
    pub previous: Previous,
    /// Each stage's outcome and the tuned weights.
    pub tuning: Tuning,
    /// The `ALTER VECTOR INDEX` statement for the adopted weights, if any.
    pub alter: Option<String>,
    /// Whether `alter` ran.
    pub applied: Applied,
}

/// The index's record of the tuning that chose its current weights.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Previous {
    /// The weights were set by hand, or never changed.
    Untuned,
    /// Tuned under the model image the index holds now.
    SameModel(SearchTuning),
    /// Tuned under another model image: the weights were chosen for another model.
    OtherModel(SearchTuning),
}

impl Previous {
    fn of(parts: &SearchScoreParts) -> Self {
        match &parts.tuned {
            None => Self::Untuned,
            Some(tuned) if tuned.model_image == parts.model_image => Self::SameModel(tuned.clone()),
            Some(tuned) => Self::OtherModel(tuned.clone()),
        }
    }
}

/// Whether the adopted weights were written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Applied {
    /// `--apply` wrote the adopted weights.
    Written,
    /// Report only: `--apply` was not given.
    DryRun,
    /// No stage adopted a value.
    NothingToWrite,
}

/// Ids per lookup query.
const IDS_PER_LOOKUP: usize = 256;

/// The `LABEL.PROPERTY` of `--id`.
fn split_id(id: &str) -> Result<(&str, &str), String> {
    id.split_once('.')
        .filter(|(label, property)| is_name(label) && is_name(property))
        .ok_or_else(|| format!("--id expects LABEL.PROPERTY such as Doc.doc_id, got {id:?}"))
}

fn is_name(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Element ids of the vertices whose `property` holds a label id: one read query per
/// [`IDS_PER_LOOKUP`] ids.
fn lookup_ids(
    transport: &RemoteTransport,
    label: &str,
    property: &str,
    ids: &[LabelId],
) -> Result<BTreeMap<Vec<u8>, LabelId>, String> {
    let query = format!(
        "MATCH (d:{label}) WHERE d.{property} IN $ids RETURN ELEMENT_ID(d) AS id, d.{property} AS key"
    );
    let mut found = BTreeMap::new();
    // One type per list: an id has the property's type, and a list should not mix them.
    let (ints, texts): (Vec<LabelId>, Vec<LabelId>) = ids
        .iter()
        .cloned()
        .partition(|id| matches!(id, LabelId::Int(_)));
    for chunk in ints
        .chunks(IDS_PER_LOOKUP)
        .chain(texts.chunks(IDS_PER_LOOKUP))
    {
        let params: GqlParams = vec![(
            "ids".to_owned(),
            GqlValue::List(chunk.iter().map(LabelId::to_param).collect()),
        )];
        let blob = prepared::encode_run_params(params).map_err(|error| error.to_string())?;
        let result = crate::gql::execute(transport, &query, blob)?;
        let rows = match result.rows_blob {
            Some(blob) => GqlWireRows::decode_blob(&blob)
                .map_err(|error| format!("decode id lookup rows: {error}"))?,
            None => GqlWireRows::default(),
        };
        for row in &rows.rows {
            if let [
                (_, gleaph_gql_ic_wire::GqlWireValue::Bytes(element_id)),
                (_, key),
            ] = row.columns.as_slice()
                && let Some(key) = LabelId::from_wire(key)
            {
                found.insert(element_id.clone(), key);
            }
        }
    }
    Ok(found)
}

/// One question's parts from the Router.
fn score_parts(
    transport: &RemoteTransport,
    query: &str,
    params: &GqlParams,
    question: (&str, &str),
) -> Result<SearchScoreParts, String> {
    let mut params = params.clone();
    params.push((
        question.0.to_owned(),
        gql_param_value(question.1.to_owned()),
    ));
    let blob = prepared::encode_run_params(params).map_err(|error| error.to_string())?;
    match transport
        .query_args::<SearchScoreParts, RouterError>(
            "search_score_parts",
            (query.to_owned(), blob, SearchWeightsPatch::default()),
        )
        .map_err(|error| format!("query search_score_parts: {error}"))?
    {
        Ok(parts) => Ok(parts),
        Err(error) => Err(format!("Router rejected search_score_parts: {error:?}")),
    }
}

/// A question with its parts, graded through the element ids the lookup found.
fn graded(parts: SearchScoreParts, label: &Label, ids: &BTreeMap<Vec<u8>, LabelId>) -> Question {
    let found = parts
        .vertices
        .iter()
        .enumerate()
        .filter_map(|(vertex, element_id)| {
            let grade = *label.relevant.get(ids.get(element_id)?)?;
            Some((PartsVertex::try_from(vertex).ok()?, grade))
        })
        .collect();
    Question {
        grades: Grades::new(found, label.relevant.values().copied()),
        parts,
    }
}

/// Each labelled question's parts, in label order, read by `jobs` workers that each `connect`
/// their own Router connection.
fn collect_parts<'a>(
    work: &[&'a Label],
    jobs: usize,
    connect: &(dyn Fn() -> Result<RemoteTransport, String> + Sync),
    search: &(dyn Fn(&RemoteTransport, &Label) -> Result<SearchScoreParts, String> + Sync),
) -> Result<Vec<(&'a Label, SearchScoreParts)>, String> {
    let done = std::sync::atomic::AtomicUsize::new(0);
    let workers = jobs.clamp(1, work.len().max(1));
    let results: Vec<Result<Vec<(usize, SearchScoreParts)>, String>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|worker| {
                    let done = &done;
                    scope.spawn(move || {
                        let transport = connect()?;
                        let mut found = Vec::new();
                        for (position, label) in
                            work.iter().enumerate().skip(worker).step_by(workers)
                        {
                            found.push((position, search(&transport, label)?));
                            let count = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                            eprint!("\rsearch tune: question {count}/{}", work.len());
                        }
                        Ok(found)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("a search worker panicked".into()))
                })
                .collect()
        });
    eprintln!();
    let mut found = Vec::with_capacity(work.len());
    for result in results {
        found.extend(result?);
    }
    found.sort_by_key(|(position, _)| *position);
    Ok(found
        .into_iter()
        .filter_map(|(position, parts)| work.get(position).map(|label| (*label, parts)))
        .collect())
}

/// Runs `gleaph search tune` against the Router `connect` reaches: one connection for the id
/// lookup and the `ALTER`, and one per worker for the questions.
///
/// # Errors
///
/// Returns a message when an input does not read or parse, a Router call fails, or the
/// statement has nothing to tune.
pub fn execute(
    args: &SearchTuneArgs,
    connect: &(dyn Fn() -> Result<RemoteTransport, String> + Sync),
) -> Result<TuneOutcome, String> {
    let query = match (&args.query, &args.query_file) {
        (Some(text), None) => text.clone(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .map_err(|error| format!("read query file {}: {error}", path.display()))?,
        _ => return Err("pass --query <GQL> or --file <PATH>".into()),
    };
    let (label, property) = split_id(&args.id)?;
    let text = std::fs::read_to_string(&args.labels)
        .map_err(|error| format!("read labels {}: {error}", args.labels.display()))?;
    let labels = labels::parse_labels(&text)?;
    let params = prepared::parse_run_params(&args.param).map_err(|error| error.to_string())?;
    if params.iter().any(|(name, _)| name == &args.question_param) {
        return Err(format!(
            "--param {} is the question parameter: the labels fill it",
            args.question_param
        ));
    }

    let mut wanted: Vec<LabelId> = labels
        .iter()
        .flat_map(|label| label.relevant.keys().cloned())
        .collect();
    wanted.sort();
    wanted.dedup();
    let transport = connect()?;
    let transport = &transport;
    let ids = lookup_ids(transport, label, property, &wanted)?;
    let held: std::collections::BTreeSet<&LabelId> = ids.values().collect();
    let missing_ids = labels
        .iter()
        .flat_map(|label| label.relevant.keys())
        .filter(|id| !held.contains(id))
        .count();

    let work: Vec<&Label> = labels
        .iter()
        .filter(|label| label.relevant.keys().any(|id| held.contains(id)))
        .collect();
    let skipped_questions = labels.len() - work.len();
    let search = |transport: &RemoteTransport, label: &Label| {
        score_parts(
            transport,
            &query,
            &params,
            (&args.question_param, &label.question),
        )
    };
    let questions: Vec<Question> = collect_parts(&work, args.jobs.get(), connect, &search)?
        .into_iter()
        .map(|(label, parts)| graded(parts, label, &ids))
        .collect();
    let (index, previous) = questions.first().map_or_else(
        || (String::new(), Previous::Untuned),
        |q| (q.parts.index_name.clone(), Previous::of(&q.parts)),
    );
    let tuning = fit::tune(&questions, args.metric)?;
    let note = u32::try_from(tuning.questions)
        .ok()
        .and_then(|questions| TuningNote::new(questions, &tuning.metric));
    let alter =
        gleaph_index_ddl::alter_vector_index_statement(&index, &tuning.patch(), note.as_ref());
    let applied = match (&alter, args.apply) {
        (None, _) => Applied::NothingToWrite,
        (Some(_), false) => Applied::DryRun,
        (Some(statement), true) => {
            let request = transport.next_mutation_request()?;
            crate::gql::execute_update(
                transport,
                statement,
                prepared::encode_run_params(Vec::new()).map_err(|error| error.to_string())?,
                request,
            )?;
            Applied::Written
        }
    };
    Ok(TuneOutcome {
        index,
        skipped_questions,
        missing_ids,
        previous,
        tuning,
        alter,
        applied,
    })
}

/// The weights a stage tunes, as the `ALTER` options name them.
fn stage_values(stage: Stage, weights: SearchWeights) -> String {
    match stage {
        Stage::Fusion => format!("hybrid_text_weight {}", weights.text_share().text()),
        Stage::Rerank => format!(
            "rerank_weight {}, rerank_passages {}",
            weights.rerank_weight().get(),
            weights.rerank_passages().get()
        ),
        Stage::Expand => format!(
            "expand_pagerank {}, expand_adjacent {}",
            weights.expand().pagerank.get(),
            weights.expand().adjacent.get()
        ),
    }
}

/// When a tuning was written, as an RFC 3339 UTC time.
fn tuned_at(tuned: &SearchTuning) -> String {
    jiff::Timestamp::from_nanosecond(i128::from(tuned.at_ns))
        .map_or_else(|_| format!("{} ns", tuned.at_ns), |at| at.to_string())
}

/// The first bytes of an image hash, as hex.
fn short_hex(image: &[u8; 32]) -> String {
    image.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// The report for a terminal.
#[must_use]
pub fn render(outcome: &TuneOutcome) -> String {
    let tuning = &outcome.tuning;
    let mut lines = vec![format!(
        "index {}: {} questions, {} (skipped {} questions with no labelled document in the graph; \
         {} labelled documents not found)",
        outcome.index,
        tuning.questions,
        tuning.metric,
        outcome.skipped_questions,
        outcome.missing_ids
    )];
    match &outcome.previous {
        Previous::Untuned => lines.push("the index's weights were not set by search tune".into()),
        Previous::SameModel(tuned) => lines.push(format!(
            "last tuned {} on {} questions for {}, under the current model",
            tuned_at(tuned),
            tuned.note.questions(),
            tuned.note.metric()
        )),
        Previous::OtherModel(tuned) => lines.push(format!(
            "warning: the weights were tuned {} under another model image ({}); the index's \
             model changed since, so re-tune and --apply",
            tuned_at(tuned),
            tuned
                .model_image
                .map_or_else(|| "none".to_owned(), |image| short_hex(&image)),
        )),
    }
    for stage in &tuning.stages {
        let decision = match stage.decision {
            Decision::Adopted => "adopted",
            Decision::CurrentIsBest => "kept: the current value is best",
            Decision::TooFewQuestions => "kept: fewer than 100 questions",
            Decision::NoClearGain => "kept: the held-out gain's interval reaches 0",
        };
        lines.push(format!(
            "{:?}: {} ({:.4}) -> {} ({:.4}); held-out gain {:+.4} [{:+.4}, {:+.4}]; {decision}",
            stage.stage,
            stage_values(stage.stage, stage.from),
            stage.from_score,
            stage_values(stage.stage, stage.best),
            stage.best_score,
            stage.gain,
            stage.gain_low,
            stage.gain_high,
        ));
    }
    match (&outcome.alter, outcome.applied) {
        (Some(statement), Applied::Written) => lines.push(format!("wrote: {statement}")),
        (Some(statement), _) => lines.push(format!("to write, rerun with --apply: {statement}")),
        (None, _) => lines.push("no weight changes".into()),
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tuning_under_another_model_image_is_flagged() {
        use gleaph_graph_kernel::search_scoring::SearchScoreParts;
        use gleaph_graph_kernel::vector_index::VectorMetric;
        let tuned = SearchTuning {
            note: TuningNote::new(120, "ndcg@10").unwrap(),
            at_ns: 1_796_000_000_000_000_000,
            model_image: Some([1; 32]),
        };
        let parts = |tuned: Option<SearchTuning>, model_image| SearchScoreParts {
            index_name: "doc".into(),
            weights: SearchWeights::default(),
            tuned,
            model_image,
            limit: 10,
            metric: VectorMetric::Cosine,
            vertices: Vec::new(),
            vector: Vec::new(),
            text: None,
            late: None,
            expand: None,
        };
        assert_eq!(Previous::of(&parts(None, Some([1; 32]))), Previous::Untuned);
        assert_eq!(
            Previous::of(&parts(Some(tuned.clone()), Some([1; 32]))),
            Previous::SameModel(tuned.clone())
        );
        assert_eq!(
            Previous::of(&parts(Some(tuned.clone()), Some([2; 32]))),
            Previous::OtherModel(tuned.clone())
        );
        assert_eq!(tuned_at(&tuned), "2026-11-30T00:53:20Z");
    }

    #[test]
    fn id_names_a_label_and_a_property() {
        assert_eq!(split_id("Doc.doc_id").unwrap(), ("Doc", "doc_id"));
        for bad in ["Doc", "Doc.", ".x", "Doc.a-b", "1Doc.x"] {
            assert!(split_id(bad).is_err(), "{bad}");
        }
    }
}
