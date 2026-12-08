//! PocketIC E2E for plan 0297 slice 5a: `text_score(prop, query)` through GQL (top-k phase).
//!
//! Flow: reuse the ADR 0059 bootstrap (single-shard provision-wired federation, real
//! text-canister wasm, migration-driven CREATE TEXT INDEX). Once the definition reaches
//! `Ready` and the pending log is flushed, a scored top-k GQL query must return ranked
//! vertices with Float64 scores; before readiness the same call resolves as function-unknown
//! fail-closed.
//!
//! Fast lane: `cargo test -p gleaph-pocket-ic-tests --test text_score_query -- --test-threads=8`.
//!
//! Dictionary frames are cached under `target/pocket-ic-fixtures/framed-dicts` (override with
//! `POCKET_IC_FRAME_CACHE`), so zstd-19 framing runs once per container. The five dictionary
//! analyzer tests are `#[ignore]`d so the PR lane stays fast; run them with
//! `scripts/text-dictionary-e2e.sh`. The full-container cycle budget leg is additionally opt-in
//! with `TEXT_DICT_BUDGET=1`.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![cfg_attr(
    test,
    expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        clippy::default_trait_access,
        clippy::float_cmp,
        clippy::format_collect,
        clippy::indexing_slicing,
        clippy::items_after_statements,
        clippy::needless_pass_by_value,
        clippy::too_many_lines,
        clippy::unwrap_used,
        clippy::wildcard_enum_match_arm,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::{Decode, Encode, Principal};
use gleaph_gql_ic::wire::encode_gql_params_blob;
use gleaph_gql_ic_wire::{GqlWireRows, GqlWireValue};
use gleaph_graph_kernel::federation::RouterError;
use gleaph_graph_kernel::plan_exec::GqlQueryResult;
use gleaph_migration_api::{
    ApplySchemaMigrationArgs, ApplySchemaMigrationArgsV1, ApplySchemaMigrationResult,
    ApplySchemaMigrationResultV1, SchemaMigrationApplyStatus, SchemaMigrationGraphSelector,
};
use gleaph_pocket_ic_tests::CanisterWasm;
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, ProvisionWiredRouterEnv,
    finish_provision_wired_single_shard_federation, gql_mutate_as_admin,
    gql_query_with_params_as_admin, gql_query_with_params_on_router,
    install_provision_wired_router, wasm_bytes,
};
use gleaph_router::types::{TextIndexInfo, TextIndexStatusView};
use leaph_gql::Value;
use pocket_ic::PocketIc;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

const INDEX_NAME: &str = "text_score_query_idx";
const MIGRATION_ID: &str = "000103_text_score_query";
const LABEL: &str = "Document";
const PROPERTY: &str = "bio";
/// Matches Provision's 1 MiB install-chunk bound.
const PUBLISH_CHUNK_BYTES: usize = 1024 * 1024;

struct Env {
    fed: FederationEnv,
    /// The Provision canister (catalog owner); captured from the wired bootstrap before
    /// the federation finish consumes it (plan 0335 todo-4 catalog seeding).
    provision: Principal,
}

// -- Wasm acquisition -------------------------------------------------------------------------

fn ensure_wasm(env_var: &str, package: &str, artifact: &str, cache_dir: &str) -> Vec<u8> {
    if let Ok(path) = std::env::var(env_var) {
        return std::fs::read(&path).unwrap_or_else(|e| panic!("read {env_var} {path}: {e}"));
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest_dir
        .parent()
        .and_then(|crates_dir| crates_dir.parent())
        .expect("workspace root above crates/");
    let target_dir = workspace_root.join("target").join(cache_dir);
    let status = Command::new("cargo")
        .current_dir(workspace_root)
        .env("CARGO_TARGET_DIR", &target_dir)
        .args(["build", "--release", "--target", "wasm32-unknown-unknown"])
        .arg("--package")
        .arg(package)
        .status()
        .expect("spawn cargo build for PocketIC wasm");
    assert!(status.success(), "wasm build for {package} failed");
    let wasm_path = target_dir
        .join("wasm32-unknown-unknown")
        .join("release")
        .join(artifact);
    std::fs::read(&wasm_path).unwrap_or_else(|e| panic!("read {}: {e}", wasm_path.display()))
}

fn text_wasm() -> Vec<u8> {
    ensure_wasm(
        "TEXT_INDEX_WASM",
        "text-canister",
        "text_canister.wasm",
        "pocket-ic-text-wasm",
    )
}

fn graph_wasm() -> Vec<u8> {
    wasm_bytes(CanisterWasm::Graph)
}

// -- Provision calls --------------------------------------------------------------------------
fn call_artifact<R: candid::CandidType + serde::de::DeserializeOwned>(
    pic: &PocketIc,
    sender: Principal,
    provision: Principal,
    method: &str,
    args: &impl candid::CandidType,
) -> R {
    let bytes = pic
        .update_call(provision, sender, method, Encode!(args).expect("encode"))
        .unwrap_or_else(|e| panic!("{method} on provision: {e:?}"));
    Decode!(
        &bytes,
        Result<R, gleaph_provision::types::ArtifactError>
    )
    .expect("decode artifact reply")
    .expect("artifact reply ok")
}
fn call_release<R: candid::CandidType + serde::de::DeserializeOwned>(
    pic: &PocketIc,
    sender: Principal,
    provision: Principal,
    method: &str,
    args: &impl candid::CandidType,
) -> R {
    let bytes = pic
        .update_call(provision, sender, method, Encode!(args).expect("encode"))
        .unwrap_or_else(|e| panic!("{method} on provision: {e:?}"));
    Decode!(&bytes, Result<R, gleaph_provision::types::ReleaseError>)
        .expect("decode release reply")
        .expect("release reply ok")
}

fn publish_verified_artifact(
    pic: &PocketIc,
    admin: Principal,
    provision: Principal,
    kind: gleaph_provision::types::CanisterKind,
    wasm: &[u8],
) -> gleaph_provision::types::ArtifactId {
    use gleaph_provision::types::{
        ArtifactMetadata, ArtifactPublishMetadataArgs, ArtifactUpload, ArtifactUploadChunkArgs,
        sha256,
    };

    let full_sha = sha256(wasm);
    let chunks: Vec<&[u8]> = if wasm.len() <= PUBLISH_CHUNK_BYTES {
        vec![wasm]
    } else {
        wasm.chunks(PUBLISH_CHUNK_BYTES).collect()
    };
    let chunk_hashes: Vec<[u8; 32]> = chunks.iter().map(|c| sha256(c)).collect();
    let _: ArtifactMetadata = call_artifact(
        pic,
        admin,
        provision,
        "artifact_publish_metadata",
        &ArtifactPublishMetadataArgs {
            canister_kind: kind,
            semantic_version: "0.1.0".to_owned(),
            sha256: full_sha,
            byte_length: wasm.len() as u64,
            chunk_hashes,
        },
    );
    let id = gleaph_provision::types::ArtifactId::new(kind, "0.1.0".to_owned(), full_sha);
    for (index, chunk) in chunks.iter().enumerate() {
        let _: ArtifactUpload = call_artifact(
            pic,
            admin,
            provision,
            "artifact_upload_chunk",
            &ArtifactUploadChunkArgs {
                artifact_id: id.clone(),
                chunk_index: index as u32,
                bytes: chunk.to_vec(),
            },
        );
    }
    id
}

/// Publishes all release kinds (Text and Vector carry their real wasm) and activates.
fn activate_release(pic: &PocketIc, admin: Principal, provision: Principal) {
    use gleaph_provision::types::{
        ArtifactId, CanisterKind, ReleaseActivateArgs, ReleaseId, ReleaseManifest,
        ReleasePublishArgs,
    };

    let dummy = vec![0x00, 0x61, 0x73, 0x6D, 0x01, 0x00, 0x00, 0x00];
    let ids: Vec<ArtifactId> = vec![
        publish_verified_artifact(pic, admin, provision, CanisterKind::Router, &dummy),
        publish_verified_artifact(pic, admin, provision, CanisterKind::Graph, &graph_wasm()),
        publish_verified_artifact(pic, admin, provision, CanisterKind::PropertyIndex, &dummy),
        // The hybrid scenario's CREATE VECTOR INDEX provisions a real vector canister.
        publish_verified_artifact(
            pic,
            admin,
            provision,
            CanisterKind::VectorCanister,
            &wasm_bytes(CanisterWasm::VectorIndex),
        ),
        publish_verified_artifact(
            pic,
            admin,
            provision,
            CanisterKind::TextCanister,
            &text_wasm(),
        ),
        publish_verified_artifact(pic, admin, provision, CanisterKind::Inference, &dummy),
    ];
    let _: ReleaseManifest = call_release(
        pic,
        admin,
        provision,
        "release_publish",
        &ReleasePublishArgs {
            release_id: ReleaseId("release-text-score-query-0297".to_owned()),
            artifact_ids: ids,
        },
    );
    let _: gleaph_provision::types::ReleaseActivateResult = call_release(
        pic,
        admin,
        provision,
        "release_activate",
        &ReleaseActivateArgs {
            release_id: ReleaseId("release-text-score-query-0297".to_owned()),
        },
    );
}

fn bootstrap_with_active_release() -> ProvisionWiredRouterEnv {
    let wired = install_provision_wired_router();
    activate_release(&wired.pic, wired.admin, wired.provision);
    wired
}

// -- Router / migration helpers ---------------------------------------------------------------

/// Inserts a `Document` with `bio` on the source shard and answers its local vertex id.
fn seed_text_vertex(env: &Env, bio: &str) -> u32 {
    let label_raw = gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL).raw();
    let property_raw = gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY).raw();
    gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_text_property(
        &env.fed,
        env.fed.graph_source,
        label_raw,
        property_raw,
        bio.to_owned(),
    )
    .local_vertex_id
}

fn create_text_index_definition(env: &Env) -> TextIndexInfo {
    // Re-pinned (plan 0332): the absent `ANALYZER` clause now resolves to the
    // multilingual composite (id 0); this leg's assertions are bigram-specific, so
    // the definition pins `ANALYZER unicode_bigram` explicitly through the GQL DDL
    // surface — the id-1 pipeline is byte-unchanged by the promotion.
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    gql_mutate_as_admin(&env.fed, &statement, "text-ddl");
    get_text_index(env)
}

fn get_text_index(env: &Env) -> TextIndexInfo {
    get_text_index_named(env, INDEX_NAME)
}

fn get_text_index_named(env: &Env, index_name: &str) -> TextIndexInfo {
    let bytes = env
        .fed
        .pic
        .query_call(
            env.fed.router,
            env.fed.admin,
            "get_text_index",
            Encode!(&GRAPH_NAME.to_string(), &index_name.to_string()).expect("encode"),
        )
        .unwrap_or_else(|e| panic!("get_text_index on router: {e:?}"));
    Decode!(&bytes, Result<TextIndexInfo, RouterError>)
        .expect("decode get_text_index")
        .expect("definition exists")
}

fn migration_args(id: &str, statement: &str) -> ApplySchemaMigrationArgs {
    let selector = SchemaMigrationGraphSelector::Default;
    ApplySchemaMigrationArgs::V1(ApplySchemaMigrationArgsV1 {
        id: id.to_owned(),
        parent: None,
        graph_selector: selector.clone(),
        checksum: gleaph_migration_api::schema_migration_checksum(
            id,
            None,
            &selector,
            statement.as_bytes(),
        ),
        statement: statement.to_owned(),
    })
}

fn try_apply_once(
    env: &Env,
    args: &ApplySchemaMigrationArgs,
) -> Result<ApplySchemaMigrationResultV1, RouterError> {
    let bytes = env
        .fed
        .pic
        .update_call(
            env.fed.router,
            env.fed.admin,
            "apply_schema_migration",
            Encode!(args).expect("encode apply_schema_migration"),
        )
        .unwrap_or_else(|e| panic!("apply_schema_migration on router: {e:?}"));
    let decoded: Result<ApplySchemaMigrationResult, RouterError> =
        Decode!(&bytes, Result<ApplySchemaMigrationResult, RouterError>)
            .expect("decode apply_schema_migration");
    decoded.map(|applied| match applied {
        ApplySchemaMigrationResult::V1(result) => result,
    })
}

fn apply_retrying_busy(
    env: &Env,
    args: &ApplySchemaMigrationArgs,
    max_attempts: usize,
) -> ApplySchemaMigrationResultV1 {
    for attempt in 0..max_attempts {
        match try_apply_once(env, args) {
            Ok(result) => return result,
            Err(err @ RouterError::Busy { .. }) => {
                assert!(
                    attempt + 1 < max_attempts,
                    "apply_schema_migration still Busy after {max_attempts} attempts: {err:?}"
                );
                for _ in 0..16 {
                    env.fed.pic.tick();
                }
            }
            Err(err) => panic!("apply_schema_migration rejected: {err:?}"),
        }
    }
    unreachable!("retry loop must return or panic")
}

/// Drives the migration to `Applied` within the bounded-step budget.
fn drive_to_ready(env: &Env, args: &ApplySchemaMigrationArgs) {
    drive_to_ready_for(env, args, INDEX_NAME);
}

fn drive_to_ready_for(env: &Env, args: &ApplySchemaMigrationArgs, index_name: &str) {
    let prepare =
        try_apply_once(env, args).unwrap_or_else(|err| panic!("prepare rejected: {err:?}"));
    assert!(matches!(
        prepare.status,
        SchemaMigrationApplyStatus::Progress(_)
    ));
    for step in 0..16 {
        let status_now = get_text_index_named(env, index_name).status;
        if status_now == TextIndexStatusView::Ready {
            return;
        }
        let result = apply_retrying_busy(env, args, 8);
        assert!(
            matches!(result.status, SchemaMigrationApplyStatus::Progress(_)),
            "step {step}: unexpected terminal status before Ready: {:?}",
            result.status
        );
    }
    panic!("migration did not reach Ready within the bounded-step budget");
}

/// Attaches the shard to `text` as a document writer. The e2e Router build leaves the attach legs
/// to the harness; they run in the production order: writer authorization on the text canister
/// first, then the shard's local target.
fn attach_shard_writer(env: &Env, text: Principal) {
    let router_update = |canister: Principal, method: &str, args: Vec<u8>| {
        let bytes = env
            .fed
            .pic
            .update_call(canister, env.fed.router, method, args)
            .unwrap_or_else(|e| panic!("{method}: {e:?}"));
        Decode!(&bytes, Result<(), String>)
            .expect("decode attach reply")
            .unwrap_or_else(|e| panic!("{method} rejected: {e}"));
    };
    router_update(
        text,
        "admin_attach_shard_canister",
        Encode!(&0_u32, &env.fed.graph_source).expect("encode text writer attach"),
    );
    let label_raw = gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL).raw();
    let property_raw = gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY).raw();
    router_update(
        env.fed.graph_source,
        "admin_set_text_canister",
        Encode!(&label_raw, &property_raw, &text).expect("encode graph text target"),
    );
}

/// Flushes the canister pending log until done so ingested docs become searchable.
fn flush_until_done(env: &Env) {
    flush_until_done_for(env, INDEX_NAME);
}

fn flush_until_done_for(env: &Env, index_name: &str) {
    let canister = get_text_index_named(env, index_name)
        .canister
        .expect("provisioned text canister attached");
    for _ in 0..16 {
        let bytes = env
            .fed
            .pic
            .update_call(
                canister,
                env.fed.router,
                "admin_flush",
                Encode!(&()).expect("encode"),
            )
            .unwrap_or_else(|e| panic!("admin_flush: {e:?}"));
        let report: text_canister::FlushReport =
            Decode!(&bytes, text_canister::FlushReport).expect("decode flush report");
        if report.done {
            return;
        }
        for _ in 0..4 {
            env.fed.pic.tick();
        }
    }
    panic!("text pending log did not drain within the flush budget");
}

// -- text_score queries -----------------------------------------------------------------------

fn raw_gql_query(
    env: &Env,
    query: &str,
    params_blob: Vec<u8>,
) -> Result<GqlQueryResult, RouterError> {
    let bytes = env
        .fed
        .pic
        .query_call(
            env.fed.router,
            env.fed.admin,
            "gql_query",
            Encode!(
                &query.to_string(),
                &params_blob,
                &gleaph_graph_kernel::plan_exec::ReadMode::Eventual
            )
            .expect("encode gql_query"),
        )
        .expect("gql_query call");
    Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql_query result")
}

/// Runs one scored top-k query and returns `(element_id?, score)` per returned row in order.
fn scored_rows(result: &GqlQueryResult) -> Vec<(Option<String>, f64)> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let id = columns.get("d_id").map(|value| match value {
                GqlWireValue::Text(text) => text.clone(),
                // ELEMENT_ID encodes the global element id as fixed-length bytes.
                GqlWireValue::Bytes(bytes) => bytes.iter().map(|b| format!("{b:02X}")).collect(),
                other => panic!("ELEMENT_ID must decode as Text or Bytes, got {other:?}"),
            });
            let score = match columns.get("score").expect("score column present") {
                GqlWireValue::Float64(score) => *score,
                other => panic!("score must be Float64, got {other:?}"),
            };
            (id, score)
        })
        .collect()
}

const QUERY: &str = "MATCH (d:Document) \
     RETURN ELEMENT_ID(d) AS d_id, text_score(d.bio, $query) AS score \
     ORDER BY text_score(d.bio, $query) DESC LIMIT 10";

fn scored_query_params(query: &str, k: i64) -> Vec<u8> {
    encode_gql_params_blob(vec![
        ("query".to_string(), Value::Text(query.to_string())),
        ("k".to_string(), Value::Int64(k)),
    ])
    .expect("encode params")
}

// -- Scenario ---------------------------------------------------------------------------------

#[test]
fn text_score_ranks_through_gql_after_ready_and_fails_closed_before() {
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };

    // Corpus with discriminating term frequencies: two wombats docs, one unrelated.
    // Insertion order fixes vertex ids ascending: heavy(0) < light(1) < unrelated(2).
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    seed_text_vertex(&env, "wombat wombat wombat");
    seed_text_vertex(&env, "wombat");
    seed_text_vertex(&env, "unrelated zebra");

    // Declare + provision: born Backfilling (planner-invisible).
    let info = create_text_index_definition(&env);
    env.fed.pic.add_cycles(
        info.canister.expect("provisioned canister attached"),
        20_000_000_000_000,
    );
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    assert_eq!(info.status, TextIndexStatusView::Backfilling);

    // NEGATIVE: while Backfilling the definition is planner-invisible, so the call does not
    // lower into a TextScan and the Router rejects the residual mention fail-closed.
    let early_err = raw_gql_query(&env, QUERY, scored_query_params("wombat", 10))
        .expect_err("pre-ready text_score must fail closed");
    let message = early_err.to_string();
    assert!(
        message.contains("did not lower into a TextScan"),
        "unexpected pre-ready error: {message}"
    );

    // Drive the migration to convergence, then flush so docs are searchable.
    // Matches the definition (pinned ANALYZER unicode_bigram, plan 0332 re-pin).
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    let args = migration_args(MIGRATION_ID, &statement);
    drive_to_ready(&env, &args);
    assert_eq!(get_text_index(&env).status, TextIndexStatusView::Ready);
    flush_until_done(&env);

    // POSITIVE: ranked results through GQL. Both wombat docs come back, heavier doc first;
    // the unrelated doc is not part of the candidate set.
    let result = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("wombat", 10));
    assert_eq!(result.row_count, 2, "only matching docs rank");
    let rows = scored_rows(&result);
    assert_eq!(rows.len(), 2);
    let ids: Vec<String> = rows.iter().map(|(id, _)| id.clone().expect("id")).collect();
    assert_ne!(ids[0], ids[1], "two distinct documents");
    assert!(
        rows[0].1 >= rows[1].1,
        "scores arrive descending: [{}, {}]",
        rows[0].1,
        rows[1].1
    );
    assert!(
        rows[0].1 > 0.0,
        "matching docs carry positive engine scores"
    );

    // The heavier-frequency doc ranks strictly above the single-term doc under the
    // frequency-sensitive v0 scorer.
    assert_ne!(rows[0].1, rows[1].1, "frequency must discriminate");

    // Determinism: an identical re-run returns the identical order.
    let replay = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("wombat", 10));
    assert_eq!(scored_rows(&replay), rows, "merge must be deterministic");

    // TOP-K cap: a literal LIMIT 1 keeps only the best-ranked row.
    const CAPPED_QUERY: &str = "MATCH (d:Document) \
         RETURN ELEMENT_ID(d) AS d_id, text_score(d.bio, $query) AS score \
         ORDER BY text_score(d.bio, $query) DESC LIMIT 1";
    let capped =
        gql_query_with_params_as_admin(&env.fed, CAPPED_QUERY, scored_query_params("wombat", 1));
    assert_eq!(capped.row_count, 1, "LIMIT clamps the returned rows");
    let capped_rows = scored_rows(&capped);
    assert_eq!(capped_rows[0], rows[0], "the cap keeps the top-ranked row");

    // A different query term selects exactly the unrelated doc.
    let zebra = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("zebra", 5));
    assert_eq!(zebra.row_count, 1);
    let zebra_rows = scored_rows(&zebra);
    assert!(zebra_rows[0].1 > 0.0);

    // A trailing `*` asks for every word starting with what precedes it, a trailing `~` for
    // the nearest words within a few typos (here one transposition); neither needs positions.
    let expanded = |query: &str| {
        gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params(query, 10)).row_count
    };
    assert_eq!(expanded("wom*"), 2, "both wombat documents start with wom");
    assert_eq!(
        expanded("wom"),
        0,
        "without the star, wom is a word of its own"
    );
    assert_eq!(expanded("wombta~"), 2, "a typo finds wombat");
    assert_eq!(expanded("zebr* wombta~1"), 3);
    // Without positions, quotes in free text are punctuation: a question quoting a name
    // still ranks by its words.
    assert_eq!(expanded("\"wombat\""), 2);

    // An index without positions refuses phrase queries before any TEXT call, rather than
    // answering them as term queries.
    let phrase_err = raw_gql_query(&env, PHRASE_QUERY, scored_query_params("wombat", 10))
        .expect_err("a phrase query needs WITH POSITIONS");
    let message = phrase_err.to_string();
    assert!(
        message.contains("WITH POSITIONS"),
        "unexpected phrase error: {message}"
    );
}

// -- Snippets and highlights of the returned rows ---------------------------------------------

/// The rows of `result` as column maps, in order.
fn row_maps(result: &GqlQueryResult) -> Vec<BTreeMap<String, GqlWireValue>> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    GqlWireRows::decode_blob(rows_blob)
        .expect("decode rows")
        .rows
        .into_iter()
        .map(|row| row.columns.into_iter().collect())
        .collect()
}

/// `[[start, end], ...]` as written by the Router.
fn spans(pairs: &[(i64, i64)]) -> GqlWireValue {
    GqlWireValue::List(
        pairs
            .iter()
            .map(|&(start, end)| {
                GqlWireValue::List(vec![GqlWireValue::Int64(start), GqlWireValue::Int64(end)])
            })
            .collect(),
    )
}

