//! MLDR-ja on the production path of ADR 0152: documents are embedded natively as passages with
//! the release's INT8 model (`GlevEmbedder::passages`, 510 tokens, 64 overlap), ingested through
//! Router's `ingest_vertex_embeddings` (the API `gleaph embed ingest` calls) into a `model` index
//! (384-d, i8, cosine, IVF), and each judged query is searched as a string that the inference
//! canister embeds inside `gql_query`. It reports nDCG@10 and Recall@100 against the qrels, next
//! to the same native vectors ranked by brute force (so model and index losses separate), and the
//! wall time of each step and each search.
//!
//! Not a gate: it needs the model image, the inference wasm and an MLDR subset in the BEIR layout
//! (`scripts/mldr-subset.py`), and embeds for tens of minutes on a laptop.
//!
//! ```text
//! GLEAPH_EMBEDDING_IMAGE=.../bekko-a8m.glevemb1 MLDR_DATASET=target/mldr-e2e/mldr-ja-2000 \
//!   cargo test --release -p gleaph-pocket-ic-tests --test adr0152_mldr_passages -- --ignored --nocapture
//! ```
//!
//! Optional: `MLDR_OUT` (default `<dataset>/e2e`, holds the vector cache and the results),
//! `MLDR_EMBED_THREADS` (default 4), `MLDR_ESTIMATE_DOCS` (embed that many documents, print the
//! projected total and stop), `MLDR_MAX_EMBED_MINUTES` (default 90: refuse a longer projection).

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use candid::{Decode, Encode, Principal};
use gleaph_gql_ic::{GqlWireRows, GqlWireValue};
use gleaph_graph_kernel::federation::{
    ElementIdEncodingKey, GlobalVertexId, RouterError, ShardId, encode_global_vertex_id,
};
use gleaph_graph_kernel::plan_exec::{GqlQueryResult, ReadMode};
use gleaph_graph_kernel::vector_index::{
    VertexEmbeddingIngestionResult, VertexEmbeddingProjectionOutcome,
};
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, activate_vector_target, create_model_vector_index_as_admin,
    e2e_insert_vertex_with_label, ensure_user_graph_type, graph_element_id_encoding_key,
    install_provision_canister, install_single_shard_federation, install_vector_canister,
    user_vertex_label_id,
};
use gleaph_provision::types::{
    ArtifactId, ArtifactMetadata, ArtifactPublishMetadataArgs, ArtifactUpload,
    ArtifactUploadChunkArgs, CanisterKind, EmbeddingModelImage, InstallError, MAX_CHUNK_BYTES,
    ReleaseActivateArgs, ReleaseActivateResult, ReleaseError, ReleaseId, ReleaseInstallArgs,
    ReleaseInstallResult, ReleaseManifest, ReleasePublishArgs, sha256,
};
use gleaph_router::types::{
    AdminIngestVertexEmbeddingBatchArgs, AdminIngestVertexEmbeddingBatchItem,
};
use gleaph_routing_wire::{EmbeddingModelId, LoadedEmbeddingModel, MAX_EMBED_TEXT_TOKENS};
use gleaph_sdk::embedding::glev::{
    DEFAULT_PASSAGE_OVERLAP, DEFAULT_PASSAGE_TOKENS, GlevEmbedder, ModelImage,
};
use leaph_gql::Value;

const EMBEDDING_NAME: &str = "doc_text";
const MODEL: EmbeddingModelId = EmbeddingModelId::BekkoEmbeddingV1A8m;
const DIMS: usize = MODEL.dims() as usize;
const TOP: usize = 10;
const DEPTH: usize = 100;
/// Router's ingest outbox takes at most 512 rows per call (`gleaph embed ingest` caps there too).
const MAX_ITEMS_PER_BATCH: usize = 512;
/// Values per ingest call: about 1.2 MB of f32, under the 2 MB inter-canister payload bound.
const MAX_VALUES_PER_BATCH: usize = 300_000;

