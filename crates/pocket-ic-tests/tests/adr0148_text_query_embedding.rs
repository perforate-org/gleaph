//! PocketIC E2E for ADR 0148: a vector index that names its embedding model is searched with a
//! string, which the Router has the inference canister embed inside the composite `gql_query`.
//! The model reaches the inference canister the production way: it is an artifact of the active
//! release, and Provision relays it after installing the canister.
//!
//! The model image (glev `GLEVEMB1`, about 140 MB) is not in the repository, so the test runs only
//! when `GLEAPH_EMBEDDING_IMAGE` names it and the inference wasm is built
//! (`cargo build -p gleaph-routing-canister --target wasm32-unknown-unknown --release`, or
//! `INFERENCE_WASM`). It prints the wall time of each step, since the mainnet cost of a text search
//! is the composite query's.
//!
//! The last test (`GLEAPH_LATE_EMBEDDING_IMAGE`, an image exported with `--late`) reranks the hits
//! by late interaction (ADR 0157): documents carry their passages' token vectors, and `RERANK`
//! scores them in the inference canister inside the same query.
//!
//! The second test swaps the model the ADR 0155 way: a later release carries another image, the
//! inference canister is upgraded through Provision and holds both, the old index keeps querying
//! with its own image, and the old image is retired once no index uses it.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]

use std::time::{Duration, Instant};

use candid::{Decode, Encode, Principal};
use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::federation::{
    ElementIdEncodingKey, GlobalVertexId, RouterError, ShardId, encode_global_vertex_id,
};
use gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult;
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, activate_vector_target, create_late_vector_index_as_admin,
    create_model_vector_index_as_admin, e2e_insert_vertex_with_label, ensure_user_graph_type,
    gql_mutate_as_admin, gql_query_with_params_as_admin, graph_element_id_encoding_key,
    install_provision_canister, install_single_shard_federation, install_vector_canister,
    user_vertex_label_id,
};
use gleaph_provision::types::{
    ArtifactId, ArtifactMetadata, ArtifactPublishMetadataArgs, ArtifactUpload,
    ArtifactUploadChunkArgs, CanisterKind, EmbeddingModelImage, EmbeddingModelRetireArgs,
    InstallError, MAX_CHUNK_BYTES, ReleaseActivateArgs, ReleaseActivateResult, ReleaseError,
    ReleaseId, ReleaseInstallArgs, ReleaseInstallMode, ReleaseInstallResult, ReleaseManifest,
    ReleasePublishArgs, sha256,
};
use gleaph_router::types::{
    AdminIngestVertexEmbeddingBatchArgs, AdminIngestVertexEmbeddingBatchItem,
};
use gleaph_routing_wire::{
    EmbedTextError, EmbedTextRequest, EmbeddingImages, EmbeddingModelId, LoadedEmbeddingModel,
};
use gleaph_sdk::embedding::glev::{DEFAULT_MAX_DOCUMENT_TOKENS, GlevEmbedder, ModelImage};
use leaph_gql::Value;

const EMBEDDING_NAME: &str = "doc_text";
const MODEL: EmbeddingModelId = EmbeddingModelId::BekkoEmbeddingV1A8m;

/// Documents and, for each, a query whose nearest document it must be.
const DOCS: [(&str, &str); 4] = [
    (
        "猫は一日の大半を寝て過ごし、夜になると活発に動き回る。",
        "猫はどれくらい寝るの？",
    ),
    (
        "The Treaty of Westphalia ended the Thirty Years' War in 1648.",
        "When did the Thirty Years War end?",
    ),
    (
        "富士山は標高3776メートルで、日本で最も高い山である。",
        "日本一高い山の高さ",
    ),
    (
        "Sourdough bread rises with wild yeast and lactic acid bacteria instead of commercial yeast.",
        "how does sourdough rise without yeast packets",
    ),
];

fn workspace_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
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
        std::path::PathBuf::from,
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

/// Publishes `bytes` to Provision's artifact catalog as a verified `kind` artifact.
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
/// model is `image` (the other code kinds are placeholders this test never installs). Returns
/// the model artifact.
fn activate_release(
    env: &FederationEnv,
    provision: Principal,
    release: &str,
    wasm: &[u8],
    image: &[u8],
) -> ArtifactId {
    let mut ids: Vec<ArtifactId> = CanisterKind::CODE
        .into_iter()
        .filter(|kind| *kind != CanisterKind::Inference)
        .map(|kind| publish_artifact(env, provision, kind, release, &[0x5a]))
        .collect();
    ids.push(publish_artifact(
        env,
        provision,
        CanisterKind::Inference,
        release,
        wasm,
    ));
    let model = publish_artifact(
        env,
        provision,
        CanisterKind::EmbeddingModel,
        &format!("{}@{release}", MODEL.name()),
        image,
    );
    ids.push(model.clone());
    let release_id = ReleaseId(release.to_owned());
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
    model
}