#[test]
fn text_snippet_and_text_highlights_mark_the_returned_rows() {
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    let long = format!(
        "{} a wombat digs its burrow at night. {}",
        "Nothing here. ".repeat(20),
        "Still nothing. ".repeat(20)
    );
    seed_text_vertex(&env, "wombat wombat wombat");
    seed_text_vertex(&env, &long);
    seed_text_vertex(&env, "unrelated zebra");

    let info = create_text_index_definition(&env);
    env.fed.pic.add_cycles(
        info.canister.expect("provisioned canister attached"),
        20_000_000_000_000,
    );
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    drive_to_ready(&env, &migration_args(MIGRATION_ID, &statement));
    flush_until_done(&env);

    // Ranked by text_score: the snippet window of each returned row, with its matches.
    const RANKED: &str = "MATCH (d:Document) \
         RETURN text_snippet(d.bio, $query, 40) AS s, text_score(d.bio, $query) AS score \
         ORDER BY text_score(d.bio, $query) DESC LIMIT 10";
    let ranked =
        gql_query_with_params_as_admin(&env.fed, RANKED, scored_query_params("wombat", 10));
    let rows = row_maps(&ranked);
    assert_eq!(rows.len(), 2, "only matching docs rank");
    assert_eq!(
        rows[0]["s"],
        GqlWireValue::Record(vec![
            (
                "text".to_owned(),
                GqlWireValue::Text("wombat wombat wombat".to_owned())
            ),
            ("highlights".to_owned(), spans(&[(0, 6), (7, 13), (14, 20)])),
        ]),
        "a short value is its own snippet"
    );
    let GqlWireValue::Record(fields) = &rows[1]["s"] else {
        panic!("snippet must be a record, got {:?}", rows[1]["s"]);
    };
    let GqlWireValue::Text(text) = &fields[0].1 else {
        panic!("snippet text, got {fields:?}");
    };
    assert!(
        text.starts_with('…') && text.ends_with('…'),
        "the window cuts the long value on both sides: {text:?}"
    );
    assert!(text.chars().count() <= 42, "{text:?}");
    let GqlWireValue::List(marks) = &fields[1].1 else {
        panic!("highlights, got {fields:?}");
    };
    assert_eq!(marks.len(), 1, "{fields:?}");
    let GqlWireValue::List(pair) = &marks[0] else {
        panic!("pair, got {marks:?}");
    };
    let (GqlWireValue::Int64(start), GqlWireValue::Int64(end)) = (&pair[0], &pair[1]) else {
        panic!("offsets, got {pair:?}");
    };
    let marked: String = text
        .chars()
        .skip(usize::try_from(*start).expect("start"))
        .take(usize::try_from(end - start).expect("len"))
        .collect();
    assert_eq!(marked, "wombat", "offsets count characters of the snippet");

    // Without text_score: every match in the whole value, a literal query, a plain scan. The
    // variable carries no label (this fixture registers no label index for a labeled scan), so
    // the one TEXT index over the property answers.
    const PLAIN: &str = "MATCH (d) RETURN text_highlights(d.bio, 'wombat') AS h";
    let plain = gql_query_with_params_as_admin(&env.fed, PLAIN, scored_query_params("", 0));
    let mut highlights: Vec<GqlWireValue> = row_maps(&plain)
        .into_iter()
        .map(|mut row| row.remove("h").expect("h column"))
        .collect();
    highlights.sort_by_key(|value| format!("{value:?}"));
    let wombat_at = i64::try_from(long.find("wombat").expect("wombat in long")).expect("offset");
    let mut expected = vec![
        spans(&[(0, 6), (7, 13), (14, 20)]),
        spans(&[(wombat_at, wombat_at + 6)]),
        spans(&[]),
    ];
    expected.sort_by_key(|value| format!("{value:?}"));
    assert_eq!(highlights, expected, "offsets are over the whole value");
}

// -- Phrase search on an index declared WITH POSITIONS ----------------------------------------

/// Calls the provisioned text canister's `search_phrase` as its controller (the Router).
fn search_phrase_on(
    env: &Env,
    canister: Principal,
    query: &str,
) -> Result<Vec<text_canister::TextHit>, String> {
    let bytes = env
        .fed
        .pic
        .query_call(
            canister,
            env.fed.router,
            "search_phrase",
            Encode!(&query.to_string(), &10u32).expect("encode"),
        )
        .unwrap_or_else(|e| panic!("search_phrase: {e:?}"));
    Decode!(&bytes, Result<Vec<text_canister::TextHit>, String>).expect("decode search_phrase")
}

/// `WITH POSITIONS` reaches the provisioned canister: after backfill, phrases match only where
/// their words (and CJK bigrams) stand in order, while bag-of-words search still matches both
/// orders.
#[test]
fn with_positions_backfills_phrase_search_into_the_provisioned_canister() {
    const PHRASE_INDEX: &str = "text_phrase_idx";
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    // The ascending leg seeds candidates from a label-anchored scan, which pages through the
    // Router-side index attach (see `seed_candidate_fixture`).
    gleaph_pocket_ic_tests::attach_index_canister_to_shard(
        &env.fed.pic,
        env.fed.admin,
        env.fed.router,
        GRAPH_NAME,
        gleaph_pocket_ic_tests::SOURCE_SHARD,
        env.fed.index,
    );
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    for bio in [
        "the quick brown fox",
        "brown quick the fox",
        "全文検索の位置情報",
        "位置情報の全文検索",
    ] {
        seed_text_vertex(&env, bio);
    }

    let statement = format!(
        "CREATE TEXT INDEX {PHRASE_INDEX} FOR (v:{LABEL}) ON (v.{PROPERTY}) WITH POSITIONS"
    );
    gql_mutate_as_admin(&env.fed, &statement, "text-ddl");
    let canister = get_text_index_named(&env, PHRASE_INDEX)
        .canister
        .expect("provisioned canister attached");
    env.fed.pic.add_cycles(canister, 20_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    let args = migration_args("000104_text_phrase", &statement);
    drive_to_ready_for(&env, &args, PHRASE_INDEX);
    flush_until_done_for(&env, PHRASE_INDEX);

    let count = |query: &str| {
        search_phrase_on(&env, canister, query)
            .expect("phrase")
            .len()
    };
    assert_eq!(count("quick brown"), 1, "only the in-order document");
    assert_eq!(count("fox brown"), 0);
    assert_eq!(count("検索の位置"), 1, "bigrams keep their order");
    assert_eq!(count("全文検索"), 2);
    let bag = env
        .fed
        .pic
        .query_call(
            canister,
            env.fed.router,
            "search",
            Encode!(&"quick brown".to_string(), &10u32).expect("encode"),
        )
        .expect("search");
    let bag = Decode!(&bag, Result<Vec<text_canister::TextHit>, String>)
        .expect("decode search")
        .expect("search ok");
    assert_eq!(bag.len(), 2, "bag-of-words search ignores order");

    // Through GQL: `text_phrase_score` ranks on the leading phrase scan, while
    // `text_score` over the same index keeps matching either order.
    let phrase_rows = |query: &str| {
        scored_rows(&gql_query_with_params_as_admin(
            &env.fed,
            PHRASE_QUERY,
            scored_query_params(query, 10),
        ))
    };
    assert_eq!(
        phrase_rows("quick brown").len(),
        1,
        "only the in-order document"
    );
    assert!(phrase_rows("quick brown")[0].1 > 0.0);
    assert_eq!(phrase_rows("fox brown").len(), 0);
    assert_eq!(
        phrase_rows("検索の位置").len(),
        1,
        "bigrams keep their order"
    );
    assert_eq!(phrase_rows("全文検索").len(), 2);
    let terms =
        gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("quick brown", 10));
    assert_eq!(terms.row_count, 2, "text_score ignores order");
    // Quotes inside a `text_score` query make the run a required phrase; the words around
    // it only add to the score.
    let quoted = |query: &str| {
        gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params(query, 10)).row_count
    };
    assert_eq!(quoted("\"quick brown\""), 1, "only the in-order document");
    assert_eq!(
        quoted("\"quick brown\" fox"),
        1,
        "other words never widen the match"
    );
    assert_eq!(quoted("\"fox brown\" quick"), 0);
    assert_eq!(quoted("\"検索の位置\""), 1, "bigrams keep their order");

    // The ascending form ranks candidates after the scan prefix, through the canister's
    // candidate-scoped phrase search.
    let ascending = gql_query_with_params_as_admin(
        &env.fed,
        PHRASE_ASC_QUERY,
        scored_query_params("全文検索", 10),
    );
    assert_eq!(ascending.row_count, 2);
    let ascending = scored_rows(&ascending);
    assert!(ascending[0].1 <= ascending[1].1, "scores arrive ascending");
    let ascending = gql_query_with_params_as_admin(
        &env.fed,
        PHRASE_ASC_QUERY,
        scored_query_params("fox brown", 10),
    );
    assert_eq!(ascending.row_count, 0);
}

const PHRASE_QUERY: &str = "MATCH (d:Document) \
     RETURN ELEMENT_ID(d) AS d_id, text_phrase_score(d.bio, $query) AS score \
     ORDER BY text_phrase_score(d.bio, $query) DESC LIMIT 10";

const PHRASE_ASC_QUERY: &str = "MATCH (d:Document) \
     RETURN ELEMENT_ID(d) AS d_id, text_phrase_score(d.bio, $query) AS score \
     ORDER BY score ASC LIMIT 10";

// -- Durable text delivery across a Graph upgrade ---------------------------------------------

/// A text op committed while its text canister is unreachable is durable Graph state: it
/// survives a Graph canister upgrade and is delivered by the re-armed maintenance timer once the
/// text canister is back, so the document becomes searchable without a rewrite or backfill.
#[test]
fn undelivered_text_ops_survive_graph_upgrade() {
    use std::time::Duration;

    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    seed_text_vertex(&env, "wombat");
    let info = create_text_index_definition(&env);
    let text = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(text, 20_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    drive_to_ready(&env, &migration_args(MIGRATION_ID, &statement));
    flush_until_done(&env);

    attach_shard_writer(&env, text);

    // The text canister is unreachable while the new document commits: every delivery attempt
    // (inline and timer) fails, so the op can only wait.
    env.fed
        .pic
        .stop_canister(text, Some(env.fed.admin))
        .expect("stop text canister");
    gql_mutate_as_admin(
        &env.fed,
        &format!("INSERT (:{LABEL} {{{PROPERTY}: 'platypus'}})"),
        "text-durable-insert",
    );
    for _ in 0..3 {
        env.fed.pic.advance_time(Duration::from_secs(2));
        env.fed.pic.tick();
    }
    assert!(
        gleaph_pocket_ic_tests::e2e_derived_index_outbox_len(&env.fed, env.fed.graph_source) > 0,
        "the undelivered text op is a durable outbox row"
    );

    // The upgrade discards all Graph heap state.
    let graph_controller = env
        .fed
        .pic
        .get_controllers(env.fed.graph_source)
        .into_iter()
        .next()
        .expect("provisioned graph canister has a controller");
    env.fed
        .pic
        .upgrade_canister(
            env.fed.graph_source,
            graph_wasm(),
            Encode!(&()).expect("encode upgrade args"),
            Some(graph_controller),
        )
        .expect("upgrade graph canister");

    env.fed
        .pic
        .start_canister(text, Some(env.fed.admin))
        .expect("start text canister");
    gleaph_pocket_ic_tests::drain_maintenance_via_timer(&env.fed, env.fed.graph_source);
    flush_until_done(&env);

    let result =
        gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("platypus", 10));
    assert_eq!(
        result.row_count, 1,
        "the document committed before the upgrade is searchable after it"
    );
}

/// ADR 0138: `DROP TEXT INDEX` deletes the definition's text canister through
/// Provision, and the shard discards the definition's undelivered outbox rows instead of
/// retrying them against a canister that no longer exists.
#[test]
fn drop_text_index_deletes_the_canister_and_discards_undelivered_rows() {
    use std::time::Duration;

    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    seed_text_vertex(&env, "wombat");
    let info = create_text_index_definition(&env);
    let text = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(text, 20_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    drive_to_ready(&env, &migration_args(MIGRATION_ID, &statement));
    flush_until_done(&env);

    attach_shard_writer(&env, text);

    // A document commits while the text canister is unreachable, so its op waits in the outbox.
    env.fed
        .pic
        .stop_canister(text, Some(env.fed.admin))
        .expect("stop text canister");
    gql_mutate_as_admin(
        &env.fed,
        &format!("INSERT (:{LABEL} {{{PROPERTY}: 'platypus'}})"),
        "text-drop-undelivered-insert",
    );
    for _ in 0..3 {
        env.fed.pic.advance_time(Duration::from_secs(2));
        env.fed.pic.tick();
    }
    assert!(
        gleaph_pocket_ic_tests::e2e_derived_index_outbox_len(&env.fed, env.fed.graph_source) > 0,
        "the undelivered text op is a durable outbox row"
    );

    gql_mutate_as_admin(
        &env.fed,
        &format!("DROP TEXT INDEX {INDEX_NAME}"),
        "text-drop",
    );

    assert!(
        !env.fed.pic.canister_exists(text),
        "Provision deleted the text canister"
    );
    let bytes = env
        .fed
        .pic
        .query_call(
            env.fed.router,
            env.fed.admin,
            "get_text_index",
            Encode!(&GRAPH_NAME.to_string(), &INDEX_NAME.to_string())
                .expect("encode get_text_index"),
        )
        .expect("get_text_index");
    assert!(matches!(
        Decode!(&bytes, Result<TextIndexInfo, RouterError>).expect("decode get_text_index"),
        Err(RouterError::NotFound(_))
    ));
    // The shard discards the retired definition's rows instead of retrying a deleted canister.
    gleaph_pocket_ic_tests::drain_maintenance_via_timer(&env.fed, env.fed.graph_source);
    assert_eq!(
        gleaph_pocket_ic_tests::e2e_derived_index_outbox_len(&env.fed, env.fed.graph_source),
        0
    );

    // The drop finished, so the name is free again: a repeat is NotFound, IF EXISTS is a no-op.
    let again = gleaph_pocket_ic_tests::gql_mutate_as_admin_expect_err(
        &env.fed,
        &format!("DROP TEXT INDEX {INDEX_NAME}"),
        "text-drop-again",
    );
    assert!(matches!(again, RouterError::NotFound(_)), "{again:?}");
    gql_mutate_as_admin(
        &env.fed,
        &format!("DROP TEXT INDEX {INDEX_NAME} IF EXISTS"),
        "text-drop-if-exists",
    );
}

// -- Long documents ---------------------------------------------------------------------------

/// A document of 6,000 words ending in `last`: about 40 KB, so within every byte cap, but more
/// analyzed units (one per word under `ANALYZER unicode_bigram`) than the 4,096 the text canister
/// once took per document.
fn long_text(last: &str) -> String {
    let mut words: Vec<String> = (0..6_000).map(|i| format!("w{i}")).collect();
    words.push(last.to_owned());
    words.join(" ")
}

/// Brings up a single-shard federation with the label and property registered.
fn bootstrap_env() -> Env {
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    env
}

/// Creates the index, backfills it to Ready, flushes it, and attaches the shard as its writer.
fn ready_index_with_writer(env: &Env) -> Principal {
    let info = create_text_index_definition(env);
    let text = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(text, 20_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    drive_to_ready(env, &migration_args(MIGRATION_ID, &statement));
    flush_until_done(env);
    attach_shard_writer(env, text);
    text
}

fn hits(env: &Env, query: &str) -> u64 {
    gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params(query, 10)).row_count
}

/// A long document already in the graph is indexed whole by the backfill, and the backfill page
/// that carries it still reaches Ready with its other documents.
#[test]
fn a_long_document_is_backfilled_whole() {
    let env = bootstrap_env();
    seed_text_vertex(&env, &long_text("quokka"));
    seed_text_vertex(&env, "wombat");
    ready_index_with_writer(&env);

    assert_eq!(hits(&env, "wombat"), 1, "the short document beside it");
    assert_eq!(hits(&env, "quokka"), 1, "the long document's last word");
}

/// A long document written after the index is Ready neither stalls the shard's text outbox nor
/// the documents delivered in the same batch, and its last word is searchable.
#[test]
fn a_long_document_does_not_stall_delivery() {
    let env = bootstrap_env();
    seed_text_vertex(&env, "wombat");
    ready_index_with_writer(&env);

    gql_mutate_as_admin(
        &env.fed,
        &format!(
            "INSERT (:{LABEL} {{{PROPERTY}: '{}'}})",
            long_text("numbat")
        ),
        "text-long-insert",
    );
    gql_mutate_as_admin(
        &env.fed,
        &format!("INSERT (:{LABEL} {{{PROPERTY}: 'platypus'}})"),
        "text-short-insert",
    );
    gleaph_pocket_ic_tests::drain_maintenance_via_timer(&env.fed, env.fed.graph_source);
    flush_until_done(&env);

    assert_eq!(hits(&env, "platypus"), 1, "the short document after it");
    assert_eq!(hits(&env, "numbat"), 1, "the long document's last word");
}

// -- Plan 0329: compound WHERE-threshold + ORDER BY top-k lowering ----------------------------

const COMBINED_QUERY: &str = "MATCH (d:Document) \
     WHERE text_score(d.bio, $query) > $min \
     RETURN ELEMENT_ID(d) AS d_id, text_score(d.bio, $query) AS score \
     ORDER BY text_score(d.bio, $query) DESC LIMIT 10";

const COMBINED_LIMIT_1_QUERY: &str = "MATCH (d:Document) \
     WHERE text_score(d.bio, $query) > $min \
     RETURN ELEMENT_ID(d) AS d_id, text_score(d.bio, $query) AS score \
     ORDER BY text_score(d.bio, $query) DESC LIMIT 1";

fn combined_query_params(query: &str, min: f64) -> Vec<u8> {
    encode_gql_params_blob(vec![
        ("query".to_string(), Value::Text(query.to_string())),
        ("min".to_string(), Value::Float64(min)),
    ])
    .expect("encode params")
}

#[test]
fn text_score_compound_threshold_topk_lowers_and_ranks() {
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };

    // Same frequency-discriminated corpus as the plan 0297 leg: heavy(0) < light(1).
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    seed_text_vertex(&env, "wombat wombat wombat");
    seed_text_vertex(&env, "wombat");
    seed_text_vertex(&env, "unrelated zebra");

    let info = create_text_index_definition(&env);
    env.fed.pic.add_cycles(
        info.canister.expect("provisioned canister attached"),
        20_000_000_000_000,
    );
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);

    // Matches the definition (pinned ANALYZER unicode_bigram, plan 0332 re-pin).
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    let args = migration_args(MIGRATION_ID, &statement);
    drive_to_ready(&env, &args);
    assert_eq!(get_text_index(&env).status, TextIndexStatusView::Ready);
    flush_until_done(&env);

    // Plain top-k reference: both wombat docs rank, heavier first.
    let plain = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("wombat", 10));
    assert_eq!(plain.row_count, 2);
    let plain_rows = scored_rows(&plain);
    assert!(plain_rows[0].1 > plain_rows[1].1, "frequency discriminates");
    let weakest = plain_rows[1].1;

    // LEG 1 — COMBINED positive: the fused compound scan returns ranked rows in
    // frequency-discriminated order, every returned score > $min, alias bound.
    let combined = gql_query_with_params_as_admin(
        &env.fed,
        COMBINED_QUERY,
        combined_query_params("wombat", 0.0),
    );
    assert_eq!(combined.row_count, 2, "both docs above the floor rank");
    let combined_rows = scored_rows(&combined);
    assert_eq!(
        combined_rows, plain_rows,
        "compound order matches plain top-k"
    );
    assert!(combined_rows.iter().all(|(_, score)| *score > 0.0));

    // LEG 2 — threshold enforcement: a $min above the weakest plain top-k score returns
    // strictly fewer rows than the plain top-k, and every remaining score > $min.
    // Midway between the two: BM25 scores are fractional, so a fixed offset could pass both.
    let strict_min = f64::midpoint(weakest, plain_rows[0].1);
    let strict = gql_query_with_params_as_admin(
        &env.fed,
        COMBINED_QUERY,
        combined_query_params("wombat", strict_min),
    );
    assert_eq!(strict.row_count, 1, "only the strongest doc survives $min");
    let strict_rows = scored_rows(&strict);
    assert_eq!(strict_rows[0].0, plain_rows[0].0, "the heavy doc survives");
    assert!(
        strict_rows[0].1 > strict_min,
        "every returned score must exceed the threshold"
    );

    // LEG 3 — empty: $min above every score returns 0 rows, no error.
    let empty_min = plain_rows[0].1 + 0.5;
    let empty = gql_query_with_params_as_admin(
        &env.fed,
        COMBINED_QUERY,
        combined_query_params("wombat", empty_min),
    );
    assert_eq!(empty.row_count, 0, "nothing survives the impossible floor");

    // LEG 4 — fail-closed: WHERE and ORDER BY disagreeing on the query literal keeps the
    // shape unfused and the Router rejects the residual mention.
    const MISMATCHED_QUERY: &str = "MATCH (d:Document) \
         WHERE text_score(d.bio, 'other') > 0.0 \
         RETURN ELEMENT_ID(d) AS d_id, text_score(d.bio, $query) AS score \
         ORDER BY text_score(d.bio, $query) DESC LIMIT 10";
    let mismatch_err = raw_gql_query(&env, MISMATCHED_QUERY, combined_query_params("wombat", 0.0))
        .expect_err("disagreeing query literals must fail closed");
    let mismatch_message = mismatch_err.to_string();
    assert!(
        mismatch_message
            .contains("residual text_score references are only supported as projected expressions")
            || mismatch_message.contains("did not lower into a TextScan"),
        "unexpected mismatch error: {mismatch_message}"
    );

    // LEG 5 — compound + LIMIT clamp sanity: LIMIT 1 returns the single best row above
    // $min (the frequency-heaviest wombat doc).
    let capped = gql_query_with_params_as_admin(
        &env.fed,
        COMBINED_LIMIT_1_QUERY,
        combined_query_params("wombat", 0.0),
    );
    assert_eq!(capped.row_count, 1, "LIMIT clamps the compound scan");
    let capped_rows = scored_rows(&capped);
    assert_eq!(
        capped_rows[0], combined_rows[0],
        "the cap keeps the best row"
    );

    // Determinism: an identical compound re-run returns the identical order.
    let replay = gql_query_with_params_as_admin(
        &env.fed,
        COMBINED_QUERY,
        combined_query_params("wombat", 0.0),
    );
    assert_eq!(
        scored_rows(&replay),
        combined_rows,
        "merge must be deterministic"
    );
}

// -- Plan 0331: ANALYZER japanese (ANALYZER_ID=2, plan 0343 rename mecab -> japanese) + stable-resident ipadic dictionary -----

/// The pinned ipadic artifact source (plan 0334): the immutable `PyPI` `ipadic 1.0.0`
/// sdist — the compiled MeCab-format 2.7.0 utf8 four-image set. (The Debian snapshot
/// `mecab-ipadic-utf8` .deb was evaluated first per the plan and REJECTED: it is an
/// install-time stub — the binary images are built by the package postinst on the
/// target machine, so the .deb carries no sys.dic/unk.dic/matrix.bin/char.bin.)
/// Tarball SHA-256: f5923d31eca6131acaaf18ed28d8998665b1347b640d3a6476f64650e9a71c07.
/// Per-image SHA-256 (recorded in the plan audit):
///   sys.dic    223af63996d5d9a104d8c8baaf32029fbbf6a370d7dff33fe19fda2e92ac0ac1
///   unk.dic    f0bf15e3e28259f4470b9c1e775d98bef53207d4b09afcd6d8545209b7b53f88
///   matrix.bin ee44d7350cdcb680ebd699f83e121be1dc63310f8832d55bcb537a068177611a
///   char.bin   81bba502ae48fa005a374819f15e44452eb68086a8b323ec20a044d514400832
const MECAB_DICT_URL: &str = "https://files.pythonhosted.org/packages/e7/4e/c459f94d62a0bef89f866857bc51b9105aff236b83928618315b41a26b7b/ipadic-1.0.0.tar.gz";

/// Returns the MORPHDICT1 container bytes (the region-16 payload; the digest is over
/// THESE bytes) from the gitignored `crates/pocket-ic-tests/resources/mecrab/` cache,
/// fetching the pinned source (curl + tar) when absent. FAIL-CLOSED: an unreachable
/// artifact aborts the test with fetch instructions — the mecab legs never silently
/// skip. Size note (management-verified correction): the container is the FULL
/// `container::build` output — 52,931,159 B = image sum 52,930,923 + 236 B framing
/// (header + entry table); digests/lengths pin these full bytes, not the image sum.
fn fetch_mecab_container() -> Vec<u8> {
    const IMAGES: [&str; 4] = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"];
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join("mecrab");
    if !dir.join("sys.dic").exists() {
        std::fs::create_dir_all(&dir).expect("create resources/mecrab");
        let tarball = dir.join("ipadic-1.0.0.tar.gz");
        let status = Command::new("curl")
            .args(["-sL", "-o"])
            .arg(&tarball)
            .arg(MECAB_DICT_URL)
            .status()
            .expect("spawn curl for the ipadic dictionary");
        assert!(status.success(), "curl fetch of {MECAB_DICT_URL} failed");
        let extracted = Command::new("tar")
            .args(["-xzf"])
            .arg(&tarball)
            .arg("-C")
            .arg(&dir)
            .status()
            .expect("spawn tar");
        assert!(
            extracted.success(),
            "tar extract of the ipadic tarball failed"
        );
        let dicdir = dir.join("ipadic-1.0.0").join("ipadic").join("dicdir");
        for name in IMAGES {
            std::fs::copy(dicdir.join(name), dir.join(name))
                .unwrap_or_else(|e| panic!("move {name} into place: {e}"));
        }
        let _ = std::fs::remove_file(&tarball);
        let _ = std::fs::remove_dir_all(dir.join("ipadic-1.0.0"));
    }
    let images: Vec<(String, Vec<u8>)> = IMAGES
        .iter()
        .map(|n| {
            (
                n.to_string(),
                std::fs::read(dir.join(n)).unwrap_or_else(|e| panic!("read {n}: {e}")),
            )
        })
        .collect();
    morph_dict::container::build(&images).expect("the four MeCab images fit a container")
}