fn log(message: &str) {
    eprintln!("[adr0152-mldr] {message}");
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .map_or(default, |value| value.parse().expect("a number"))
}

// ──── dataset ────

struct Dataset {
    ids: Vec<String>,
    texts: Vec<String>,
    /// (query id, text, relevant document ids with their grade)
    queries: Vec<(String, String, HashMap<String, u32>)>,
}

fn jsonl(path: &Path) -> Vec<serde_json::Value> {
    let file = std::fs::File::open(path).unwrap_or_else(|error| panic!("{path:?}: {error}"));
    std::io::BufReader::new(file)
        .lines()
        .map(|line| serde_json::from_str(&line.expect("line")).expect("json line"))
        .collect()
}

fn field(row: &serde_json::Value, name: &str) -> String {
    row.get(name)
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Reads the BEIR layout as concorde's longdoc.py does: a document is `title\ntext`, or `text`
/// without a title; a query counts when it has a relevant document in the corpus.
fn load_dataset(dir: &Path) -> Dataset {
    let mut ids = Vec::new();
    let mut texts = Vec::new();
    for row in jsonl(&dir.join("corpus.jsonl")) {
        let title = field(&row, "title");
        let text = field(&row, "text");
        ids.push(field(&row, "_id"));
        texts.push(if title.is_empty() {
            text
        } else {
            format!("{title}\n{text}")
        });
    }
    let known: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
    let mut relevant: BTreeMap<String, HashMap<String, u32>> = BTreeMap::new();
    let qrels = std::fs::read_to_string(dir.join("qrels/test.tsv")).expect("qrels");
    for line in qrels.lines().skip(1) {
        let mut parts = line.split('\t');
        let (Some(qid), Some(doc), Some(grade)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let grade: u32 = grade.trim().parse().expect("grade");
        if grade > 0 && known.contains(doc) {
            relevant
                .entry(qid.to_owned())
                .or_default()
                .insert(doc.to_owned(), grade);
        }
    }
    let mut queries = Vec::new();
    for row in jsonl(&dir.join("queries.jsonl")) {
        let qid = field(&row, "_id");
        if let Some(grades) = relevant.remove(&qid) {
            queries.push((qid, field(&row, "text"), grades));
        }
    }
    Dataset {
        ids,
        texts,
        queries,
    }
}

/// nDCG@10 and Recall@100 of one ranking, as hybrid_eval.py and longdoc.py compute them.
fn quality(ranked: &[&str], grades: &HashMap<String, u32>) -> (f64, f64) {
    let gain = |doc: &str| f64::from(grades.get(doc).copied().unwrap_or(0));
    let dcg: f64 = ranked
        .iter()
        .take(TOP)
        .enumerate()
        .map(|(rank, doc)| gain(doc) / ((rank + 2) as f64).log2())
        .sum();
    let mut ideal: Vec<u32> = grades.values().copied().collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let idcg: f64 = ideal
        .iter()
        .take(TOP)
        .enumerate()
        .map(|(rank, grade)| f64::from(*grade) / ((rank + 2) as f64).log2())
        .sum();
    let found = ranked
        .iter()
        .take(DEPTH)
        .filter(|doc| grades.get(**doc).copied().unwrap_or(0) > 0)
        .count();
    (
        if idcg > 0.0 { dcg / idcg } else { 0.0 },
        found as f64 / grades.len() as f64,
    )
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len().max(1) as f64
}

fn percentile(values: &[f64], share: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let index = ((sorted.len() as f64 * share).ceil() as usize).clamp(1, sorted.len()) - 1;
    sorted[index]
}

// ──── native passages, cached ────

/// Every document's passage vectors, in corpus order.
struct Passages {
    per_doc: Vec<Vec<Vec<f32>>>,
    seconds: f64,
}

fn image_description(bytes: &[u8]) -> EmbeddingModelImage {
    EmbeddingModelImage {
        artifact_id: ArtifactId::new(
            CanisterKind::EmbeddingModel,
            format!("{}@e2e", MODEL.name()),
            sha256(bytes),
        ),
        byte_length: u64::try_from(bytes.len()).expect("image length"),
        chunk_count: 1,
    }
}

fn write_cache(path: &Path, passages: &Passages) {
    let mut out = std::io::BufWriter::new(std::fs::File::create(path).expect("create cache"));
    out.write_all(&passages.seconds.to_le_bytes())
        .expect("write");
    for doc in &passages.per_doc {
        out.write_all(&u32::try_from(doc.len()).expect("count").to_le_bytes())
            .expect("write");
        for vector in doc {
            for value in vector {
                out.write_all(&value.to_le_bytes()).expect("write");
            }
        }
    }
    out.flush().expect("flush cache");
}

fn read_cache(path: &Path, docs: usize) -> Option<Passages> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .read_to_end(&mut bytes)
        .ok()?;
    let mut at = 0usize;
    let mut take = |n: usize| {
        let slice = bytes.get(at..at + n)?;
        at += n;
        Some(slice.to_vec())
    };
    let seconds = f64::from_le_bytes(take(8)?.try_into().ok()?);
    let mut per_doc = Vec::with_capacity(docs);
    for _ in 0..docs {
        let count = u32::from_le_bytes(take(4)?.try_into().ok()?) as usize;
        let mut doc = Vec::with_capacity(count);
        for _ in 0..count {
            let raw = take(DIMS * 4)?;
            doc.push(
                raw.chunks_exact(4)
                    .map(|c| f32::from_le_bytes(c.try_into().expect("4 bytes")))
                    .collect(),
            );
        }
        per_doc.push(doc);
    }
    Some(Passages { per_doc, seconds })
}

/// Embeds `texts` as passages on `threads` threads, printing progress and the projected total.
/// With `stop_after`, embeds that many documents only and returns `None` after projecting.
fn embed_passages(
    embedder: &GlevEmbedder,
    texts: &[String],
    threads: usize,
    stop_after: Option<usize>,
    max_minutes: f64,
) -> Option<Passages> {
    let splitter = embedder
        .passages(DEFAULT_PASSAGE_TOKENS, DEFAULT_PASSAGE_OVERLAP)
        .expect("passage splitter");
    let total_bytes: usize = texts.iter().map(String::len).sum();
    let limit = stop_after.unwrap_or(texts.len()).min(texts.len());
    let next = AtomicUsize::new(0);
    let done_bytes = AtomicUsize::new(0);
    let done_docs = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Vec<Vec<f32>>>>> = Mutex::new(vec![None; limit]);
    let started = Instant::now();
    let projection_checked = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= limit {
                        break;
                    }
                    let vectors: Vec<Vec<f32>> = splitter
                        .embed(&texts[index])
                        .expect("embed passages")
                        .into_iter()
                        .map(|passage| passage.values)
                        .collect();
                    results.lock().expect("results")[index] = Some(vectors);
                    let bytes = done_bytes.fetch_add(texts[index].len(), Ordering::Relaxed)
                        + texts[index].len();
                    let docs = done_docs.fetch_add(1, Ordering::Relaxed) + 1;
                    let elapsed = started.elapsed().as_secs_f64();
                    let projected = elapsed * total_bytes as f64 / bytes as f64;
                    if docs % 50 == 0 || docs == limit {
                        log(&format!(
                            "embedded {docs}/{} docs in {:.1} min; projected total {:.1} min",
                            texts.len(),
                            elapsed / 60.0,
                            projected / 60.0
                        ));
                    }
                    // Decide once, after enough text to project from.
                    if stop_after.is_none()
                        && docs == (threads * 8).min(limit)
                        && !projection_checked.swap(true, Ordering::Relaxed)
                        && projected / 60.0 > max_minutes
                    {
                        panic!(
                            "embedding projects to {:.0} min (> {max_minutes} min); \
                             stopping before the long run",
                            projected / 60.0
                        );
                    }
                }
            });
        }
    });
    let seconds = started.elapsed().as_secs_f64();
    if stop_after.is_some() {
        let bytes = done_bytes.load(Ordering::Relaxed);
        log(&format!(
            "estimate: {limit} docs ({bytes} bytes) in {seconds:.1}s on {threads} threads; \
             all {} docs ({total_bytes} bytes) project to {:.1} min",
            texts.len(),
            seconds * total_bytes as f64 / bytes as f64 / 60.0
        ));
        return None;
    }
    let per_doc = results
        .into_inner()
        .expect("results")
        .into_iter()
        .map(|doc| doc.expect("every document embedded"))
        .collect();
    Some(Passages { per_doc, seconds })
}