fn embed(env: &FederationEnv, inference: Principal, text: &str) -> Vec<f32> {
    let request = EmbedTextRequest {
        model: MODEL,
        image: None,
        text: text.to_owned(),
    };
    let bytes = env
        .pic
        .query_call(
            inference,
            env.admin,
            "embed_text",
            Encode!(&request).expect("encode embed_text"),
        )
        .expect("embed_text");
    Decode!(&bytes, Result<Vec<f32>, EmbedTextError>)
        .expect("decode embed_text")
        .expect("embed_text succeeds")
}

/// Downloads the active release's image from Provision the way the SDK does and loads it
/// natively, as `gleaph embed text` embeds documents.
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

fn assert_native_matches_canister(values: &[f32], in_canister: &[f32], doc: &str) {
    assert_eq!(values.len(), usize::from(MODEL.dims()));
    let max_diff = values
        .iter()
        .zip(in_canister)
        .map(|(a, b)| (a - b).abs())
        .fold(0f32, f32::max);
    eprintln!(
        "[adr0148] native vs canister: cosine {:.7}, max |diff| {max_diff:e}",
        cosine(values, in_canister)
    );
    assert!(
        cosine(values, in_canister) > 0.9999,
        "native and canister vectors diverge for {doc}"
    );
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn encoded_vertex(env: &FederationEnv, local: u32) -> Vec<u8> {
    let key = ElementIdEncodingKey(
        graph_element_id_encoding_key(&env.pic, env.admin, env.router, GRAPH_NAME).0,
    );
    let global = GlobalVertexId::new(ShardId::new(0), local.into());
    encode_global_vertex_id(&key, global).0.to_vec()
}

/// What vectors are embedded with and where they go.
struct Target<'a> {
    embedding_name: &'a str,
    image: [u8; 32],
}

fn ingest(env: &FederationEnv, target: &Target<'_>, encoded_vertex_id: Vec<u8>, values: Vec<f32>) {
    ingest_with_late(env, target, encoded_vertex_id, values, None);
}

fn ingest_with_late(
    env: &FederationEnv,
    target: &Target<'_>,
    encoded_vertex_id: Vec<u8>,
    values: Vec<f32>,
    late: Option<Vec<u32>>,
) {
    let args = AdminIngestVertexEmbeddingBatchArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        embedding_name: target.embedding_name.to_string(),
        model: Some(MODEL),
        model_image: Some(target.image),
        items: vec![AdminIngestVertexEmbeddingBatchItem {
            encoded_vertex_id,
            values,
            late,
        }],
    };
    let results =
        update::<Result<Vec<Result<VertexEmbeddingIngestionResult, String>>, RouterError>>(
            env,
            env.router,
            "ingest_vertex_embeddings",
            Encode!(&args).expect("encode ingest"),
        )
        .expect("ingest succeeds");
    for result in results {
        result.expect("embedding ingested");
    }
}

/// The element ids of a text search's hits, nearest first.
fn search(
    env: &FederationEnv,
    embedding_name: &str,
    text: &str,
) -> Vec<gleaph_gql_ic::GqlWireValue> {
    search_with(env, embedding_name, text, "")
}

/// [`search`] with a stage (`RERANK ...`) between the provider and `SCORE AS`.
fn search_with(
    env: &FederationEnv,
    embedding_name: &str,
    text: &str,
    stage: &str,
) -> Vec<gleaph_gql_ic::GqlWireValue> {
    let query = format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {embedding_name} FOR $q LIMIT 4) {stage} \
         SCORE AS score RETURN ELEMENT_ID(d) AS d_id, score ORDER BY score DESC"
    );
    let params = gleaph_gql_ic::wire::encode_gql_params_blob(vec![(
        "q".to_owned(),
        Value::Text(text.into()),
    )])
    .expect("encode params");
    let result = gql_query_with_params_as_admin(env, &query, params);
    let Some(rows_blob) = result.rows_blob else {
        return Vec::new();
    };
    GqlWireRows::decode_blob(&rows_blob)
        .expect("decode rows")
        .rows
        .into_iter()
        .map(|row| {
            row.columns
                .into_iter()
                .find(|(name, _)| name == "d_id")
                .map(|(_, value)| value)
                .expect("d_id column")
        })
        .collect()
}

