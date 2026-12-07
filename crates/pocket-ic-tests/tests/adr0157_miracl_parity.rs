//! Accuracy parity on real data (ADR 0153, 0157): a MIRACL-ja subset goes into a PocketIC graph
//! the production way, and its held-out questions are searched through `gql_query`, hybrid
//! (`VECTOR INDEX ... , TEXT INDEX ...`) with and without `RERANK FOR $q ON d.body`, so glev's
//! `experiments/decision_rag/gleaph_parity.py score` can compare nDCG@10 with the experiments'.
//!
//! The documents are vertices whose `body` is indexed by a TEXT index (the default multilingual
//! analyzer with the Japanese dictionary) and by a vector index with `model` and
//! `late_interaction`; their passage vectors and token vectors are embedded natively from the
//! release's image, as `gleaph embed text --late-interaction` does, and the questions are embedded
//! in the inference canister inside the query.
//!
//! Ignored: it needs `GLEAPH_PARITY_SET` (`set.jsonl` from `gleaph_parity.py make`),
//! `GLEAPH_LATE_EMBEDDING_IMAGE` (a bekko-a8m image exported with `--late`), the inference wasm
//! (`cargo build -p gleaph-routing-canister --target wasm32-unknown-unknown --release`) and the
//! ipadic images under `resources/mecrab`. It writes `GLEAPH_PARITY_OUT` (one JSON line per
//! question and mode: the hits as `[document, score]`, best first, and the call's wall time).
//! Native embedding is slow in a debug build; run with
//! `--config 'profile.dev.package.glev-infer.opt-level=3'` (and `tokenizers`).

#![expect(
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "a test harness reports a failure by panicking"
)]

use std::collections::HashMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use candid::{Decode, Encode, Principal};
use gleaph_gql_ic::wire::encode_gql_params_blob;
use gleaph_gql_ic_wire::{GqlWireRows, GqlWireValue};
use gleaph_graph_kernel::federation::{
    ElementIdEncodingKey, GlobalVertexId, RouterError, ShardId, encode_global_vertex_id,
};
use gleaph_graph_kernel::plan_exec::GqlQueryResult;
use gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult;
use gleaph_migration_api::{
    ApplySchemaMigrationArgs, ApplySchemaMigrationArgsV1, ApplySchemaMigrationResult,
    ApplySchemaMigrationResultV1, SchemaMigrationApplyStatus, SchemaMigrationGraphSelector,
};
use gleaph_pocket_ic_tests::{
    CanisterWasm, FederationEnv, GRAPH_NAME, activate_vector_target,
    create_late_vector_index_as_admin, finish_provision_wired_single_shard_federation,
    gql_mutate_as_admin, graph_element_id_encoding_key, install_provision_canister,
    install_provision_wired_router, list_vector_indexes_as_admin, wasm_bytes,
};
use gleaph_provision::types::{
    ArtifactId, ArtifactMetadata, ArtifactPublishMetadataArgs, ArtifactUpload,
    ArtifactUploadChunkArgs, CanisterKind, EmbeddingModelImage, InstallError, MAX_CHUNK_BYTES,
    ReleaseActivateArgs, ReleaseActivateResult, ReleaseError, ReleaseId, ReleaseInstallArgs,
    ReleaseInstallResult, ReleaseManifest, ReleasePublishArgs, sha256,
};
use gleaph_router::types::{
    AdminIngestVertexEmbeddingBatchArgs, AdminIngestVertexEmbeddingBatchItem, TextIndexInfo,
    TextIndexStatusView,
};
use gleaph_routing_wire::EmbeddingModelId;
use gleaph_sdk::embedding::glev::{
    DEFAULT_MAX_DOCUMENT_TOKENS, DEFAULT_PASSAGE_OVERLAP, DEFAULT_PASSAGE_TOKENS, GlevEmbedder,
    ModelImage,
};
use leaph_gql::Value;
use pocket_ic::PocketIc;

const LABEL: &str = "Doc";
const PROPERTY: &str = "body";
const TEXT_INDEX: &str = "doc_text";
const VECTOR_INDEX: &str = "doc_vec";
const MIGRATION_ID: &str = "000157_miracl_parity";
const MODEL: EmbeddingModelId = EmbeddingModelId::BekkoEmbeddingV1A8m;
const INGEST_BATCH: usize = 16;

fn log(step: &str, started: Instant) {
    eprintln!("[parity] {step}: {:.1}s", started.elapsed().as_secs_f64());
}