/// Cuts `text` to what the inference canister takes (`MAX_EMBED_TEXT_TOKENS` with the special
/// tokens): the first passage of the 126-token splitter. Returns the text and whether it was cut.
fn fit_query(short: &GlevEmbedder, text: &str) -> (String, bool) {
    let splitter = short
        .passages(MAX_EMBED_TEXT_TOKENS - 2, 0)
        .expect("query splitter");
    let passages = splitter.embed(text).expect("split query");
    match passages.as_slice() {
        [] | [_] => (text.to_owned(), false),
        [first, ..] => (text[first.start..first.end].to_owned(), true),
    }
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Brute-force ranking by the best passage, nearest first.
fn brute_force(query: &[f32], passages: &Passages) -> Vec<usize> {
    let mut scored: Vec<(usize, f32)> = passages
        .per_doc
        .iter()
        .enumerate()
        .map(|(doc, vectors)| {
            let best = vectors
                .iter()
                .map(|v| dot(query, v))
                .fold(f32::NEG_INFINITY, f32::max);
            (doc, best)
        })
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().take(DEPTH).map(|(doc, _)| doc).collect()
}

// ──── canisters (as adr0148_text_query_embedding) ────

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|crates| crates.parent())
        .expect("workspace root")
        .to_path_buf()
}