/// Read-only dictionary status query on the text canister.
fn get_dict_status(env: &Env, canister: Principal) -> text_canister::DictStatus {
    let bytes = env
        .fed
        .pic
        .query_call(
            canister,
            env.fed.router,
            "admin_get_dict_status",
            Encode!(&()).expect("encode"),
        )
        .unwrap_or_else(|e| panic!("admin_get_dict_status: {e:?}"));
    Decode!(&bytes, text_canister::DictStatus).expect("decode status")
}

/// Plan 0342 todo-4 fixture leg: seeds the Provision dictionary catalog with the FRAMED
/// REAL MPD container (N independent zstd frames, level 19, adaptive slice-to-cap so each
/// frame fits the kernel relay cap) so the post-install relay (`relay_dict_catalog`, todo 3)
/// auto-finalizes every dictionary-required text canister this test provisions. MUST run
/// before the first `CREATE TEXT INDEX`; the management's size correction is load-bearing
/// here: the catalog's `raw_len`/`raw_digest` pin the FULL `container::build` output
/// (52,931,159 B = image sum + 236 B framing), not the four-image sum. Frame i = catalog
/// row i = relay call i; each row's `frame_digest` is verified at upload time. Returns the
/// (frames, raw) pair for the manual framed-mode legs to reuse without re-reading.
/// The (raw, frames) pair MUST be computed BEFORE the PocketIC server boots (the zstd-19
/// framing takes ~85 s, longer than the server idle TTL) and passed in here.
fn seed_dictionary_catalog(env: &Env, raw: &[u8], frames: &[Vec<u8>]) {
    seed_dictionary_catalog_for(env, "ipadic", "2.7.0", raw, frames);
}

/// Plan 0341 todo 3: key-parameterized catalog seeding — the korean leg pins the
/// mecab-ko-dic 2.1.1-20180720 entry (the provision-side
/// `dict_catalog_key_for_analyzer(3)` mapping) while every older leg keeps the
/// ipadic entry through the wrapper above (zero behavior change there).
fn seed_dictionary_catalog_for(
    env: &Env,
    kind: &str,
    version: &str,
    raw: &[u8],
    frames: &[Vec<u8>],
) {
    let key = gleaph_provision::types::DictCatalogKey {
        kind: kind.to_owned(),
        version: version.to_owned(),
    };
    for (chunk_index, frame) in frames.iter().enumerate() {
        let bytes = env
            .fed
            .pic
            .update_call(
                env.provision,
                env.fed.admin,
                "admin_upload_dict_catalog_chunk",
                Encode!(&gleaph_provision::types::DictCatalogUploadChunkArgs {
                    key: key.clone(),
                    chunk_index: chunk_index as u32,
                    frame_digest: xxhash_rust::xxh3::xxh3_128(frame),
                    bytes: frame.clone(),
                })
                .expect("encode catalog chunk"),
            )
            .unwrap_or_else(|e| panic!("admin_upload_dict_catalog_chunk: {e:?}"));
        let status: Result<
            gleaph_provision::types::DictCatalogStatus,
            gleaph_provision::types::DictCatalogError,
        > = Decode!(
            &bytes,
            Result<
                gleaph_provision::types::DictCatalogStatus,
                gleaph_provision::types::DictCatalogError,
            >
        )
        .expect("decode catalog upload reply");
        status.expect("catalog frame accepted");
    }
    let bytes = env
        .fed
        .pic
        .update_call(
            env.provision,
            env.fed.admin,
            "admin_finalize_dict_catalog",
            Encode!(&gleaph_provision::types::DictCatalogFinalizeArgs {
                key: key.clone(),
                raw_digest: xxhash_rust::xxh3::xxh3_128(raw),
                raw_len: raw.len() as u64,
            })
            .expect("encode catalog finalize"),
        )
        .unwrap_or_else(|e| panic!("admin_finalize_dict_catalog: {e:?}"));
    let status: Result<
        gleaph_provision::types::DictCatalogStatus,
        gleaph_provision::types::DictCatalogError,
    > = Decode!(
        &bytes,
        Result<
            gleaph_provision::types::DictCatalogStatus,
            gleaph_provision::types::DictCatalogError,
        >
    )
    .expect("decode catalog finalize reply");
    let status = status.expect("catalog finalize accepted");
    assert_eq!(
        status.state,
        gleaph_provision::types::DictCatalogState::Finalized,
        "catalog must be Finalized before provisioning"
    );
}

/// Returns the KO-DIC container bytes (the region-16 payload for analyzer 3) from the
/// gitignored `crates/pocket-ic-tests/resources/mecab-ko-dic/` build outputs (plan 0341
/// todo 1 artifact pipeline: sys.dic + unk.dic + matrix.bin + char.bin). FAIL-CLOSED:
/// absent images abort with build instructions — the korean leg never silently skips.
/// Size pins (plan 0341 gates): FULL `container::build` output 101,411,116 B; zstd-19
/// framed total ~20.3 MB (20.0%), within the 32 MiB provision cap.
fn fetch_ko_container() -> Vec<u8> {
    const IMAGES: [&str; 4] = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"];
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join("mecab-ko-dic");
    for name in IMAGES {
        assert!(
            dir.join(name).exists(),
            "missing ko-dic image {name} under crates/pocket-ic-tests/resources/mecab-ko-dic/ — \
             build it per plan 0341 todo 1 (mecab-dict-index -f utf-8 -t utf-8 over mecab-ko-dic-2.1.1-20180720)"
        );
    }
    let images: Vec<(String, Vec<u8>)> = IMAGES
        .iter()
        .map(|n| {
            (
                n.to_string(),
                std::fs::read(dir.join(n)).unwrap_or_else(|e| panic!("read {n}: {e}")),
            )
        })
        .collect();
    morph_dict::container::build(&images).expect("the four MeCab images fit a container")
}

/// Returns the container of a dictionary morph-dict builds, from the gitignored
/// `crates/pocket-ic-tests/resources/<dir>/` images: `just <recipe>` in morph-dict, then copy
/// its `crates/morph-dict/tests/<built>/{sys.dic,unk.dic,matrix.bin,char.bin}`. FAIL-CLOSED
/// like the ko-dic leg: absent images abort with the build instructions.
fn fetch_built_container(dir: &str, recipe: &str, built: &str) -> Vec<u8> {
    const IMAGES: [&str; 4] = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"];
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources")
        .join(dir);
    let images: Vec<(String, Vec<u8>)> = IMAGES
        .iter()
        .map(|n| {
            let bytes = std::fs::read(path.join(n)).unwrap_or_else(|e| {
                panic!(
                    "missing image {n} under crates/pocket-ic-tests/resources/{dir}/ ({e}) — \
                     build it with `just {recipe}` in morph-dict and copy tests/{built}/*.{{dic,bin}}"
                )
            });
            (n.to_string(), bytes)
        })
        .collect();
    morph_dict::container::build(&images).expect("the four MeCab images fit a container")
}

/// The Thai dictionary container (`resources/thai/`, morph-dict's `just thai`).
fn fetch_thai_container() -> Vec<u8> {
    fetch_built_container("thai", "thai", "dict-thai")
}

/// The Chinese dictionary container (`resources/chinese/`, morph-dict's `just chinese`).
fn fetch_chinese_container() -> Vec<u8> {
    fetch_built_container("chinese", "chinese", "dict-zh")
}

const MECAB_INDEX_NAME: &str = "text_score_mecab_idx";
const MECAB_MIGRATION_ID: &str = "000104_text_score_mecab";
const KOREAN_INDEX_NAME: &str = "text_score_korean_idx";
const KOREAN_PROBE_INDEX_NAME: &str = "text_score_korean_unseeded_probe_idx";
const KOREAN_MIGRATION_ID: &str = "000105_text_score_korean";
const KOREAN_CATALOG_KIND: &str = "korean";
const KOREAN_CATALOG_VERSION: &str = "2.1.1-20180720";

#[test]
#[ignore = "dictionary E2E: run with scripts/text-dictionary-e2e.sh"]
fn mecab_analyzer_recalls_lemma_through_gql_and_fails_closed() {
    // Framed container FIRST: zstd-19 framing idles ~85 s, past the PocketIC server idle
    // TTL, so the bytes must exist before the server boots.
    let raw = fetch_mecab_container();
    let frames = gleaph_pocket_ic_tests::framed_container_cached(&raw, "mecab");
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };

    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    // Corpus: two inflected 走った docs and one unrelated (ids ascend with insertion).
    seed_text_vertex(&env, "毎日公園を走った。");
    seed_text_vertex(&env, "走った走った走った");
    seed_text_vertex(&env, "unrelated zebra");

    // LEG 0 — catalog seeding (plan 0342 todo 4): frame the REAL MPD container once and
    // pin it in the Provision catalog; the post-install relay then auto-finalizes the
    // dictionary on every dictionary-required text canister this test provisions.
    seed_dictionary_catalog(&env, &raw, &frames);

    // LEG 0b — gate-2 measurement (plan 0342): the framed path decodes EACH frame on its own
    // upload call (verify frame digest → ruzstd-decode THIS frame → append to region 16),
    // so the single-call decompression spike is gone. The relayed canister is born
    // Finalized, so the per-call cost is measured on a bare id-2 canister (installed
    // directly, no relay) driven through the framed path manually — the exact code path the
    // relay invokes. The MAX per-frame upload call's cycle delta is the gate-2 number, and
    // the finalize (one-pass region-16 hash under 案A) is recorded separately.
    let bare = env.fed.pic.create_canister();
    env.fed.pic.add_cycles(bare, 50_000_000_000_000);
    env.fed.pic.install_canister(
        bare,
        text_wasm(),
        Encode!(&text_canister::TextCanisterInitArgs {
            controller: Some(env.fed.router),
            analyzer_id: Some(text_canister::ANALYZER_MECAB),
            dict_relay_caller: None,
            // Plan 0343: the bare id-2 budget leg pins kinds=[Japanese] explicitly
            // (dict_required(2, [Japanese]) is the only true pair for id 2).
            kinds: vec![gleaph_graph_kernel::provisioning::dictionary::DictKind::Japanese,],
            positions: Default::default(),
            language: Default::default(),
            stop_words: Default::default(),
            document_limit: Default::default(),
        })
        .expect("encode bare init"),
        None,
    );
    use gleaph_graph_kernel::provisioning::dictionary::{
        CompressedDictFinalize, CompressedDictUpload,
    };
    let raw_len = raw.len() as u64;
    let stable_before = env.fed.pic.get_stable_memory(bare).len();
    let mut max_frame_cycles = 0u128;
    let mut first_frame_cycles = 0u128;
    for (i, frame) in frames.iter().enumerate() {
        let cycles_before = env.fed.pic.cycle_balance(bare);
        let bytes = env
            .fed
            .pic
            .update_call(
                bare,
                env.fed.router,
                "admin_upload_dict_chunk",
                Encode!(
                    &frame.clone(),
                    &Some(CompressedDictUpload {
                        frame_digest: xxhash_rust::xxh3::xxh3_128(frame),
                        raw_len,
                    })
                )
                .expect("encode framed chunk"),
            )
            .unwrap_or_else(|e| panic!("admin_upload_dict_chunk: {e:?}"));
        let total: u64 = Decode!(&bytes, Result<u64, String>)
            .expect("decode upload reply")
            .expect("framed chunk ok");
        assert!(total > 0, "framed decode appends raw bytes");
        let call_cycles = cycles_before.saturating_sub(env.fed.pic.cycle_balance(bare));
        if i == 0 {
            first_frame_cycles = call_cycles;
        }
        max_frame_cycles = max_frame_cycles.max(call_cycles);
    }
    let raw_digest = xxhash_rust::xxh3::xxh3_128(&raw);
    let cycles_before_finalize = env.fed.pic.cycle_balance(bare);
    let bytes = env
        .fed
        .pic
        .update_call(
            bare,
            env.fed.router,
            "admin_finalize_dict_upload",
            Encode!(
                &raw_digest,
                &Some(CompressedDictFinalize {
                    raw_digest,
                    raw_len,
                })
            )
            .expect("encode framed finalize"),
        )
        .unwrap_or_else(|e| panic!("admin_finalize_dict_upload: {e:?}"));
    let finalized: text_canister::DictStatus =
        Decode!(&bytes, Result<text_canister::DictStatus, String>)
            .expect("decode finalize reply")
            .expect("framed finalize ok");
    let finalize_cycles = cycles_before_finalize.saturating_sub(env.fed.pic.cycle_balance(bare));
    println!(
        "plan-0342 gate-2 (案A): first-frame upload call cycles {first_frame_cycles}; max per-frame upload call cycles {max_frame_cycles}; finalize (one-pass region-16 hash + validation + pin) cycles {finalize_cycles}"
    );
    assert_eq!(finalized.state, text_canister::DictState::Finalized);
    // Gate 2: each per-frame decode call must fit ONE update message (~10B instructions).
    assert!(
        max_frame_cycles < 10_000_000_000,
        "a per-frame decode call took {max_frame_cycles} cycles — exceeds the update-message budget"
    );
    // Stable-write volume (plan 0342 gate): the framed path writes ONLY the raw container to
    // region 16 (no compressed staging — region 17 is gone). Stable memory is bucketed
    // (MemoryManager grows in 128-page = 8 MiB buckets, one bucket minimum per touched
    // memory), so the absolute size (~176 MB) is bucket overhead, not data. The regression
    // signal is the DELTA across the upload: raw bytes + at most one trailing partial
    // bucket. A resurrected 10.9 MB compressed staging copy would cost ~2 extra buckets
    // and fail this bound.
    let stable_bytes = env.fed.pic.get_stable_memory(bare).len();
    println!(
        "plan-0342 stable-write volume: bare id-2 canister stable memory after framed dictionary upload = {stable_bytes} B ({:.1} MB; raw container {:.1} MB + non-dict regions)",
        stable_bytes as f64 / (1024.0 * 1024.0),
        raw.len() as f64 / (1024.0 * 1024.0),
    );
    assert!(
        stable_bytes.saturating_sub(stable_before) < raw.len() + 8 * 1024 * 1024,
        "stable-memory delta exceeds raw + one bucket — compressed staging may have been resurrected"
    );

    // LEG 1 — GQL-surface admission with the ANALYZER clause: the provisioned canister
    // pins analyzer 2 (install-arg flow through Provision).
    let statement = format!(
        "CREATE TEXT INDEX {MECAB_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER japanese WITH DICTIONARY japanese"
    );
    gql_mutate_as_admin(&env.fed, &statement, "mecab-ddl");
    let info = {
        let bytes = env
            .fed
            .pic
            .query_call(
                env.fed.router,
                env.fed.admin,
                "get_text_index",
                Encode!(&GRAPH_NAME.to_string(), &MECAB_INDEX_NAME).expect("encode"),
            )
            .unwrap_or_else(|e| panic!("get_text_index on router: {e:?}"));
        Decode!(&bytes, Result<TextIndexInfo, RouterError>)
            .expect("decode get_text_index")
            .expect("definition exists")
    };
    assert_eq!(
        info.analyzer_id, 2,
        "the ANALYZER japanese clause pins id 2"
    );
    let canister = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(canister, 50_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);

    // LEG 2 — fail-closed admission: an unknown analyzer name never reaches a durable
    // or remote effect.
    let nonsense = format!(
        "CREATE TEXT INDEX nonsense_analyzer_idx FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER nonsense"
    );
    let err = gleaph_pocket_ic_tests::gql_mutate_as_admin_expect_err(
        &env.fed,
        &nonsense,
        "mecab-ddl-nonsense",
    );
    assert!(
        err.to_string().contains("unknown ANALYZER name `nonsense`"),
        "unexpected admission error: {err}"
    );

    // LEG 3 — the post-install RELAY (plan 0342 todo 3): provisioning a
    // dictionary-required analyzer auto-relayed the catalog's frames (one frame per call,
    // each decoded immediately) and finalized it — no manual dictionary steps. Assert the
    // full observable end state.
    let status = get_dict_status(&env, canister);
    assert_eq!(
        status.state,
        text_canister::DictState::Finalized,
        "the relay must finalize the dictionary during provisioning"
    );
    let dict = fetch_mecab_container();
    let digest = xxhash_rust::xxh3::xxh3_128(&dict);
    assert_eq!(
        status.digest,
        Some(digest),
        "relay pins the raw container digest"
    );
    assert_eq!(
        status.len,
        dict.len() as u64,
        "raw length matches the container"
    );
    // The relay caller (Provision) is authorized on the relay endpoints; a THIRD
    // principal is not (plan 0335 §5-2 guard scoping — exercised through the real wasm
    // guard, whose Err surfaces as a PocketIC CanisterReject).
    let outsider = Principal::from_slice(&[0x3D; 29]);
    let err = env
        .fed
        .pic
        .update_call(
            canister,
            outsider,
            "admin_finalize_dict_upload",
            Encode!(&digest, &None::<CompressedDictFinalize>).expect("encode"),
        )
        .expect_err("a third principal must not finalize the dictionary");
    assert!(
        err.reject_message
            .contains("is neither the text index controller"),
        "unexpected guard reject: {}",
        err.reject_message
    );

    // LEG 4 — post_upgrade rebind on the relayed canister (the plan 0342 invariant: the
    // framed path must NOT touch open/upgrade). The dictionary is already Finalized,
    // so this upgrade exercises the 0334 rebind: structural validation + resident memcpy,
    // NO decode. The install-overhead BASELINE is measured IN THIS RUN on a bare id-1
    // canister (same wasm, no dictionary → the open path skips the rebind), so the delta
    // isolates the rebind work under identical PocketIC conditions.
    let empty = Encode!(&()).expect("encode empty upgrade arg");
    let bare_id1 = env.fed.pic.create_canister();
    env.fed.pic.add_cycles(bare_id1, 50_000_000_000_000);
    env.fed
        .pic
        .set_controllers(bare_id1, None, vec![env.fed.admin, Principal::anonymous()])
        .expect("set bare controllers");
    env.fed.pic.install_canister(
        bare_id1,
        text_wasm(),
        Encode!(&text_canister::TextCanisterInitArgs {
            controller: Some(env.fed.admin),
            analyzer_id: Some(text_canister::ANALYZER_UNICODE_BIGRAM),
            dict_relay_caller: None,
            // Plan 0343: dict-less bigram baseline.
            kinds: Vec::new(),
            positions: Default::default(),
            language: Default::default(),
            stop_words: Default::default(),
            document_limit: Default::default(),
        })
        .expect("encode bare id-1 init"),
        None,
    );
    let cycles_before_baseline = env.fed.pic.cycle_balance(bare_id1);
    env.fed
        .pic
        .upgrade_canister(bare_id1, text_wasm(), empty.clone(), Some(env.fed.admin))
        .expect("dict-absent upgrade (install-overhead baseline leg)");
    let install_overhead =
        cycles_before_baseline.saturating_sub(env.fed.pic.cycle_balance(bare_id1));
    println!("plan-0335 upgrade install overhead (bare id-1, dict absent): {install_overhead}");
    let cycles_before_upgrade = env.fed.pic.cycle_balance(canister);
    env.fed
        .pic
        .upgrade_canister(canister, text_wasm(), empty, Some(env.fed.admin))
        .expect("in-place upgrade of the relayed text canister (rebind leg)");
    let rebind_cycles = cycles_before_upgrade.saturating_sub(env.fed.pic.cycle_balance(canister));
    let rebind_delta = rebind_cycles.saturating_sub(install_overhead);
    println!(
        "plan-0335 post_upgrade over relayed dictionary: {rebind_cycles} total; rebind DELTA vs same-run install overhead: {rebind_delta}"
    );
    // Same bound as the 0334 gate: page-charge dominated, orders below the decode era.
    assert!(
        rebind_delta < 500_000_000,
        "post_upgrade rebind delta {rebind_delta} cycles — expected ~10-100M (page-charge dominated), not the decode-era baseline (total {rebind_cycles})"
    );

    // LEG 6 — the SAME registration that held before finalize now replays idempotently:
    // drive the migration (statement carries the matching ANALYZER clause) to Ready.
    let args = migration_args(
        MECAB_MIGRATION_ID,
        &format!(
            "CREATE TEXT INDEX {MECAB_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER japanese WITH DICTIONARY japanese"
        ),
    );
    drive_to_ready_for(&env, &args, MECAB_INDEX_NAME);
    assert_eq!(
        get_text_index_named(&env, MECAB_INDEX_NAME).status,
        TextIndexStatusView::Ready
    );
    flush_until_done_for(&env, MECAB_INDEX_NAME);

    // LEG 7 — RECALL through GQL: doc 走った ranks under query 走る (lemma shares the
    // unit), the unrelated doc is absent, deterministic order, alias ride-along intact.
    let result = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("走る", 10));
    assert_eq!(result.row_count, 2, "both 走った docs recall under 走る");
    let rows = scored_rows(&result);
    assert!(rows[0].1 >= rows[1].1, "scores arrive descending");
    assert!(rows.iter().all(|(_, score)| *score > 0.0));
    let replay = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("走る", 10));
    assert_eq!(scored_rows(&replay), rows, "recall must be deterministic");

    // The unrelated doc stays out of the candidate set under a discriminating term.
    let zebra = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("zebra", 10));
    assert_eq!(zebra.row_count, 1, "zebra still matches its own doc");
}

