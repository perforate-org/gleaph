//! ADR 0148: a release may carry one embedding model, and Provision relays it into the
//! Inference canister after installing that canister, unless the canister already holds it.

use super::*;
use crate::canister::embedding_model::seam::{self, RelayCall};
use gleaph_routing_wire::{
    EmbeddingModelId, EmbeddingUploadBegin, EmbeddingUploadChunk, LoadedEmbeddingModel,
};

const MODEL_VERSION: &str = "bekko-embedding-v1-a8m@1";
const IMAGE: [&[u8]; 2] = [&[0x11; 300], &[0x22; 200]];

fn code_artifacts() -> Vec<ArtifactId> {
    vec![
        publish_verified_artifact_for_release(CanisterKind::Router, "0.1.0", vec![b"r0"]),
        publish_verified_artifact_for_release(CanisterKind::Graph, "0.1.0", vec![b"g0"]),
        publish_verified_artifact_for_release(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]),
        publish_verified_artifact_for_release(CanisterKind::VectorCanister, "0.1.0", vec![b"v0"]),
        publish_verified_artifact_for_release(CanisterKind::TextCanister, "0.1.0", vec![b"t0"]),
        publish_verified_artifact_for_release(CanisterKind::Inference, "0.1.0", vec![b"i0"]),
    ]
}

/// Publishes and activates a release whose embedding model is `IMAGE` under `version`.
fn activate_release_with_model(version: &str) -> ArtifactId {
    reset_all_maps();
    seam::reset();
    seed_bootstrap();
    let model = publish_verified_artifact_for_release(
        CanisterKind::EmbeddingModel,
        version,
        IMAGE.to_vec(),
    );
    let mut ids = code_artifacts();
    ids.push(model.clone());
    let r = release_id("release-embedding");
    let manifest = release_publish_with_caller(
        gov(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: ids,
        },
        100,
    )
    .unwrap();
    assert_eq!(manifest.embedding_model_artifact, Some(model.clone()));
    release_activate_with_caller(gov_principal(), ReleaseActivateArgs { release_id: r }, 200)
        .unwrap();
    model
}

fn install(kind: CanisterKind) -> Result<crate::types::ReleaseInstallResult, InstallError> {
    block_on(release_install_with_caller(
        gov_principal(),
        ReleaseInstallArgs {
            target_canister_kind: kind,
            target_canister_id: Some(install_target()),
            install_args: vec![],
            registry_version: 1,
        },
        300,
    ))
}

fn ok() -> Option<Vec<u8>> {
    Some(Encode!(&Ok::<(), String>(())).unwrap())
}

fn loaded(model: Option<LoadedEmbeddingModel>) -> Option<Vec<u8>> {
    Some(Encode!(&model).unwrap())
}

fn call(method: &'static str, args: Vec<u8>) -> RelayCall {
    RelayCall {
        target: install_target(),
        method,
        args,
    }
}

fn wanted(model: &ArtifactId) -> LoadedEmbeddingModel {
    LoadedEmbeddingModel {
        model: EmbeddingModelId::BekkoEmbeddingV1A8m,
        sha256: model.sha256,
    }
}

#[test]
fn release_without_a_model_publishes_and_installs_without_relaying() {
    reset_all_maps();
    seam::reset();
    seed_bootstrap();
    let r = release_id("release-no-model");
    let manifest = release_publish_with_caller(
        gov(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: code_artifacts(),
        },
        100,
    )
    .unwrap();
    assert_eq!(manifest.embedding_model_artifact, None);
    release_activate_with_caller(gov_principal(), ReleaseActivateArgs { release_id: r }, 200)
        .unwrap();

    install(CanisterKind::Inference).unwrap();
    assert!(seam::calls().is_empty());
}

#[test]
fn release_rejects_a_model_artifact_naming_no_known_model() {
    reset_all_maps();
    seed_bootstrap();
    let model = publish_verified_artifact_for_release(
        CanisterKind::EmbeddingModel,
        "no-such-model",
        IMAGE.to_vec(),
    );
    let mut ids = code_artifacts();
    ids.push(model.clone());
    let err = release_publish_with_caller(
        gov(),
        ReleasePublishArgs {
            release_id: release_id("release-bad-model"),
            artifact_ids: ids,
        },
        100,
    )
    .unwrap_err();
    assert_eq!(err, ReleaseError::UnknownEmbeddingModel(model));
}

#[test]
fn release_still_requires_every_code_kind_beside_a_model() {
    reset_all_maps();
    seed_bootstrap();
    let model = publish_verified_artifact_for_release(
        CanisterKind::EmbeddingModel,
        MODEL_VERSION,
        IMAGE.to_vec(),
    );
    let mut ids = code_artifacts();
    ids.pop();
    ids.push(model);
    let err = release_publish_with_caller(
        gov(),
        ReleasePublishArgs {
            release_id: release_id("release-missing-inference"),
            artifact_ids: ids,
        },
        100,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        ReleaseError::IncompleteManifest { missing, .. }
            if missing.len() == 1 && missing[0].canister_kind == CanisterKind::Inference
    ));
}

#[test]
fn installing_inference_streams_the_model_chunk_by_chunk() {
    let model = activate_release_with_model(MODEL_VERSION);
    seam::script(loaded(None));
    seam::script(ok());
    seam::script(ok());
    seam::script(ok());
    seam::script(ok());

    install(CanisterKind::Inference).unwrap();

    assert_eq!(
        seam::calls(),
        vec![
            call("embedding_model", Encode!().unwrap()),
            call(
                "admin_embedding_upload_begin",
                Encode!(&EmbeddingUploadBegin {
                    model: EmbeddingModelId::BekkoEmbeddingV1A8m,
                    image_len: 500,
                    sha256: model.sha256,
                })
                .unwrap()
            ),
            call(
                "admin_embedding_upload_chunk",
                Encode!(&EmbeddingUploadChunk {
                    offset: 0,
                    bytes: IMAGE[0].to_vec(),
                })
                .unwrap()
            ),
            call(
                "admin_embedding_upload_chunk",
                Encode!(&EmbeddingUploadChunk {
                    offset: 300,
                    bytes: IMAGE[1].to_vec(),
                })
                .unwrap()
            ),
            call("admin_embedding_upload_commit", Encode!().unwrap()),
        ]
    );
}