fn inference_wasm() -> Option<Vec<u8>> {
    let path = std::env::var("INFERENCE_WASM").map_or_else(
        |_| {
            workspace_root()
                .join("target/wasm32-unknown-unknown/release/gleaph_routing_canister.wasm")
        },
        PathBuf::from,
    );
    path.exists()
        .then(|| std::fs::read(path).expect("read inference wasm"))
}

fn update<T: candid::CandidType + for<'de> candid::Deserialize<'de>>(
    env: &FederationEnv,
    canister: Principal,
    method: &str,
    args: Vec<u8>,
) -> T {
    let bytes = env
        .pic
        .update_call(canister, env.admin, method, args)
        .unwrap_or_else(|error| panic!("{method}: {error}"));
    Decode!(&bytes, T).unwrap_or_else(|error| panic!("decode {method}: {error}"))
}

fn publish_artifact(
    env: &FederationEnv,
    provision: Principal,
    kind: CanisterKind,
    version: &str,
    bytes: &[u8],
) -> ArtifactId {
    let chunks: Vec<&[u8]> = bytes.chunks(MAX_CHUNK_BYTES).collect();
    let id = ArtifactId::new(kind, version.to_owned(), sha256(bytes));
    update::<Result<ArtifactMetadata, gleaph_provision::types::ArtifactError>>(
        env,
        provision,
        "artifact_publish_metadata",
        Encode!(&ArtifactPublishMetadataArgs {
            canister_kind: kind,
            semantic_version: version.to_owned(),
            sha256: id.sha256,
            byte_length: u64::try_from(bytes.len()).expect("artifact length"),
            chunk_hashes: chunks.iter().map(|chunk| sha256(chunk)).collect(),
        })
        .expect("encode metadata"),
    )
    .expect("publish metadata");
    for (index, chunk) in chunks.iter().enumerate() {
        update::<Result<ArtifactUpload, gleaph_provision::types::ArtifactError>>(
            env,
            provision,
            "artifact_upload_chunk",
            Encode!(&ArtifactUploadChunkArgs {
                artifact_id: id.clone(),
                chunk_index: u32::try_from(index).expect("chunk index"),
                bytes: chunk.to_vec(),
            })
            .expect("encode chunk"),
        )
        .expect("upload chunk");
    }
    id
}