fn element_id(env: &FederationEnv, local: u32) -> gleaph_gql_ic::GqlWireValue {
    gleaph_gql_ic::GqlWireValue::Bytes(encoded_vertex(env, local))
}

fn report(step: &str, elapsed: Duration) {
    eprintln!("[adr0148] {step}: {:.2}s", elapsed.as_secs_f64());
}

/// Has Provision install a new inference canister from a release that carries `image`, and
/// returns Provision, the canister and the model artifact.
fn provision_inference(
    env: &FederationEnv,
    wasm: &[u8],
    image: &[u8],
) -> (Principal, Principal, ArtifactId) {
    let provision = install_provision_canister(&env.pic, env.admin, &[]);
    let started = Instant::now();
    let model = activate_release(env, provision, "adr0148", wasm, image);
    report("publish release with the image", started.elapsed());

    let inference = env.pic.create_canister();
    env.pic.add_cycles(inference, 1_000_000_000_000_000);
    env.pic
        .set_controllers(inference, None, vec![env.admin, env.router, provision])
        .expect("inference controllers");
    let started = Instant::now();
    let installed = update::<Result<ReleaseInstallResult, InstallError>>(
        env,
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
    )
    .expect("install inference with its model");
    assert_eq!(installed.target_canister_id, inference);
    report("install, relay and load image", started.elapsed());
    (provision, inference, model)
}

/// Inserts one vertex per document, embeds each natively and in the canister (they must agree),
/// and ingests the native vectors into `embedding_name`'s index. Returns the vertices.
fn embed_and_ingest_docs(
    env: &FederationEnv,
    inference: Principal,
    native: &GlevEmbedder,
    embedding_name: &str,
) -> Vec<u32> {
    let label = user_vertex_label_id(env);
    let target = Target {
        embedding_name,
        image: native.image_sha256(),
    };
    let mut locals = Vec::new();
    for (doc, _) in DOCS {
        let local = e2e_insert_vertex_with_label(env, env.graph_source, label).local_vertex_id;
        let started = Instant::now();
        let in_canister = embed(env, inference, doc);
        report("embed one document in the canister", started.elapsed());
        let values = native.embed_document(doc).expect("embed natively").values;
        assert_native_matches_canister(&values, &in_canister, doc);
        ingest(env, &target, encoded_vertex(env, local), values);
        locals.push(local);
    }
    locals
}

#[test]
#[ignore = "needs GLEAPH_EMBEDDING_IMAGE (the bekko-a8m glev image) and the inference wasm"]
fn a_string_for_searches_with_the_index_model() {
    let Some(image_path) = std::env::var_os("GLEAPH_EMBEDDING_IMAGE") else {
        eprintln!("GLEAPH_EMBEDDING_IMAGE is unset; skipping");
        return;
    };
    let Some(wasm) = inference_wasm() else {
        eprintln!("inference wasm is not built; skipping");
        return;
    };
    let image = std::fs::read(image_path).expect("read embedding image");

    let env = install_single_shard_federation();
    // Binding the inference canister is controller-only.
    env.pic
        .set_controllers(env.router, None, vec![env.admin])
        .expect("router controller");
    let (provision, inference, model) = provision_inference(&env, &wasm, &image);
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

    // Documents are embedded outside the canister, with the image downloaded from Provision; the
    // vectors must match what the canister computes for the same text.
    let started = Instant::now();
    let native = native_embedder(&env, provision);
    report("download and load image natively", started.elapsed());
    assert_eq!(native.model(), MODEL);
    let locals = embed_and_ingest_docs(&env, inference, &native, EMBEDDING_NAME);

    for ((_, query), local) in DOCS.iter().zip(&locals) {
        let started = Instant::now();
        let hits = search(&env, EMBEDDING_NAME, query);
        report("text search (gql_query)", started.elapsed());
        assert_eq!(hits.len(), DOCS.len(), "every document is a hit");
        assert_eq!(
            hits.first(),
            Some(&element_id(&env, *local)),
            "{query} finds its document first"
        );
    }

    // Upgrading the inference canister keeps the relayed model.
    let started = Instant::now();
    env.pic
        .upgrade_canister(
            inference,
            inference_wasm().expect("inference wasm"),
            Encode!().expect("encode upgrade"),
            Some(env.admin),
        )
        .expect("upgrade inference canister");
    report("upgrade (reload image)", started.elapsed());
    let (_, query) = DOCS[0];
    assert_eq!(
        search(&env, EMBEDDING_NAME, query).first(),
        Some(&element_id(&env, locals[0]))
    );
}