/// Plan 0341 todo 3 — ko-dic relay E2E leg. Flow: hoisted ko container + level-19
/// adaptive framing BEFORE bootstrap (idle-TTL rule) → provision-wired federation →
/// corpus → analyzer-3 DDL against an UNSEEDED korean catalog fails closed with no
/// definition row → seed the korean catalog entry via FRAMED ingress → redefined
/// budget gate on the 101.4 MB container (bare id-3 canister: MAX per-frame upload
/// cycles + finalize one-pass hash cycles) → `ANALYZER korean` DDL → relay
/// auto-supplies ko-dic (ZERO manual dict steps) → Ready → backfill → GQL recall
/// (학교 → both docs, 공부 → one doc, zebra discriminates) → re-provision
/// idempotence → relay/resident/stable-$ figures.
#[test]
#[ignore = "dictionary E2E: run with scripts/text-dictionary-e2e.sh"]
fn korean_analyzer_recalls_through_gql_via_relay() {
    // Hoist FIRST: the ko container is 101.4 MB raw (~20.3 MB framed); zstd-19 framing
    // idles minutes, far past the PocketIC server idle TTL, so the bytes must exist
    // before the server boots.
    let raw = fetch_ko_container();
    let frames = gleaph_pocket_ic_tests::framed_container_cached(&raw, "korean");
    let framed_total: usize = frames.iter().map(Vec::len).sum();
    println!(
        "plan-0341 ko-dic container: raw {} B ({:.1} MB) -> zstd-19 {} frames, {} B total ({:.1}%)",
        raw.len(),
        raw.len() as f64 / (1024.0 * 1024.0),
        frames.len(),
        framed_total,
        100.0 * framed_total as f64 / raw.len() as f64,
    );
    assert!(
        framed_total < 32 * 1024 * 1024,
        "framed ko-dic {framed_total} B must fit the 32 MiB provision cap"
    );
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    // Corpus: two 학교 docs and one unrelated (ids ascend with insertion).
    seed_text_vertex(&env, "학교에서 공부했다");
    seed_text_vertex(&env, "친구와 학교에 갔다");
    seed_text_vertex(&env, "unrelated zebra");

    // LEG F — fail-closed: analyzer-3 DDL with the korean catalog UNSEEDED must fail
    // (the relay has no Finalized entry to stream) and leave NO definition row. The
    // probe name is distinct so the failed job can never collide with the real index.
    let probe_statement = format!(
        "CREATE TEXT INDEX {KOREAN_PROBE_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER korean WITH DICTIONARY korean"
    );
    let probe_err = gleaph_pocket_ic_tests::gql_mutate_as_admin_expect_err(
        &env.fed,
        &probe_statement,
        "korean-ddl-unseeded",
    );
    assert!(
        !probe_err.to_string().is_empty(),
        "unseeded korean provisioning must surface an error"
    );
    let probe_lookup = env
        .fed
        .pic
        .query_call(
            env.fed.router,
            env.fed.admin,
            "get_text_index",
            Encode!(
                &GRAPH_NAME.to_string(),
                &KOREAN_PROBE_INDEX_NAME.to_string()
            )
            .expect("encode"),
        )
        .unwrap_or_else(|e| panic!("get_text_index call: {e:?}"));
    let probe_info: Result<TextIndexInfo, RouterError> =
        Decode!(&probe_lookup, Result<TextIndexInfo, RouterError>).expect("decode get_text_index");
    assert!(
        probe_info.is_err(),
        "failed unseeded provisioning must leave no definition row"
    );

    // LEG 0 — seed the KOREAN catalog entry via FRAMED ingress (frame i = row i +
    // frame_digest, verified per upload; raw_digest + raw_len pinned at finalize).
    seed_dictionary_catalog_for(
        &env,
        KOREAN_CATALOG_KIND,
        KOREAN_CATALOG_VERSION,
        &raw,
        &frames,
    );
    let raw_digest = xxhash_rust::xxh3::xxh3_128(&raw);

    // LEG 0b — capacity measurement. It uploads the full framed container a second
    // time; keep it out of the functional PR run and execute it with
    // `TEXT_DICT_BUDGET=1 cargo test ...` (nightly/capacity lane).
    if std::env::var_os("TEXT_DICT_BUDGET").is_some() {
        // LEG 0b — REDEFINED budget gate (post-0342 amendment: NOT the old single-finalize
        // gate): MAX per-frame upload cycles + finalize one-pass hash cycles on the
        // 101.4 MB container, measured on a bare id-3 canister through the exact framed
        // path the relay invokes. Surface bounds: any frame >~10B or hash >~5B fails.
        let bare = env.fed.pic.create_canister();
        env.fed.pic.add_cycles(bare, 50_000_000_000_000);
        env.fed.pic.install_canister(
            bare,
            text_wasm(),
            Encode!(&text_canister::TextCanisterInitArgs {
                controller: Some(env.fed.router),
                analyzer_id: Some(text_canister::ANALYZER_KOREAN),
                dict_relay_caller: None,
                // Plan 0343: the bare id-3 budget leg pins kinds=[Korean] explicitly
                // (dict_required(3, [Korean]) is the only true pair for id 3).
                kinds: vec![gleaph_graph_kernel::provisioning::dictionary::DictKind::Korean,],
                positions: Default::default(),
                language: Default::default(),
                stop_words: Default::default(),
                document_limit: Default::default(),
            })
            .expect("encode bare id-3 init"),
            None,
        );
        use gleaph_graph_kernel::provisioning::dictionary::{
            CompressedDictFinalize, CompressedDictUpload,
        };
        let raw_len = raw.len() as u64;
        let stable_before = env.fed.pic.get_stable_memory(bare).len();
        let mut max_frame_cycles = 0u128;
        let mut first_frame_cycles = 0u128;
        for (i, frame) in frames.iter().enumerate() {
            let cycles_before = env.fed.pic.cycle_balance(bare);
            let bytes = env
                .fed
                .pic
                .update_call(
                    bare,
                    env.fed.router,
                    "admin_upload_dict_chunk",
                    Encode!(
                        &frame.clone(),
                        &Some(CompressedDictUpload {
                            frame_digest: xxhash_rust::xxh3::xxh3_128(frame),
                            raw_len,
                        })
                    )
                    .expect("encode framed chunk"),
                )
                .unwrap_or_else(|e| panic!("admin_upload_dict_chunk: {e:?}"));
            let total: u64 = Decode!(&bytes, Result<u64, String>)
                .expect("decode upload reply")
                .expect("framed chunk ok");
            assert!(total > 0, "framed decode appends raw bytes");
            let call_cycles = cycles_before.saturating_sub(env.fed.pic.cycle_balance(bare));
            if i == 0 {
                first_frame_cycles = call_cycles;
            }
            max_frame_cycles = max_frame_cycles.max(call_cycles);
        }
        let cycles_before_finalize = env.fed.pic.cycle_balance(bare);
        let bytes = env
            .fed
            .pic
            .update_call(
                bare,
                env.fed.router,
                "admin_finalize_dict_upload",
                Encode!(
                    &raw_digest,
                    &Some(CompressedDictFinalize {
                        raw_digest,
                        raw_len,
                    })
                )
                .expect("encode framed finalize"),
            )
            .unwrap_or_else(|e| panic!("admin_finalize_dict_upload: {e:?}"));
        let finalized: text_canister::DictStatus =
            Decode!(&bytes, Result<text_canister::DictStatus, String>)
                .expect("decode finalize reply")
                .expect("framed finalize ok");
        let finalize_cycles =
            cycles_before_finalize.saturating_sub(env.fed.pic.cycle_balance(bare));
        println!(
            "plan-0341 budget gate (101.4 MB ko-dic): first-frame upload call cycles {first_frame_cycles}; max per-frame upload call cycles {max_frame_cycles}; finalize (one-pass region-16 hash + validation + pin) cycles {finalize_cycles}"
        );
        assert_eq!(finalized.state, text_canister::DictState::Finalized);
        assert!(
            max_frame_cycles < 10_000_000_000,
            "a ko-dic per-frame decode call took {max_frame_cycles} cycles — exceeds the ~10B surface bound"
        );
        assert!(
            finalize_cycles < 5_000_000_000,
            "the ko-dic one-pass finalize hash took {finalize_cycles} cycles — exceeds the ~5B surface bound"
        );
        // Stable-write volume (0342 discipline): ONLY the raw container lands in region 16.
        let stable_bytes = env.fed.pic.get_stable_memory(bare).len();
        println!(
            "plan-0341 stable-write volume: bare id-3 stable memory after framed ko-dic upload = {stable_bytes} B ({:.1} MB; raw {:.1} MB)",
            stable_bytes as f64 / (1024.0 * 1024.0),
            raw.len() as f64 / (1024.0 * 1024.0),
        );
        assert!(
            stable_bytes.saturating_sub(stable_before) < raw.len() + 8 * 1024 * 1024,
            "stable-memory delta exceeds raw + one bucket — compressed staging may have been resurrected"
        );
    }

    // LEG 1 — GQL-surface admission with `ANALYZER korean`: the provisioned canister
    // pins analyzer 3, and the post-install relay streams the KOREAN catalog entry's
    // frames and finalizes — ZERO manual dictionary steps on this canister (no
    // admin_upload_dict_chunk call below touches it before the assertions).
    let statement = format!(
        "CREATE TEXT INDEX {KOREAN_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER korean WITH DICTIONARY korean"
    );
    let provision_cycles_before = env.fed.pic.cycle_balance(env.provision);
    gql_mutate_as_admin(&env.fed, &statement, "korean-ddl");
    let relay_cycles =
        provision_cycles_before.saturating_sub(env.fed.pic.cycle_balance(env.provision));
    println!("plan-0341 relay cost (provision-side cycle delta across korean DDL): {relay_cycles}");
    let info = {
        let bytes = env
            .fed
            .pic
            .query_call(
                env.fed.router,
                env.fed.admin,
                "get_text_index",
                Encode!(&GRAPH_NAME.to_string(), &KOREAN_INDEX_NAME.to_string()).expect("encode"),
            )
            .unwrap_or_else(|e| panic!("get_text_index on router: {e:?}"));
        Decode!(&bytes, Result<TextIndexInfo, RouterError>)
            .expect("decode get_text_index")
            .expect("definition exists")
    };
    assert_eq!(info.analyzer_id, 3, "the ANALYZER korean clause pins id 3");
    let canister = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(canister, 50_000_000_000_000);
    let status = get_dict_status(&env, canister);
    assert_eq!(
        status.state,
        text_canister::DictState::Finalized,
        "the relay must finalize the ko-dic dictionary during provisioning"
    );
    assert_eq!(
        status.digest,
        Some(raw_digest),
        "relay pins the ko-dic raw digest"
    );
    assert_eq!(
        status.len,
        raw.len() as u64,
        "raw length matches the ko-dic container"
    );

    // LEG 2 — drive the migration lane to Ready, flush, then RECALL through GQL:
    // query 학교 recalls both 학교 docs (조사 stripped at index AND query time),
    // query 공부 recalls only the 공부했다 doc, query 가서 recalls only the 갔다 doc (both
    // stem to 가), zebra stays discriminating, and the replay is deterministic.
    let args = migration_args(
        KOREAN_MIGRATION_ID,
        &format!(
            "CREATE TEXT INDEX {KOREAN_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER korean WITH DICTIONARY korean"
        ),
    );
    drive_to_ready_for(&env, &args, KOREAN_INDEX_NAME);
    assert_eq!(
        get_text_index_named(&env, KOREAN_INDEX_NAME).status,
        TextIndexStatusView::Ready
    );
    flush_until_done_for(&env, KOREAN_INDEX_NAME);
    let hakgyo = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("학교", 10));
    assert_eq!(hakgyo.row_count, 2, "both 학교 docs recall under 학교");
    let hakgyo_rows = scored_rows(&hakgyo);
    assert!(
        hakgyo_rows[0].1 >= hakgyo_rows[1].1,
        "scores arrive descending"
    );
    assert!(hakgyo_rows.iter().all(|(_, score)| *score > 0.0));
    let replay = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("학교", 10));
    assert_eq!(
        scored_rows(&replay),
        hakgyo_rows,
        "recall must be deterministic"
    );
    let gongbu = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("공부", 10));
    assert_eq!(
        gongbu.row_count, 1,
        "only the 공부했다 doc recalls under 공부"
    );
    let gaseo = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("가서", 10));
    assert_eq!(
        gaseo.row_count, 1,
        "only the 갔다 doc recalls under 가서: an inflected entry indexes its stem"
    );
    let zebra = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("zebra", 10));
    assert_eq!(zebra.row_count, 1, "zebra still matches its own doc");

    // LEG 3 — re-provision idempotence: the SAME registration replays without
    // re-appending the dictionary (relay short-circuit: Finalized + matching digest).
    gql_mutate_as_admin(&env.fed, &statement, "korean-ddl-replay");
    let replayed = get_text_index_named(&env, KOREAN_INDEX_NAME);
    assert_eq!(replayed.canister, Some(canister), "same canister id");
    assert_eq!(replayed.status, TextIndexStatusView::Ready);
    let status_after = get_dict_status(&env, canister);
    assert_eq!(status_after.state, text_canister::DictState::Finalized);
    assert_eq!(status_after.digest, Some(raw_digest));
    let catalog_bytes = env
        .fed
        .pic
        .query_call(
            env.provision,
            env.fed.admin,
            "admin_get_dict_catalog_status",
            Encode!(&gleaph_provision::types::DictCatalogKey {
                kind: KOREAN_CATALOG_KIND.to_owned(),
                version: KOREAN_CATALOG_VERSION.to_owned(),
            })
            .expect("encode"),
        )
        .unwrap_or_else(|e| panic!("admin_get_dict_catalog_status: {e:?}"));
    let catalog: Option<gleaph_provision::types::DictCatalogStatus> = Decode!(
        &catalog_bytes,
        Option<gleaph_provision::types::DictCatalogStatus>
    )
    .expect("decode catalog status");
    assert_eq!(
        catalog.expect("seeded korean entry").state,
        gleaph_provision::types::DictCatalogState::Finalized
    );

    // LEG 4 — figures: relay cycles (LEG 1), on-canister stable footprint, and the
    // stable-memory $/month at the design-doc rate ($0.058/month per 52,931,159 B).
    let memory_size = env
        .fed
        .pic
        .canister_status(canister, Some(env.fed.admin))
        .expect("relayed canister status")
        .memory_size;
    let monthly_usd = raw.len() as f64 * 0.058 / 52_931_159.0;
    println!(
        "plan-0341 figures: relay provision-side cycles {relay_cycles}; relayed analyzer-3 canister memory_size {memory_size} B; ko-dic stable $/month ~${monthly_usd:.3} (native resident set ~64.3 MB, feature region lazy)"
    );
}

#[test]
#[ignore = "dictionary E2E: run with scripts/text-dictionary-e2e.sh"]
fn mecab_counter_leg_explicit_bigram_pin_does_not_recall_lemma() {
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    seed_text_vertex(&env, "毎日公園を走った。");

    // Declare via the GQL DDL surface with the explicit bigram pin (plan 0332 re-pin:
    // the ABSENT clause now defaults to the multilingual composite, so this counter-leg
    // pins `ANALYZER unicode_bigram` to keep testing the id-1 pipeline's no-lemma
    // behavior byte-unchanged).
    let info = create_text_index_definition(&env);
    env.fed.pic.add_cycles(
        info.canister.expect("provisioned canister attached"),
        20_000_000_000_000,
    );
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);

    // Explicit bigram pin (matches the definition; the id-1 pipeline is unchanged).
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    let args = migration_args(MIGRATION_ID, &statement);
    drive_to_ready(&env, &args);
    assert_eq!(get_text_index(&env).status, TextIndexStatusView::Ready);
    flush_until_done(&env);

    // Query 走る does NOT match the 走った doc under bigrams ([走っ, った] vs [走る]).
    let result = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("走る", 10));
    assert_eq!(result.row_count, 0, "bigram counter-leg: no lemma recall");
    // …while its own surface bigrams match (sanity that the corpus IS indexed).
    let own = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("走っ", 10));
    assert_eq!(own.row_count, 1, "bigram index matches its own unit");
}

// -- Plan 0332: the multilingual composite (ANALYZER_ID=0) is the DEFAULT -------------------

const COMPOSITE_MIGRATION_ID: &str = "000105_text_score_composite";

/// One composite index, four languages: the plan 0332 default-promotion leg. The
/// definition is declared with the ABSENT `ANALYZER` clause (the bare admin
/// endpoint) — proving end-to-end that the default resolves to the multilingual
/// composite (id 0) — then the same MPD container as id 2 finalizes into region 16
/// and the multilingual recall matrix recalls through GQL:
/// - Japanese 走った doc ⇄ 走る query (the mecab layer over {kanji∪kana} runs),
/// - Korean 학교에서 doc ⇄ 학교 query (the 조사 strip layer),
/// - English running doc ⇄ run query (the Porter layer),
/// - Chinese 数据库 doc ⇄ 数据 query (the pure-Han bigram fallback).
///
/// The dict-not-finalized hold applies to the id-0 index exactly like id 2 (the
/// `DICT_REQUIRED` gate is shared).
#[test]
#[ignore = "dictionary E2E: run with scripts/text-dictionary-e2e.sh"]
fn multilingual_composite_default_recalls_across_languages() {
    // Framed container FIRST (see mecab leg): zstd-19 framing outlasts the server idle TTL.
    let raw = fetch_mecab_container();
    let frames = gleaph_pocket_ic_tests::framed_container_cached(&raw, "mecab_multilingual");
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    // One doc per language layer (insertion order ascends the docids).
    seed_text_vertex(&env, "毎日公園を走った。");
    seed_text_vertex(&env, "학교에서 공부했다");
    seed_text_vertex(&env, "I was running fast yesterday");
    seed_text_vertex(&env, "知识图谱数据库应用");
    seed_text_vertex(&env, "unrelated zebra");
    // Mixed-language doc for LEG 6: all four layers in ONE document, with terms
    // chosen to NOT overlap the single-language docs' query units above
    // (ねこ/walking/책에서/图书 vs 走る/학교/run/数据).
    seed_text_vertex(&env, "ねこが walking 중 책과 图书");

    // LEG 0 — catalog seeding (plan 0335 todo 4): the relay (todo 3) then auto-finalizes
    // the id-0 canister's dictionary during provisioning.
    seed_dictionary_catalog(&env, &raw, &frames);

    // LEG 1 — plan 0343 single-kind composite: the GQL DDL surface with
    // `ANALYZER multilingual WITH DICTIONARY japanese` resolves to (0, [Japanese])
    // (id 0 takes any subset of {Japanese, Korean}; the multi-kind composite awaits
    // the undecided multi-container layout). The bare-endpoint dict-less default is
    // pinned by the text_index_provisioning E2E instead.
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER multilingual WITH DICTIONARY japanese"
    );
    gql_mutate_as_admin(&env.fed, &statement, "composite-ddl");
    let info = get_text_index_named(&env, INDEX_NAME);
    assert_eq!(
        info.analyzer_id, 0,
        "the ANALYZER multilingual clause pins id 0"
    );
    let canister = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(canister, 50_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);

    // LEG 2 — the post-install RELAY covers the selected kind: the provisioned
    // canister's dictionary is already relay-Finalized (ipadic), and the backfill
    // registration proceeds with no hold. Korean recall in LEG 5/6 runs the legacy
    // strip path (as in the 0332 era); ko-dic lemma quality is pinned by the
    // dedicated korean leg instead.
    let status = get_dict_status(&env, canister);
    assert_eq!(status.state, text_canister::DictState::Finalized);
    let dict = fetch_mecab_container();
    let digest = xxhash_rust::xxh3::xxh3_128(&dict);
    assert_eq!(status.digest, Some(digest));
    assert_eq!(status.len, dict.len() as u64);

    // LEG 4 — the migration statement carries the SAME (analyzer, kinds) selection
    // (the kinds-match gate compares statement kinds against the pinned row).
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER multilingual WITH DICTIONARY japanese"
    );
    let args = migration_args(COMPOSITE_MIGRATION_ID, &statement);
    drive_to_ready_for(&env, &args, INDEX_NAME);
    assert_eq!(
        get_text_index_named(&env, INDEX_NAME).status,
        TextIndexStatusView::Ready
    );
    flush_until_done_for(&env, INDEX_NAME);

    // LEG 5 — the multilingual recall matrix through GQL, all on ONE index.
    // Japanese: 走った doc recalls under the lemma 走る.
    let jp = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("走る", 10));
    let jp_rows = scored_rows(&jp);
    assert_eq!(
        jp.row_count, 1,
        "mecab layer: 走った doc recalls under 走る"
    );
    assert!(jp_rows[0].1 > 0.0, "the hit carries a positive score");
    // Korean: 학교에서 doc recalls under the stem 학교 (조사 strip).
    let kr = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("학교", 10));
    assert_eq!(
        kr.row_count, 1,
        "조사 layer: 학교에서 doc recalls under 학교"
    );
    // English: running doc recalls under running (no index language, so no stem).
    let en = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("running", 10));
    assert_eq!(
        en.row_count, 1,
        "word layer: running doc recalls under running"
    );
    // Chinese: 数据库 doc recalls under the bigram 数据.
    let zh = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("数据", 10));
    assert_eq!(
        zh.row_count, 1,
        "bigram fallback: 数据库 doc recalls under 数据"
    );
    // The unrelated doc stays out of every candidate set.
    let zebra = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("zebra", 10));
    assert_eq!(zebra.row_count, 1, "zebra still matches its own doc");
    // Cross-language precision: the English query does not surface the Japanese doc.
    let cross = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("running", 10));
    assert_ne!(
        cross.row_count, 2,
        "an English word must not leak into the Japanese doc's candidate set"
    );

    // LEG 6 — a MIXED-language query against the MIXED-language doc: every layer
    // dispatches inside ONE query string and all four units hit the same doc.
    // ねこ → mecab layer, walking → word, 책 (from 책과) → Hangul layer, 图书 → Han bigram.
    let mixed = gql_query_with_params_as_admin(
        &env.fed,
        QUERY,
        scored_query_params("ねこ walking 책 图书", 10),
    );
    assert_eq!(
        mixed.row_count, 1,
        "the mixed query must recall exactly the mixed-language doc"
    );
    assert!(
        scored_rows(&mixed)[0].1 > 0.0,
        "the mixed-language hit carries a positive score"
    );

    // Determinism: an identical re-run returns the identical order.
    let replay = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("走る", 10));
    assert_eq!(
        scored_rows(&replay),
        jp_rows,
        "recall must be deterministic"
    );
}

// -- Thai dictionary: the composite with `WITH DICTIONARY thai` -----------------------------

const THAI_INDEX_NAME: &str = "text_score_thai_idx";
const THAI_MIGRATION_ID: &str = "000107_text_score_thai";

/// The composite with the Thai dictionary: the catalog relay supplies the dictionary, and a
/// Thai query matches whole words. เรียน (study) recalls the doc that says it and not the
/// one holding โรงเรียน (school), which grapheme bigrams would also match.
#[test]
#[ignore = "dictionary E2E: run with scripts/text-dictionary-e2e.sh"]
fn thai_dictionary_recalls_words_through_gql_via_relay() {
    // Framed container FIRST (see the mecab leg): framing outlasts the server idle TTL.
    let raw = fetch_thai_container();
    let frames = gleaph_pocket_ic_tests::framed_container_cached(&raw, "thai");
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    seed_text_vertex(&env, "ไปโรงเรียนทุกวัน");
    seed_text_vertex(&env, "ฉันเรียนภาษาไทย");
    seed_text_vertex(&env, "unrelated zebra");
    seed_dictionary_catalog_for(&env, "thai", "pythainlp-5.4.0", &raw, &frames);

    let statement = format!(
        "CREATE TEXT INDEX {THAI_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER multilingual WITH DICTIONARY thai"
    );
    gql_mutate_as_admin(&env.fed, &statement, "thai-ddl");
    let info = get_text_index_named(&env, THAI_INDEX_NAME);
    assert_eq!(info.analyzer_id, 0, "Thai rides the composite");
    let canister = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(canister, 50_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    let status = get_dict_status(&env, canister);
    assert_eq!(status.state, text_canister::DictState::Finalized);
    assert_eq!(status.digest, Some(xxhash_rust::xxh3::xxh3_128(&raw)));

    let args = migration_args(THAI_MIGRATION_ID, &statement);
    drive_to_ready_for(&env, &args, THAI_INDEX_NAME);
    flush_until_done_for(&env, THAI_INDEX_NAME);

    let school =
        gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("โรงเรียน", 10));
    assert_eq!(school.row_count, 1, "โรงเรียน is one word of the first doc");
    let study = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("เรียน", 10));
    assert_eq!(
        study.row_count, 1,
        "เรียน matches the doc that says it, not the one holding โรงเรียน"
    );
    let language =
        gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("ภาษาไทย", 10));
    assert_eq!(language.row_count, 1, "a two-word query recalls its doc");
}

// -- Chinese dictionary: the composite with `WITH DICTIONARY chinese` -----------------------

const CHINESE_INDEX_NAME: &str = "text_score_chinese_idx";
const CHINESE_MIGRATION_ID: &str = "000108_text_score_chinese";

/// The composite with the Chinese dictionary: the catalog relay supplies the dictionary, a
/// run of ideographs indexes its words beside its bigrams, and a query recalls by either.
#[test]
#[ignore = "dictionary E2E: run with scripts/text-dictionary-e2e.sh"]
fn chinese_dictionary_recalls_words_through_gql_via_relay() {
    // Framed container FIRST (see the mecab leg): framing outlasts the server idle TTL.
    let raw = fetch_chinese_container();
    let frames = gleaph_pocket_ic_tests::framed_container_cached(&raw, "chinese");
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    seed_text_vertex(&env, "我来到北京清华大学");
    seed_text_vertex(&env, "研究生命起源");
    seed_text_vertex(&env, "unrelated zebra");
    seed_dictionary_catalog_for(&env, "chinese", "jieba-0.42.1", &raw, &frames);

    let statement = format!(
        "CREATE TEXT INDEX {CHINESE_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER multilingual WITH DICTIONARY chinese"
    );
    gql_mutate_as_admin(&env.fed, &statement, "chinese-ddl");
    let info = get_text_index_named(&env, CHINESE_INDEX_NAME);
    assert_eq!(info.analyzer_id, 0, "Chinese rides the composite");
    let canister = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(canister, 50_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);
    let status = get_dict_status(&env, canister);
    assert_eq!(status.state, text_canister::DictState::Finalized);
    assert_eq!(status.digest, Some(xxhash_rust::xxh3::xxh3_128(&raw)));

    let args = migration_args(CHINESE_MIGRATION_ID, &statement);
    drive_to_ready_for(&env, &args, CHINESE_INDEX_NAME);
    flush_until_done_for(&env, CHINESE_INDEX_NAME);

    let university =
        gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("清华大学", 10));
    assert_eq!(
        university.row_count, 1,
        "清华大学 is one word of the first doc"
    );
    let life = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("生命", 10));
    assert_eq!(life.row_count, 1, "生命 recalls the doc that says it");
}