/// Publishes and activates a release whose Inference artifact is `wasm` and whose embedding
/// model is `image`, then has Provision install the inference canister with it.
fn provision_inference(env: &FederationEnv, wasm: &[u8], image: &[u8]) -> (Principal, ArtifactId) {
    let provision = install_provision_canister(&env.pic, env.admin, &[]);
    let mut ids: Vec<ArtifactId> = CanisterKind::CODE
        .into_iter()
        .filter(|kind| *kind != CanisterKind::Inference)
        .map(|kind| publish_artifact(env, provision, kind, "0.1.0", &[0x5a]))
        .collect();
    ids.push(publish_artifact(
        env,
        provision,
        CanisterKind::Inference,
        "0.1.0",
        wasm,
    ));
    let model = publish_artifact(
        env,
        provision,
        CanisterKind::EmbeddingModel,
        &format!("{}@e2e", MODEL.name()),
        image,
    );
    ids.push(model.clone());
    let release_id = ReleaseId("adr0152-mldr".to_owned());
    let manifest = update::<Result<ReleaseManifest, ReleaseError>>(
        env,
        provision,
        "release_publish",
        Encode!(&ReleasePublishArgs {
            artifact_ids: ids,
            release_id: release_id.clone(),
        })
        .expect("encode release"),
    )
    .expect("publish release");
    assert_eq!(manifest.embedding_model_artifact, Some(model.clone()));
    update::<Result<ReleaseActivateResult, ReleaseError>>(
        env,
        provision,
        "release_activate",
        Encode!(&ReleaseActivateArgs { release_id }).expect("encode activate"),
    )
    .expect("activate release");

    let inference = env.pic.create_canister();
    env.pic.add_cycles(inference, 1_000_000_000_000_000);
    env.pic
        .set_controllers(inference, None, vec![env.admin, env.router, provision])
        .expect("inference controllers");
    let installed = update::<Result<ReleaseInstallResult, InstallError>>(
        env,
        provision,
        "release_install",
        Encode!(&ReleaseInstallArgs {
            target_canister_kind: CanisterKind::Inference,
            registry_version: 1,
            install_args: Encode!().expect("encode init"),
            target_canister_id: Some(inference),
        })
        .expect("encode install"),
    )
    .expect("install inference with its model");
    assert_eq!(installed.target_canister_id, inference);
    (inference, model)
}

fn ingest_batch(env: &FederationEnv, items: Vec<AdminIngestVertexEmbeddingBatchItem>) -> usize {
    let count = items.len();
    let args = AdminIngestVertexEmbeddingBatchArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        embedding_name: EMBEDDING_NAME.to_string(),
        model: Some(MODEL),
        items,
    };
    let encoded = Encode!(&args).expect("encode ingest");
    let mut attempt = 0;
    let results = loop {
        let reply = update::<
            Result<Vec<Result<VertexEmbeddingIngestionResult, String>>, RouterError>,
        >(env, env.router, "ingest_vertex_embeddings", encoded.clone());
        match reply {
            Ok(results) => break results,
            Err(error) if format!("{error:?}").contains("outbox capacity") && attempt < 50 => {
                attempt += 1;
                env.pic.advance_time(Duration::from_secs(5));
                for _ in 0..10 {
                    env.pic.tick();
                }
            }
            Err(error) => panic!("ingest_vertex_embeddings: {error:?}"),
        }
    };
    assert_eq!(results.len(), count);
    let mut pending = 0;
    for result in results {
        if result.expect("embedding ingested").projection_outcome
            == VertexEmbeddingProjectionOutcome::Pending
        {
            pending += 1;
        }
    }
    pending
}