/// Another loadable image of the same model: one byte of whitespace after the tokenizer JSON,
/// which glev ignores, so the vectors stay the same and only the SHA-256 differs.
fn respun_image(image: &[u8]) -> Vec<u8> {
    use glev_infer::assets::{HEADER_LEN, Layout};
    let header_len = usize::try_from(HEADER_LEN).expect("header length");
    let header: [u8; 24] = image
        .get(..header_len)
        .and_then(|header| header.try_into().ok())
        .expect("image header");
    let layout = Layout::parse(&header).expect("image layout");
    let (start, len) = layout.tokenizer();
    let end = usize::try_from(start + len).expect("tokenizer end");
    let (_, pack_len) = layout.pack();
    let respun = Layout::new(len + 1, pack_len).expect("respun layout");
    let mut bytes = respun.header().to_vec();
    bytes.extend_from_slice(image.get(header_len..end).expect("tokenizer"));
    bytes.push(b' ');
    bytes.extend_from_slice(image.get(end..).expect("pack"));
    bytes
}

fn held_images(env: &FederationEnv, inference: Principal) -> Vec<[u8; 32]> {
    let bytes = env
        .pic
        .query_call(
            inference,
            env.admin,
            "embedding_images",
            Encode!().expect("encode"),
        )
        .expect("embedding_images");
    Decode!(&bytes, EmbeddingImages)
        .expect("decode embedding_images")
        .images
        .iter()
        .map(|image| image.sha256)
        .collect()
}

fn retire(
    env: &FederationEnv,
    provision: Principal,
    inference: Principal,
    sha256: [u8; 32],
) -> Result<(), InstallError> {
    update::<Result<(), InstallError>>(
        env,
        provision,
        "embedding_model_retire",
        Encode!(&EmbeddingModelRetireArgs {
            inference_canister_id: inference,
            router_canister_id: env.router,
            sha256,
        })
        .expect("encode retire"),
    )
}

/// Activates a release carrying `image` and upgrades the inference canister through Provision,
/// which relays the new image beside the old one.
fn upgrade_to_release(
    env: &FederationEnv,
    provision: Principal,
    inference: Principal,
    wasm: &[u8],
    image: &[u8],
) -> ArtifactId {
    let model = activate_release(env, provision, "adr0155", wasm, image);
    let started = Instant::now();
    update::<Result<ReleaseInstallResult, InstallError>>(
        env,
        provision,
        "release_install",
        Encode!(&ReleaseInstallArgs {
            target_canister_kind: CanisterKind::Inference,
            registry_version: 2,
            install_args: Encode!().expect("encode init"),
            target_canister_id: Some(inference),
            mode: Some(ReleaseInstallMode::Upgrade),
        })
        .expect("encode install"),
    )
    .expect("upgrade inference and relay the new image");
    report(
        "upgrade, relay and load the second image",
        started.elapsed(),
    );
    model
}

#[test]
#[ignore = "needs GLEAPH_EMBEDDING_IMAGE (the bekko-a8m glev image) and the inference wasm"]
fn a_new_model_image_runs_beside_the_old_one_until_retired() {
    const NEW_EMBEDDING: &str = "doc_text_v2";
    let Some(image_path) = std::env::var_os("GLEAPH_EMBEDDING_IMAGE") else {
        eprintln!("GLEAPH_EMBEDDING_IMAGE is unset; skipping");
        return;
    };
    let Some(wasm) = inference_wasm() else {
        eprintln!("inference wasm is not built; skipping");
        return;
    };
    let old_image = std::fs::read(image_path).expect("read embedding image");
    let new_image = respun_image(&old_image);

    let env = install_single_shard_federation();
    env.pic
        .set_controllers(env.router, None, vec![env.admin])
        .expect("router controller");
    let (provision, inference, old_model) = provision_inference(&env, &wasm, &old_image);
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
    let old_native = native_embedder(&env, provision);
    let old_locals = embed_and_ingest_docs(&env, inference, &old_native, EMBEDDING_NAME);

    // The new release's image becomes the default; the old one stays for the old index.
    let new_model = upgrade_to_release(&env, provision, inference, &wasm, &new_image);
    assert_eq!(
        held_images(&env, inference),
        vec![new_model.sha256, old_model.sha256]
    );
    let (_, query) = DOCS[0];
    assert_eq!(
        search(&env, EMBEDDING_NAME, query).first(),
        Some(&element_id(&env, old_locals[0])),
        "the old index still embeds its queries with the old image"
    );

    // A new index takes the new image's vectors; the old index refuses them.
    let new_native = native_embedder(&env, provision);
    assert_eq!(new_native.image_sha256(), new_model.sha256);
    create_model_vector_index_as_admin(&env, NEW_EMBEDDING, "User", MODEL.name(), Some(vector));
    let new_locals = embed_and_ingest_docs(&env, inference, &new_native, NEW_EMBEDDING);
    assert_eq!(
        search(&env, NEW_EMBEDDING, query).first(),
        Some(&element_id(&env, new_locals[0]))
    );

    // The old image cannot go while the old index uses it; once the index is dropped, it can.
    assert_eq!(
        retire(&env, provision, inference, old_model.sha256),
        Err(InstallError::EmbeddingModelInUse)
    );
    gql_mutate_as_admin(
        &env,
        &format!("DROP VECTOR INDEX {EMBEDDING_NAME}"),
        "adr0155-drop-old",
    );
    retire(&env, provision, inference, old_model.sha256).expect("retire the old image");
    assert_eq!(held_images(&env, inference), vec![new_model.sha256]);
    assert_eq!(
        search(&env, NEW_EMBEDDING, query).first(),
        Some(&element_id(&env, new_locals[0]))
    );
}