#[test]
fn installing_inference_that_already_holds_the_model_uploads_nothing() {
    let model = activate_release_with_model(MODEL_VERSION);
    seam::script(loaded(Some(wanted(&model))));

    install(CanisterKind::Inference).unwrap();

    assert_eq!(
        seam::calls(),
        vec![call("embedding_model", Encode!().unwrap())]
    );
}

#[test]
fn installing_inference_replaces_a_different_image() {
    let model = activate_release_with_model(MODEL_VERSION);
    let mut older = wanted(&model);
    older.sha256 = [0x99; 32];
    seam::script(loaded(Some(older)));
    for _ in 0..4 {
        seam::script(ok());
    }

    install(CanisterKind::Inference).unwrap();

    assert_eq!(seam::calls().len(), 5);
}

#[test]
fn a_refused_upload_fails_the_install_and_stops_the_relay() {
    let model = activate_release_with_model(MODEL_VERSION);
    seam::script(loaded(None));
    seam::script(Some(
        Encode!(&Err::<(), String>("not a controller".to_owned())).unwrap(),
    ));

    let err = install(CanisterKind::Inference).unwrap_err();

    assert!(matches!(
        &err,
        InstallError::EmbeddingModelRelayFailed(reason) if reason.contains("not a controller")
    ));
    assert_eq!(seam::calls().len(), 2);
    let history = ProvisionArtifactStore::new().audit_history(gov_principal());
    let failed = history
        .iter()
        .rev()
        .find(|e| e.action == crate::types::ArtifactAuditAction::InstallRelease)
        .unwrap();
    assert_eq!(failed.outcome, crate::types::ArtifactAuditOutcome::Failed);
    assert_eq!(failed.artifact_id, Some(model));
}

#[test]
fn installing_another_kind_does_not_relay_the_model() {
    activate_release_with_model(MODEL_VERSION);
    install(CanisterKind::Router).unwrap();
    assert!(seam::calls().is_empty());
}

#[test]
fn the_model_cannot_be_installed_as_code() {
    activate_release_with_model(MODEL_VERSION);
    assert_eq!(
        install(CanisterKind::EmbeddingModel).unwrap_err(),
        InstallError::TargetCanisterKindForbidden(CanisterKind::EmbeddingModel)
    );
    assert!(seam::calls().is_empty());
}

#[test]
fn issuing_an_inference_canister_relays_the_model_before_the_job_completes() {
    let model = activate_release_with_model(MODEL_VERSION);
    seam::script(loaded(Some(wanted(&model))));
    let (deployment_store, store) = init_and_grant(deployment_issuer());
    let req = relay_request(
        vec![test_resource(LogicalResource::Inference)],
        vec![vec![]],
    );

    block_on(accept_envelope_with_caller(
        router_principal(),
        &store,
        &deployment_store,
        req,
        600,
    ))
    .unwrap();

    assert_eq!(relay_job_state(&store), JobState::RouterRegistrationPending);
    assert_eq!(seam::calls().len(), 1);
    assert_eq!(seam::calls()[0].method, "embedding_model");
}

#[test]
fn a_failed_relay_fails_the_issuance_job() {
    activate_release_with_model(MODEL_VERSION);
    let (deployment_store, store) = init_and_grant(deployment_issuer());
    let req = relay_request(
        vec![test_resource(LogicalResource::Inference)],
        vec![vec![]],
    );

    let result = block_on(accept_envelope_with_caller(
        router_principal(),
        &store,
        &deployment_store,
        req,
        600,
    ));

    assert!(
        result.is_ok(),
        "a failed job is reported in its state: {result:?}"
    );
    assert!(matches!(relay_job_state(&store), JobState::Failed { .. }));
}

#[test]
fn the_active_release_serves_its_model_image_chunk_by_chunk() {
    let model = activate_release_with_model(MODEL_VERSION);
    let image = crate::canister::embedding_model::active_image().expect("active image");
    assert_eq!(image.artifact_id, model);
    assert_eq!(image.byte_length, 500);
    assert_eq!(image.chunk_count, 2);
    let mut bytes = Vec::new();
    for chunk_index in 0..image.chunk_count {
        bytes.extend(crate::canister::embedding_model::image_chunk(&model, chunk_index).unwrap());
    }
    assert_eq!(bytes, IMAGE.concat());
    assert_eq!(sha256(&bytes), model.sha256);
    assert!(matches!(
        crate::canister::embedding_model::image_chunk(&model, 2),
        Err(ArtifactError::ChunkOutOfRange { declared: 2, .. })
    ));
}

#[test]
fn code_artifacts_are_not_served_as_model_images() {
    activate_release_with_model(MODEL_VERSION);
    let router = artifact_id_for_kind(CanisterKind::Router, "0.1.0", sha256(b"r0"));
    assert!(matches!(
        crate::canister::embedding_model::image_chunk(&router, 0),
        Err(ArtifactError::UnknownArtifact(_))
    ));
}

#[test]
fn no_image_without_an_active_release_carrying_one() {
    reset_all_maps();
    assert_eq!(crate::canister::embedding_model::active_image(), None);
    seed_active_release();
    assert_eq!(crate::canister::embedding_model::active_image(), None);
}