fn search_query_text() -> String {
    format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {EMBEDDING_NAME} FOR $q LIMIT {DEPTH}) SCORE AS score \
         RETURN ELEMENT_ID(d) AS d_id, score ORDER BY score DESC"
    )
}

/// One text search through Router's composite `gql_query`: the hits' element ids, nearest
/// first, or the Router's error.
fn search(env: &FederationEnv, query: &str, text: &str) -> Result<Vec<Vec<u8>>, RouterError> {
    let params = gleaph_gql_ic::wire::encode_gql_params_blob(vec![(
        "q".to_owned(),
        Value::Text(text.into()),
    )])
    .expect("encode params");
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query",
            Encode!(&query.to_string(), &params, &ReadMode::Eventual).expect("encode gql_query"),
        )
        .unwrap_or_else(|error| panic!("gql_query: {error:?}"));
    let result = Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql_query")?;
    let Some(rows_blob) = result.rows_blob else {
        return Ok(Vec::new());
    };
    Ok(GqlWireRows::decode_blob(&rows_blob)
        .expect("decode rows")
        .rows
        .into_iter()
        .map(|row| {
            match row
                .columns
                .into_iter()
                .find(|(name, _)| name == "d_id")
                .map(|(_, value)| value)
            {
                Some(GqlWireValue::Bytes(id)) => id,
                other => panic!("d_id must be bytes, got {other:?}"),
            }
        })
        .collect())
}

