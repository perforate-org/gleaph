//! PocketIC E2E for ADR 0148: a vector index that names its embedding model is searched with a
//! string, which the Router has the inference canister embed inside the composite `gql_query`.
//!
//! The model image (glev `GLEVEMB1`, about 140 MB) is not in the repository, so the test runs only
//! when `GLEAPH_EMBEDDING_IMAGE` names it and the inference wasm is built
//! (`cargo build -p gleaph-routing-canister --target wasm32-unknown-unknown --release`, or
//! `INFERENCE_WASM`). It prints the wall time of each step, since the mainnet cost of a text search
//! is the composite query's.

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
    FederationEnv, GRAPH_NAME, activate_vector_target, create_model_vector_index_as_admin,
    e2e_insert_vertex_with_label, ensure_user_graph_type, gql_query_with_params_as_admin,
    graph_element_id_encoding_key, install_single_shard_federation, install_vector_canister,
    user_vertex_label_id,
};
use gleaph_router::types::{
    AdminIngestVertexEmbeddingBatchArgs, AdminIngestVertexEmbeddingBatchItem,
};
use gleaph_routing_wire::{
    EmbedTextError, EmbedTextRequest, EmbeddingModelId, EmbeddingUploadBegin, EmbeddingUploadChunk,
    MAX_EMBEDDING_UPLOAD_CHUNK_BYTES,
};
use leaph_gql::Value;
use sha2::{Digest, Sha256};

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

fn upload_image(env: &FederationEnv, inference: Principal, image: &[u8]) {
    let begin = EmbeddingUploadBegin {
        model: MODEL,
        image_len: u64::try_from(image.len()).expect("image length"),
        sha256: Sha256::digest(image).to_vec(),
    };
    update::<Result<(), String>>(
        env,
        inference,
        "admin_embedding_upload_begin",
        Encode!(&begin).expect("encode begin"),
    )
    .expect("upload begin");
    let mut offset = 0u64;
    for chunk in image.chunks(MAX_EMBEDDING_UPLOAD_CHUNK_BYTES) {
        let request = EmbeddingUploadChunk {
            offset,
            bytes: chunk.to_vec(),
        };
        update::<Result<(), String>>(
            env,
            inference,
            "admin_embedding_upload_chunk",
            Encode!(&request).expect("encode chunk"),
        )
        .expect("upload chunk");
        offset += u64::try_from(chunk.len()).expect("chunk length");
    }
    update::<Result<(), String>>(
        env,
        inference,
        "admin_embedding_upload_commit",
        Encode!().expect("encode commit"),
    )
    .expect("upload commit");
}

fn embed(env: &FederationEnv, inference: Principal, text: &str) -> Vec<f32> {
    let request = EmbedTextRequest {
        model: MODEL,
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

fn encoded_vertex(env: &FederationEnv, local: u32) -> Vec<u8> {
    let key = ElementIdEncodingKey(
        graph_element_id_encoding_key(&env.pic, env.admin, env.router, GRAPH_NAME).0,
    );
    let global = GlobalVertexId::new(ShardId::new(0), local.into());
    encode_global_vertex_id(&key, global).0.to_vec()
}

fn ingest(env: &FederationEnv, encoded_vertex_id: Vec<u8>, values: Vec<f32>) {
    let args = AdminIngestVertexEmbeddingBatchArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        embedding_name: EMBEDDING_NAME.to_string(),
        items: vec![AdminIngestVertexEmbeddingBatchItem {
            encoded_vertex_id,
            values,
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
fn search(env: &FederationEnv, text: &str) -> Vec<gleaph_gql_ic::GqlWireValue> {
    let query = format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {EMBEDDING_NAME} FOR $q LIMIT 4) SCORE AS score \
         RETURN ELEMENT_ID(d) AS d_id, score ORDER BY score DESC"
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
    let inference = env.pic.create_canister();
    env.pic.add_cycles(inference, 1_000_000_000_000_000);
    env.pic
        .set_controllers(inference, None, vec![env.admin, env.router])
        .expect("inference controllers");
    env.pic.install_canister(
        inference,
        wasm,
        Encode!().expect("encode init"),
        Some(env.admin),
    );

    let started = Instant::now();
    upload_image(&env, inference, &image);
    report("upload and load image", started.elapsed());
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
        Decode!(&loaded, Option<EmbeddingModelId>).expect("decode embedding_model"),
        Some(MODEL)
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

    let label = user_vertex_label_id(&env);
    let mut locals = Vec::new();
    for (doc, _) in DOCS {
        let local = e2e_insert_vertex_with_label(&env, env.graph_source, label).local_vertex_id;
        let started = Instant::now();
        let values = embed(&env, inference, doc);
        report("embed one document", started.elapsed());
        assert_eq!(values.len(), usize::from(MODEL.dims()));
        ingest(&env, encoded_vertex(&env, local), values);
        locals.push(local);
    }

    for ((_, query), local) in DOCS.iter().zip(&locals) {
        let started = Instant::now();
        let hits = search(&env, query);
        report("text search (gql_query)", started.elapsed());
        assert_eq!(hits.len(), DOCS.len(), "every document is a hit");
        assert_eq!(
            hits.first(),
            Some(&element_id(&env, *local)),
            "{query} finds its document first"
        );
    }

    // Upgrading the inference canister keeps the uploaded model.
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
        search(&env, query).first(),
        Some(&element_id(&env, locals[0]))
    );
}