// -- Provision: one release for the graph's own canisters, one for the inference canister ------

fn call<
    R: candid::CandidType + serde::de::DeserializeOwned,
    E: candid::CandidType + serde::de::DeserializeOwned + std::fmt::Debug,
>(
    pic: &PocketIc,
    sender: Principal,
    canister: Principal,
    method: &str,
    args: Vec<u8>,
) -> R {
    let bytes = pic
        .update_call(canister, sender, method, args)
        .unwrap_or_else(|e| panic!("{method}: {e:?}"));
    Decode!(&bytes, Result<R, E>)
        .unwrap_or_else(|e| panic!("decode {method}: {e}"))
        .unwrap_or_else(|e| panic!("{method} rejected: {e:?}"))
}

fn publish(
    pic: &PocketIc,
    admin: Principal,
    provision: Principal,
    kind: CanisterKind,
    version: &str,
    bytes: &[u8],
) -> ArtifactId {
    let chunks: Vec<&[u8]> = bytes.chunks(MAX_CHUNK_BYTES).collect();
    let id = ArtifactId::new(kind, version.to_owned(), sha256(bytes));
    let _: ArtifactMetadata = call::<_, gleaph_provision::types::ArtifactError>(
        pic,
        admin,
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
    );
    for (index, chunk) in chunks.iter().enumerate() {
        let _: ArtifactUpload = call::<_, gleaph_provision::types::ArtifactError>(
            pic,
            admin,
            provision,
            "artifact_upload_chunk",
            Encode!(&ArtifactUploadChunkArgs {
                artifact_id: id.clone(),
                chunk_index: u32::try_from(index).expect("chunk index"),
                bytes: chunk.to_vec(),
            })
            .expect("encode chunk"),
        );
    }
    id
}

fn activate(
    pic: &PocketIc,
    admin: Principal,
    provision: Principal,
    release: &str,
    ids: Vec<ArtifactId>,
) -> ReleaseManifest {
    let release_id = ReleaseId(release.to_owned());
    let manifest: ReleaseManifest = call::<_, ReleaseError>(
        pic,
        admin,
        provision,
        "release_publish",
        Encode!(&ReleasePublishArgs {
            artifact_ids: ids,
            release_id: release_id.clone(),
        })
        .expect("encode release"),
    );
    let _: ReleaseActivateResult = call::<_, ReleaseError>(
        pic,
        admin,
        provision,
        "release_activate",
        Encode!(&ReleaseActivateArgs { release_id }).expect("encode activate"),
    );
    manifest
}