#[test]
#[ignore = "needs GLEAPH_LATE_EMBEDDING_IMAGE (a bekko-a8m image with the late head) and the inference wasm"]
fn rerank_scores_the_hits_by_their_token_vectors() {
    let Some(image_path) = std::env::var_os("GLEAPH_LATE_EMBEDDING_IMAGE") else {
        eprintln!("GLEAPH_LATE_EMBEDDING_IMAGE is unset; skipping");
        return;
    };
    let Some(wasm) = inference_wasm() else {
        eprintln!("inference wasm is not built; skipping");
        return;
    };
    let image = std::fs::read(image_path).expect("read embedding image");

    let env = install_single_shard_federation();
    env.pic
        .set_controllers(env.router, None, vec![env.admin])
        .expect("router controller");
    let (provision, inference, _) = provision_inference(&env, &wasm, &image);
    update::<Result<(), RouterError>>(
        &env,
        env.router,
        "admin_set_inference_canister",
        Encode!(&Some(inference)).expect("encode"),
    )
    .expect("bind inference canister");
    let vector = install_vector_canister(&env.pic, env.router);
    ensure_user_graph_type(&env);
    create_late_vector_index_as_admin(
        &env,
        EMBEDDING_NAME,
        "User",
        MODEL.name(),
        "body",
        Some(vector),
    );
    activate_vector_target(&env, vector);

    let native = native_embedder(&env, provision);
    let passages = native
        .passages(
            gleaph_sdk::embedding::glev::DEFAULT_PASSAGE_TOKENS,
            gleaph_sdk::embedding::glev::DEFAULT_PASSAGE_OVERLAP,
        )
        .expect("passages")
        .with_late_interaction()
        .expect("the image has a late-interaction head");
    let label = user_vertex_label_id(&env);
    let target = Target {
        embedding_name: EMBEDDING_NAME,
        image: native.image_sha256(),
    };
    let mut locals = Vec::new();
    let started = Instant::now();
    for (doc, _) in DOCS {
        let local = e2e_insert_vertex_with_label(&env, env.graph_source, label).local_vertex_id;
        let embedded = passages.embed(doc).expect("embed with token vectors");
        let values = embedded.iter().flat_map(|p| p.values.clone()).collect();
        let late = embedded
            .iter()
            .map(|p| p.late.clone().expect("token vectors"))
            .collect::<Vec<_>>()
            .concat();
        ingest_with_late(
            &env,
            &target,
            encoded_vertex(&env, local),
            values,
            Some(late),
        );
        locals.push(local);
    }
    report("embed and ingest with token vectors", started.elapsed());

    for (stage, what) in [
        ("RERANK FOR $q ON d.body", "default weight"),
        (
            "RERANK FOR $q ON d.body WEIGHT 1.0",
            "late interaction alone",
        ),
    ] {
        for ((_, query), local) in DOCS.iter().zip(&locals) {
            let started = Instant::now();
            let hits = search_with(&env, EMBEDDING_NAME, query, stage);
            report(
                &format!("RERANK search, {what} (gql_query)"),
                started.elapsed(),
            );
            assert_eq!(hits.len(), DOCS.len(), "every document is a hit");
            assert_eq!(
                hits.first(),
                Some(&element_id(&env, *local)),
                "{query} finds its document first ({what})"
            );
        }
    }
}