// -- Plan 0339: Japanese text folding (IVS strip + kana counter-variant unification) --------

const FOLDING_INDEX_NAME: &str = "text_score_folding_idx";
const FOLDING_MIGRATION_ID: &str = "000106_text_score_folding";

/// The IVS fixture: 葛󠄀 = 葛 (U+845B, UTF-8 E8 91 9B) + VARIATION SELECTOR-17
/// (U+E0100, UTF-8 F3 A0 84 80). The bare-base query 葛区 must recall this doc.
const IVS_DOC: &str = "葛\u{E0100}区";

/// One leg proving the plan 0339 folding contract end-to-end through provisioning +
/// backfill + GQL on the ANALYZER japanese (id 2, plan 0343 rename mecab -> japanese) pipeline (the dictionary is supplied
/// automatically by the plan 0335 catalog relay — ZERO manual dict steps):
///   (a) an IVS-bearing doc is recalled by the bare-base query (and by its own
///       IVS-literal query — the strip is side-symmetric);
///   (b) a 3ヶ月 doc is recalled by the ３ケ月 query (fullwidth NFKC + kana fold
///       chained) and vice versa;
///   (c) the HONEST negative: 3か月 does NOT fold-match — the か counter is not
///       unified to ケ, so the か月 doc is absent from the ケ月 candidate set.
#[test]
#[ignore = "dictionary E2E: run with scripts/text-dictionary-e2e.sh"]
fn japanese_text_folding_recalls_ivs_and_kana_counter_variants() {
    // Framed container FIRST (see mecab leg): zstd-19 framing outlasts the server idle TTL.
    let raw = fetch_mecab_container();
    let frames = gleaph_pocket_ic_tests::framed_container_cached(&raw, "mecab_japanese");
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    // Corpus: an IVS-bearing doc, a ヶ-counter doc, a か-counter doc (v1 boundary),
    // and an unrelated doc. Insertion order fixes vertex ids ascending.
    seed_text_vertex(&env, IVS_DOC);
    seed_text_vertex(&env, "3ヶ月");
    seed_text_vertex(&env, "3か月");
    seed_text_vertex(&env, "unrelated zebra");

    // Catalog seeding (plan 0335 todo 4): the relay auto-finalizes the dictionary on
    // the provisioned mecab canister — ZERO manual dict steps.
    seed_dictionary_catalog(&env, &raw, &frames);

    // Declare via the GQL DDL surface with ANALYZER japanese (id 2) + the strict
    // WITH DICTIONARY japanese selection (plan 0343: id 2 admits exactly [Japanese]).
    let statement = format!(
        "CREATE TEXT INDEX {FOLDING_INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER japanese WITH DICTIONARY japanese"
    );
    gql_mutate_as_admin(&env.fed, &statement, "folding-ddl");
    let info = get_text_index_named(&env, FOLDING_INDEX_NAME);
    assert_eq!(
        info.analyzer_id, 2,
        "the ANALYZER japanese clause pins id 2"
    );
    let canister = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(canister, 50_000_000_000_000);
    env.fed
        .pic
        .add_cycles(env.fed.graph_source, 20_000_000_000_000);

    let args = migration_args(FOLDING_MIGRATION_ID, &statement);
    drive_to_ready_for(&env, &args, FOLDING_INDEX_NAME);
    assert_eq!(
        get_text_index_named(&env, FOLDING_INDEX_NAME).status,
        TextIndexStatusView::Ready
    );
    flush_until_done_for(&env, FOLDING_INDEX_NAME);

    // (a) IVS strip: the IVS-bearing doc is recalled by the bare-base query 葛区.
    let base = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("葛区", 10));
    assert_eq!(
        base.row_count, 1,
        "IVS doc recalls under the bare base form"
    );
    // ...and by the doc's own IVS-literal query (the strip is side-symmetric).
    let literal = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params(IVS_DOC, 10));
    assert_eq!(
        literal.row_count, 1,
        "IVS-literal query recalls the same doc"
    );
    assert_eq!(
        scored_rows(&literal)[0].0,
        scored_rows(&base)[0].0,
        "bare-base and IVS-literal queries hit the same doc"
    );

    // (b) kana counter fold: the 3ヶ月 doc is recalled by the ３ケ月 query (fullwidth
    // NFKC ３→3 + the ヶ→ケ emitted-unit fold chained).
    let ke = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("ケ月", 10));
    assert_eq!(
        ke.row_count, 1,
        "the ヶ doc recalls under the folded ケ月 unit"
    );
    let full = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("３ケ月", 10));
    assert_eq!(
        full.row_count, 2,
        "３ケ月 recalls the ヶ doc (2 units) and the か doc (shared 3)"
    );
    let full_rows = scored_rows(&full);
    assert_eq!(
        full_rows[0].0,
        scored_rows(&ke)[0].0,
        "the ヶ doc ranks first (matches both query units)"
    );
    assert!(
        full_rows[0].1 > full_rows[1].1,
        "strict score order: ヶ doc above the か doc"
    );

    // (c) the HONEST negative: 3か月 does NOT fold-match. The か counter is not
    // unified to ケ, so the か月 doc is absent from the ケ月 candidate set (ke above
    // returned exactly one row — the ヶ doc) and か月/ケ月 are distinct units.
    let ka = gql_query_with_params_as_admin(&env.fed, QUERY, scored_query_params("か月", 10));
    assert_eq!(
        ka.row_count, 1,
        "the か doc recalls under its own か月 unit"
    );
    assert_ne!(
        scored_rows(&ka)[0].0,
        scored_rows(&ke)[0].0,
        "か月 and ケ月 are distinct units (v1 boundary)"
    );
}

// -- Plan 0344: candidate-scoped non-leading text_score top-k ------------------------------

const CANDIDATE_USER_LABEL: &str = "User";
const CANDIDATE_PROJECT_LABEL: &str = "Project";
const CANDIDATE_UID_PROPERTY: &str = "uid";
const CANDIDATE_RANK_PROPERTY: &str = "rank";
const CANDIDATE_MEMBER_EDGE: &str = "MEMBER_OF";
const CANDIDATE_DOC_EDGE: &str = "HAS_DOCUMENT";
const CANDIDATE_USER_ID: i64 = 7;
const CANDIDATE_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, ELEMENT_ID(d) AS d_id, text_score(d.bio,$q) AS score \
     ORDER BY score DESC LIMIT 20";

fn candidate_query_params(user_id: i64, query: &str) -> Vec<u8> {
    encode_gql_params_blob(vec![
        ("user_id".to_string(), Value::Int64(user_id)),
        ("q".to_string(), Value::Text(query.to_string())),
    ])
    .expect("encode params")
}

fn candidate_rows(result: &GqlQueryResult) -> Vec<(i64, Vec<u8>, f64)> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let rank = match columns.get("rank").expect("rank column present") {
                GqlWireValue::Int64(rank) => *rank,
                other => panic!("rank must be Int64, got {other:?}"),
            };
            let id = match columns.get("d_id").expect("d_id column present") {
                GqlWireValue::Bytes(bytes) => {
                    assert_eq!(bytes.len(), 8, "ELEMENT_ID is the 8-byte vertex encoding");
                    bytes.clone()
                }
                other => panic!("ELEMENT_ID must decode as Bytes, got {other:?}"),
            };
            let score = match columns.get("score").expect("score column present") {
                GqlWireValue::Float64(score) => *score,
                other => panic!("score must be Float64, got {other:?}"),
            };
            (rank, id, score)
        })
        .collect()
}

/// Shared 21-reachable + 101-unreachable candidate fixture: two users sharing
/// `uid = 7` fan every reachable document out to two prefix rows, while the 101
/// unreachable documents carry strictly heavier term frequencies so no global
/// top-100 window can hold a reachable row.
struct CandidateFixture {
    env: Env,
    text_canister: Principal,
    /// Local vertex ids of the 21 reachable documents, indexed by rank. The
    /// two-variable dual-score slice links one Summary per document; only that
    /// seed pays for the extra vertices.
    reachable_docs: Vec<u32>,
    /// Local vertex ids of the two anchor users. The nested-keep slice links
    /// one document-less project per user; only that seed pays for them.
    users: Vec<u32>,
}

fn seed_candidate_fixture() -> CandidateFixture {
    let wired = bootstrap_with_active_release();
    let provision = wired.provision;
    let env = Env {
        provision,
        fed: finish_provision_wired_single_shard_federation(wired),
    };
    let graph = env.fed.graph_source;

    // The provision-wired bootstrap handshakes the index canister index-side only;
    // label-anchor seed routing pages through the Router-side attach, so attach it
    // explicitly (the candidate prefix starts from a label-anchored `u:User` scan).
    gleaph_pocket_ic_tests::attach_index_canister_to_shard(
        &env.fed.pic,
        env.fed.admin,
        env.fed.router,
        GRAPH_NAME,
        gleaph_pocket_ic_tests::SOURCE_SHARD,
        env.fed.index,
    );

    // Labels / properties / edges for the two-hop candidate fixture.
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL);
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_USER_LABEL);
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_PROJECT_LABEL);
    gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY);
    let uid_property = gleaph_pocket_ic_tests::ensure_property(&env.fed, CANDIDATE_UID_PROPERTY);
    let rank_property = gleaph_pocket_ic_tests::ensure_property(&env.fed, CANDIDATE_RANK_PROPERTY);
    let member_edge = gleaph_pocket_ic_tests::ensure_edge_label(&env.fed, CANDIDATE_MEMBER_EDGE);
    let doc_edge = gleaph_pocket_ic_tests::ensure_edge_label(&env.fed, CANDIDATE_DOC_EDGE);
    let user_label =
        gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_USER_LABEL).raw();
    let project_label =
        gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_PROJECT_LABEL).raw();
    let document_label = gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, LABEL).raw();

    // Two users share the anchor uid: every reachable document fans out to TWO prefix
    // rows, so LIMIT counts rows (not distinct candidates).
    let mut users = Vec::new();
    for _ in 0..2 {
        users.push(
            gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_property(
                &env.fed,
                graph,
                user_label,
                uid_property.raw(),
                CANDIDATE_USER_ID,
            )
            .local_vertex_id,
        );
    }
    let project =
        gleaph_pocket_ic_tests::e2e_insert_vertex_with_label(&env.fed, graph, project_label)
            .local_vertex_id;
    for user in &users {
        gleaph_pocket_ic_tests::e2e_insert_edge_with_label(
            &env.fed,
            graph,
            *user,
            project,
            member_edge.raw(),
        );
    }

    // 21 reachable documents with discriminating frequencies. Docs 0 and 1 share an
    // identical body (engineered score tie); rank carries the insertion index.
    let mut reachable = Vec::new();
    for i in 0..21 {
        let body = if i < 2 {
            "wombat wombat tiebreak".to_string()
        } else {
            format!("wombat DOC{i} {}", "wombat ".repeat(i % 6 + 1))
        };
        let doc = gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_text_property(
            &env.fed,
            graph,
            document_label,
            gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY).raw(),
            body,
        )
        .local_vertex_id;
        gleaph_pocket_ic_tests::e2e_set_vertex_property(
            &env.fed,
            graph,
            doc.into(),
            rank_property.raw(),
            i as i64,
        );
        gleaph_pocket_ic_tests::e2e_insert_edge_with_label(
            &env.fed,
            graph,
            project,
            doc,
            doc_edge.raw(),
        );
        reachable.push(doc);
    }

    // 101 unreachable documents with strictly heavier frequencies: the global
    // `search(100)` window holds ONLY unreachable docs, so any global-top-k-then-filter
    // execution could never return a reachable row.
    for i in 0..101 {
        gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_text_property(
            &env.fed,
            graph,
            document_label,
            gleaph_pocket_ic_tests::ensure_property(&env.fed, PROPERTY).raw(),
            format!("wombat UNREACH{i} {}", "wombat ".repeat(20)),
        );
    }

    // Declare + provision, drive Ready, flush.
    let info = create_text_index_definition(&env);
    let text_canister = info.canister.expect("provisioned canister attached");
    env.fed.pic.add_cycles(text_canister, 20_000_000_000_000);
    env.fed.pic.add_cycles(graph, 20_000_000_000_000);
    let statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    let args = migration_args(MIGRATION_ID, &statement);
    drive_to_ready(&env, &args);
    assert_eq!(get_text_index(&env).status, TextIndexStatusView::Ready);
    flush_until_done(&env);
    CandidateFixture {
        env,
        text_canister,
        reachable_docs: reachable,
        users,
    }
}

fn candidate_scenario_topk(fixture: &CandidateFixture) {
    let env = &fixture.env;
    let text_canister = fixture.text_canister;

    // POSITIVE: top-20 rows over graph-qualified candidates only.
    let result = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(result.row_count, 20, "LIMIT counts ranked rows");
    assert_eq!(
        result.truncated,
        Some(false),
        "exact top-k is never truncated"
    );
    let rows = candidate_rows(&result);
    assert_eq!(rows.len(), 20);
    for window in rows.windows(2) {
        assert!(
            window[0].2 >= window[1].2,
            "scores arrive descending: {} before {}",
            window[0].2,
            window[1].2
        );
        assert!(window[0].2 > 0.0, "matching rows carry positive scores");
    }
    // Every returned rank belongs to the reachable set: unreachable heavy docs never
    // leak through a global window.
    assert!(
        rows.iter().all(|(rank, _, _)| (0..21).contains(rank)),
        "only reachable documents rank"
    );
    // Row multiplicity: the top-ranked document fans out through both anchor users,
    // so its rank heads the frame twice in a row.
    assert_eq!(
        rows[0].0, rows[1].0,
        "duplicate prefix paths share the frame head"
    );
    assert_eq!(rows[0].1, rows[1].1, "duplicated rows share identity");
    assert_eq!(
        rows[0].2, rows[1].2,
        "duplicated rows carry identical score"
    );

    // Determinism: an identical re-run returns the identical frame.
    let replay = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        candidate_rows(&replay),
        rows,
        "ranking must be deterministic"
    );

    // GUARD MATRIX (real wasm): the candidate endpoint enforces the stored
    // controller. A third principal and the anonymous caller both reject; the
    // Router path above proves the controller itself succeeds.
    for (sender, what) in [
        (Principal::from_slice(&[0x3D; 29]), "third principal"),
        (Principal::anonymous(), "anonymous caller"),
    ] {
        let err = env
            .fed
            .pic
            .query_call(
                text_canister,
                sender,
                "search_candidates",
                Encode!(&("wombat".to_string(), &vec![1u64])).expect("encode candidates call"),
            )
            .expect_err(format!("{what} must not reach search_candidates").leak());
        assert!(
            err.reject_message
                .contains("is not the text index controller"),
            "unexpected {what} guard reject: {}",
            err.reject_message
        );
    }

    // POLICY-DENIED HIGH SCORER (plan 0344 deferred gate): rank 5 carries a tf-7
    // body, so it heads the authorized frame — yet a conditional MATCH grant covers
    // every Document rank EXCEPT 5 (two AND-free range rows compose by union), while
    // the rest of the traversal surface stays granted. The denied candidate must
    // never enter the TEXT request: the remaining frame stays full at LIMIT 20 with
    // descending scores, headed by the tf-7 peers (ranks 11, 17).
    const DENIED_RANK: i64 = 5;
    let policy_caller = Principal::from_slice(&[0x41; 29]);
    for (key, statement) in [
        (
            "candidate-grant-match-user",
            format!(
                "GRANT MATCH ON GRAPH {GRAPH_NAME} NODES User TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
        (
            "candidate-grant-match-project",
            format!(
                "GRANT MATCH ON GRAPH {GRAPH_NAME} NODES Project TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
        (
            "candidate-grant-traverse-member",
            format!(
                "GRANT TRAVERSE ON GRAPH {GRAPH_NAME} EDGES MEMBER_OF TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
        (
            "candidate-grant-traverse-doc",
            format!(
                "GRANT TRAVERSE ON GRAPH {GRAPH_NAME} EDGES HAS_DOCUMENT TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
        (
            "candidate-grant-read-user",
            format!(
                "GRANT READ ON GRAPH {GRAPH_NAME} NODES User {{ uid }} TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
        (
            "candidate-grant-read-doc",
            format!(
                "GRANT READ ON GRAPH {GRAPH_NAME} NODES Document {{ rank, bio }} TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
        (
            "candidate-grant-match-doc-below",
            format!(
                "GRANT MATCH ON GRAPH {GRAPH_NAME} NODES Document FOR (d:Document) \
                 WHERE d.rank < {DENIED_RANK} TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
        (
            "candidate-grant-match-doc-above",
            format!(
                "GRANT MATCH ON GRAPH {GRAPH_NAME} NODES Document FOR (d:Document) \
                 WHERE d.rank > {DENIED_RANK} TO PRINCIPAL '{}'",
                policy_caller.to_text()
            ),
        ),
    ] {
        gql_mutate_as_admin(&env.fed, &statement, key);
    }

    // Control: the implicit-root admin frame still ranks the denied doc at the head,
    // proving the exclusion below is policy — not scoring.
    let admin_frame = candidate_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    ));
    assert!(
        admin_frame[..6]
            .iter()
            .all(|(rank, _, _)| [5, 11, 17].contains(rank)),
        "admin frame head is the tf-7 group: {:?}",
        &admin_frame[..6]
    );
    assert!(
        admin_frame[..6]
            .iter()
            .any(|(rank, _, _)| *rank == DENIED_RANK),
        "denied doc scores into the authorized head"
    );

    let denied = candidate_rows(&gql_query_with_params_on_router(
        &env.fed.pic,
        policy_caller,
        env.fed.router,
        CANDIDATE_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    ));
    assert_eq!(denied.len(), 20, "remaining frame stays full at LIMIT");
    assert!(
        denied.iter().all(|(rank, _, _)| *rank != DENIED_RANK),
        "policy-denied high scorer never ranks"
    );
    assert!(
        denied.iter().all(|(rank, _, _)| (0..21).contains(rank)),
        "only reachable, authorized documents rank"
    );
    for window in denied.windows(2) {
        assert!(
            window[0].2 >= window[1].2,
            "authorized scores stay descending: {} before {}",
            window[0].2,
            window[1].2
        );
    }
    // The tf-7 peers inherit the head (each fanned out through both anchor users).
    assert!(
        denied[..4]
            .iter()
            .all(|(rank, _, _)| [11, 17].contains(rank)),
        "tf-7 peers head the denied frame: {:?}",
        &denied[..4]
    );
    assert_eq!(
        denied[0].0, denied[1].0,
        "head multiplicity survives denial"
    );
    let denied_replay = candidate_rows(&gql_query_with_params_on_router(
        &env.fed.pic,
        policy_caller,
        env.fed.router,
        CANDIDATE_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    ));
    assert_eq!(denied_replay, denied, "denied frame is deterministic");
}

const CANDIDATE_ASC_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, ELEMENT_ID(d) AS d_id, text_score(d.bio,$q) AS score \
     ORDER BY score ASC LIMIT 42";

/// Ascending candidate top-k: the barrier ranks the least-relevant reachable
/// rows first under the same nulls-last contract (no misses exist here, so
/// the frame is fully scored). The score-multiset kill below pins the
/// direction: an ASC that secretly ranked descending would carry the top-20
/// multiset, not the bottom-42 one.
fn candidate_scenario_asc(fixture: &CandidateFixture) {
    let env = &fixture.env;

    let result = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_ASC_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        result.row_count, 42,
        "LIMIT covers the full candidate frame"
    );
    assert_eq!(
        result.truncated,
        Some(false),
        "exact rank is never truncated"
    );
    let rows = candidate_rows(&result);
    assert_eq!(rows.len(), 42);
    for window in rows.windows(2) {
        assert!(
            window[0].2 <= window[1].2,
            "scores arrive ascending: {} before {}",
            window[0].2,
            window[1].2
        );
        assert!(window[0].2 > 0.0, "matching rows carry positive scores");
    }
    assert!(
        rows.iter().all(|(rank, _, _)| (0..21).contains(rank)),
        "only reachable documents rank"
    );
    // Direction kill: the ASC frame's score multiset is the DESC frame's
    // multiset over the same 42 rows — a descending mis-rank would instead
    // repeat the DESC head scores.
    let desc = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_BIO_FRAME_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    let mut desc_scores: Vec<u64> = threshold_scored_rows(&desc)
        .iter()
        .map(|(_, score)| score.to_bits())
        .collect();
    desc_scores.sort_unstable();
    let mut asc_scores: Vec<u64> = rows.iter().map(|(_, _, score)| score.to_bits()).collect();
    asc_scores.sort_unstable();
    assert_eq!(asc_scores, desc_scores, "ASC and DESC rank the same rows");

    let replay = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_ASC_QUERY,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        candidate_rows(&replay),
        rows,
        "ascending rank is deterministic"
    );
}

// ──── Candidate-scoped non-leading threshold ────

const CANDIDATE_THRESHOLD_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score";
const CANDIDATE_THRESHOLD_SCORED_GE_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) >= $t \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score";

fn threshold_query_params(user_id: i64, query: &str, bound: f64) -> Vec<u8> {
    encode_gql_params_blob(vec![
        ("user_id".to_string(), Value::Int64(user_id)),
        ("q".to_string(), Value::Text(query.to_string())),
        ("t".to_string(), Value::Float64(bound)),
    ])
    .expect("encode params")
}

fn threshold_scored_rows(result: &GqlQueryResult) -> Vec<(i64, f64)> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let rank = match columns.get("rank").expect("rank column present") {
                GqlWireValue::Int64(rank) => *rank,
                other => panic!("rank must be Int64, got {other:?}"),
            };
            let score = match columns.get("score").expect("score column present") {
                GqlWireValue::Float64(score) => *score,
                other => panic!("score must be Float64, got {other:?}"),
            };
            (rank, score)
        })
        .collect()
}

/// A `text_score > bound` that every candidate document passes. Every document of the
/// candidate fixture contains "wombat", so its BM25 idf (and every score) is far below 1;
/// any positive literal could cut the frame, while every matching posting scores above 0.
const ALL_PASS_BOUND: f64 = 0.0;

fn candidate_scenario_threshold(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // ALL-PASS calibration: a bound below every reachable score returns the full
    // 42-row frame (21 documents × 2 anchor users). A global-window-then-filter
    // execution could never return a reachable row — the global top-100 window
    // holds only unreachable heavy docs — so a full reachable frame proves
    // candidate-first scoring.
    let all = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", ALL_PASS_BOUND),
    );
    assert_eq!(all.row_count, 42, "every candidate passes the low bound");
    assert_eq!(
        all.truncated,
        Some(false),
        "exact filtering never truncates"
    );
    let rows = threshold_scored_rows(&all);
    assert_eq!(rows.len(), 42);
    assert!(
        rows.iter().all(|(rank, _)| (0..21).contains(rank)),
        "only reachable documents pass"
    );
    for window in rows.windows(2) {
        assert!(
            window[0].1 >= window[1].1,
            "scores arrive descending: {} before {}",
            window[0].1,
            window[1].1
        );
    }
    // Row multiplicity: every rank fans out through both anchor users.
    let mut sorted: Vec<i64> = rows.iter().map(|(rank, _)| *rank).collect();
    sorted.sort_unstable();
    let mut expected = Vec::new();
    for rank in 0..21 {
        expected.push(rank);
        expected.push(rank);
    }
    assert_eq!(sorted, expected, "each reachable rank passes twice");

    // Boundary calibration from the observed frame (engine scores are exact
    // integer-valued floats): split at an interior distinct score.
    let mut distinct: Vec<f64> = rows.iter().map(|(_, score)| *score).collect();
    distinct.sort_by(f64::total_cmp);
    distinct.dedup();
    assert!(distinct.len() >= 2, "frame must span scores");
    let bound = distinct[(distinct.len() - 1) / 2];
    let above: Vec<(i64, f64)> = rows
        .iter()
        .filter(|(_, score)| *score > bound)
        .copied()
        .collect();
    let at: Vec<(i64, f64)> = rows
        .iter()
        .filter(|(_, score)| *score == bound)
        .copied()
        .collect();
    assert!(!above.is_empty(), "bound must not be the frame maximum");
    assert!(!at.is_empty(), "bound must hit the frame");

    // Strict `>` drops the boundary rows; inclusive `>=` keeps exactly those.
    let gt = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    ));
    assert!(
        gt.iter().all(|(_, score)| *score > bound),
        "strict bound drops equality"
    );
    assert_eq!(gt.len(), above.len(), "strict frame matches calibration");
    let ge = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_GE_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    ));
    assert_eq!(
        ge.len(),
        above.len() + at.len(),
        "inclusive frame adds exactly the boundary rows"
    );
    assert!(
        ge.iter().all(|(_, score)| *score >= bound),
        "inclusive bound keeps equality"
    );

    // Determinism on the inclusive frame.
    let replay = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_GE_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    ));
    assert_eq!(replay, ge, "threshold frame is deterministic");

    // LITERAL bound above every reachable score, threshold-only RETURN (no score
    // column): the exact empty set, not an error. Only candidates are scored, so
    // any bound above the reachable maximum empties the result.
    let max = *distinct.last().expect("nonempty");
    let high_query = format!(
        "MATCH (u:User {{uid:$user_id}})-[:MEMBER_OF]->(p:Project) \
         MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > {} \
         RETURN d.rank AS rank",
        max + 0.5
    );
    let high = gql_query_with_params_as_admin(
        &env.fed,
        &high_query,
        candidate_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(high.row_count, 0, "no candidate clears the high bound");
    assert_eq!(
        high.truncated,
        Some(false),
        "empty filtering never truncates"
    );
}