fn text_wasm() -> Vec<u8> {
    if let Ok(path) = std::env::var("TEXT_INDEX_WASM") {
        return std::fs::read(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let target = root.join("target").join("pocket-ic-text-wasm");
    let status = std::process::Command::new("cargo")
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", &target)
        .args([
            "build",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "--package",
            "text-canister",
        ])
        .status()
        .expect("spawn cargo build");
    assert!(status.success(), "text canister wasm build failed");
    std::fs::read(target.join("wasm32-unknown-unknown/release/text_canister.wasm"))
        .expect("read text wasm")
}

/// The wired Provision's release: the graph, vector and text canisters it provisions.
fn activate_graph_release(pic: &PocketIc, admin: Principal, provision: Principal) {
    let dummy = [0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
    let ids = vec![
        publish(pic, admin, provision, CanisterKind::Router, "0.1.0", &dummy),
        publish(
            pic,
            admin,
            provision,
            CanisterKind::Graph,
            "0.1.0",
            &wasm_bytes(CanisterWasm::Graph),
        ),
        publish(
            pic,
            admin,
            provision,
            CanisterKind::PropertyIndex,
            "0.1.0",
            &dummy,
        ),
        publish(
            pic,
            admin,
            provision,
            CanisterKind::VectorCanister,
            "0.1.0",
            &wasm_bytes(CanisterWasm::VectorIndex),
        ),
        publish(
            pic,
            admin,
            provision,
            CanisterKind::TextCanister,
            "0.1.0",
            &text_wasm(),
        ),
        publish(
            pic,
            admin,
            provision,
            CanisterKind::Inference,
            "0.1.0",
            &dummy,
        ),
    ];
    activate(pic, admin, provision, "parity-graph", ids);
}

/// A second Provision whose release carries the inference wasm and the model image installs the
/// inference canister (as in `adr0148_text_query_embedding`); returns it and that Provision.
fn provision_inference(env: &FederationEnv, wasm: &[u8], image: &[u8]) -> (Principal, Principal) {
    let provision = install_provision_canister(&env.pic, env.admin, &[]);
    let mut ids: Vec<ArtifactId> = CanisterKind::CODE
        .into_iter()
        .filter(|kind| *kind != CanisterKind::Inference)
        .map(|kind| publish(&env.pic, env.admin, provision, kind, "parity", &[0x5a]))
        .collect();
    ids.push(publish(
        &env.pic,
        env.admin,
        provision,
        CanisterKind::Inference,
        "parity",
        wasm,
    ));
    ids.push(publish(
        &env.pic,
        env.admin,
        provision,
        CanisterKind::EmbeddingModel,
        &format!("{}@parity", MODEL.name()),
        image,
    ));
    activate(&env.pic, env.admin, provision, "parity", ids);
    let inference = env.pic.create_canister();
    env.pic.add_cycles(inference, 1_000_000_000_000_000);
    env.pic
        .set_controllers(inference, None, vec![env.admin, env.router, provision])
        .expect("inference controllers");
    let installed: ReleaseInstallResult = call::<_, InstallError>(
        &env.pic,
        env.admin,
        provision,
        "release_install",
        Encode!(&ReleaseInstallArgs {
            target_canister_kind: CanisterKind::Inference,
            registry_version: 1,
            install_args: Encode!().expect("encode init"),
            target_canister_id: Some(inference),
            mode: None,
        })
        .expect("encode install"),
    );
    assert_eq!(installed.target_canister_id, inference);
    (provision, inference)
}

/// The release's image, downloaded from Provision the way the SDK does and loaded natively.
fn native_embedder(env: &FederationEnv, provision: Principal) -> GlevEmbedder {
    let query = |method: &str, args: Vec<u8>| {
        env.pic
            .query_call(provision, env.admin, method, args)
            .unwrap_or_else(|error| panic!("{method}: {error}"))
    };
    let image = Decode!(
        &query("embedding_model_image", Encode!().expect("encode")),
        Option<EmbeddingModelImage>
    )
    .expect("decode image")
    .expect("the release carries a model");
    let mut bytes = Vec::new();
    for chunk_index in 0..image.chunk_count {
        let chunk = Decode!(
            &query(
                "embedding_model_image_chunk",
                Encode!(&image.artifact_id, &chunk_index).expect("encode")
            ),
            Result<Vec<u8>, gleaph_provision::types::ArtifactError>
        )
        .expect("decode chunk")
        .expect("chunk");
        bytes.extend(chunk);
    }
    let image = ModelImage::verified(&image, bytes).expect("the release's image");
    GlevEmbedder::load(&image, DEFAULT_MAX_DOCUMENT_TOKENS).expect("load natively")
}

// -- The TEXT index: catalog dictionary, DDL, backfill to Ready, writer -------------------------

fn mecab_container() -> Vec<u8> {
    const IMAGES: [&str; 4] = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"];
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/mecrab");
    let images: Vec<(String, Vec<u8>)> = IMAGES
        .iter()
        .map(|n| {
            (
                (*n).to_owned(),
                std::fs::read(dir.join(n))
                    .unwrap_or_else(|e| panic!("read resources/mecrab/{n}: {e}")),
            )
        })
        .collect();
    morph_dict::container::build(&images).expect("the four MeCab images fit a container")
}

fn seed_dictionary_catalog(
    env: &FederationEnv,
    provision: Principal,
    raw: &[u8],
    frames: &[Vec<u8>],
) {
    use gleaph_provision::types::{
        DictCatalogError, DictCatalogFinalizeArgs, DictCatalogKey, DictCatalogStatus,
        DictCatalogUploadChunkArgs,
    };
    let key = DictCatalogKey {
        kind: "ipadic".to_owned(),
        version: "2.7.0".to_owned(),
    };
    for (chunk_index, frame) in frames.iter().enumerate() {
        let _: DictCatalogStatus = call::<_, DictCatalogError>(
            &env.pic,
            env.admin,
            provision,
            "admin_upload_dict_catalog_chunk",
            Encode!(&DictCatalogUploadChunkArgs {
                key: key.clone(),
                chunk_index: u32::try_from(chunk_index).expect("chunk index"),
                frame_digest: xxhash_rust::xxh3::xxh3_128(frame),
                bytes: frame.clone(),
            })
            .expect("encode catalog chunk"),
        );
    }
    let _: DictCatalogStatus = call::<_, DictCatalogError>(
        &env.pic,
        env.admin,
        provision,
        "admin_finalize_dict_catalog",
        Encode!(&DictCatalogFinalizeArgs {
            key,
            raw_digest: xxhash_rust::xxh3::xxh3_128(raw),
            raw_len: u64::try_from(raw.len()).expect("dictionary length"),
        })
        .expect("encode catalog finalize"),
    );
}

fn text_index(env: &FederationEnv) -> TextIndexInfo {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_text_index",
            Encode!(&GRAPH_NAME.to_string(), &TEXT_INDEX.to_string()).expect("encode"),
        )
        .expect("get_text_index");
    Decode!(&bytes, Result<TextIndexInfo, RouterError>)
        .expect("decode get_text_index")
        .expect("definition exists")
}

fn migration_args(statement: &str) -> ApplySchemaMigrationArgs {
    let selector = SchemaMigrationGraphSelector::Default;
    ApplySchemaMigrationArgs::V1(ApplySchemaMigrationArgsV1 {
        id: MIGRATION_ID.to_owned(),
        parent: None,
        graph_selector: selector.clone(),
        checksum: gleaph_migration_api::schema_migration_checksum(
            MIGRATION_ID,
            None,
            &selector,
            statement.as_bytes(),
        ),
        statement: statement.to_owned(),
    })
}

fn apply(env: &FederationEnv, args: &ApplySchemaMigrationArgs) -> ApplySchemaMigrationResultV1 {
    for _ in 0..64 {
        let bytes = env
            .pic
            .update_call(
                env.router,
                env.admin,
                "apply_schema_migration",
                Encode!(args).expect("encode"),
            )
            .expect("apply_schema_migration");
        match Decode!(&bytes, Result<ApplySchemaMigrationResult, RouterError>).expect("decode") {
            Ok(ApplySchemaMigrationResult::V1(result)) => return result,
            Err(RouterError::Busy { .. }) => {
                for _ in 0..16 {
                    env.pic.tick();
                }
            }
            Err(error) => panic!("apply_schema_migration rejected: {error:?}"),
        }
    }
    panic!("apply_schema_migration stayed Busy");
}

/// Backfills the TEXT index over the documents already in the graph, flushes it, and makes the
/// shard its writer.
fn ready_text_index(env: &FederationEnv, statement: &str) {
    let text = text_index(env).canister.expect("provisioned text canister");
    env.pic.add_cycles(text, 500_000_000_000_000);
    env.pic.add_cycles(env.graph_source, 500_000_000_000_000);
    let args = migration_args(statement);
    let mut steps = 0;
    while text_index(env).status != TextIndexStatusView::Ready {
        let result = apply(env, &args);
        assert!(
            matches!(
                result.status,
                SchemaMigrationApplyStatus::Progress(_) | SchemaMigrationApplyStatus::Applied
            ),
            "step {steps}: {:?}",
            result.status
        );
        steps += 1;
        assert!(steps < 20_000, "backfill did not reach Ready");
    }
    eprintln!("[parity] text backfill: {steps} migration steps");
    for _ in 0..100_000 {
        let bytes = env
            .pic
            .update_call(
                text,
                env.router,
                "admin_flush",
                Encode!(&()).expect("encode"),
            )
            .expect("admin_flush");
        let report = Decode!(&bytes, text_canister::FlushReport).expect("decode flush report");
        if report.done {
            break;
        }
        for _ in 0..4 {
            env.pic.tick();
        }
    }
    let attach = |canister: Principal, method: &str, args: Vec<u8>| {
        let bytes = env
            .pic
            .update_call(canister, env.router, method, args)
            .unwrap_or_else(|e| panic!("{method}: {e:?}"));
        Decode!(&bytes, Result<(), String>)
            .expect("decode attach")
            .unwrap_or_else(|e| panic!("{method} rejected: {e}"));
    };
    attach(
        text,
        "admin_attach_shard_canister",
        Encode!(&0_u32, &env.graph_source).expect("encode"),
    );
    let label = gleaph_pocket_ic_tests::ensure_vertex_label(env, LABEL).raw();
    let property = gleaph_pocket_ic_tests::ensure_property(env, PROPERTY).raw();
    attach(
        env.graph_source,
        "admin_set_text_canister",
        Encode!(&label, &property, &text).expect("encode"),
    );
}

// -- Queries ------------------------------------------------------------------------------------

fn encoded_vertex(key: &ElementIdEncodingKey, local: u32) -> Vec<u8> {
    encode_global_vertex_id(key, GlobalVertexId::new(ShardId::new(0), local.into()))
        .0
        .to_vec()
}

/// One `SEARCH d IN (provider) [stage] SCORE AS score` through `gql_query`: the hits as
/// `(document, score)`, best first, and the call's wall time.
fn run(
    env: &FederationEnv,
    provider: &str,
    stage: &str,
    text: &str,
    names: &HashMap<Vec<u8>, String>,
) -> Result<(Vec<(String, f64)>, f64), RouterError> {
    let query = format!(
        "MATCH (d:{LABEL}) SEARCH d IN ({provider}) {stage} SCORE AS score \
         RETURN ELEMENT_ID(d) AS d_id, score ORDER BY score DESC"
    );
    let params = encode_gql_params_blob(vec![("q".to_owned(), Value::Text(text.to_owned()))])
        .expect("encode params");
    let started = Instant::now();
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query",
            Encode!(
                &query,
                &params,
                &gleaph_graph_kernel::plan_exec::ReadMode::Eventual
            )
            .expect("encode gql_query"),
        )
        .expect("gql_query call");
    let seconds = started.elapsed().as_secs_f64();
    let result = Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql_query")?;
    let Some(blob) = result.rows_blob else {
        return Ok((Vec::new(), seconds));
    };
    let hits = GqlWireRows::decode_blob(&blob)
        .expect("decode rows")
        .rows
        .into_iter()
        .map(|row| {
            let mut id = None;
            let mut score = None;
            for (name, value) in row.columns {
                match (name.as_str(), value) {
                    ("d_id", GqlWireValue::Bytes(bytes)) => {
                        id = Some(names.get(&bytes).expect("a known vertex").clone());
                    }
                    ("score", GqlWireValue::Float64(value)) => score = Some(value),
                    _ => {}
                }
            }
            (id.expect("d_id"), score.expect("score"))
        })
        .collect();
    Ok((hits, seconds))
}

#[test]
#[ignore = "needs GLEAPH_PARITY_SET, GLEAPH_LATE_EMBEDDING_IMAGE, the inference wasm and resources/mecrab"]
fn miracl_ja_subset_through_gql_query() {
    let (Some(set), Some(image_path), Some(out)) = (
        std::env::var_os("GLEAPH_PARITY_SET"),
        std::env::var_os("GLEAPH_LATE_EMBEDDING_IMAGE"),
        std::env::var_os("GLEAPH_PARITY_OUT"),
    ) else {
        eprintln!(
            "GLEAPH_PARITY_SET, GLEAPH_LATE_EMBEDDING_IMAGE or GLEAPH_PARITY_OUT unset; skipping"
        );
        return;
    };
    let wasm = std::fs::read(std::env::var("INFERENCE_WASM").map_or_else(
        |_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/wasm32-unknown-unknown/release/gleaph_routing_canister.wasm")
        },
        PathBuf::from,
    ))
    .expect("the inference wasm");
    let image = std::fs::read(image_path).expect("read the late image");
    let mut queries: Vec<(String, String)> = Vec::new();
    let mut docs: Vec<(String, String)> = Vec::new();
    for line in std::fs::read_to_string(set).expect("read the set").lines() {
        let row: serde_json::Value = serde_json::from_str(line).expect("a JSON line");
        if let Some(q) = row.get("query") {
            queries.push((
                q.as_str().expect("query id").to_owned(),
                row["text"].as_str().expect("text").to_owned(),
            ));
        } else {
            docs.push((
                row["doc"].as_str().expect("doc id").to_owned(),
                row["body"].as_str().expect("body").to_owned(),
            ));
        }
    }
    eprintln!(
        "[parity] {} questions, {} documents",
        queries.len(),
        docs.len()
    );

    // The graph, its wired Provision and the dictionary catalog.
    let started = Instant::now();
    let raw = mecab_container();
    let frames = gleaph_pocket_ic_tests::framed_container_cached(&raw, "mecab_parity");
    let wired = install_provision_wired_router();
    activate_graph_release(&wired.pic, wired.admin, wired.provision);
    let graph_provision = wired.provision;
    let env = finish_provision_wired_single_shard_federation(wired);
    let label = gleaph_pocket_ic_tests::ensure_vertex_label(&env, LABEL).raw();
    let property = gleaph_pocket_ic_tests::ensure_property(&env, PROPERTY).raw();
    seed_dictionary_catalog(&env, graph_provision, &raw, &frames);
    env.pic.add_cycles(env.graph_source, 500_000_000_000_000);
    log("federation", started);

    // The documents, then the TEXT index over them (backfill).
    let started = Instant::now();
    let locals: Vec<u32> = docs
        .iter()
        .map(|(_, body)| {
            gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_text_property(
                &env,
                env.graph_source,
                label,
                property,
                body.clone(),
            )
            .local_vertex_id
        })
        .collect();
    log("insert documents", started);
    let started = Instant::now();
    let statement = format!(
        "CREATE TEXT INDEX {TEXT_INDEX} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER multilingual WITH DICTIONARY japanese"
    );
    gql_mutate_as_admin(&env, &statement, "parity-text-ddl");
    ready_text_index(&env, &statement);
    log("TEXT index ready", started);

    // The inference canister, bound to the Router, and the late-interaction vector index.
    let started = Instant::now();
    let (inference_provision, inference) = provision_inference(&env, &wasm, &image);
    let mut controllers = env.pic.get_controllers(env.router);
    if !controllers.contains(&env.admin) {
        controllers.push(env.admin);
        env.pic
            .set_controllers(env.router, None, controllers)
            .expect("router controllers");
    }
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "admin_set_inference_canister",
            Encode!(&Some(inference)).expect("encode"),
        )
        .expect("admin_set_inference_canister");
    Decode!(&bytes, Result<(), RouterError>)
        .expect("decode")
        .expect("bind the inference canister");
    let index_id =
        create_late_vector_index_as_admin(&env, VECTOR_INDEX, LABEL, MODEL.name(), PROPERTY, None);
    let vector = list_vector_indexes_as_admin(&env)
        .into_iter()
        .find(|info| info.index_id == index_id)
        .and_then(|info| info.target)
        .expect("CREATE VECTOR INDEX provisions a target");
    env.pic.add_cycles(vector, 500_000_000_000_000);
    activate_vector_target(&env, vector);
    log("inference canister and vector index", started);

    // Passage and token vectors, embedded natively from the release's image, then ingested.
    let started = Instant::now();
    let native = native_embedder(&env, inference_provision);
    let passages = native
        .passages(DEFAULT_PASSAGE_TOKENS, DEFAULT_PASSAGE_OVERLAP)
        .expect("passages")
        .with_late_interaction()
        .expect("the image has a late-interaction head");
    let bodies: Vec<&str> = docs.iter().map(|(_, body)| body.as_str()).collect();
    let embedded = passages.embed_batch(&bodies);
    log("embed documents natively", started);
    let started = Instant::now();
    let key = ElementIdEncodingKey(
        graph_element_id_encoding_key(&env.pic, env.admin, env.router, GRAPH_NAME).0,
    );
    let image_sha = native.image_sha256();
    let mut passage_count = 0;
    let mut batches = 0;
    for chunk in locals
        .iter()
        .zip(embedded)
        .collect::<Vec<_>>()
        .chunks(INGEST_BATCH)
    {
        let items = chunk
            .iter()
            .map(|(local, embedded)| {
                let embedded = embedded.as_ref().expect("embed a document");
                passage_count += embedded.len();
                AdminIngestVertexEmbeddingBatchItem {
                    encoded_vertex_id: encoded_vertex(&key, **local),
                    values: embedded.iter().flat_map(|p| p.values.clone()).collect(),
                    late: Some(
                        embedded
                            .iter()
                            .flat_map(|p| p.late.clone().expect("token vectors"))
                            .collect(),
                    ),
                }
            })
            .collect();
        let args = AdminIngestVertexEmbeddingBatchArgs {
            logical_graph_name: GRAPH_NAME.to_string(),
            embedding_name: VECTOR_INDEX.to_string(),
            model: Some(MODEL),
            model_image: Some(image_sha),
            items,
        };
        // The Router's vector-ingest outbox holds 1024 rows; let the sync drain it when full.
        let encoded = Encode!(&args).expect("encode ingest");
        let results = loop {
            let bytes = env
                .pic
                .update_call(
                    env.router,
                    env.admin,
                    "ingest_vertex_embeddings",
                    encoded.clone(),
                )
                .expect("ingest_vertex_embeddings");
            match Decode!(
                &bytes,
                Result<Vec<Result<VertexEmbeddingIngestionResult, String>>, RouterError>
            )
            .expect("decode ingest")
            {
                Ok(results) => break results,
                Err(RouterError::Internal(message)) if message.contains("outbox capacity") => {
                    // Delivery runs on a timer: let simulated time pass.
                    env.pic.advance_time(std::time::Duration::from_secs(2));
                    for _ in 0..12 {
                        env.pic.tick();
                    }
                }
                Err(error) => panic!("ingest_vertex_embeddings rejected: {error:?}"),
            }
        };
        for result in results {
            result.expect("embedding ingested");
        }
        batches += 1;
        if batches % 50 == 0 {
            log(&format!("ingested {batches} batches"), started);
        }
    }
    // Wait for the vector canister to hold every passage, then let it split oversized partitions.
    let status = || {
        let bytes = env
            .pic
            .query_call(
                vector,
                env.router,
                "admin_vector_index_status",
                Encode!(&index_id).expect("encode"),
            )
            .expect("admin_vector_index_status");
        Decode!(&bytes, Result<gleaph_graph_kernel::vector_index::VectorIndexStatus, String>)
            .expect("decode status")
            .expect("status")
    };
    let mut ticks = 0;
    let passages = u64::try_from(passage_count).expect("passage count");
    while status().live_rows < passages {
        env.pic.advance_time(std::time::Duration::from_secs(2));
        env.pic.tick();
        ticks += 1;
        if ticks % 200 == 0 {
            eprintln!(
                "[parity] waiting for the vector canister: {ticks} ticks, {:?}",
                status()
            );
        }
        assert!(
            ticks < 20_000,
            "the vector canister did not receive every passage: {:?}",
            status()
        );
    }
    while status().oversized_partitions > 0 {
        let bytes = env
            .pic
            .update_call(
                vector,
                env.router,
                "admin_vector_maintenance_step",
                Encode!().expect("encode"),
            )
            .expect("admin_vector_maintenance_step");
        Decode!(&bytes, Result<gleaph_graph_kernel::vector_index::VectorMaintenanceProgress, String>)
            .expect("decode step")
            .expect("maintenance step");
    }
    eprintln!("[parity] vector index: {:?}", status());
    log(
        &format!("ingest {passage_count} passages with token vectors"),
        started,
    );

    // The questions.
    let names: HashMap<Vec<u8>, String> = locals
        .iter()
        .zip(&docs)
        .map(|(local, (doc, _))| (encoded_vertex(&key, *local), doc.clone()))
        .collect();
    let hybrid =
        format!("VECTOR INDEX {VECTOR_INDEX} FOR $q, TEXT INDEX {TEXT_INDEX} FOR $q LIMIT 50");
    let rerank = format!("RERANK FOR $q ON d.{PROPERTY}");
    let modes = [
        (
            "vector",
            format!("VECTOR INDEX {VECTOR_INDEX} FOR $q LIMIT 50"),
            String::new(),
        ),
        ("hybrid", hybrid.clone(), String::new()),
        ("rerank", hybrid, rerank),
    ];
    let mut file = std::fs::File::create(out).expect("create GLEAPH_PARITY_OUT");
    let started = Instant::now();
    for (n, (qid, text)) in queries.iter().enumerate() {
        for (mode, provider, stage) in &modes {
            // A question holding a pair of ASCII double quotes is a phrase query to TEXT, which
            // an index without positions rejects; record that, and search again without the
            // quotes so the question still counts.
            let (outcome, error) = match run(&env, provider, stage, text, &names) {
                Ok(outcome) => (outcome, None),
                Err(error) => {
                    let unquoted = text.replace('"', " ");
                    let outcome = run(&env, provider, stage, &unquoted, &names)
                        .unwrap_or_else(|again| panic!("{qid} {mode}: {error:?}, then {again:?}"));
                    (outcome, Some(format!("{error:?}")))
                }
            };
            let (hits, seconds) = outcome;
            writeln!(
                file,
                "{}",
                serde_json::json!({"query": qid, "mode": mode, "hits": hits, "seconds": seconds, "error": error})
            )
            .expect("write a line");
        }
        if (n + 1) % 10 == 0 {
            log(&format!("{} questions", n + 1), started);
        }
    }
    drop(file);

    if let (Some(labels), Some(tune_out)) = (
        std::env::var_os("GLEAPH_TUNE_LABELS"),
        std::env::var_os("GLEAPH_TUNE_OUT"),
    ) {
        tune_on_the_parts(&env, &queries, &names, &labels, &tune_out);
    }
}