#[test]
#[ignore = "needs GLEAPH_EMBEDDING_IMAGE, the inference wasm and MLDR_DATASET; embeds for tens of minutes"]
#[expect(
    clippy::too_many_lines,
    reason = "one measured run, step by step, reads best in one place"
)]
fn mldr_passages_rank_through_the_production_path() {
    let (Some(image_path), Some(dataset_dir)) = (
        std::env::var_os("GLEAPH_EMBEDDING_IMAGE"),
        std::env::var_os("MLDR_DATASET").map(PathBuf::from),
    ) else {
        eprintln!("GLEAPH_EMBEDDING_IMAGE or MLDR_DATASET is unset; skipping");
        return;
    };
    let out_dir =
        std::env::var_os("MLDR_OUT").map_or_else(|| dataset_dir.join("e2e"), PathBuf::from);
    std::fs::create_dir_all(&out_dir).expect("out dir");
    let threads = env_usize("MLDR_EMBED_THREADS", 4);
    let max_minutes = env_usize("MLDR_MAX_EMBED_MINUTES", 90) as f64;

    let dataset = load_dataset(&dataset_dir);
    log(&format!(
        "{} docs, {} judged queries from {}",
        dataset.ids.len(),
        dataset.queries.len(),
        dataset_dir.display()
    ));
    let image = std::fs::read(&image_path).expect("read embedding image");
    let verified = ModelImage::verified(&image_description(&image), image.clone()).expect("image");
    let embedder = GlevEmbedder::load(&verified, DEFAULT_PASSAGE_TOKENS + 2).expect("load image");
    let short = GlevEmbedder::load(&verified, MAX_EMBED_TEXT_TOKENS).expect("load image");

    // 1. Passages, embedded natively (cached: the canister half can rerun without it).
    if let Some(docs) = std::env::var("MLDR_ESTIMATE_DOCS")
        .ok()
        .map(|value| value.parse::<usize>().expect("a number"))
    {
        embed_passages(
            &embedder,
            &dataset.texts,
            threads,
            Some(docs),
            f64::INFINITY,
        );
        return;
    }
    let digest: String = sha256(&image)[..4].iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    let cache = out_dir.join(format!("int8-passages-n{}-{digest}.bin", dataset.ids.len()));
    let passages = read_cache(&cache, dataset.ids.len()).unwrap_or_else(|| {
        let passages = embed_passages(&embedder, &dataset.texts, threads, None, max_minutes)
            .expect("all documents");
        write_cache(&cache, &passages);
        passages
    });
    let passage_count: usize = passages.per_doc.iter().map(Vec::len).sum();
    log(&format!(
        "passages: {passage_count} over {} docs (max {} per doc), embedded in {:.1} min on {threads} threads",
        passages.per_doc.len(),
        passages.per_doc.iter().map(Vec::len).max().unwrap_or(0),
        passages.seconds / 60.0
    ));

    // 2. Queries as the canister takes them: cut to 128 tokens when longer.
    let fitted: Vec<(String, bool)> = dataset
        .queries
        .iter()
        .map(|(_, text, _)| fit_query(&short, text))
        .collect();
    let cut = fitted.iter().filter(|(_, cut)| *cut).count();
    let over_bytes = dataset
        .queries
        .iter()
        .filter(|(_, text, _)| text.len() > gleaph_routing_wire::MAX_EMBED_TEXT_BYTES)
        .count();
    log(&format!(
        "queries over {MAX_EMBED_TEXT_TOKENS} tokens: {cut} (cut to fit); over 2 KiB: {over_bytes}"
    ));

    // 3. Native brute force over the same INT8 vectors: the index's loss is the gap to this.
    let mut native = Vec::new();
    for ((_, _, grades), (text, _)) in dataset.queries.iter().zip(&fitted) {
        let query = short.embed_document(text).expect("embed query").values;
        let ranked: Vec<&str> = brute_force(&query, &passages)
            .into_iter()
            .map(|doc| dataset.ids[doc].as_str())
            .collect();
        native.push(quality(&ranked, grades));
    }
    let native_ndcg = mean(&native.iter().map(|q| q.0).collect::<Vec<_>>());
    let native_recall = mean(&native.iter().map(|q| q.1).collect::<Vec<_>>());
    log(&format!(
        "native INT8 brute force: nDCG@10 {native_ndcg:.4}, R@100 {native_recall:.4}"
    ));

    // 4. Canisters: Provision installs the inference canister with the release's image.
    let Some(wasm) = inference_wasm() else {
        eprintln!("inference wasm is not built; stopping after the native half");
        return;
    };
    let env = install_single_shard_federation();
    env.pic
        .set_controllers(env.router, None, vec![env.admin])
        .expect("router controller");
    let started = Instant::now();
    let (inference, model) = provision_inference(&env, &wasm, &image);
    log(&format!(
        "provision release and install inference: {:.1}s",
        started.elapsed().as_secs_f64()
    ));
    let loaded = env
        .pic
        .query_call(
            inference,
            env.admin,
            "embedding_model",
            Encode!().expect("encode"),
        )
        .expect("embedding_model");
    assert_eq!(
        Decode!(&loaded, Option<LoadedEmbeddingModel>).expect("decode embedding_model"),
        Some(LoadedEmbeddingModel {
            model: MODEL,
            sha256: model.sha256,
        })
    );
    update::<Result<(), RouterError>>(
        &env,
        env.router,
        "admin_set_inference_canister",
        Encode!(&Some(inference)).expect("encode"),
    )
    .expect("bind inference canister");
    let vector = install_vector_canister(&env.pic, env.router);
    ensure_user_graph_type(&env);
    create_model_vector_index_as_admin(&env, EMBEDDING_NAME, "User", MODEL.name(), Some(vector));
    activate_vector_target(&env, vector);

    // 5. One vertex per document, then its passages through ingest_vertex_embeddings.
    let label = user_vertex_label_id(&env);
    let key = ElementIdEncodingKey(
        graph_element_id_encoding_key(&env.pic, env.admin, env.router, GRAPH_NAME).0,
    );
    let started = Instant::now();
    let encoded: Vec<Vec<u8>> = (0..dataset.ids.len())
        .map(|_| {
            let local = e2e_insert_vertex_with_label(&env, env.graph_source, label).local_vertex_id;
            encode_global_vertex_id(&key, GlobalVertexId::new(ShardId::new(0), local.into()))
                .0
                .to_vec()
        })
        .collect();
    log(&format!(
        "insert {} vertices: {:.1}s",
        encoded.len(),
        started.elapsed().as_secs_f64()
    ));
    let doc_of: HashMap<&[u8], usize> = encoded
        .iter()
        .enumerate()
        .map(|(doc, id)| (id.as_slice(), doc))
        .collect();

    let started = Instant::now();
    let (mut batches, mut pending) = (0usize, 0usize);
    let mut items = Vec::new();
    let mut values_in_batch = 0usize;
    for (doc, vectors) in passages.per_doc.iter().enumerate() {
        let values: Vec<f32> = vectors.iter().flatten().copied().collect();
        if !items.is_empty()
            && (items.len() == MAX_ITEMS_PER_BATCH
                || values_in_batch + values.len() > MAX_VALUES_PER_BATCH)
        {
            pending += ingest_batch(&env, std::mem::take(&mut items));
            batches += 1;
            values_in_batch = 0;
        }
        values_in_batch += values.len();
        items.push(AdminIngestVertexEmbeddingBatchItem {
            encoded_vertex_id: encoded[doc].clone(),
            values,
        });
    }
    if !items.is_empty() {
        pending += ingest_batch(&env, items);
        batches += 1;
    }
    for _ in 0..20 {
        env.pic.tick();
    }
    let ingest_seconds = started.elapsed().as_secs_f64();
    log(&format!(
        "ingest {passage_count} passages of {} docs in {batches} calls: {ingest_seconds:.1}s \
         ({pending} pending)",
        dataset.ids.len()
    ));

    // 6. Every judged query as a string, embedded in the canister, top 100 documents.
    let query = search_query_text();
    let mut rows = Vec::new();
    let mut latencies = Vec::new();
    let mut run = String::new();
    for ((qid, _, grades), (text, was_cut)) in dataset.queries.iter().zip(&fitted) {
        let started = Instant::now();
        let hits = search(&env, &query, text)
            .unwrap_or_else(|error| panic!("search {qid} ({was_cut}): {error:?}"));
        let seconds = started.elapsed().as_secs_f64();
        latencies.push(seconds);
        let ranked: Vec<&str> = hits
            .iter()
            .map(|id| dataset.ids[*doc_of.get(id.as_slice()).expect("a document vertex")].as_str())
            .collect();
        for (rank, doc) in ranked.iter().enumerate() {
            let _ = writeln!(run, "{qid}\t{}\t{doc}", rank + 1);
        }
        rows.push(quality(&ranked, grades));
    }
    let ndcg = mean(&rows.iter().map(|q| q.0).collect::<Vec<_>>());
    let recall = mean(&rows.iter().map(|q| q.1).collect::<Vec<_>>());
    let (mean_ms, p95_ms) = (mean(&latencies) * 1e3, percentile(&latencies, 0.95) * 1e3);
    log(&format!(
        "canister text search: nDCG@10 {ndcg:.4}, R@100 {recall:.4}; \
         wall per query mean {mean_ms:.0} ms, p95 {p95_ms:.0} ms"
    ));

    let summary = serde_json::json!({
        "docs": dataset.ids.len(),
        "queries": dataset.queries.len(),
        "passages": passage_count,
        "embed_threads": threads,
        "embed_seconds": passages.seconds,
        "queries_cut_to_128_tokens": cut,
        "queries_over_2kib": over_bytes,
        "native_int8_bruteforce": {"ndcg10": native_ndcg, "recall100": native_recall},
        "canister": {"ndcg10": ndcg, "recall100": recall},
        "ingest_seconds": ingest_seconds,
        "ingest_calls": batches,
        "ingest_pending": pending,
        "search_wall_ms": {"mean": mean_ms, "p95": p95_ms, "max": percentile(&latencies, 1.0) * 1e3},
    });
    std::fs::write(
        out_dir.join("summary.json"),
        serde_json::to_string_pretty(&summary).expect("json"),
    )
    .expect("write summary");
    std::fs::write(out_dir.join("run.tsv"), run).expect("write run");
    log(&format!("wrote {}", out_dir.join("summary.json").display()));
}