const CANDIDATE_COMPOUND_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 5";
const CANDIDATE_COMPOUND_NOSCORE_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank ORDER BY text_score(d.bio,$q) DESC LIMIT 5";

const CANDIDATE_TOPK_OFFSET_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 10 OFFSET 5";
const CANDIDATE_TOPK_OFFSET_ZERO_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 10 OFFSET 0";
const CANDIDATE_TOPK_OFFSET_PAST_END_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 10 OFFSET 100";
const CANDIDATE_COMPOUND_OFFSET_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 5 OFFSET 3";

fn candidate_scenario_offset(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // Calibration frame: the threshold-only barrier returns every candidate in
    // Router ranking order, so an offset query must equal the sliced frame.
    let frame = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", ALL_PASS_BOUND),
    ));
    assert_eq!(frame.len(), 42, "full candidate frame");
    let params = encode_gql_params_blob(vec![
        ("user_id".to_string(), Value::Int64(CANDIDATE_USER_ID)),
        ("q".to_string(), Value::Text("wombat".to_string())),
    ])
    .expect("encode params");

    // LIMIT 10 OFFSET 5: exactly the frame slice — an offset-ignoring
    // misimplementation would return the first 10 rows, and a limit-before-cut
    // misimplementation only 5.
    let offset = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_TOPK_OFFSET_SCORED_QUERY,
        params.clone(),
    );
    assert_eq!(offset.row_count, 10, "skip-then-take keeps 10 rows");
    assert_eq!(
        offset.truncated,
        Some(false),
        "exact offset never truncates"
    );
    let expected: Vec<(i64, f64)> = frame.iter().skip(5).take(10).copied().collect();
    assert_eq!(
        threshold_scored_rows(&offset),
        expected,
        "offset query equals the sliced frame"
    );

    // OFFSET 0 is the offset-free head.
    let zero = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_TOPK_OFFSET_ZERO_QUERY,
        params.clone(),
    ));
    assert_eq!(
        zero,
        frame.iter().take(10).copied().collect::<Vec<_>>(),
        "OFFSET 0 keeps the head"
    );

    // OFFSET past the end: the exact empty set, not an error.
    let past = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_TOPK_OFFSET_PAST_END_QUERY,
        params.clone(),
    );
    assert_eq!(past.row_count, 0, "no rows survive the past-end skip");
    assert_eq!(past.truncated, Some(false), "empty skip never truncates");

    // Compound with offset: threshold first, then skip-then-take on the filtered
    // frame. The interior bound from the threshold lifecycle leaves 20+ rows
    // above it, so rows 3..8 exist.
    let mut distinct: Vec<f64> = frame.iter().map(|(_, score)| *score).collect();
    distinct.sort_by(f64::total_cmp);
    distinct.dedup();
    let bound = distinct[(distinct.len() - 1) / 2];
    let filtered: Vec<(i64, f64)> = frame
        .iter()
        .filter(|(_, score)| *score > bound)
        .copied()
        .collect();
    assert!(filtered.len() >= 8, "calibration must clear skip + limit");
    let compound = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_COMPOUND_OFFSET_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    );
    assert_eq!(compound.row_count, 5);
    assert_eq!(
        threshold_scored_rows(&compound),
        filtered.iter().skip(3).take(5).copied().collect::<Vec<_>>(),
        "compound offset slices the filtered frame"
    );

    // Determinism on the offset query.
    let replay = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_TOPK_OFFSET_SCORED_QUERY,
        params,
    ));
    assert_eq!(replay, expected, "offset frame is deterministic");
}

const CANDIDATE_DISTINCT_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN DISTINCT d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 42";
const CANDIDATE_DISTINCT_SCORE_ONLY_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN DISTINCT text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 42";
const CANDIDATE_DISTINCT_OFFSET_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN DISTINCT d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 10 OFFSET 5";
const CANDIDATE_DISTINCT_THRESHOLD_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN DISTINCT d.rank AS rank";
const CANDIDATE_DISTINCT_COMPOUND_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN DISTINCT d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 42";

fn distinct_score_only_rows(result: &GqlQueryResult) -> Vec<f64> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            match columns.get("score").expect("score column present") {
                GqlWireValue::Float64(score) => *score,
                other => panic!("score must be Float64, got {other:?}"),
            }
        })
        .collect()
}

fn candidate_scenario_distinct(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // Calibration frame: every candidate in Router ranking order. The two-user
    // fan-out yields each document twice as byte-identical projected rows.
    let frame = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", ALL_PASS_BOUND),
    ));
    assert_eq!(frame.len(), 42, "full candidate frame");
    let params = encode_gql_params_blob(vec![
        ("user_id".to_string(), Value::Int64(CANDIDATE_USER_ID)),
        ("q".to_string(), Value::Text("wombat".to_string())),
    ])
    .expect("encode params");

    // kill-1 (count) + kill-2 (order): DISTINCT collapses the fan-out pairs
    // and keeps rank order. A dedup-skipping misimplementation returns 42
    // rows; a re-sorting one breaks the exact frame equality.
    let mut deduped: Vec<(i64, f64)> = Vec::with_capacity(frame.len());
    for row in &frame {
        if !deduped.contains(row) {
            deduped.push(*row);
        }
    }
    assert_eq!(deduped.len(), 21, "each document fanned out exactly twice");
    let distinct =
        gql_query_with_params_as_admin(&env.fed, CANDIDATE_DISTINCT_SCORED_QUERY, params.clone());
    assert_eq!(distinct.row_count, 21, "DISTINCT collapses fan-out pairs");
    assert_eq!(
        distinct.truncated,
        Some(false),
        "exact dedup never truncates"
    );
    assert_eq!(
        threshold_scored_rows(&distinct),
        deduped,
        "DISTINCT keeps first occurrences in rank order"
    );

    // kill-3 (key): the score-only projection dedups on the whole row. Docs 0
    // and 1 tie on score, so at least one pair collapses; a document-identity
    // dedup would wrongly keep all 42 rows.
    let mut distinct_scores: Vec<f64> = Vec::with_capacity(frame.len());
    for (_, score) in &frame {
        if !distinct_scores.contains(score) {
            distinct_scores.push(*score);
        }
    }
    assert!(
        distinct_scores.len() < frame.len(),
        "the engineered tie guarantees a collapse"
    );
    let score_only = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DISTINCT_SCORE_ONLY_QUERY,
        params.clone(),
    );
    assert_eq!(
        score_only.row_count as usize,
        distinct_scores.len(),
        "score-only DISTINCT collapses tied scores"
    );
    assert_eq!(
        score_only.truncated,
        Some(false),
        "exact dedup never truncates"
    );
    assert_eq!(
        distinct_score_only_rows(&score_only),
        distinct_scores,
        "score-only DISTINCT keeps rank order"
    );

    // kill-4 (DISTINCT + OFFSET): dedup runs before skip/take, so the result
    // is the deduped-frame slice — never a pre-dedup window cut.
    let offset =
        gql_query_with_params_as_admin(&env.fed, CANDIDATE_DISTINCT_OFFSET_QUERY, params.clone());
    assert_eq!(offset.row_count, 10);
    assert_eq!(offset.truncated, Some(false));
    assert_eq!(
        threshold_scored_rows(&offset),
        deduped.iter().skip(5).take(10).copied().collect::<Vec<_>>(),
        "DISTINCT offset slices the deduped frame"
    );

    // Threshold + DISTINCT opens together: the all-pass calibration passes every
    // candidate, so 21 distinct ranks survive in frame order.
    let threshold = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DISTINCT_THRESHOLD_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", ALL_PASS_BOUND),
    );
    assert_eq!(threshold.row_count, 21);
    assert_eq!(threshold.truncated, Some(false));
    assert_eq!(
        compound_rank_rows(&threshold),
        deduped.iter().map(|(rank, _)| *rank).collect::<Vec<_>>(),
        "threshold DISTINCT keeps frame order"
    );

    // Compound + DISTINCT: retain-threshold first, then the same mode-agnostic
    // dedup → take. The interior bound splits the frame, so a compound path
    // that ignores the distinct flag returns the uncollapsed filtered count.
    let mut ordered_bounds: Vec<f64> = frame.iter().map(|(_, score)| *score).collect();
    ordered_bounds.sort_by(f64::total_cmp);
    ordered_bounds.dedup();
    let bound = ordered_bounds[(ordered_bounds.len() - 1) / 2];
    let mut filtered_deduped: Vec<(i64, f64)> = Vec::new();
    for row in frame.iter().filter(|(_, score)| *score > bound) {
        if !filtered_deduped.contains(row) {
            filtered_deduped.push(*row);
        }
    }
    assert!(
        filtered_deduped.len() < frame.iter().filter(|(_, score)| *score > bound).count(),
        "the interior bound must leave collapsible duplicates"
    );
    let compound = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DISTINCT_COMPOUND_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    );
    assert_eq!(
        compound.row_count as usize,
        filtered_deduped.len(),
        "compound DISTINCT collapses the filtered frame"
    );
    assert_eq!(
        compound.truncated,
        Some(false),
        "exact compound dedup never truncates"
    );
    assert_eq!(
        threshold_scored_rows(&compound),
        filtered_deduped,
        "compound DISTINCT keeps filtered rank order"
    );

    // Determinism on the DISTINCT query.
    let replay = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DISTINCT_SCORED_QUERY,
        params,
    ));
    assert_eq!(replay, deduped, "DISTINCT frame is deterministic");
}

fn compound_rank_rows(result: &GqlQueryResult) -> Vec<i64> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            match columns.get("rank").expect("rank column present") {
                GqlWireValue::Int64(rank) => *rank,
                other => panic!("rank must be Int64, got {other:?}"),
            }
        })
        .collect()
}

fn candidate_scenario_compound(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // Calibration frame: the threshold-only barrier returns every candidate in
    // Router ranking order (score DESC, key ASC, prefix stable), so the compound
    // expectation is exactly the filtered frame truncated to the row limit.
    let frame = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", ALL_PASS_BOUND),
    ));
    assert_eq!(frame.len(), 42, "full candidate frame");
    let mut distinct: Vec<f64> = frame.iter().map(|(_, score)| *score).collect();
    distinct.sort_by(f64::total_cmp);
    distinct.dedup();
    let bound = distinct[(distinct.len() - 1) / 2];
    let expected: Vec<(i64, f64)> = frame
        .iter()
        .filter(|(_, score)| *score > bound)
        .take(5)
        .copied()
        .collect();
    assert_eq!(expected.len(), 5, "calibration must clear the row limit");

    // Scored compound: threshold first, then top-k — a truncate-then-filter
    // misimplementation would return fewer than 5 rows here.
    let compound = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_COMPOUND_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    );
    assert_eq!(
        compound.row_count, 5,
        "threshold-then-truncate keeps 5 rows"
    );
    assert_eq!(
        compound.truncated,
        Some(false),
        "exact compound never truncates"
    );
    assert_eq!(
        threshold_scored_rows(&compound),
        expected,
        "compound is the filtered frame truncated to the limit"
    );

    // Score-less compound: the ORDER BY call drives ranking without a residual
    // score column; ranks match the scored frame.
    let noscore = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_COMPOUND_NOSCORE_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    );
    assert_eq!(noscore.row_count, 5);
    assert_eq!(
        compound_rank_rows(&noscore),
        expected.iter().map(|(rank, _)| *rank).collect::<Vec<_>>(),
        "score-less ranking matches"
    );

    // Determinism on the scored compound.
    let replay = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_COMPOUND_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    ));
    assert_eq!(replay, expected, "compound frame is deterministic");
}

/// The six read-only candidate lifecycles share one provisioned 122-vertex fixture. Keeping
/// them in one test removes five PocketIC boots and five index bootstrap/flush cycles; the
/// individual scenarios remain separately named helpers with their original assertions.
#[test]
fn non_leading_text_candidate_fixture_scenarios() {
    let fixture = seed_candidate_fixture();
    candidate_scenario_topk(&fixture);
    candidate_scenario_asc(&fixture);
    candidate_scenario_threshold(&fixture);
    candidate_scenario_offset(&fixture);
    candidate_scenario_distinct(&fixture);
    candidate_scenario_compound(&fixture);
}

// ──── Candidate-scoped dual-score (same variable, two properties) ────

const CANDIDATE_DUAL_BLURB_PROPERTY: &str = "blurb";
const CANDIDATE_DUAL_INDEX_NAME: &str = "text_score_query_blurb_idx";
const CANDIDATE_DUAL_MIGRATION_ID: &str = "000104_text_score_query_blurb";
/// Document rank whose blurb carries no query term: its rows must drop.
const CANDIDATE_DUAL_DROP_RANK: i64 = 7;

/// Blurb bodies cycle wombat counts out of phase with the bio bodies, so the
/// blurb ranking differs from the bio ranking (an s2-ordered execution cannot
/// pass as s1-ordered). The drop rank carries no query term at all.
fn dual_blurb_text(i: i64) -> String {
    if i == CANDIDATE_DUAL_DROP_RANK {
        "quiet harbor notes".to_string()
    } else {
        format!(
            "wombat BLURB{i} {}",
            "wombat ".repeat((i * 5 + 3) as usize % 7 + 1)
        )
    }
}

const CANDIDATE_DUAL_BIO_FRAME_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 42";
const CANDIDATE_DUAL_BLURB_FRAME_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.blurb,$q) > $t \
     RETURN d.rank AS rank, text_score(d.blurb,$q) AS score";
const CANDIDATE_DUAL_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS s1, text_score(d.blurb,$q) AS s2 ORDER BY s1 DESC LIMIT 42";

fn dual_query_params(user_id: i64, query: &str) -> Vec<u8> {
    encode_gql_params_blob(vec![
        ("user_id".to_string(), Value::Int64(user_id)),
        ("q".to_string(), Value::Text(query.to_string())),
    ])
    .expect("encode params")
}

/// Reads `(rank, s1, s2)` rows in order from a dual-score result.
fn dual_scored_rows(result: &GqlQueryResult) -> Vec<(i64, f64, f64)> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let rank = match columns.get("rank").expect("rank column present") {
                GqlWireValue::Int64(rank) => *rank,
                other => panic!("rank must be Int64, got {other:?}"),
            };
            let score = |name: &str| match columns
                .get(name)
                .unwrap_or_else(|| panic!("{name} column present"))
            {
                GqlWireValue::Float64(score) => *score,
                other => panic!("{name} must be Float64, got {other:?}"),
            };
            (rank, score("s1"), score("s2"))
        })
        .collect()
}

/// Composes the shared candidate fixture with a second indexed text property
/// (`blurb`) on the same documents. Other candidate tests keep the unextended
/// seed; only the dual-score lifecycle pays for the extra migration.
fn seed_dual_score_fixture() -> CandidateFixture {
    let fixture = seed_candidate_fixture();
    let env = &fixture.env;
    gleaph_pocket_ic_tests::ensure_property(&env.fed, CANDIDATE_DUAL_BLURB_PROPERTY);
    for i in 0..21 {
        let statement = format!(
            "MATCH (d:Document) WHERE d.rank = {i} SET d.blurb = '{}'",
            dual_blurb_text(i)
        );
        gql_mutate_as_admin(&env.fed, &statement, &format!("seed-blurb-{i}"));
    }
    let statement = format!(
        "CREATE TEXT INDEX {CANDIDATE_DUAL_INDEX_NAME} FOR (v:{LABEL}) ON (v.{CANDIDATE_DUAL_BLURB_PROPERTY}) ANALYZER unicode_bigram"
    );
    gql_mutate_as_admin(&env.fed, &statement, "text-ddl-blurb");
    let canister = get_text_index_named(env, CANDIDATE_DUAL_INDEX_NAME)
        .canister
        .expect("provisioned blurb canister attached");
    env.fed.pic.add_cycles(canister, 20_000_000_000_000);
    // Settle the bio migration head to a terminal replay before chaining. The
    // shared seed stops driving once the index reads Ready, and the blurb SETs
    // plus the second DDL re-arm the bio backfill build — so the settle runs
    // here, after all writes, immediately before the chained prepare.
    let bio_statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    let bio_args = migration_args(MIGRATION_ID, &bio_statement);
    let mut settled = false;
    for _ in 0..128 {
        match try_apply_once(env, &bio_args) {
            Ok(result)
                if matches!(
                    result.status,
                    SchemaMigrationApplyStatus::Applied | SchemaMigrationApplyStatus::Replay
                ) =>
            {
                settled = true;
                break;
            }
            Ok(result) => assert!(
                matches!(result.status, SchemaMigrationApplyStatus::Progress(_)),
                "unexpected bio settle status: {:?}",
                result.status
            ),
            Err(err) => panic!("bio settle rejected: {err:?}"),
        }
    }
    assert!(settled, "bio migration head did not settle to Replay");

    // The ledger already roots at the bio migration: the blurb migration chains
    // under it (checksum binds the same parent).
    let blurb_selector = SchemaMigrationGraphSelector::Default;
    let args = ApplySchemaMigrationArgs::V1(ApplySchemaMigrationArgsV1 {
        id: CANDIDATE_DUAL_MIGRATION_ID.to_owned(),
        parent: Some(MIGRATION_ID.to_owned()),
        graph_selector: blurb_selector.clone(),
        checksum: gleaph_migration_api::schema_migration_checksum(
            CANDIDATE_DUAL_MIGRATION_ID,
            Some(MIGRATION_ID),
            &blurb_selector,
            statement.as_bytes(),
        ),
        statement: statement.clone(),
    });
    drive_to_ready_for(env, &args, CANDIDATE_DUAL_INDEX_NAME);
    assert_eq!(
        get_text_index_named(env, CANDIDATE_DUAL_INDEX_NAME).status,
        TextIndexStatusView::Ready
    );
    flush_until_done_for(env, CANDIDATE_DUAL_INDEX_NAME);
    fixture
}

#[test]
fn non_leading_text_candidate_dual_score_lifecycle() {
    let fixture = seed_dual_score_fixture();
    let env = fixture.env;

    // Calibration frames, both self-calibrating with no hand-computed scores:
    // the bio top-k (ORDER BY s1 source) and the blurb threshold (s2 source).
    let bio = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_BIO_FRAME_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    let bio_frame = threshold_scored_rows(&bio);
    assert_eq!(bio_frame.len(), 42, "bio frame holds every candidate row");
    let blurb = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_BLURB_FRAME_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", ALL_PASS_BOUND),
    );
    let blurb_frame = threshold_scored_rows(&blurb);
    assert_eq!(
        blurb_frame.len(),
        40,
        "the drop document has no blurb postings (21 docs minus one, times two users)"
    );
    let blurb_by_rank: BTreeMap<i64, f64> = blurb_frame.into_iter().collect();
    // Premise: on the surviving set the blurb ranking differs from the bio
    // ranking, so an s2-ordered execution cannot pass as s1-ordered.
    let bio_order: Vec<i64> = bio_frame
        .iter()
        .map(|(rank, _)| *rank)
        .filter(|rank| *rank != CANDIDATE_DUAL_DROP_RANK)
        .collect();
    let mut blurb_ranked: Vec<(f64, i64)> = blurb_by_rank
        .iter()
        .map(|(rank, score)| (*score, *rank))
        .collect();
    blurb_ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let blurb_order: Vec<i64> = blurb_ranked.into_iter().map(|(_, rank)| rank).collect();
    assert_ne!(
        bio_order, blurb_order,
        "blurb ranking must differ from bio ranking for the order-confusion kill"
    );

    // Dual score: rank by s1, project both, drop the scoreless blurb rows.
    let dual = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        dual.row_count, 40,
        "rows missing either score drop symmetrically"
    );
    assert_eq!(
        dual.truncated,
        Some(false),
        "exact dual join never truncates"
    );
    let expected: Vec<(i64, f64, f64)> = bio_frame
        .iter()
        .filter(|(rank, _)| *rank != CANDIDATE_DUAL_DROP_RANK)
        .map(|(rank, s1)| (*rank, *s1, blurb_by_rank[rank]))
        .collect();
    assert_eq!(
        dual_scored_rows(&dual),
        expected,
        "s1 order with per-row s2: a second-join-ignoring execution cannot match"
    );

    let replay = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        dual_scored_rows(&replay),
        expected,
        "dual-score replay is deterministic"
    );
}

/// Live dual-score contract: the second triple resolves BEFORE any TEXT I/O, so
/// a dual query whose second property has no Ready index fails closed with the
/// function-unknown `NotFound` — never a partial single-score frame, never a hang.
#[test]
fn non_leading_text_candidate_dual_score_unready_lifecycle() {
    let fixture = seed_candidate_fixture();
    let env = fixture.env;
    // The property exists (planner-plausible triple) but no TEXT definition
    // covers it: resolution fails closed before the first candidate call.
    gleaph_pocket_ic_tests::ensure_property(&env.fed, CANDIDATE_DUAL_BLURB_PROPERTY);
    let err = raw_gql_query(
        &env,
        CANDIDATE_DUAL_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    )
    .expect_err("dual score without a second Ready index must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("no ready TEXT index covers text_score"),
        "unexpected unready second-index error: {message}"
    );
}

// ──── Candidate-scoped dual-score (two variables: Document + Summary) ────

const CANDIDATE_SUMMARY_LABEL: &str = "Summary";
const CANDIDATE_SUMMARY_TEXT_PROPERTY: &str = "text";
const CANDIDATE_SUMMARY_EDGE: &str = "HAS_SUMMARY";
const CANDIDATE_DUAL_VAR_INDEX_NAME: &str = "text_score_query_summary_idx";
const CANDIDATE_DUAL_VAR_MIGRATION_ID: &str = "000105_text_score_query_summary";
/// Document rank whose summary carries no query term: its rows must drop.
const CANDIDATE_DUAL_VAR_DROP_RANK: i64 = 7;

/// Summary bodies cycle wombat counts out of phase with BOTH the bio and blurb
/// bodies, so the summary ranking differs from the bio ranking (an s2-ordered
/// execution cannot pass as s1-ordered). The drop rank carries no query term.
fn dual_var_summary_text(i: i64) -> String {
    if i == CANDIDATE_DUAL_VAR_DROP_RANK {
        "silent meadow pages".to_string()
    } else {
        format!(
            "wombat SUMMARY{i} {}",
            "wombat ".repeat((i * 3 + 1) as usize % 7 + 1)
        )
    }
}

const CANDIDATE_DUAL_VAR_FRAME_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     MATCH (d)-[:HAS_SUMMARY]->(s:Summary) WHERE text_score(s.text,$q) > $t \
     RETURN d.rank AS rank, text_score(s.text,$q) AS score";
const CANDIDATE_DUAL_VAR_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     MATCH (d)-[:HAS_SUMMARY]->(s:Summary) \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS s1, text_score(s.text,$q) AS s2 ORDER BY s1 DESC LIMIT 42";

