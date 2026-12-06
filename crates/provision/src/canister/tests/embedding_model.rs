//! ADR 0148: a release may carry one embedding model, and Provision relays it into the
//! Inference canister after installing that canister, unless the canister already holds it.
//! ADR 0155: the canister keeps up to two images side by side; the release's becomes the default,
//! and an image no index uses is retired through Provision.

use super::*;
use crate::canister::embedding_model::seam::{self, RelayCall};
use crate::types::EmbeddingModelRetireArgs;
use gleaph_routing_wire::{
    EmbeddingImages, EmbeddingModelId, EmbeddingUploadBegin, EmbeddingUploadChunk,
    LoadedEmbeddingModel,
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
            mode: None,
            install_args: vec![],
            registry_version: 1,
        },
        300,
    ))
}

fn ok() -> Option<Vec<u8>> {
    Some(Encode!(&Ok::<(), String>(())).unwrap())
}

/// The `embedding_images` reply of a canister holding `images`, newest first.
fn held(images: Vec<LoadedEmbeddingModel>) -> Option<Vec<u8>> {
    Some(
        Encode!(&EmbeddingImages {
            images,
            numerics: 2,
        })
        .unwrap(),
    )
}

fn other_image(sha: u8) -> LoadedEmbeddingModel {
    LoadedEmbeddingModel {
        model: EmbeddingModelId::BekkoEmbeddingV1A8m,
        sha256: [sha; 32],
    }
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
    seam::script(held(vec![]));
    seam::script(ok());
    seam::script(ok());
    seam::script(ok());
    seam::script(ok());

    install(CanisterKind::Inference).unwrap();

    assert_eq!(
        seam::calls(),
        vec![
            call("embedding_images", Encode!().unwrap()),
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
    seam::script(held(vec![wanted(&model), other_image(0x99)]));

    install(CanisterKind::Inference).unwrap();

    assert_eq!(
        seam::calls(),
        vec![call("embedding_images", Encode!().unwrap())]
    );
}

#[test]
fn installing_inference_adds_the_image_beside_an_older_one() {
    let model = activate_release_with_model(MODEL_VERSION);
    seam::script(held(vec![other_image(0x99)]));
    for _ in 0..4 {
        seam::script(ok());
    }

    install(CanisterKind::Inference).unwrap();

    let calls = seam::calls();
    assert_eq!(calls.len(), 5);
    assert_eq!(calls[1].method, "admin_embedding_upload_begin");
    assert_eq!(calls[4].method, "admin_embedding_upload_commit");
    assert_ne!(model.sha256, [0x99; 32]);
}

#[test]
fn installing_inference_promotes_the_image_it_already_holds_behind_another() {
    let model = activate_release_with_model(MODEL_VERSION);
    seam::script(held(vec![other_image(0x99), wanted(&model)]));
    seam::script(ok());

    install(CanisterKind::Inference).unwrap();

    assert_eq!(
        seam::calls(),
        vec![
            call("embedding_images", Encode!().unwrap()),
            call("admin_embedding_promote", Encode!(&model.sha256).unwrap()),
        ]
    );
}

#[test]
fn installing_inference_with_both_slots_taken_asks_to_retire_one() {
    activate_release_with_model(MODEL_VERSION);
    seam::script(held(vec![other_image(0x98), other_image(0x99)]));

    let err = install(CanisterKind::Inference).unwrap_err();

    assert!(matches!(
        &err,
        InstallError::EmbeddingModelRelayFailed(reason) if reason.contains("retire")
    ));
    assert_eq!(seam::calls().len(), 1);
}

fn retire(caller: Principal, sha256: [u8; 32]) -> Result<(), InstallError> {
    block_on(crate::canister::embedding_model_retire_with_caller(
        caller,
        EmbeddingModelRetireArgs {
            inference_canister_id: install_target(),
            router_canister_id: router_principal(),
            sha256,
        },
        400,
    ))
}

#[test]
fn retiring_an_image_is_governance_only() {
    activate_release_with_model(MODEL_VERSION);
    assert_eq!(
        retire(router_principal(), [0x99; 32]),
        Err(InstallError::Unauthorized)
    );
    assert!(seam::calls().is_empty());
}

#[test]
fn retiring_an_image_an_index_uses_is_refused() {
    activate_release_with_model(MODEL_VERSION);
    seam::script(Some(Encode!(&vec![[0x99u8; 32]]).unwrap()));

    assert_eq!(
        retire(gov_principal(), [0x99; 32]),
        Err(InstallError::EmbeddingModelInUse)
    );
    assert_eq!(seam::calls().len(), 1);
    assert_eq!(seam::calls()[0].target, router_principal());
    assert_eq!(seam::calls()[0].method, "embedding_images_in_use");
}

#[test]
fn retiring_an_unused_image_drops_it_from_the_inference_canister() {
    activate_release_with_model(MODEL_VERSION);
    seam::script(Some(Encode!(&vec![[0x11u8; 32]]).unwrap()));
    seam::script(ok());

    retire(gov_principal(), [0x99; 32]).unwrap();

    assert_eq!(
        seam::calls()[1],
        call("admin_embedding_retire", Encode!(&[0x99u8; 32]).unwrap())
    );
    let history = ProvisionArtifactStore::new().audit_history(gov_principal());
    let last = history.last().unwrap();
    assert_eq!(
        last.action,
        crate::types::ArtifactAuditAction::RetireEmbeddingModel
    );
    assert_eq!(last.outcome, crate::types::ArtifactAuditOutcome::Success);
}

#[test]
fn every_verified_model_image_is_listed() {
    let model = activate_release_with_model(MODEL_VERSION);
    let listed = crate::canister::embedding_model::images();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].artifact_id, model);
}

#[test]
fn a_refused_upload_fails_the_install_and_stops_the_relay() {
    let model = activate_release_with_model(MODEL_VERSION);
    seam::script(held(vec![]));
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
    seam::script(held(vec![wanted(&model)]));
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
    assert_eq!(seam::calls()[0].method, "embedding_images");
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