/// `gleaph search tune` on the real subset (ADR 0159): each question's parts through
/// `search_score_parts`, checked to rank as `gql_query` does at the index's weights, then tuned
/// against `GLEAPH_TUNE_LABELS` (search tune labels JSONL keyed by question text, with MIRACL doc
/// ids); the report goes to `GLEAPH_TUNE_OUT`.
fn tune_on_the_parts(
    env: &FederationEnv,
    queries: &[(String, String)],
    names: &HashMap<Vec<u8>, String>,
    labels: &std::ffi::OsStr,
    out: &std::ffi::OsStr,
) {
    use gleaph_cli::search_tune::fit::{Question, tune};
    use gleaph_cli::search_tune::labels::{LabelId, parse_labels};
    use gleaph_cli::search_tune::metric::{Grades, Metric};
    use gleaph_graph_kernel::search_scoring::{PartsVertex, SearchScoreParts};
    use gleaph_graph_kernel::search_weights::SearchWeightsPatch;

    let labels = parse_labels(&std::fs::read_to_string(labels).expect("read the labels"))
        .expect("parse the labels");
    let by_question: HashMap<&str, &gleaph_cli::search_tune::labels::Label> = labels
        .iter()
        .map(|label| (label.question.as_str(), label))
        .collect();
    let provider =
        format!("VECTOR INDEX {VECTOR_INDEX} FOR $q, TEXT INDEX {TEXT_INDEX} FOR $q LIMIT 50");
    let stage = format!("RERANK FOR $q ON d.{PROPERTY}");
    let statement = format!(
        "MATCH (d:{LABEL}) SEARCH d IN ({provider}) {stage} SCORE AS score \
         RETURN ELEMENT_ID(d) AS d_id, score ORDER BY score DESC"
    );
    let started = Instant::now();
    let mut questions = Vec::new();
    let mut mismatches = 0;
    for (qid, text) in queries {
        let Some(label) = by_question.get(text.as_str()) else {
            continue;
        };
        let params = encode_gql_params_blob(vec![("q".to_owned(), Value::Text(text.clone()))])
            .expect("encode params");
        let bytes = env
            .pic
            .query_call(
                env.router,
                env.admin,
                "search_score_parts",
                Encode!(&statement, &params, &SearchWeightsPatch::default())
                    .expect("encode search_score_parts"),
            )
            .expect("search_score_parts call");
        let parts = Decode!(&bytes, Result<SearchScoreParts, RouterError>)
            .expect("decode search_score_parts")
            .unwrap_or_else(|error| panic!("{qid}: search_score_parts: {error:?}"));
        let doc = |vertex: PartsVertex| {
            usize::try_from(vertex)
                .ok()
                .and_then(|vertex| parts.vertices.get(vertex))
                .and_then(|id| names.get(id))
                .expect("a known vertex")
                .clone()
        };
        let ranked: Vec<String> = parts.ranking(parts.weights).into_iter().map(doc).collect();
        let (rows, _) = run(env, &provider, &stage, text, names).expect("gql_query");
        let rows: Vec<String> = rows.into_iter().map(|(doc, _)| doc).collect();
        if ranked != rows {
            mismatches += 1;
            eprintln!("[tune] {qid}: parts rank {ranked:?}, gql_query {rows:?}");
        }
        let found = (0..parts.vertices.len())
            .filter_map(|vertex| {
                let vertex = PartsVertex::try_from(vertex).ok()?;
                let grade = label.relevant.get(&LabelId::Text(doc(vertex)))?;
                Some((vertex, *grade))
            })
            .collect();
        questions.push(Question {
            grades: Grades::new(found, label.relevant.values().copied()),
            parts,
        });
    }
    log(&format!("{} questions' parts", questions.len()), started);
    let tuning = tune(&questions, Metric::Ndcg(10)).expect("tune");
    let report = serde_json::json!({ "mismatches": mismatches, "tuning": tuning });
    std::fs::write(
        out,
        serde_json::to_string_pretty(&report).expect("encode the report"),
    )
    .expect("write GLEAPH_TUNE_OUT");
    eprintln!("[tune] {}", serde_json::to_string(&report).expect("encode"));
    assert_eq!(mismatches, 0, "the parts must rank as gql_query does");
}