/// Composes the shared candidate fixture with one Summary vertex per reachable
/// document plus a second TEXT index on `(Summary, text)`. The summaries reuse
/// the fixture's reachable document ids, so no vertex lookup is needed.
fn seed_dual_var_score_fixture() -> CandidateFixture {
    let fixture = seed_candidate_fixture();
    let env = &fixture.env;
    gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_SUMMARY_LABEL);
    let text_property =
        gleaph_pocket_ic_tests::ensure_property(&env.fed, CANDIDATE_SUMMARY_TEXT_PROPERTY);
    let summary_edge = gleaph_pocket_ic_tests::ensure_edge_label(&env.fed, CANDIDATE_SUMMARY_EDGE);
    let summary_label =
        gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_SUMMARY_LABEL).raw();
    let graph = env.fed.graph_source;
    for (i, doc) in fixture.reachable_docs.iter().enumerate() {
        let summary = gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_text_property(
            &env.fed,
            graph,
            summary_label,
            text_property.raw(),
            dual_var_summary_text(i as i64),
        )
        .local_vertex_id;
        gleaph_pocket_ic_tests::e2e_insert_edge_with_label(
            &env.fed,
            graph,
            *doc,
            summary,
            summary_edge.raw(),
        );
    }
    let statement = format!(
        "CREATE TEXT INDEX {CANDIDATE_DUAL_VAR_INDEX_NAME} FOR (v:{CANDIDATE_SUMMARY_LABEL}) ON (v.{CANDIDATE_SUMMARY_TEXT_PROPERTY}) ANALYZER unicode_bigram"
    );
    gql_mutate_as_admin(&env.fed, &statement, "text-ddl-summary");
    let canister = get_text_index_named(env, CANDIDATE_DUAL_VAR_INDEX_NAME)
        .canister
        .expect("provisioned summary canister attached");
    env.fed.pic.add_cycles(canister, 20_000_000_000_000);
    // Settle the bio migration head to a terminal replay before chaining: the
    // summary inserts plus the second DDL re-arm the bio backfill build, so the
    // settle runs here, after all writes, immediately before the chained prepare.
    let bio_statement = format!(
        "CREATE TEXT INDEX {INDEX_NAME} FOR (v:{LABEL}) ON (v.{PROPERTY}) ANALYZER unicode_bigram"
    );
    let bio_args = migration_args(MIGRATION_ID, &bio_statement);
    let mut settled = false;
    for _ in 0..128 {
        match try_apply_once(env, &bio_args) {
            Ok(result)
                if matches!(
                    result.status,
                    SchemaMigrationApplyStatus::Applied | SchemaMigrationApplyStatus::Replay
                ) =>
            {
                settled = true;
                break;
            }
            Ok(result) => assert!(
                matches!(result.status, SchemaMigrationApplyStatus::Progress(_)),
                "unexpected bio settle status: {:?}",
                result.status
            ),
            Err(err) => panic!("bio settle rejected: {err:?}"),
        }
    }
    assert!(settled, "bio migration head did not settle to Replay");

    let summary_selector = SchemaMigrationGraphSelector::Default;
    let args = ApplySchemaMigrationArgs::V1(ApplySchemaMigrationArgsV1 {
        id: CANDIDATE_DUAL_VAR_MIGRATION_ID.to_owned(),
        parent: Some(MIGRATION_ID.to_owned()),
        graph_selector: summary_selector.clone(),
        checksum: gleaph_migration_api::schema_migration_checksum(
            CANDIDATE_DUAL_VAR_MIGRATION_ID,
            Some(MIGRATION_ID),
            &summary_selector,
            statement.as_bytes(),
        ),
        statement: statement.clone(),
    });
    drive_to_ready_for(env, &args, CANDIDATE_DUAL_VAR_INDEX_NAME);
    assert_eq!(
        get_text_index_named(env, CANDIDATE_DUAL_VAR_INDEX_NAME).status,
        TextIndexStatusView::Ready
    );
    flush_until_done_for(env, CANDIDATE_DUAL_VAR_INDEX_NAME);
    fixture
}

#[test]
fn non_leading_text_candidate_dual_var_score_lifecycle() {
    let fixture = seed_dual_var_score_fixture();
    let env = fixture.env;

    // Calibration frames, both self-calibrating with no hand-computed scores:
    // the bio top-k (ORDER BY s1 source) and the summary threshold (s2 source).
    let bio = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_BIO_FRAME_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    let bio_frame = threshold_scored_rows(&bio);
    assert_eq!(bio_frame.len(), 42, "bio frame holds every candidate row");
    let summary = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_VAR_FRAME_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", ALL_PASS_BOUND),
    );
    let summary_frame = threshold_scored_rows(&summary);
    assert_eq!(
        summary_frame.len(),
        40,
        "the drop document's summary has no postings (21 docs minus one, times two users)"
    );
    let summary_by_rank: BTreeMap<i64, f64> = summary_frame.into_iter().collect();
    // Premise: on the surviving set the summary ranking differs from the bio
    // ranking, so an s2-ordered execution cannot pass as s1-ordered.
    let bio_order: Vec<i64> = bio_frame
        .iter()
        .map(|(rank, _)| *rank)
        .filter(|rank| *rank != CANDIDATE_DUAL_VAR_DROP_RANK)
        .collect();
    let mut summary_ranked: Vec<(f64, i64)> = summary_by_rank
        .iter()
        .map(|(rank, score)| (*score, *rank))
        .collect();
    summary_ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let summary_order: Vec<i64> = summary_ranked.into_iter().map(|(_, rank)| rank).collect();
    assert_ne!(
        bio_order, summary_order,
        "summary ranking must differ from bio ranking for the order-confusion kill"
    );

    // Dual score across two variables: rank by s1, project both, drop rows
    // whose summary never scored.
    let dual = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_VAR_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        dual.row_count, 40,
        "rows missing either score drop symmetrically"
    );
    assert_eq!(
        dual.truncated,
        Some(false),
        "exact dual join never truncates"
    );
    let expected: Vec<(i64, f64, f64)> = bio_frame
        .iter()
        .filter(|(rank, _)| *rank != CANDIDATE_DUAL_VAR_DROP_RANK)
        .map(|(rank, s1)| (*rank, *s1, summary_by_rank[rank]))
        .collect();
    assert_eq!(
        dual_scored_rows(&dual),
        expected,
        "s1 order with per-row s2: a second-join-ignoring execution cannot match"
    );

    let replay = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_VAR_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        dual_scored_rows(&replay),
        expected,
        "two-variable dual-score replay is deterministic"
    );
}

// ──── Candidate-scoped top-k over an OPTIONAL MATCH prefix (nulls last) ────

const CANDIDATE_NESTED_PNO_PROPERTY: &str = "pno";
/// Project numbers of the two document-less projects, one per anchor user.
/// They distinguish the two null rows so the null group's prefix order is
/// observable (rank and score are both NULL there).
const CANDIDATE_NESTED_EMPTY_A: i64 = 101;
const CANDIDATE_NESTED_EMPTY_B: i64 = 102;

const CANDIDATE_NESTED_PREFIX_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, p.pno AS pno";
const CANDIDATE_NESTED_SCORED_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, p.pno AS pno, text_score(d.bio,$q) AS s ORDER BY s DESC LIMIT 44";
const CANDIDATE_NESTED_SLOT_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, p.pno AS pno, text_score(d.bio,$q) AS s ORDER BY s DESC LIMIT 43";
const CANDIDATE_NESTED_FIRST_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, p.pno AS pno, text_score(d.bio,$q) AS s ORDER BY s DESC NULLS FIRST LIMIT 44";
const CANDIDATE_NESTED_DISTINCT_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN DISTINCT d.rank AS rank, p.pno AS pno, text_score(d.bio,$q) AS s ORDER BY s DESC LIMIT 45";
const CANDIDATE_NESTED_DISTINCT_BASE_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, p.pno AS pno, text_score(d.bio,$q) AS s ORDER BY s DESC LIMIT 45";

/// Composes the shared candidate fixture with one document-less project per
/// anchor user. The main project keeps its 21 documents; each empty project
/// contributes exactly one OPTIONAL MATCH miss row per user.
fn seed_nested_score_fixture() -> CandidateFixture {
    let fixture = seed_candidate_fixture();
    let env = &fixture.env;
    let pno_property =
        gleaph_pocket_ic_tests::ensure_property(&env.fed, CANDIDATE_NESTED_PNO_PROPERTY);
    let member_edge = gleaph_pocket_ic_tests::ensure_edge_label(&env.fed, CANDIDATE_MEMBER_EDGE);
    let project_label =
        gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_PROJECT_LABEL).raw();
    let graph = env.fed.graph_source;
    for (user, pno) in fixture
        .users
        .iter()
        .zip([CANDIDATE_NESTED_EMPTY_A, CANDIDATE_NESTED_EMPTY_B])
    {
        let empty = gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_property(
            &env.fed,
            graph,
            project_label,
            pno_property.raw(),
            pno,
        )
        .local_vertex_id;
        gleaph_pocket_ic_tests::e2e_insert_edge_with_label(
            &env.fed,
            graph,
            *user,
            empty,
            member_edge.raw(),
        );
    }
    fixture
}

/// Reads `(rank, pno, score)` rows in order; any position may be NULL.
fn nested_scored_rows(result: &GqlQueryResult) -> Vec<(Option<i64>, Option<i64>, Option<f64>)> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let int_or_null = |name: &str| match columns.get(name).expect("column present") {
                GqlWireValue::Int64(v) => Some(*v),
                GqlWireValue::Null => None,
                other => panic!("{name} must be Int64 or Null, got {other:?}"),
            };
            let score = match columns.get("s").expect("s column present") {
                GqlWireValue::Float64(score) => Some(*score),
                GqlWireValue::Null => None,
                other => panic!("s must be Float64 or Null, got {other:?}"),
            };
            (int_or_null("rank"), int_or_null("pno"), score)
        })
        .collect()
}

fn nested_scenario_nested_nulls_last(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // Calibration: the scored side follows the shared bio top-k frame.
    let bio = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_DUAL_BIO_FRAME_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    let bio_frame = threshold_scored_rows(&bio);
    assert_eq!(bio_frame.len(), 42, "bio frame holds every candidate row");

    // The barrier-free prefix order, observed without scoring: the null
    // group's emission order is the contract the barrier must preserve.
    let prefix = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_PREFIX_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    let prefix_blob = prefix.rows_blob.as_ref().expect("rows blob present");
    let prefix_nulls: Vec<(Option<i64>, Option<i64>)> = GqlWireRows::decode_blob(prefix_blob)
        .expect("decode rows")
        .rows
        .iter()
        .filter_map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let int_or_null = |name: &str| match columns.get(name).expect("column present") {
                GqlWireValue::Int64(v) => Some(*v),
                GqlWireValue::Null => None,
                other => panic!("{name} must be Int64 or Null, got {other:?}"),
            };
            let rank = int_or_null("rank");
            rank.is_none().then(|| (rank, int_or_null("pno")))
        })
        .collect();
    assert_eq!(
        prefix_nulls.len(),
        2,
        "one OPTIONAL MATCH miss per empty project"
    );

    // Nulls last: 42 scored rows in bio-frame order, then the null group in
    // prefix order with NULL scores.
    let scored = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(scored.row_count, 44, "miss rows are kept, not dropped");
    assert_eq!(scored.truncated, Some(false), "exact nulls-last join");
    let rows = nested_scored_rows(&scored);
    let expected_head: Vec<(Option<i64>, Option<i64>, Option<f64>)> = bio_frame
        .iter()
        .map(|(rank, score)| (Some(*rank), None, Some(*score)))
        .collect();
    assert_eq!(
        rows[..42],
        expected_head,
        "scored head follows the bio frame with no pno"
    );
    let null_tail: Vec<(Option<i64>, Option<i64>)> = rows[42..]
        .iter()
        .map(|(rank, pno, score)| {
            assert_eq!(*score, None, "miss rows project a NULL score");
            (*rank, *pno)
        })
        .collect();
    assert_eq!(null_tail, prefix_nulls, "null group trails in prefix order");

    // LIMIT counts null slots: 43 rows keep 42 scored plus the first null.
    let slot = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_SLOT_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(slot.row_count, 43, "a null row consumes a LIMIT slot");
    let slot_rows = nested_scored_rows(&slot);
    assert_eq!(slot_rows[..42], expected_head);
    assert_eq!(
        (slot_rows[42].0, slot_rows[42].1, slot_rows[42].2),
        (prefix_nulls[0].0, prefix_nulls[0].1, None),
        "the surviving null is the prefix-first miss"
    );

    let replay = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        nested_scored_rows(&replay),
        rows,
        "nulls-last replay is deterministic"
    );
}

const CANDIDATE_NESTED_ASC_FIRST_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) \
     RETURN d.rank AS rank, p.pno AS pno, text_score(d.bio,$q) AS s ORDER BY s ASC NULLS FIRST LIMIT 44";

/// Ascending nulls-first over the nested shape: the two miss rows head in
/// prefix order, then the 42 scored rows ascend. The head/tail split pins the
/// sweep contract — a nulls-last mis-rank would bury the misses at positions
/// 42..43, and a descending mis-rank would invert the scored tail.
fn nested_scenario_nested_asc_nulls_first(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // The barrier-free prefix order, observed without scoring.
    let prefix = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_PREFIX_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    let prefix_blob = prefix.rows_blob.as_ref().expect("rows blob present");
    let prefix_nulls: Vec<(Option<i64>, Option<i64>)> = GqlWireRows::decode_blob(prefix_blob)
        .expect("decode rows")
        .rows
        .iter()
        .filter_map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let int_or_null = |name: &str| match columns.get(name).expect("column present") {
                GqlWireValue::Int64(v) => Some(*v),
                GqlWireValue::Null => None,
                other => panic!("{name} must be Int64 or Null, got {other:?}"),
            };
            let rank = int_or_null("rank");
            if rank.is_none() {
                Some((rank, int_or_null("pno")))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        prefix_nulls.len(),
        2,
        "two empty projects contribute one miss each"
    );

    let result = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_ASC_FIRST_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        result.row_count, 44,
        "LIMIT counts null slots from the head"
    );
    assert_eq!(
        result.truncated,
        Some(false),
        "exact rank is never truncated"
    );
    let rows = nested_scored_rows(&result);
    assert_eq!(rows.len(), 44);
    // Null head in prefix order.
    assert_eq!(
        (rows[0].0, rows[0].1, rows[0].2),
        (prefix_nulls[0].0, prefix_nulls[0].1, None),
        "first miss heads in prefix order"
    );
    assert_eq!(
        (rows[1].0, rows[1].1, rows[1].2),
        (prefix_nulls[1].0, prefix_nulls[1].1, None),
        "second miss follows in prefix order"
    );
    // Scored tail ascends with positive scores.
    for window in rows[2..].windows(2) {
        assert!(
            window[0].2.is_some() && window[1].2.is_some(),
            "tail is fully scored"
        );
        assert!(
            window[0].2 <= window[1].2,
            "tail scores ascend: {:?} before {:?}",
            window[0].2,
            window[1].2
        );
        assert!(
            window[0].2.unwrap() > 0.0,
            "matching rows carry positive scores"
        );
    }
    // The scored tail ranks the same rows as the DESC nested frame.
    let desc = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_SCORED_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    let mut desc_keys: Vec<(Option<i64>, Option<i64>)> = nested_scored_rows(&desc)
        .iter()
        .filter(|(_, _, score)| score.is_some())
        .map(|(rank, pno, _)| (*rank, *pno))
        .collect();
    desc_keys.sort();
    let mut asc_keys: Vec<(Option<i64>, Option<i64>)> = rows[2..]
        .iter()
        .map(|(rank, pno, _)| (*rank, *pno))
        .collect();
    asc_keys.sort();
    assert_eq!(
        asc_keys, desc_keys,
        "ASC and DESC nest the same scored rows"
    );

    let replay = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_ASC_FIRST_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        nested_scored_rows(&replay),
        rows,
        "nulls-head replay is deterministic"
    );
}

/// No barrier honors null-first ranking: the mention stays residual and the
/// Router rejects the surviving `TopK` tail fail-closed.
fn nested_scenario_nested_nulls_first_rejected(fixture: &CandidateFixture) {
    let env = &fixture.env;
    let err = raw_gql_query(
        env,
        CANDIDATE_NESTED_FIRST_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    )
    .expect_err("explicit NULLS FIRST must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("did not lower into a TextScan"),
        "unexpected nulls-first rejection: {message}"
    );
}

/// Composes the nested fixture with a second document-less project carrying
/// the SAME `pno` (101) for the first user: the miss group holds two
/// byte-identical `(NULL, 101, NULL)` rows plus `(NULL, 102, NULL)`, so the
/// DISTINCT tail must collapse the duplicate miss while keeping the survivor.
fn seed_nested_distinct_fixture() -> CandidateFixture {
    let fixture = seed_nested_score_fixture();
    let env = &fixture.env;
    let pno_property =
        gleaph_pocket_ic_tests::ensure_property(&env.fed, CANDIDATE_NESTED_PNO_PROPERTY);
    let member_edge = gleaph_pocket_ic_tests::ensure_edge_label(&env.fed, CANDIDATE_MEMBER_EDGE);
    let project_label =
        gleaph_pocket_ic_tests::ensure_vertex_label(&env.fed, CANDIDATE_PROJECT_LABEL).raw();
    let graph = env.fed.graph_source;
    let duplicate = gleaph_pocket_ic_tests::e2e_insert_vertex_with_label_and_property(
        &env.fed,
        graph,
        project_label,
        pno_property.raw(),
        CANDIDATE_NESTED_EMPTY_A,
    )
    .local_vertex_id;
    gleaph_pocket_ic_tests::e2e_insert_edge_with_label(
        &env.fed,
        graph,
        fixture.users[0],
        duplicate,
        member_edge.raw(),
    );
    fixture
}

/// DISTINCT over an OPTIONAL MATCH prefix: the whole-row dedup key is
/// null-safe, so the duplicate miss collapses to one row, scored rows keep
/// their score-separated identity, and the null group still trails in prefix
/// order with NULL scores. Skip/take apply after dedup per the existing rule.
#[test]
fn non_leading_text_candidate_nested_distinct_lifecycle() {
    let fixture = seed_nested_distinct_fixture();
    let env = fixture.env;

    // Baseline without DISTINCT: 42 scored rows plus 3 misses (the 101 miss
    // fanned out twice by the duplicate empty project).
    let base = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_DISTINCT_BASE_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        base.row_count, 45,
        "duplicate miss is kept without DISTINCT"
    );
    let base_rows = nested_scored_rows(&base);
    let base_nulls: Vec<(Option<i64>, Option<i64>)> = base_rows[42..]
        .iter()
        .map(|(rank, pno, score)| {
            assert_eq!(
                (*rank, *score),
                (None, None),
                "miss rows carry no rank/score"
            );
            (*rank, *pno)
        })
        .collect();
    assert_eq!(
        base_nulls,
        vec![(None, Some(101)), (None, Some(101)), (None, Some(102))],
        "miss group holds the duplicate 101 row in prefix order"
    );

    // DISTINCT: the scored fan-out pairs collapse (42 → 21, same as the
    // non-nested DISTINCT contract) and the duplicate miss collapses (3 → 2).
    // A dedup-skipping misimplementation returns 45 rows; a null-dropping one
    // returns 21.
    let distinct = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_DISTINCT_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        distinct.row_count, 23,
        "fan-out pairs and the duplicate miss collapse"
    );
    assert_eq!(
        distinct.truncated,
        Some(false),
        "exact dedup never truncates"
    );
    let rows = nested_scored_rows(&distinct);
    let mut deduped_base: Vec<(Option<i64>, Option<i64>, Option<f64>)> =
        Vec::with_capacity(base_rows.len());
    for row in &base_rows {
        if !deduped_base.contains(row) {
            deduped_base.push(*row);
        }
    }
    assert_eq!(
        rows, deduped_base,
        "DISTINCT keeps first occurrences in rank order with the null group trailing"
    );
    let null_tail: Vec<(Option<i64>, Option<i64>)> = rows[21..]
        .iter()
        .map(|(rank, pno, score)| {
            assert_eq!(*score, None, "miss rows project a NULL score");
            (*rank, *pno)
        })
        .collect();
    assert_eq!(
        null_tail,
        vec![(None, Some(101)), (None, Some(102))],
        "one 101 miss survives in prefix order"
    );

    let replay = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_DISTINCT_QUERY,
        dual_query_params(CANDIDATE_USER_ID, "wombat"),
    );
    assert_eq!(
        nested_scored_rows(&replay),
        rows,
        "nested DISTINCT replay is deterministic"
    );
}

const CANDIDATE_NESTED_THRESHOLD_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank, p.pno AS pno";
const CANDIDATE_NESTED_THRESHOLD_GE_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) >= $t \
     RETURN d.rank AS rank, p.pno AS pno";
const CANDIDATE_NESTED_THRESHOLD_DISTINCT_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN DISTINCT d.rank AS rank, p.pno AS pno";

/// Reads `(rank, pno)` rows of a threshold-only nested query. The rank must be
/// non-null: a leaked miss row would surface here as `Null` and fail loudly.
/// The main project carries no `pno`, so surviving rows all read `None` while
/// a leaked miss would read 101/102.
fn nested_threshold_rows(result: &GqlQueryResult) -> Vec<(i64, Option<i64>)> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let rank = match columns.get("rank").expect("rank column present") {
                GqlWireValue::Int64(rank) => *rank,
                other => panic!("a surviving row must carry a rank, got {other:?}"),
            };
            let pno = match columns.get("pno").expect("pno column present") {
                GqlWireValue::Int64(pno) => Some(*pno),
                GqlWireValue::Null => None,
                other => panic!("pno must be Int64 or Null, got {other:?}"),
            };
            (rank, pno)
        })
        .collect()
}

fn nested_scenario_nested_threshold(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // Calibration: the non-nested threshold frame for the same query text.
    let base = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", -1.0),
    );
    let base_frame = threshold_scored_rows(&base);
    assert_eq!(base_frame.len(), 42, "bio frame holds every candidate row");
    assert_eq!(base.truncated, Some(false), "threshold never truncates");

    // Null drop: every scored row survives, both misses leave (44 would mean
    // TopK-style keep). The surviving rows carry no pno — a leaked miss would
    // read 101/102 and fail the assertion below.
    let all = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_THRESHOLD_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", -1.0),
    );
    let rows = nested_threshold_rows(&all);
    assert_eq!(rows.len(), 42, "null rows drop under three-valued logic");
    assert!(
        rows.iter().all(|(_, pno)| pno.is_none()),
        "no miss row may leak, got: {rows:?}"
    );
    assert_eq!(
        all.truncated,
        Some(false),
        "a drop is filtering, not truncation"
    );
    // Membership and order equal the non-nested frame exactly: the barrier
    // must neither lose a scored row nor reorder the frame.
    assert_eq!(
        rows.iter().map(|(rank, _)| *rank).collect::<Vec<_>>(),
        base_frame.iter().map(|(rank, _)| *rank).collect::<Vec<_>>(),
        "nested frame matches the non-nested threshold frame"
    );

    // Boundary: an interior score splits `>` and `>=` exactly as the base
    // frame predicts.
    let probe = base_frame[10].1;
    let gt = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_THRESHOLD_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", probe),
    );
    let gt_rows = nested_threshold_rows(&gt);
    let gt_expected: Vec<i64> = base_frame
        .iter()
        .filter(|(_, score)| *score > probe)
        .map(|(rank, _)| *rank)
        .collect();
    assert_eq!(
        gt_rows.iter().map(|(rank, _)| *rank).collect::<Vec<_>>(),
        gt_expected,
        "strict bound keeps scores above the probe only"
    );
    let ge = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_THRESHOLD_GE_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", probe),
    );
    let ge_rows = nested_threshold_rows(&ge);
    let ge_expected: Vec<i64> = base_frame
        .iter()
        .filter(|(_, score)| *score >= probe)
        .map(|(rank, _)| *rank)
        .collect();
    assert_eq!(
        ge_rows.iter().map(|(rank, _)| *rank).collect::<Vec<_>>(),
        ge_expected,
        "inclusive bound keeps scores at or above the probe"
    );

    // NaN bound retains nothing: every comparison is UNKNOWN, never an error.
    let nan = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_THRESHOLD_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", f64::NAN),
    );
    assert_eq!(nan.row_count, 0, "NaN bound matches no row");
    assert_eq!(nan.truncated, Some(false));

    // DISTINCT over the dropped set dedups scored duplicates: 42 rows become
    // the 21 distinct documents, with no null group left to collapse.
    let distinct = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_THRESHOLD_DISTINCT_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", -1.0),
    );
    let distinct_rows = nested_threshold_rows(&distinct);
    let mut deduped: Vec<(i64, Option<i64>)> = Vec::with_capacity(rows.len());
    for row in &rows {
        if !deduped.contains(row) {
            deduped.push(*row);
        }
    }
    assert_eq!(distinct_rows, deduped, "DISTINCT dedups the scored set");
    assert_eq!(distinct_rows.len(), 21, "two users fan out to 21 documents");

    // Replay determinism: the drop contract replays row-identical.
    let again = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_THRESHOLD_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", -1.0),
    );
    assert_eq!(
        nested_threshold_rows(&again),
        rows,
        "threshold drop replays deterministically"
    );
}

const CANDIDATE_NESTED_COMPOUND_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 5";
const CANDIDATE_NESTED_COMPOUND_WIDE_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 45";
const CANDIDATE_NESTED_COMPOUND_OFFSET_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 5 OFFSET 3";
const CANDIDATE_NESTED_COMPOUND_DISTINCT_QUERY: &str = "MATCH (u:User {uid:$user_id})-[:MEMBER_OF]->(p:Project) \
     OPTIONAL MATCH (p)-[:HAS_DOCUMENT]->(d:Document) WHERE text_score(d.bio,$q) > $t \
     RETURN DISTINCT d.rank AS rank, text_score(d.bio,$q) AS score ORDER BY score DESC LIMIT 5";

/// Compound over an OPTIONAL MATCH prefix: the barrier drops the two miss
/// rows first, then truncates the scored-only set. The suite reuses the
/// nested doc-less-project fixture (42 scored rows + 2 misses) and the
/// non-nested threshold frame as calibration.
fn nested_scenario_nested_compound(fixture: &CandidateFixture) {
    let env = &fixture.env;

    // Calibration: the non-nested threshold frame for the same query text.
    let frame = threshold_scored_rows(&gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_THRESHOLD_SCORED_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", -1.0),
    ));
    assert_eq!(frame.len(), 42, "full candidate frame");
    let mut distinct: Vec<f64> = frame.iter().map(|(_, score)| *score).collect();
    distinct.sort_by(f64::total_cmp);
    distinct.dedup();
    let bound = distinct[(distinct.len() - 1) / 2];

    // Drop → truncate: LIMIT 5 over the dropped set returns 5 scored rows
    // identical (membership and order) to the non-nested compound frame.
    // Returning rows at all proves the hoist fired (else the residual
    // text_score fails closed); frame equality pins the fused triple and
    // the drop-before-truncate membership.
    let compound = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_COMPOUND_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    );
    assert_eq!(compound.row_count, 5, "truncate keeps 5 scored rows");
    assert_eq!(
        compound.truncated,
        Some(false),
        "exact compound never truncates"
    );
    let expected: Vec<(i64, f64)> = frame
        .iter()
        .filter(|(_, score)| *score > bound)
        .take(5)
        .copied()
        .collect();
    assert_eq!(expected.len(), 5, "calibration must clear the row limit");
    assert_eq!(
        threshold_scored_rows(&compound),
        expected,
        "nested compound matches the non-nested frame"
    );

    // Over-supply: LIMIT 45 returns the 42 scored rows only — the two misses
    // were dropped, never counted, never padded back.
    let wide = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_COMPOUND_WIDE_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", -1.0),
    );
    assert_eq!(wide.row_count, 42, "no null padding past the scored set");
    assert_eq!(wide.truncated, Some(false));
    assert_eq!(
        threshold_scored_rows(&wide),
        frame,
        "wide nested compound matches the full frame"
    );

    // Skip + compound + optional stays rejected (fail-closed, pre-I/O).
    let err = raw_gql_query(
        env,
        CANDIDATE_NESTED_COMPOUND_OFFSET_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    )
    .expect_err("compound OFFSET over an optional prefix must fail closed");
    assert!(
        err.to_string().contains("did not lower into a TextScan"),
        "unexpected offset rejection: {err}"
    );

    // DISTINCT + compound + optional stays rejected (dedup would bypass the
    // row cap).
    let err = raw_gql_query(
        env,
        CANDIDATE_NESTED_COMPOUND_DISTINCT_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    )
    .expect_err("compound DISTINCT over an optional prefix must fail closed");
    assert!(
        err.to_string()
            .contains("supports neither DISTINCT nor OFFSET"),
        "unexpected distinct rejection: {err}"
    );

    // Replay determinism: the drop → truncate order replays row-identical.
    let again = gql_query_with_params_as_admin(
        &env.fed,
        CANDIDATE_NESTED_COMPOUND_QUERY,
        threshold_query_params(CANDIDATE_USER_ID, "wombat", bound),
    );
    assert_eq!(
        threshold_scored_rows(&again),
        expected,
        "compound drop-then-truncate replays deterministically"
    );
}

/// The five read-only nested ordering/shape scenarios share one fixture and one index.
#[test]
fn non_leading_text_candidate_nested_fixture_scenarios() {
    let fixture = seed_nested_score_fixture();
    nested_scenario_nested_nulls_last(&fixture);
    nested_scenario_nested_asc_nulls_first(&fixture);
    nested_scenario_nested_nulls_first_rejected(&fixture);
    nested_scenario_nested_threshold(&fixture);
    nested_scenario_nested_compound(&fixture);
}

// -- Filtered top-k: the plan's filters keep the window (ADR 0078 deepening) ------------------

/// Documents in the filtered corpus: every one holds `wombat`, `i % 7 + 1` times, so scores fall
/// into seven tiers and the filters below cut across them.
const FILTERED_DOCS: i64 = 120;

fn filtered_bio(i: i64) -> String {
    let wombats = vec!["wombat"; usize::try_from(i % 7 + 1).expect("small")].join(" ");
    format!("{wombats} filler{i}")
}

/// One row of the filtered corpus queries.
#[derive(Clone, Debug, PartialEq)]
struct FilteredRow {
    id: String,
    half: i64,
    grp: i64,
    yr: i64,
    score: f64,
}

fn filtered_rows(result: &GqlQueryResult) -> Vec<FilteredRow> {
    let int = |value: Option<&GqlWireValue>| match value {
        Some(GqlWireValue::Int64(n)) => *n,
        other => panic!("integer column, got {other:?}"),
    };
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    GqlWireRows::decode_blob(rows_blob)
        .expect("decode rows")
        .rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<&str, &GqlWireValue> =
                row.columns.iter().map(|(k, v)| (k.as_str(), v)).collect();
            let id = match columns.get("d_id") {
                Some(GqlWireValue::Bytes(bytes)) => {
                    bytes.iter().map(|b| format!("{b:02X}")).collect()
                }
                other => panic!("element id, got {other:?}"),
            };
            let score = match columns.get("score") {
                Some(GqlWireValue::Float64(score)) => *score,
                other => panic!("score, got {other:?}"),
            };
            FilteredRow {
                id,
                half: int(columns.get("half").copied()),
                grp: int(columns.get("grp").copied()),
                yr: int(columns.get("yr").copied()),
                score,
            }
        })
        .collect()
}

fn filtered_query(filter: &str, page: &str) -> String {
    format!(
        "MATCH (d:Document) {filter} \
         RETURN ELEMENT_ID(d) AS d_id, d.half AS half, d.grp AS grp, d.yr AS yr, text_score(d.bio, $query) AS score \
         ORDER BY text_score(d.bio, $query) DESC {page}"
    )
}

fn wombat_params() -> Vec<u8> {
    encode_gql_params_blob(vec![(
        "query".to_string(),
        Value::Text("wombat".to_string()),
    )])
    .expect("encode params")
}

/// Inserts the filtered corpus: `half = i % 2`, `grp = i % 10`, `yr = i`.
fn seed_filtered_corpus(env: &Env) {
    for chunk in (0..FILTERED_DOCS).collect::<Vec<_>>().chunks(20) {
        let patterns: Vec<String> = chunk
            .iter()
            .map(|i| {
                format!(
                    "(:{LABEL} {{{PROPERTY}: '{}', half: {}, grp: {}, yr: {i}}})",
                    filtered_bio(*i),
                    i % 2,
                    i % 10
                )
            })
            .collect();
        gql_mutate_as_admin(
            &env.fed,
            &format!("INSERT {}", patterns.join(", ")),
            &format!("filtered-insert-{}", chunk[0]),
        );
    }
}

fn filtered_truth(env: &Env) -> Vec<FilteredRow> {
    let all = raw_gql_query(env, &filtered_query("", "LIMIT 500"), wombat_params())
        .expect("unfiltered top-k");
    assert_eq!(all.truncated, Some(false));
    let truth = filtered_rows(&all);
    assert_eq!(truth.len(), usize::try_from(FILTERED_DOCS).expect("small"));
    truth
}

fn best_of(
    truth: &[FilteredRow],
    keep: impl Fn(&FilteredRow) -> bool,
    skip: usize,
    take: usize,
) -> Vec<FilteredRow> {
    truth
        .iter()
        .filter(|row| keep(row))
        .skip(skip)
        .take(take)
        .cloned()
        .collect()
}

/// A filter that keeps few of TEXT's best hits still fills `LIMIT k` with the best filtered
/// documents (the scan widens instead of filtering one fixed window), and OFFSET pages through
/// the same order.
#[test]
fn filtered_text_topk_fills_the_window_with_the_best_filtered_documents() {
    let env = bootstrap_env();
    seed_filtered_corpus(&env);
    ready_index_with_writer(&env);
    let truth = filtered_truth(&env);
    let query = |filter: &str, page: &str| {
        raw_gql_query(&env, &filtered_query(filter, page), wombat_params())
            .unwrap_or_else(|e| panic!("{filter} {page}: {e:?}"))
    };

    // A loose filter: half the documents. The first round's ten hits keep about five.
    let loose = query("WHERE d.half = 0", "LIMIT 10");
    assert_eq!(loose.truncated, Some(false));
    assert_eq!(
        filtered_rows(&loose),
        best_of(&truth, |row| row.half == 0, 0, 10)
    );

    // A strict filter: one document of 120; TEXT runs out, so the answer is complete.
    let strict = query("WHERE d.yr = 77", "LIMIT 10");
    assert_eq!(strict.truncated, Some(false));
    assert_eq!(
        filtered_rows(&strict),
        best_of(&truth, |row| row.yr == 77, 0, 10)
    );
    assert_eq!(strict.row_count, 1);

    // OFFSET pages through the filtered order, also past its end.
    let second_page = query("WHERE d.half = 0", "LIMIT 5 OFFSET 5");
    assert_eq!(
        filtered_rows(&second_page),
        best_of(&truth, |row| row.half == 0, 5, 5)
    );
    let past_the_end = query("WHERE d.half = 0", "LIMIT 10 OFFSET 55");
    assert_eq!(
        filtered_rows(&past_the_end),
        best_of(&truth, |row| row.half == 0, 55, 10)
    );
}

// -- Hybrid SEARCH: the TEXT index fused with a vector index by RRF ----------------------------

const HYBRID_VECTOR_INDEX: &str = "hybrid_doc_vec";
/// The first vector index the Router allocates.
const HYBRID_VECTOR_INDEX_ID: u32 = 1;
const HYBRID_DIMS: u16 = 4;

/// An embedding at distance `offset` from the query along every axis.
fn hybrid_embedding(offset: f32) -> Vec<u8> {
    gleaph_pocket_ic_tests::encode_f32_embedding(&[offset; HYBRID_DIMS as usize])
}

/// Stores the embedding of `vertex_id` in the vector canister, as the shard's sync would.
fn seed_hybrid_embedding(env: &Env, vector: Principal, vertex_id: u32, offset: f32) {
    use gleaph_graph_kernel::federation::ShardId;
    use gleaph_graph_kernel::vector_index::{
        VectorCanisterError, VectorEmbeddingSyncOp, VectorEncoding, VectorMetric, VectorSubject,
    };
    let op = VectorEmbeddingSyncOp {
        index_id: HYBRID_VECTOR_INDEX_ID,
        embedding_name_id: 0,
        subject: VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id,
        },
        mutation_id: 1,
        encoding: VectorEncoding::F32,
        dims: HYBRID_DIMS,
        metric: VectorMetric::L2Squared,
        bytes: hybrid_embedding(offset),
        remove: false,
        late: None,
        late_bytes: Vec::new(),
    };
    let bytes = env
        .fed
        .pic
        .update_call(
            vector,
            env.fed.graph_source,
            "vector_upsert",
            Encode!(&op).expect("encode upsert"),
        )
        .expect("vector_upsert call");
    Decode!(&bytes, Result<(), VectorCanisterError>)
        .expect("decode upsert result")
        .expect("seed embedding");
}

fn hybrid_query(output: &str, filter: &str, limit: u32) -> String {
    format!(
        "MATCH (d:{LABEL}) \
         SEARCH d IN ( \
           VECTOR INDEX {HYBRID_VECTOR_INDEX} FOR $vec, \
           TEXT INDEX {INDEX_NAME} FOR $query \
           LIMIT {limit} \
         ) {output} AS score \
         {filter} \
         RETURN d.{PROPERTY} AS bio, score \
         ORDER BY score DESC"
    )
}

fn hybrid_params(query: &str) -> Vec<u8> {
    encode_gql_params_blob(vec![
        ("vec".to_string(), Value::Bytes(hybrid_embedding(0.0))),
        ("query".to_string(), Value::Text(query.to_string())),
    ])
    .expect("encode params")
}

/// `(bio, score)` per row, in order.
fn hybrid_rows(result: &GqlQueryResult) -> Vec<(String, f64)> {
    let rows_blob = result.rows_blob.as_ref().expect("rows blob present");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows");
    wire.rows
        .iter()
        .map(|row| {
            let columns: BTreeMap<String, GqlWireValue> = row
                .columns
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let bio = match columns.get("bio").expect("bio column") {
                GqlWireValue::Text(text) => text.clone(),
                other => panic!("bio must be Text, got {other:?}"),
            };
            let score = match columns.get("score").expect("score column") {
                GqlWireValue::Float64(score) => *score,
                other => panic!("score must be Float64, got {other:?}"),
            };
            (bio, score)
        })
        .collect()
}

/// RRF over ranks in `[vector, text]` (1-based, `None` when absent), with the rank constant 60.
fn rrf(ranks: [Option<u32>; 2]) -> f64 {
    ranks
        .into_iter()
        .flatten()
        .map(|rank| 1.0 / (60.0 + f64::from(rank)))
        .sum()
}

/// Four documents in a TEXT index and a vector index. Vector ranks (nearest first): kangaroo,
/// wombat-koala, koala, wombat-heavy; text ranks for "wombat": wombat-heavy, wombat-koala.
fn hybrid_env() -> Env {
    let env = bootstrap_env();
    // Vector ranks (nearest first): kangaroo, wombat-koala, koala, wombat-heavy.
    // Text ranks for "wombat": wombat-heavy, wombat-koala.
    let heavy = seed_text_vertex(&env, "wombat wombat wombat");
    let kangaroo = seed_text_vertex(&env, "kangaroo");
    let both = seed_text_vertex(&env, "wombat koala");
    let koala = seed_text_vertex(&env, "koala");
    ready_index_with_writer(&env);

    // Provisioned mode: CREATE VECTOR INDEX provisions the vector canister and attaches the shard.
    let index_id = gleaph_pocket_ic_tests::create_vector_index_as_admin(
        &env.fed,
        HYBRID_VECTOR_INDEX,
        LABEL,
        HYBRID_DIMS,
        gleaph_graph_kernel::vector_index::VectorMetric::L2Squared,
        None,
    );
    assert_eq!(index_id, HYBRID_VECTOR_INDEX_ID);
    let vector = gleaph_pocket_ic_tests::list_vector_indexes_as_admin(&env.fed)
        .into_iter()
        .find(|info| info.index_id == index_id)
        .and_then(|info| info.target)
        .expect("CREATE VECTOR INDEX provisions a target");
    gleaph_pocket_ic_tests::activate_vector_target(&env.fed, vector);
    seed_hybrid_embedding(&env, vector, kangaroo, 0.0);
    seed_hybrid_embedding(&env, vector, both, 1.0);
    seed_hybrid_embedding(&env, vector, koala, 2.0);
    seed_hybrid_embedding(&env, vector, heavy, 3.0);

    env
}

/// [`hybrid_query`] fused by rank (RRF).
fn rank_query(output: &str, filter: &str, limit: u32) -> String {
    hybrid_query(output, filter, limit).replace("FOR $query", "FOR $query FUSE BY RANK")
}

#[test]
fn hybrid_search_fuses_text_and_vector_rankings() {
    let env = hybrid_env();
    // Second in both lists beats first in one: RRF rewards agreement.
    let fused = raw_gql_query(&env, &rank_query("SCORE", "", 10), hybrid_params("wombat"))
        .expect("hybrid search");
    // Four documents for LIMIT 10: like a vector SEARCH, a short result says so (ADR 0078).
    assert_eq!(fused.truncated, Some(true));
    assert_eq!(
        hybrid_rows(&fused),
        vec![
            ("wombat koala".to_string(), rrf([Some(2), Some(2)])),
            ("wombat wombat wombat".to_string(), rrf([Some(4), Some(1)])),
            ("kangaroo".to_string(), rrf([Some(1), None])),
            ("koala".to_string(), rrf([Some(3), None])),
        ]
    );

    // LIMIT keeps the fused order's head.
    let top = raw_gql_query(&env, &rank_query("SCORE", "", 2), hybrid_params("wombat"))
        .expect("hybrid top 2");
    assert_eq!(
        hybrid_rows(&top)
            .into_iter()
            .map(|(bio, _)| bio)
            .collect::<Vec<_>>(),
        vec!["wombat koala", "wombat wombat wombat"]
    );

    // A graph filter after SEARCH keeps the best fused rows that pass it.
    let filtered = raw_gql_query(
        &env,
        &rank_query("SCORE", "FILTER d.bio <> 'wombat koala'", 2),
        hybrid_params("wombat"),
    )
    .expect("filtered hybrid search");
    assert_eq!(
        hybrid_rows(&filtered)
            .into_iter()
            .map(|(bio, _)| bio)
            .collect::<Vec<_>>(),
        vec!["wombat wombat wombat", "kangaroo"]
    );

    // A heavier TEXT ranking puts its top hit ahead of the agreement.
    let weighted = raw_gql_query(
        &env,
        &rank_query("SCORE", "", 2).replace("FOR $query", "FOR $query WEIGHT 3"),
        hybrid_params("wombat"),
    )
    .expect("weighted hybrid search");
    assert_eq!(
        hybrid_rows(&weighted),
        vec![
            ("wombat wombat wombat".to_string(), 1.0 / 64.0 + 3.0 / 61.0),
            ("wombat koala".to_string(), 1.0 / 62.0 + 3.0 / 62.0),
        ]
    );
    let zero = raw_gql_query(
        &env,
        &rank_query("SCORE", "", 2).replace("FOR $query", "FOR $query WEIGHT 0"),
        hybrid_params("wombat"),
    )
    .expect_err("a zero weight fails");
    assert!(
        zero.to_string().contains("finite positive number"),
        "unexpected error: {zero}"
    );

    // The fused score has no distance shape, and an unknown TEXT index fails before any call.
    let distance = raw_gql_query(
        &env,
        &rank_query("DISTANCE", "", 10),
        hybrid_params("wombat"),
    )
    .expect_err("a hybrid search binds a score");
    assert!(
        distance.to_string().contains("use SCORE AS"),
        "unexpected error: {distance}"
    );
    let unknown = raw_gql_query(
        &env,
        &rank_query("SCORE", "", 10).replace(INDEX_NAME, "no_such_text_index"),
        hybrid_params("wombat"),
    )
    .expect_err("an unknown TEXT index fails");
    assert!(
        unknown.to_string().contains("no_such_text_index"),
        "unexpected error: {unknown}"
    );
}

/// `search_score_parts` (ADR 0159) as an operator calls it.
fn score_parts(
    env: &Env,
    query: &str,
    params_blob: Vec<u8>,
) -> Result<gleaph_graph_kernel::search_scoring::SearchScoreParts, RouterError> {
    let bytes = env
        .fed
        .pic
        .query_call(
            env.fed.router,
            env.fed.admin,
            "search_score_parts",
            Encode!(
                &query.to_string(),
                &params_blob,
                &gleaph_graph_kernel::search_weights::SearchWeightsPatch::default()
            )
            .expect("encode search_score_parts"),
        )
        .expect("search_score_parts call");
    Decode!(
        &bytes,
        Result<gleaph_graph_kernel::search_scoring::SearchScoreParts, RouterError>
    )
    .expect("decode search_score_parts result")
}

/// `gleaph search tune` re-ranks the parts offline; whatever TEXT share it picks, the parts must
/// rank as the Router ranks the rows once `ALTER VECTOR INDEX` writes that share.
#[test]
fn score_parts_rank_as_the_router_ranks_rows_after_alter() {
    use gleaph_graph_kernel::search_scoring::PartsFusion;
    use gleaph_graph_kernel::search_weights::{SearchWeightsPatch, TextShare};

    let env = hybrid_env();
    let bios: BTreeMap<Vec<u8>, String> = {
        // Every document is in the vector window, so a wide search names them all.
        let result = raw_gql_query(
            &env,
            &hybrid_query("SCORE", "", 10).replace(
                &format!("RETURN d.{PROPERTY} AS bio, score"),
                &format!("RETURN ELEMENT_ID(d) AS id, d.{PROPERTY} AS bio, score"),
            ),
            hybrid_params("wombat"),
        )
        .expect("element ids");
        let wire =
            GqlWireRows::decode_blob(result.rows_blob.as_ref().expect("rows")).expect("decode");
        wire.rows
            .iter()
            .map(|row| {
                let column = |name: &str| {
                    row.columns
                        .iter()
                        .find(|(column, _)| column == name)
                        .map(|(_, value)| value.clone())
                };
                match (column("id"), column("bio")) {
                    (Some(GqlWireValue::Bytes(id)), Some(GqlWireValue::Text(bio))) => (id, bio),
                    other => panic!("unexpected row {other:?}"),
                }
            })
            .collect()
    };
    let query = hybrid_query("SCORE", "", 3);
    let parts = score_parts(&env, &query, hybrid_params("wombat")).expect("parts");
    assert_eq!(parts.index_name, HYBRID_VECTOR_INDEX);
    assert_eq!(parts.limit, 3);
    assert_eq!(parts.vector.len(), 4, "the window is max(LIMIT, 20)");
    assert_eq!(
        parts
            .text
            .as_ref()
            .map(|text| (text.fusion, text.hits.len())),
        Some((PartsFusion::Score, 2))
    );
    assert!(parts.late.is_none() && parts.expand.is_none());

    for (step, share) in [0.1, 0.5, 0.9].into_iter().enumerate() {
        gql_mutate_as_admin(
            &env.fed,
            &format!(
                "ALTER VECTOR INDEX {HYBRID_VECTOR_INDEX} SET OPTIONS {{ hybrid_text_weight: {share} }}"
            ),
            &format!("tune-share-{step}"),
        );
        let rows: Vec<String> =
            hybrid_rows(&raw_gql_query(&env, &query, hybrid_params("wombat")).expect("rows"))
                .into_iter()
                .map(|(bio, _)| bio)
                .collect();
        let weights = parts.weights.patched(&SearchWeightsPatch {
            text_share: TextShare::new(share),
            ..SearchWeightsPatch::default()
        });
        let ranked: Vec<String> = parts
            .ranking(weights)
            .into_iter()
            .map(|vertex| bios[&parts.vertices[vertex as usize]].clone())
            .collect();
        assert_eq!(ranked, rows, "TEXT share {share}");
    }

    // The hand-written ALTERs left no tuning record; `--apply`'s ALTER carries one, stamped with
    // the time and the index's model image.
    assert_eq!(parts.tuned, None);
    gql_mutate_as_admin(
        &env.fed,
        &format!(
            "ALTER VECTOR INDEX {HYBRID_VECTOR_INDEX} SET OPTIONS \
             {{ hybrid_text_weight: 0.4, tuned_questions: 120, tuned_metric: 'ndcg@10' }}"
        ),
        "tune-apply",
    );
    let tuned = score_parts(&env, &query, hybrid_params("wombat")).expect("parts");
    let record = tuned.tuned.expect("a tuning record");
    assert_eq!(
        (record.note.questions(), record.note.metric()),
        (120, "ndcg@10")
    );
    assert!(record.at_ns > 0);
    assert_eq!(record.model_image, tuned.model_image);

    // A statement that fixes a weight leaves nothing to tune.
    let fixed = score_parts(
        &env,
        &query.replace("FOR $query", "FOR $query WEIGHT 3"),
        hybrid_params("wombat"),
    )
    .expect_err("WEIGHT is refused");
    assert!(
        fixed.to_string().contains("remove WEIGHT"),
        "unexpected error: {fixed}"
    );
}
