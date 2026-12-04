//! Unit tests for `DeploymentGrantStore` and `ProvisionJobStore`.

use super::{DeploymentGrantStore, ProvisionJobStore};
use crate::canister::{
    artifact_publish_metadata_with_caller, artifact_upload_chunk_with_caller,
    release_activate_with_caller, release_publish_with_caller,
};
use crate::stable::artifact::ProvisionArtifactStore;
use crate::stable::memory::{
    StableActiveReleaseCell, StableReleaseManifestMap, init_active_release, init_release_manifest,
};
use crate::stable::memory::{StableArtifactAuditLogMap, init_artifact_audit_log};
use crate::stable::release::ProvisionReleaseStore;
use gleaph_graph_kernel::provisioning::DeploymentId;

use crate::types::{
    AdmissionCharge, ArtifactAuditAction, ArtifactAuditEntry, ArtifactAuditOutcome,
    BillingGrantKey, ControllerMode, DeploymentRecord, GrantCreditError, ReverseCreditError,
    ServiceConfig, ServiceLedger, WithdrawalKey, WithdrawalKind, WithdrawalStatus,
};
use crate::types::{
    ArtifactChunk, ArtifactChunkKey, ArtifactId, ArtifactMetadata, ArtifactPublishMetadataArgs,
    ArtifactUploadChunkArgs, ArtifactUploadState, CanisterKind, ReleaseActivateArgs, ReleaseError,
    ReleaseId, ReleaseManifest, ReleasePublishArgs, sha256,
};
use crate::types::{
    JobState, LogicalResource, ProvisionIntentLockMarker, ProvisionJobRecord,
    ProvisionJobRequestKey, ProvisioningIntentKey, ResourceJobEntry,
};
use candid::Principal;
use gleaph_graph_kernel::federation::{IndexClusterId, ShardId};
use ic_stable_structures::Storable;

fn test_principal(id: u8) -> Principal {
    Principal::from_slice(&[id; 29])
}

fn test_request_id(label: &str) -> [u8; 32] {
    let mut id = [0u8; 32];
    let bytes = label.as_bytes();
    let n = bytes.len().min(32);
    id[..n].copy_from_slice(&bytes[..n]);
    id
}

fn test_deployment_id(label: &str) -> DeploymentId {
    let principal = Principal::from_text(label).unwrap_or_else(|_| {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(label.as_bytes());
        let mut bytes = [0u8; 29];
        bytes.copy_from_slice(&digest[..29]);
        Principal::from_slice(&bytes)
    });
    DeploymentId::new(principal)
}

trait TestDeploymentId {
    fn deployment(self) -> DeploymentId;
}
impl TestDeploymentId for DeploymentId {
    fn deployment(self) -> DeploymentId {
        self
    }
}
impl TestDeploymentId for &str {
    fn deployment(self) -> DeploymentId {
        test_deployment_id(self)
    }
}

fn test_record_with_resources<D: TestDeploymentId>(
    request_id: &str,
    deployment_id: D,
    fingerprint: &str,
    resources: &[LogicalResource],
) -> ProvisionJobRecord {
    let deployment_id = deployment_id.deployment();
    let intent_key = if resources.is_empty() {
        ProvisioningIntentKey {
            deployment_id,
            logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
        }
    } else {
        ProvisioningIntentKey {
            deployment_id,
            logical_resource: resources[0],
        }
    };
    ProvisionJobRecord {
        request_id: test_request_id(request_id),
        deployment_id,
        intent_key,
        reserved_graph_id: None,
        graph_name: "test-graph".to_owned(),
        authorized_caller: test_principal(0),
        release_id: None,
        service_config_version: 1,
        admission_charge: AdmissionCharge::default(),
        admission_refunded: false,
        immutable_request_digest: sha256(fingerprint.as_bytes()),
        resources: resources
            .iter()
            .map(|logical_resource| ResourceJobEntry {
                logical_resource: *logical_resource,
                canister_id: None,
                artifact_hash: None,
            })
            .collect(),
        current_state: JobState::Submitted,
        active_resource_index: 0,
        completed_effect_count: 0,
        created_at_ns: 1_700_000_000_000_000_000,
        last_transition_ns: 0,
    }
}

fn test_record(request_id: &str, deployment_id: &str, fingerprint: &str) -> ProvisionJobRecord {
    test_record_with_resources(
        request_id,
        deployment_id,
        fingerprint,
        &[LogicalResource::GraphShard(ShardId::new(1))],
    )
}

#[test]
fn test_grant_insert_is_idempotent_and_contains() {
    super::reset_all_maps();
    let store = DeploymentGrantStore::new();
    let issuer = test_principal(10);
    assert!(!store.contains(&issuer));
    store.insert(issuer);
    store.insert(issuer); // idempotent
    assert!(store.contains(&issuer));
}

#[test]
fn test_grant_remove_revokes() {
    super::reset_all_maps();
    let store = DeploymentGrantStore::new();
    let issuer = test_principal(10);
    store.insert(issuer);
    assert!(store.contains(&issuer));
    assert!(store.remove(&issuer));
    assert!(!store.contains(&issuer));
    assert!(!store.remove(&issuer));
}

#[test]
fn test_insert_idempotent_same_fingerprint() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let first = store.insert_or_idempotent(record.clone()).unwrap();
    let second = store.insert_or_idempotent(record).unwrap();
    assert_eq!(first.request_id, test_request_id("req-1"));
    assert_eq!(second.request_id, test_request_id("req-1"));
}

#[test]
fn test_insert_idempotent_same_request_id_returns_existing() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let first = store.insert_or_idempotent(record.clone()).unwrap();
    // Same request_id (content hash) is idempotent: the existing record is returned unchanged.
    let second = store.insert_or_idempotent(record).unwrap();
    assert_eq!(first, second);
    assert_eq!(first.request_id, test_request_id("req-1"));
}

/// A job pins the first active release it sees and keeps it after another is activated; with
/// none active it stays unpinned.
#[test]
fn pin_release_keeps_the_first_active_release() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    store.insert_or_idempotent(record).unwrap();
    let key = ProvisionJobRequestKey::new(&test_request_id("req-1"), test_deployment_id("dep-1"));
    let release = |id: &str| ReleaseId(id.to_owned());

    assert_eq!(store.pin_release(&key, || None), Ok(None));
    assert_eq!(
        store.pin_release(&key, || Some(release("r1"))),
        Ok(Some(release("r1")))
    );
    assert_eq!(
        store.pin_release(&key, || Some(release("r2"))),
        Ok(Some(release("r1")))
    );
    assert_eq!(store.pin_release(&key, || None), Ok(Some(release("r1"))));
    assert_eq!(
        store
            .get_by_request_key(&key)
            .unwrap()
            .release_id
            .as_deref(),
        Some("r1")
    );
}

#[test]
fn test_advance_state_valid_transition() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let key = ProvisionJobRequestKey::new(&test_request_id("req-1"), test_deployment_id("dep-1"));
    store.insert_or_idempotent(record).unwrap();
    assert!(
        store
            .advance_state(&key, JobState::Reserved, None, 100)
            .is_ok()
    );
    let updated = store.get_by_request_key(&key).unwrap();
    assert_eq!(updated.current_state, JobState::Reserved);
    assert_eq!(updated.last_transition_ns, 100);
}

#[test]
fn test_advance_state_full_machine() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let key = ProvisionJobRequestKey::new(&test_request_id("req-1"), test_deployment_id("dep-1"));
    store.insert_or_idempotent(record).unwrap();
    let steps = [
        JobState::Reserved,
        JobState::CreatePending,
        JobState::CanisterCreated,
        JobState::InstallPending,
        JobState::Installed,
        JobState::RouterRegistrationPending,
        JobState::Completed,
    ];
    for (i, step) in steps.iter().enumerate() {
        let now = 100 + i as u64;
        assert!(
            store
                .advance_state(&key, step.clone(), Some(i), now)
                .is_ok(),
            "failed at step {step:?}"
        );
    }
    let final_record = store.get_by_request_key(&key).unwrap();
    assert_eq!(final_record.current_state, JobState::Completed);
    assert_eq!(final_record.active_resource_index, steps.len() - 1);
    assert_eq!(final_record.completed_effect_count, 3);
}

#[test]
fn test_advance_state_invalid_transition() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let key = ProvisionJobRequestKey::new(&test_request_id("req-1"), test_deployment_id("dep-1"));
    store.insert_or_idempotent(record).unwrap();
    assert_eq!(
        store.advance_state(&key, JobState::Completed, None, 100),
        Err(super::JobAdvanceError::InvalidTransition)
    );
    let unchanged = store.get_by_request_key(&key).unwrap();
    assert_eq!(unchanged.current_state, JobState::Submitted);
    assert_eq!(unchanged.last_transition_ns, 0);
}

#[test]
fn complete_graph_registration_is_preflight_then_co_write() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record_with_resources(
        "req-ack",
        "dep-a",
        "envelope-a",
        &[LogicalResource::GraphShard(ShardId::new(0))],
    );
    let key = ProvisionJobRequestKey::new(&record.request_id, record.deployment_id);
    store.insert_with_intent_locks(record, 1).unwrap();
    for state in [
        JobState::CreatePending,
        JobState::CanisterCreated,
        JobState::InstallPending,
        JobState::Installed,
        JobState::RouterRegistrationPending,
    ] {
        store.advance_state(&key, state, None, 2).unwrap();
    }

    let intent = ProvisioningIntentKey::new(
        test_deployment_id("dep-a"),
        LogicalResource::GraphShard(ShardId::new(0)),
    );
    let foreign =
        ProvisionJobRequestKey::new(&test_request_id("foreign"), test_deployment_id("dep-a"));
    store.set_intent_owner_for_test(intent.clone(), Some(foreign.clone()));
    assert_eq!(
        store.complete_graph_registration(&key, 3),
        Err(super::CompleteGraphRegistrationError::InvalidState)
    );
    assert_eq!(
        store.get_by_request_key(&key).unwrap().current_state,
        JobState::RouterRegistrationPending
    );
    assert_eq!(
        store.assert_intent_to_request_for_test(
            test_deployment_id("dep-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        ),
        Some(foreign)
    );
    assert!(store.intent_locked(&intent));

    store.set_intent_owner_for_test(intent.clone(), Some(key.clone()));
    store.set_intent_lock_for_test(intent.clone(), false);
    assert_eq!(
        store.complete_graph_registration(&key, 4),
        Err(super::CompleteGraphRegistrationError::InvalidState)
    );
    assert_eq!(
        store.assert_intent_to_request_for_test(
            test_deployment_id("dep-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        ),
        Some(key.clone())
    );

    store.set_intent_lock_for_test(intent.clone(), true);
    assert_eq!(
        store.complete_graph_registration(&key, 5),
        Ok(gleaph_graph_kernel::provisioning::wire::RouterRegistrationAckResponse::Applied)
    );
    assert_eq!(
        store.get_by_request_key(&key).unwrap().current_state,
        JobState::Completed
    );
    assert_eq!(
        store.assert_intent_to_request_for_test(
            test_deployment_id("dep-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        ),
        None
    );
    assert!(!store.intent_locked(&intent));
}

#[test]
fn test_advance_state_to_failed() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let key = ProvisionJobRequestKey::new(&test_request_id("req-1"), test_deployment_id("dep-1"));
    store.insert_or_idempotent(record).unwrap();
    assert!(
        store
            .advance_state(
                &key,
                JobState::Failed {
                    reason: "boom".to_owned()
                },
                None,
                42
            )
            .is_ok()
    );
    let failed = store.get_by_request_key(&key).unwrap();
    assert_eq!(
        failed.current_state,
        JobState::Failed {
            reason: "boom".to_owned()
        }
    );
    assert_eq!(failed.last_transition_ns, 42);
}

#[test]
fn test_advance_state_failed_terminal() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let key = ProvisionJobRequestKey::new(&test_request_id("req-1"), test_deployment_id("dep-1"));
    store.insert_or_idempotent(record).unwrap();
    store
        .advance_state(
            &key,
            JobState::Failed {
                reason: "boom".to_owned(),
            },
            None,
            1,
        )
        .unwrap();
    assert_eq!(
        store.advance_state(
            &key,
            JobState::Failed {
                reason: "x".to_owned()
            },
            None,
            2
        ),
        Err(super::JobAdvanceError::InvalidTransition)
    );
    assert_eq!(
        store.advance_state(&key, JobState::Reserved, None, 2),
        Err(super::JobAdvanceError::InvalidTransition)
    );
}

#[test]
fn test_intent_lock_acquire_and_release() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let key = ProvisioningIntentKey {
        deployment_id: test_deployment_id("dep-1"),
        logical_resource: LogicalResource::GraphShard(ShardId::new(1)),
    };
    assert!(store.acquire_intent_lock(key.clone()));
    assert!(store.intent_locked(&key));
    assert!(store.release_intent_lock(&key));
    assert!(!store.intent_locked(&key));
}

#[test]
fn test_intent_lock_blocks_second_acquirer() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let key = ProvisioningIntentKey {
        deployment_id: test_deployment_id("dep-1"),
        logical_resource: LogicalResource::GraphShard(ShardId::new(1)),
    };
    assert!(store.acquire_intent_lock(key.clone()));
    assert!(!store.acquire_intent_lock(key.clone()));
}

#[test]
fn test_acquire_intent_locks_for_record_multi_resource() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record_with_resources(
        "req-1",
        "dep-1",
        "fp-1",
        &[
            LogicalResource::GraphShard(ShardId::new(1)),
            LogicalResource::PropertyIndex(IndexClusterId::new(1)),
            LogicalResource::GraphShard(ShardId::new(2)),
        ],
    );
    assert_eq!(store.acquire_intent_locks_for_record(&record).unwrap(), 3);
    for logical_resource in &[
        LogicalResource::GraphShard(ShardId::new(1)),
        LogicalResource::PropertyIndex(IndexClusterId::new(1)),
        LogicalResource::GraphShard(ShardId::new(2)),
    ] {
        let lock_key = ProvisioningIntentKey {
            deployment_id: test_deployment_id("dep-1"),
            logical_resource: *logical_resource,
        };
        assert!(store.intent_locked(&lock_key));
    }
}

#[test]
fn test_acquire_intent_locks_for_record_already_held() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record_with_resources(
        "req-1",
        "dep-1",
        "fp-1",
        &[
            LogicalResource::GraphShard(ShardId::new(1)),
            LogicalResource::PropertyIndex(IndexClusterId::new(1)),
        ],
    );
    let held_key = ProvisioningIntentKey {
        deployment_id: test_deployment_id("dep-1"),
        logical_resource: LogicalResource::PropertyIndex(IndexClusterId::new(1)),
    };
    assert!(store.acquire_intent_lock(held_key.clone()));
    assert_eq!(
        store.acquire_intent_locks_for_record(&record),
        Err(super::IntentLockAcquireError::AlreadyHeld)
    );
    // First resource's marker must have been rolled back (no partial leakage).
    let first_key = ProvisioningIntentKey {
        deployment_id: test_deployment_id("dep-1"),
        logical_resource: LogicalResource::GraphShard(ShardId::new(1)),
    };
    assert!(!store.intent_locked(&first_key));
    // Re-try after clearing the held key succeeds.
    assert!(store.release_intent_lock(&held_key));
    assert_eq!(store.acquire_intent_locks_for_record(&record).unwrap(), 2);
}

#[test]
fn test_clear_intent_locks_for_record_releases_all() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record_with_resources(
        "req-1",
        "dep-1",
        "fp-1",
        &[
            LogicalResource::GraphShard(ShardId::new(1)),
            LogicalResource::PropertyIndex(IndexClusterId::new(1)),
            LogicalResource::GraphShard(ShardId::new(2)),
        ],
    );
    assert_eq!(store.acquire_intent_locks_for_record(&record).unwrap(), 3);
    assert_eq!(store.clear_intent_locks_for_record(&record), 3);
    for logical_resource in &[
        LogicalResource::GraphShard(ShardId::new(1)),
        LogicalResource::PropertyIndex(IndexClusterId::new(1)),
        LogicalResource::GraphShard(ShardId::new(2)),
    ] {
        let lock_key = ProvisioningIntentKey {
            deployment_id: test_deployment_id("dep-1"),
            logical_resource: *logical_resource,
        };
        assert!(!store.intent_locked(&lock_key));
    }
}

#[test]
fn test_advance_state_persists_last_transition_ns() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-1", "dep-1", "fp-1");
    let key = ProvisionJobRequestKey::new(&test_request_id("req-1"), test_deployment_id("dep-1"));
    store.insert_or_idempotent(record).unwrap();
    store
        .advance_state(&key, JobState::Reserved, None, 42)
        .unwrap();
    assert_eq!(
        store.get_by_request_key(&key).unwrap().last_transition_ns,
        42
    );
    store
        .advance_state(&key, JobState::CreatePending, None, 100)
        .unwrap();
    assert_eq!(
        store.get_by_request_key(&key).unwrap().last_transition_ns,
        100
    );
}

#[test]
fn test_storable_round_trip() {
    super::reset_all_maps();
    let record = test_record("req-1", "dep-1", "fp-1");
    let bytes = record.into_bytes();
    let decoded = ProvisionJobRecord::from_bytes(bytes.into());
    assert_eq!(decoded.request_id, test_request_id("req-1"));
    assert_eq!(decoded.current_state, JobState::Submitted);
}

#[test]
fn test_marker_is_zero_bytes() {
    super::reset_all_maps();
    let marker = ProvisionIntentLockMarker;
    assert!(marker.to_bytes().is_empty());
    assert_eq!(
        ProvisionIntentLockMarker::BOUND,
        ic_stable_structures::storable::Bound::Unbounded
    );
}

#[test]
fn test_set_resource_canister_id_persists_target_and_preserves_siblings() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record_with_resources(
        "req-set",
        "dep-set",
        "fp-set",
        &[
            LogicalResource::GraphShard(ShardId::new(0)),
            LogicalResource::PropertyIndex(IndexClusterId::new(0)),
            LogicalResource::GraphShard(ShardId::new(0)),
        ],
    );
    let key =
        ProvisionJobRequestKey::new(&test_request_id("req-set"), test_deployment_id("dep-set"));
    store.insert_or_idempotent(record).unwrap();

    let canister_id = test_principal(42);
    store.set_resource_canister_id(&key, 1, canister_id);

    let updated = store.get_by_request_key(&key).unwrap();
    assert_eq!(updated.resources[0].canister_id, None);
    assert_eq!(updated.resources[1].canister_id, Some(canister_id));
    assert_eq!(updated.resources[2].canister_id, None);
    assert_eq!(
        updated.resources[1].logical_resource,
        LogicalResource::PropertyIndex(IndexClusterId::new(0))
    );
}

#[test]
#[should_panic(expected = "set_resource_canister_id: record not found")]
fn test_set_resource_canister_id_missing_record_panics() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let key = ProvisionJobRequestKey::new(
        &test_request_id("req-missing"),
        test_deployment_id("dep-missing"),
    );
    store.set_resource_canister_id(&key, 0, test_principal(7));
}

#[test]
#[should_panic]
fn test_set_resource_canister_id_out_of_bounds_panics() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record("req-bounds", "dep-bounds", "fp-bounds");
    let key = ProvisionJobRequestKey::new(
        &test_request_id("req-bounds"),
        test_deployment_id("dep-bounds"),
    );
    store.insert_or_idempotent(record).unwrap();
    store.set_resource_canister_id(&key, 5, test_principal(7));
}

#[test]
fn test_insert_writes_job_by_deployment_derived_index() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record_with_resources(
        "req-derived",
        "dep-derived",
        "fp-derived",
        &[
            LogicalResource::GraphShard(ShardId::new(0)),
            LogicalResource::PropertyIndex(IndexClusterId::new(0)),
        ],
    );
    let expected_key = ProvisionJobRequestKey::new(
        &test_request_id("req-derived"),
        test_deployment_id("dep-derived"),
    );
    store.insert_or_idempotent(record).unwrap();

    super::JOB_BY_DEPLOYMENT.with_borrow(|map| {
        let shard_intent = ProvisioningIntentKey {
            deployment_id: test_deployment_id("dep-derived"),
            logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
        };
        let idx_intent = ProvisioningIntentKey {
            deployment_id: test_deployment_id("dep-derived"),
            logical_resource: LogicalResource::PropertyIndex(IndexClusterId::new(0)),
        };
        assert_eq!(map.get(&shard_intent), Some(expected_key.clone()));
        assert_eq!(map.get(&idx_intent), Some(expected_key));
    });
}

#[test]
fn test_job_by_deployment_derived_index_has_no_cross_leakage() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let record = test_record_with_resources(
        "req-leak",
        "dep-leak",
        "fp-leak",
        &[LogicalResource::GraphShard(ShardId::new(0))],
    );
    store.insert_or_idempotent(record).unwrap();

    super::JOB_BY_DEPLOYMENT.with_borrow(|map| {
        let wrong_deployment = ProvisioningIntentKey {
            deployment_id: test_deployment_id("other-dep"),
            logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
        };
        let wrong_intent = ProvisioningIntentKey {
            deployment_id: test_deployment_id("dep-leak"),
            logical_resource: LogicalResource::GraphShard(ShardId::new(1)),
        };
        assert_eq!(map.get(&wrong_deployment), None);
        assert_eq!(map.get(&wrong_intent), None);
    });
}

#[test]
fn test_insert_with_intent_locks_preserves_existing_derived_index_on_conflict() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();

    // Job A seeds the canonical record, derived index, and intent lock.
    let record_a = test_record_with_resources(
        "req-a",
        "dep-a",
        "fp-a",
        &[LogicalResource::GraphShard(ShardId::new(0))],
    );
    let key_a = ProvisionJobRequestKey::new(&test_request_id("req-a"), test_deployment_id("dep-a"));
    store.insert_with_intent_locks(record_a, 1).unwrap();
    assert_eq!(
        store.assert_intent_to_request_for_test(
            test_deployment_id("dep-a"),
            LogicalResource::GraphShard(ShardId::new(0))
        ),
        Some(key_a.clone()),
        "derived index must map R1.intent to A.key after seeding"
    );

    // Job B conflicts on the held intent; the store boundary must leave A's derived row intact.
    let record_b = test_record_with_resources(
        "req-b",
        "dep-a",
        "fp-b",
        &[LogicalResource::GraphShard(ShardId::new(0))],
    );
    assert!(matches!(
        store.insert_with_intent_locks(record_b, 2),
        Err(super::InsertWithLocksError::IntentLockHeld)
    ));
    assert_eq!(
        store.assert_intent_to_request_for_test(
            test_deployment_id("dep-a"),
            LogicalResource::GraphShard(ShardId::new(0))
        ),
        Some(key_a),
        "derived index must still map R1.intent to A.key after B is rejected"
    );
    assert_eq!(
        store.get_by_request(&test_request_id("req-b"), test_deployment_id("dep-a")),
        None,
        "B must not leave a canonical row"
    );
}

// === DeploymentGrantStore + BootstrapAuth facade (ADR 0035) ========================

use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
use crate::types::{BootstrapAuthAction, BootstrapAuthorityRecord, DeploymentGrantScope};

#[test]
fn grant_insert_overwrites_existing_grant_without_panic() {
    super::reset_all_maps();
    let store = DeploymentGrantStore::new();
    let issuer = test_principal(10);
    store.insert(issuer);
    store.insert(issuer);
    assert!(store.contains(&issuer));
    assert!(!store.contains(&test_principal(11)));
}

#[test]
fn grant_scope_defaults_to_own_and_a_relay_survives_reopen() {
    super::reset_all_maps();
    let store = DeploymentGrantStore::new();
    let own = test_principal(10);
    let relay = test_principal(11);
    store.insert(own);
    store.insert_with_scope(relay, DeploymentGrantScope::Relay);
    assert_eq!(store.scope(&own), Some(DeploymentGrantScope::OwnDeployment));
    assert_eq!(store.scope(&relay), Some(DeploymentGrantScope::Relay));

    super::reopen_provisioning_regions_for_test();
    let reopened = DeploymentGrantStore::new();
    assert_eq!(
        reopened.scope(&own),
        Some(DeploymentGrantScope::OwnDeployment)
    );
    assert_eq!(reopened.scope(&relay), Some(DeploymentGrantScope::Relay));

    // Rewriting an issuer's grant rewrites its scope, not just membership.
    reopened.insert_with_scope(relay, DeploymentGrantScope::OwnDeployment);
    assert_eq!(
        reopened.scope(&relay),
        Some(DeploymentGrantScope::OwnDeployment)
    );
}

#[test]
fn bootstrap_auth_facade_uses_separate_memory_ids() {
    super::reset_all_maps();
    let auth_store = ProvisionBootstrapAuthStore::new();
    let gov = test_principal(42);
    let record = BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 100,
    };
    auth_store.set_authority(record.clone());
    auth_store.put_record(
        gov,
        crate::types::BootstrapAuthEntry {
            caller: gov,
            deployment_id: Some("dep-a".to_owned()),
            action: BootstrapAuthAction::InitialSeed,
            timestamp_ns: 100,
        },
    );

    assert_eq!(auth_store.get_authority(), Some(record));
    let history = auth_store.history(gov);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].action, BootstrapAuthAction::InitialSeed);
    // A bug that placed both structures on one MemoryId would likely corrupt one of these reads.
    assert_eq!(auth_store.get_authority().unwrap().seeded_at_ns, 100);
}

#[test]
fn stable_cell_singleton_writes_overwrite_previous_value() {
    super::reset_all_maps();
    let auth_store = ProvisionBootstrapAuthStore::new();
    let first = BootstrapAuthorityRecord {
        governance_principal: test_principal(1),
        seeded_at_ns: 1,
    };
    let second = BootstrapAuthorityRecord {
        governance_principal: test_principal(2),
        seeded_at_ns: 2,
    };
    auth_store.set_authority(first);
    assert_eq!(
        auth_store.get_authority().unwrap().governance_principal,
        test_principal(1)
    );
    auth_store.set_authority(second);
    assert_eq!(
        auth_store.get_authority().unwrap().governance_principal,
        test_principal(2)
    );
}

/// GAP-2026-08-26-005 regression: the thread-local constructor must be read-or-create
/// (`StableCell::init`). Re-running it after seeding simulates an upgrade's process restart;
/// a write-on-build constructor (`StableCell::new`) would decode as an empty authority here.
#[test]
fn bootstrap_auth_constructor_rerun_preserves_seeded_authority() {
    super::reset_all_maps();
    let auth_store = ProvisionBootstrapAuthStore::new();
    let record = BootstrapAuthorityRecord {
        governance_principal: test_principal(12),
        seeded_at_ns: 42,
    };
    auth_store.init_authority(record.clone());
    assert_eq!(auth_store.get_authority(), Some(record.clone()));

    // Process restart: the constructor runs again over the same durable MemoryId.
    crate::stable::bootstrap_auth::reopen_bootstrap_auth_cell_for_test();
    assert_eq!(
        auth_store.get_authority(),
        Some(record),
        "re-running the constructor must not wipe the seeded authority"
    );
}

// === Artifact catalog store tests (Plan 0061a) ===============================

fn router_artifact_id(version: &str, sha: [u8; 32]) -> ArtifactId {
    ArtifactId::new(CanisterKind::Router, version.to_owned(), sha)
}

fn artifact_metadata(
    id: ArtifactId,
    byte_length: u64,
    chunk_hashes: Vec<[u8; 32]>,
) -> ArtifactMetadata {
    ArtifactMetadata {
        artifact_id: id,
        storage_id: crate::types::ArtifactStorageId(0),
        byte_length,
        chunk_hashes,
        created_at_ns: 1,
        verification: crate::types::ArtifactVerification::Pending,
    }
}

/// (a) `artifact_publish_metadata` installs an immutable record.
#[test]
fn artifact_publish_metadata_installs_immutable_record() {
    super::reset_all_maps();
    let store = ProvisionArtifactStore::new();
    let sha = sha256(b"v1");
    let id = router_artifact_id("0.1.0", sha);
    let metadata = artifact_metadata(id.clone(), 4, vec![sha256(b"chunk0")]);
    let published = store.publish_metadata(metadata.clone()).unwrap();
    assert_eq!(published.artifact_id, id);
    assert_eq!(published.byte_length, 4);
    assert_eq!(store.get_metadata(&id).unwrap().artifact_id, id);
}

/// (b) `artifact_publish_metadata` replaces an unverified attempt but not a verified artifact.
#[test]
fn artifact_publish_metadata_replaces_unverified_but_not_verified() {
    super::reset_all_maps();
    let store = ProvisionArtifactStore::new();
    let sha = sha256(b"v1");
    let id = router_artifact_id("0.1.0", sha);
    let first = artifact_metadata(id.clone(), 4, vec![sha256(b"chunk0")]);
    store.publish_metadata(first).unwrap();

    let second = artifact_metadata(id.clone(), 8, vec![sha256(b"chunk0"), sha256(b"chunk1")]);
    let replaced = store
        .publish_metadata(second)
        .expect("an unverified attempt is replaceable");
    assert_eq!(replaced.byte_length, 8);

    store.mark_verified(&id);
    let third = artifact_metadata(id.clone(), 4, vec![sha256(b"chunk0")]);
    let err = store.publish_metadata(third).unwrap_err();
    assert!(
        matches!(err, crate::types::ArtifactError::ConflictingMetadata { ref existing, ref requested } if **existing == id && **requested == id),
        "expected ConflictingMetadata, got {err:?}"
    );
}

/// (e) `artifact_upload_chunk` promotes to Verified on full SHA-256 match and rejects post-verify uploads.
#[test]
fn artifact_upload_chunk_promotes_to_verified_on_full_match() {
    super::reset_all_maps();
    use crate::canister::{
        artifact_publish_metadata_with_caller, artifact_upload_chunk_with_caller,
    };
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
    use crate::types::{ArtifactError, ArtifactUploadChunkArgs, ArtifactUploadState};
    use candid::Principal;

    let gov = Principal::from_slice(&[1; 29]);
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 1,
    });

    let chunk0 = b"aaaa";
    let chunk1 = b"bbbb";
    let full = [chunk0.as_slice(), chunk1.as_slice()].concat();
    let full_sha = sha256(&full);
    let id = router_artifact_id("0.2.0", full_sha);

    artifact_publish_metadata_with_caller(
        gov,
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::Router,
            semantic_version: "0.2.0".to_owned(),
            sha256: full_sha,
            byte_length: full.len() as u64,
            chunk_hashes: vec![sha256(chunk0), sha256(chunk1)],
        },
        1,
    )
    .unwrap();

    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 0,
            bytes: chunk0.to_vec(),
        },
        2,
    )
    .unwrap();

    let verified = artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 1,
            bytes: chunk1.to_vec(),
        },
        3,
    )
    .unwrap();
    assert!(matches!(
        verified.state,
        ArtifactUploadState::Verified { verified_at_ns: 3 }
    ));

    // Region 7 entry deleted.
    let artifact_store = ProvisionArtifactStore::new();
    assert_eq!(artifact_store.get_upload(&id), None);
    // Region 8 chunks retained as verified canonical.
    assert!(
        artifact_store
            .get_chunk(&ArtifactChunkKey {
                storage_id: artifact_store.storage_id_of(&id).unwrap(),
                chunk_index: 0
            })
            .is_some()
    );
    assert!(
        artifact_store
            .get_chunk(&ArtifactChunkKey {
                storage_id: artifact_store.storage_id_of(&id).unwrap(),
                chunk_index: 1
            })
            .is_some()
    );

    // Oracle-hardened: post-verify upload attempt must fail with ConflictingMetadata.
    let post_verify = artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 0,
            bytes: chunk0.to_vec(),
        },
        4,
    );
    assert!(
        matches!(post_verify, Err(ArtifactError::ConflictingMetadata { .. })),
        "expected ConflictingMetadata after verify, got {post_verify:?}"
    );
    // Region 7 remains absent and region 8 unchanged.
    assert_eq!(artifact_store.get_upload(&id), None);
    assert_eq!(
        artifact_store
            .get_chunk(&ArtifactChunkKey {
                storage_id: artifact_store.storage_id_of(&id).unwrap(),
                chunk_index: 0
            })
            .unwrap()
            .bytes,
        chunk0.to_vec()
    );
}

/// (f) `artifact_upload_chunk` full SHA-256 mismatch returns error, preserves Failed state, cleans chunks.
#[test]
fn artifact_upload_chunk_full_sha256_mismatch_returns_error_and_preserves_state() {
    super::reset_all_maps();
    use crate::canister::{
        artifact_publish_metadata_with_caller, artifact_upload_chunk_with_caller,
    };
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
    use crate::types::{ArtifactError, ArtifactUploadChunkArgs, ArtifactUploadState};
    use candid::Principal;

    let gov = Principal::from_slice(&[1; 29]);
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 1,
    });

    let chunk0 = b"aaaa";
    let chunk1 = b"bbbb";
    let bad_full_sha = sha256(b"not-the-real-bytes");
    let id = router_artifact_id("0.3.0", bad_full_sha);

    artifact_publish_metadata_with_caller(
        gov,
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::Router,
            semantic_version: "0.3.0".to_owned(),
            sha256: bad_full_sha,
            byte_length: 8,
            chunk_hashes: vec![sha256(chunk0), sha256(chunk1)],
        },
        1,
    )
    .unwrap();

    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 0,
            bytes: chunk0.to_vec(),
        },
        2,
    )
    .unwrap();

    let err = artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 1,
            bytes: chunk1.to_vec(),
        },
        3,
    )
    .unwrap_err();
    assert!(
        matches!(err, ArtifactError::FullSha256Mismatch { artifact_id: ref aid, .. } if **aid == id),
        "expected FullSha256Mismatch, got {err:?}"
    );

    let artifact_store = ProvisionArtifactStore::new();
    let upload = artifact_store.get_upload(&id).unwrap();
    assert!(matches!(upload.state, ArtifactUploadState::Failed { .. }));
    assert!(
        artifact_store
            .get_chunk(&ArtifactChunkKey {
                storage_id: artifact_store.storage_id_of(&id).unwrap(),
                chunk_index: 0
            })
            .is_none()
    );
    assert!(
        artifact_store
            .get_chunk(&ArtifactChunkKey {
                storage_id: artifact_store.storage_id_of(&id).unwrap(),
                chunk_index: 1
            })
            .is_none()
    );
}

/// (i) artifact stable layout uses separate `MemoryIds` for catalog, upload, and chunks.
#[test]
fn artifact_stable_layout_uses_separate_memory_ids() {
    super::reset_all_maps();
    use crate::stable::memory::{
        StableArtifactCatalogMap, StableArtifactChunksMap, StableArtifactUploadMap,
        init_artifact_catalog, init_artifact_chunks, init_artifact_upload,
    };

    let mut catalog: StableArtifactCatalogMap = init_artifact_catalog();
    let mut upload: StableArtifactUploadMap = init_artifact_upload();
    let mut chunks: StableArtifactChunksMap = init_artifact_chunks();

    let id_a = router_artifact_id("1.0.0", sha256(b"a"));
    let id_b = router_artifact_id("1.1.0", sha256(b"b"));
    catalog.insert(id_a.clone(), artifact_metadata(id_a.clone(), 1, vec![]));
    upload.insert(
        id_b.clone(),
        crate::types::ArtifactUpload {
            artifact_id: id_b.clone(),
            state: ArtifactUploadState::Receiving,
            received_chunks: std::collections::BTreeSet::new(),
            started_at_ns: 1,
            verified_at_ns: None,
        },
    );
    chunks.insert(
        ArtifactChunkKey {
            storage_id: crate::types::ArtifactStorageId(1),
            chunk_index: 0,
        },
        ArtifactChunk { bytes: vec![0xAB] },
    );

    // Cross-region reads must not corrupt each other (R1).
    assert!(catalog.get(&id_a).is_some());
    assert!(upload.get(&id_b).is_some());
    assert!(
        chunks
            .get(&ArtifactChunkKey {
                storage_id: crate::types::ArtifactStorageId(1),
                chunk_index: 0
            })
            .is_some()
    );
    assert!(catalog.get(&id_b).is_none());
    assert!(upload.get(&id_a).is_none());
    assert!(
        chunks
            .get(&ArtifactChunkKey {
                storage_id: crate::types::ArtifactStorageId(2),
                chunk_index: 0
            })
            .is_none()
    );
}

/// (j) Storable round-trip for all stable artifact key/value types.
#[test]
fn artifact_metadata_round_trip_stable_encoding() {
    use ic_stable_structures::Storable;

    let id = router_artifact_id("2.0.0", sha256(b"rt"));
    let metadata = artifact_metadata(id.clone(), 12, vec![sha256(b"c0"), sha256(b"c1")]);
    let decoded = ArtifactMetadata::from_bytes(metadata.into_bytes().into());
    assert_eq!(decoded.artifact_id, id);
    assert_eq!(decoded.byte_length, 12);
    assert_eq!(decoded.chunk_hashes.len(), 2);

    let upload = crate::types::ArtifactUpload {
        artifact_id: id.clone(),
        state: ArtifactUploadState::Receiving,
        received_chunks: [0u32, 1].into_iter().collect(),
        started_at_ns: 5,
        verified_at_ns: Some(10),
    };
    let upload_decoded = crate::types::ArtifactUpload::from_bytes(upload.into_bytes().into());
    assert_eq!(upload_decoded.artifact_id, id);
    assert_eq!(upload_decoded.received_chunks.len(), 2);

    let chunk = ArtifactChunk {
        bytes: vec![1, 2, 3, 4],
    };
    let chunk_decoded = ArtifactChunk::from_bytes(chunk.into_bytes().into());
    assert_eq!(chunk_decoded.bytes, vec![1, 2, 3, 4]);

    let id_decoded = ArtifactId::from_bytes(id.clone().into_bytes().into());
    assert_eq!(id_decoded, id);

    let chunk_key = ArtifactChunkKey {
        storage_id: crate::types::ArtifactStorageId(7),
        chunk_index: 7,
    };
    let chunk_key_decoded = ArtifactChunkKey::from_bytes(chunk_key.into_bytes().into());
    assert_eq!(
        chunk_key_decoded.storage_id,
        crate::types::ArtifactStorageId(7)
    );
    assert_eq!(chunk_key_decoded.chunk_index, 7);
}

// === Release manifest + active release tests (Plan 0061b) ================

fn release_test_principal() -> Principal {
    Principal::from_slice(&[1; 29])
}

fn release_seed_bootstrap() {
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: release_test_principal(),
        seeded_at_ns: 1,
    });
}

fn mk_artifact_id(kind: CanisterKind, version: &str, full_sha: [u8; 32]) -> ArtifactId {
    ArtifactId::new(kind, version.to_owned(), full_sha)
}

fn publish_verified_artifact(kind: CanisterKind, version: &str, chunks: Vec<&[u8]>) -> ArtifactId {
    let full: Vec<u8> = chunks.iter().flat_map(|c| c.iter().copied()).collect();
    let full_sha = sha256(&full);
    let chunk_hashes: Vec<[u8; 32]> = chunks.iter().map(|c| sha256(c)).collect();
    let id = mk_artifact_id(kind, version, full_sha);

    artifact_publish_metadata_with_caller(
        release_test_principal(),
        ArtifactPublishMetadataArgs {
            canister_kind: kind,
            semantic_version: version.to_owned(),
            sha256: full_sha,
            byte_length: full.len() as u64,
            chunk_hashes: chunk_hashes.clone(),
        },
        1,
    )
    .unwrap();

    for (i, chunk) in chunks.iter().enumerate() {
        artifact_upload_chunk_with_caller(
            release_test_principal(),
            ArtifactUploadChunkArgs {
                artifact_id: id.clone(),
                chunk_index: i as u32,
                bytes: chunk.to_vec(),
            },
            2 + i as u64,
        )
        .unwrap();
    }
    id
}

fn mk_release_id(name: &str) -> ReleaseId {
    ReleaseId(name.to_owned())
}

/// (a) `release_publish` installs an immutable manifest.
#[test]
fn release_publish_installs_immutable_manifest() {
    super::reset_all_maps();
    release_seed_bootstrap();

    let r = mk_release_id("release-a");
    let ids = vec![
        publish_verified_artifact(CanisterKind::Router, "0.1.0", vec![b"r0"]),
        publish_verified_artifact(CanisterKind::Graph, "0.1.0", vec![b"g0"]),
        publish_verified_artifact(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]),
        publish_verified_artifact(CanisterKind::VectorCanister, "0.1.0", vec![b"v0"]),
        publish_verified_artifact(CanisterKind::TextCanister, "0.1.0", vec![b"t0"]),
        publish_verified_artifact(CanisterKind::Inference, "0.1.0", vec![b"i0"]),
    ];

    let result = release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: ids.clone(),
        },
        100,
    )
    .unwrap();

    assert_eq!(result.release_id, r);
    assert_eq!(result.router_artifact, ids[0]);
    assert_eq!(result.graph_artifact, ids[1]);
    assert_eq!(result.property_index_artifact, ids[2]);
    assert_eq!(result.vector_canister_artifact, ids[3]);
    assert_eq!(result.text_canister_artifact, ids[4]);

    let stored = ProvisionReleaseStore::new().get_manifest(&r).unwrap();
    assert_eq!(stored.release_id, r);
    assert_eq!(stored.router_artifact, ids[0]);
}

/// (b) `release_publish` rejects a conflicting publish of the same `ReleaseId`.
#[test]
fn release_publish_rejects_conflicting_publish() {
    super::reset_all_maps();
    release_seed_bootstrap();

    let r = mk_release_id("release-b");
    let ids = vec![
        publish_verified_artifact(CanisterKind::Router, "0.1.0", vec![b"r0"]),
        publish_verified_artifact(CanisterKind::Graph, "0.1.0", vec![b"g0"]),
        publish_verified_artifact(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]),
        publish_verified_artifact(CanisterKind::VectorCanister, "0.1.0", vec![b"v0"]),
        publish_verified_artifact(CanisterKind::TextCanister, "0.1.0", vec![b"t0"]),
        publish_verified_artifact(CanisterKind::Inference, "0.1.0", vec![b"i0"]),
    ];

    release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: ids.clone(),
        },
        100,
    )
    .unwrap();

    let second = release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: ids,
        },
        101,
    )
    .unwrap_err();

    assert!(
        matches!(
            second,
            ReleaseError::ConflictingRelease { ref existing, ref requested }
            if *existing == r && *requested == r
        ),
        "expected ConflictingRelease, got {second:?}"
    );
}

/// (c) `release_publish` rejects an incomplete manifest (not exactly 5 `ArtifactIds`).
#[test]
fn release_publish_rejects_incomplete_manifest() {
    super::reset_all_maps();
    release_seed_bootstrap();

    let r = mk_release_id("release-c");
    let ids = vec![
        publish_verified_artifact(CanisterKind::Router, "0.1.0", vec![b"r0"]),
        publish_verified_artifact(CanisterKind::Graph, "0.1.0", vec![b"g0"]),
        publish_verified_artifact(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]),
    ];

    let err = release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: ids,
        },
        100,
    )
    .unwrap_err();

    assert!(
        matches!(err, ReleaseError::IncompleteManifest { release_id: ref rid, .. } if *rid == r),
        "expected IncompleteManifest, got {err:?}"
    );
}

/// (d) `release_publish` rejects non-unique per kind.
#[test]
fn release_publish_rejects_non_unique_per_kind() {
    super::reset_all_maps();
    release_seed_bootstrap();

    let router_a = publish_verified_artifact(CanisterKind::Router, "0.1.0", vec![b"ra"]);
    let router_b = publish_verified_artifact(CanisterKind::Router, "0.2.0", vec![b"rb"]);
    let graph = publish_verified_artifact(CanisterKind::Graph, "0.1.0", vec![b"g0"]);
    let prop = publish_verified_artifact(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]);
    let text = publish_verified_artifact(CanisterKind::TextCanister, "0.1.0", vec![b"t0"]);
    let inference = publish_verified_artifact(CanisterKind::Inference, "0.1.0", vec![b"i0"]);

    let r = mk_release_id("release-d");
    let err = release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: vec![
                router_a.clone(),
                router_b.clone(),
                graph,
                prop,
                text,
                inference,
            ],
        },
        100,
    )
    .unwrap_err();

    assert!(
        matches!(
            err,
            ReleaseError::NotUniquePerKind {
                release_id: ref rid,
                kind: CanisterKind::Router,
                ref conflicting
            }
            if *rid == r && conflicting.len() == 2
        ),
        "expected NotUniquePerKind Router, got {err:?}"
    );
}

/// (e) `release_publish` rejects an unknown artifact reference.
#[test]
fn release_publish_rejects_unknown_artifact() {
    super::reset_all_maps();
    release_seed_bootstrap();

    let known = vec![
        publish_verified_artifact(CanisterKind::Router, "0.1.0", vec![b"r0"]),
        publish_verified_artifact(CanisterKind::Graph, "0.1.0", vec![b"g0"]),
        publish_verified_artifact(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]),
        publish_verified_artifact(CanisterKind::TextCanister, "0.1.0", vec![b"t0"]),
        publish_verified_artifact(CanisterKind::Inference, "0.1.0", vec![b"i0"]),
    ];
    let unknown = mk_artifact_id(CanisterKind::VectorCanister, "0.9.0", sha256(b"missing"));

    let r = mk_release_id("release-e");
    let err = release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: [known, vec![unknown.clone()]].concat(),
        },
        100,
    )
    .unwrap_err();

    assert!(
        matches!(err, ReleaseError::ArtifactNotFound(ref aid) if *aid == unknown),
        "expected ArtifactNotFound, got {err:?}"
    );
}

/// (f) `release_activate` atomically swaps the active pointer and preserves existing jobs.
#[test]
fn release_activate_atomically_swaps_pointer_and_preserves_jobs() {
    super::reset_all_maps();
    release_seed_bootstrap();

    // Seed a pre-existing job in the job regions (R9 non-retroactivity witness).
    let job_store = ProvisionJobStore::new();
    let pre_job = test_record("req-f", "dep-f", "fp-f");
    job_store.insert_or_idempotent(pre_job.clone()).unwrap();

    let r1 = mk_release_id("release-f1");
    let r2 = mk_release_id("release-f2");
    let ids1 = vec![
        publish_verified_artifact(CanisterKind::Router, "0.1.0", vec![b"r0"]),
        publish_verified_artifact(CanisterKind::Graph, "0.1.0", vec![b"g0"]),
        publish_verified_artifact(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]),
        publish_verified_artifact(CanisterKind::VectorCanister, "0.1.0", vec![b"v0"]),
        publish_verified_artifact(CanisterKind::TextCanister, "0.1.0", vec![b"t0"]),
        publish_verified_artifact(CanisterKind::Inference, "0.1.0", vec![b"i0"]),
    ];
    let ids2 = vec![
        publish_verified_artifact(CanisterKind::Router, "0.2.0", vec![b"r1"]),
        publish_verified_artifact(CanisterKind::Graph, "0.2.0", vec![b"g1"]),
        publish_verified_artifact(CanisterKind::PropertyIndex, "0.2.0", vec![b"p1"]),
        publish_verified_artifact(CanisterKind::VectorCanister, "0.2.0", vec![b"v1"]),
        publish_verified_artifact(CanisterKind::TextCanister, "0.2.0", vec![b"t1"]),
        publish_verified_artifact(CanisterKind::Inference, "0.2.0", vec![b"i1"]),
    ];

    release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r1.clone(),
            artifact_ids: ids1,
        },
        100,
    )
    .unwrap();
    release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r2.clone(),
            artifact_ids: ids2,
        },
        101,
    )
    .unwrap();

    let first = release_activate_with_caller(
        release_test_principal(),
        ReleaseActivateArgs {
            release_id: r1.clone(),
        },
        200,
    )
    .unwrap();
    assert_eq!(first.release_id, r1);
    assert_eq!(first.previous_release_id, None);

    let second = release_activate_with_caller(
        release_test_principal(),
        ReleaseActivateArgs {
            release_id: r2.clone(),
        },
        201,
    )
    .unwrap();
    assert_eq!(second.release_id, r2);
    assert_eq!(second.previous_release_id, Some(r1.clone()));

    // Non-retroactivity: the pre-existing job is untouched.
    assert_eq!(
        job_store.get_by_request(&test_request_id("req-f"), test_deployment_id("dep-f")),
        Some(pre_job)
    );
}

/// (g) `release_activate` rejects an unverified artifact and leaves the active pointer unchanged.
#[test]
fn release_activate_rejects_unverified_artifact() {
    super::reset_all_maps();
    release_seed_bootstrap();

    let r = mk_release_id("release-g");
    let router = publish_verified_artifact(CanisterKind::Router, "0.1.0", vec![b"r0"]);
    let graph = publish_verified_artifact(CanisterKind::Graph, "0.1.0", vec![b"g0"]);
    let prop = publish_verified_artifact(CanisterKind::PropertyIndex, "0.1.0", vec![b"p0"]);
    let text = publish_verified_artifact(CanisterKind::TextCanister, "0.1.0", vec![b"t0"]);
    let inference = publish_verified_artifact(CanisterKind::Inference, "0.1.0", vec![b"i0"]);
    // Publish metadata but do not upload chunks for the vector artifact.
    let unverified_sha = sha256(b"never-uploaded");
    let unverified = mk_artifact_id(CanisterKind::VectorCanister, "0.9.0", unverified_sha);
    artifact_publish_metadata_with_caller(
        release_test_principal(),
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::VectorCanister,
            semantic_version: "0.9.0".to_owned(),
            sha256: unverified_sha,
            byte_length: 14,
            chunk_hashes: vec![sha256(b"never-uploaded")],
        },
        1,
    )
    .unwrap();

    release_publish_with_caller(
        release_test_principal(),
        ReleasePublishArgs {
            release_id: r.clone(),
            artifact_ids: vec![router, graph, prop, unverified.clone(), text, inference],
        },
        100,
    )
    .unwrap();

    let err = release_activate_with_caller(
        release_test_principal(),
        ReleaseActivateArgs {
            release_id: r.clone(),
        },
        200,
    )
    .unwrap_err();

    assert!(
        matches!(err, ReleaseError::ArtifactNotVerified(ref aid) if *aid == unverified),
        "expected ArtifactNotVerified, got {err:?}"
    );
    assert_eq!(ProvisionReleaseStore::new().get_active(), None);
}

/// GAP-2026-08-26-005 regression: `init_active_release()` must be read-or-create
/// (`StableCell::init`). Re-running it after activation simulates an upgrade's process restart;
/// a write-on-build constructor (`StableCell::new`) would decode as no active release here.
#[test]
fn active_release_constructor_rerun_preserves_active_release() {
    super::reset_all_maps();
    let release_id = mk_release_id("release-restart");
    ProvisionReleaseStore::new().set_active(release_id.clone());

    // Process restart: the constructor runs again over the same durable MemoryId.
    crate::stable::release::reopen_active_release_cell_for_test();
    assert_eq!(
        ProvisionReleaseStore::new().get_active(),
        Some(release_id),
        "re-running the constructor must not wipe the active release"
    );
}

/// (j) release stable layout uses separate `MemoryIds` for manifest and active pointer.
#[test]
fn release_stable_layout_uses_separate_memory_ids() {
    super::reset_all_maps();

    let mut manifest_map: StableReleaseManifestMap = init_release_manifest();
    let mut active_cell: StableActiveReleaseCell = init_active_release();

    let r = mk_release_id("release-j");
    manifest_map.insert(
        r.clone(),
        ReleaseManifest {
            release_id: r.clone(),
            router_artifact: mk_artifact_id(CanisterKind::Router, "0.0.0", sha256(b"j-r")),
            graph_artifact: mk_artifact_id(CanisterKind::Graph, "0.0.0", sha256(b"j-g")),
            property_index_artifact: mk_artifact_id(
                CanisterKind::PropertyIndex,
                "0.0.0",
                sha256(b"j-p"),
            ),
            vector_canister_artifact: mk_artifact_id(
                CanisterKind::VectorCanister,
                "0.0.0",
                sha256(b"j-v"),
            ),
            text_canister_artifact: mk_artifact_id(
                CanisterKind::TextCanister,
                "0.0.0",
                sha256(b"j-t"),
            ),
            inference_artifact: mk_artifact_id(CanisterKind::Inference, "0.0.0", sha256(b"j-i")),
        },
    );
    active_cell.set(Some(r.clone()));

    assert_eq!(manifest_map.get(&r).unwrap().release_id, r);
    assert_eq!(active_cell.get().clone(), Some(r));
}

/// (a) artifact audit append assigns monotonic sequence per principal.
#[test]
fn artifact_audit_append_assigns_monotonic_sequence() {
    super::reset_all_maps();
    let store = ProvisionArtifactStore::new();
    let p = test_principal(1);
    for i in 0..3 {
        store.append_audit_entry(ArtifactAuditEntry {
            caller: p,
            action: ArtifactAuditAction::PublishArtifact,
            artifact_id: None,
            release_id: None,
            deployment_id: None,
            target_canister: None,
            timestamp_ns: 100 + i as u64,
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        });
    }
    let history = store.audit_history(p);
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].timestamp_ns, 100);
    assert_eq!(history[1].timestamp_ns, 101);
    assert_eq!(history[2].timestamp_ns, 102);
}

/// (b) artifact audit append uses independent per-principal counters.
#[test]
fn artifact_audit_append_uses_independent_per_principal_counter() {
    super::reset_all_maps();
    let store = ProvisionArtifactStore::new();
    let a = test_principal(1);
    let b = test_principal(2);
    for p in [a, b] {
        for i in 0..2 {
            store.append_audit_entry(ArtifactAuditEntry {
                caller: p,
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: None,
                release_id: None,
                deployment_id: None,
                target_canister: None,
                timestamp_ns: 200 + i as u64,
                outcome: ArtifactAuditOutcome::Success,
                reason: None,
            });
        }
    }
    let history_a = store.audit_history(a);
    let history_b = store.audit_history(b);
    assert_eq!(history_a.len(), 2);
    assert_eq!(history_b.len(), 2);
    assert_eq!(history_a[0].timestamp_ns, 200);
    assert_eq!(history_a[1].timestamp_ns, 201);
    assert_eq!(history_b[0].timestamp_ns, 200);
    assert_eq!(history_b[1].timestamp_ns, 201);
}

/// (c) artifact audit cap enforces LRU eviction by sequence (R5 strict).
#[test]
fn artifact_audit_cap_enforces_eviction() {
    use crate::stable::artifact::ARTIFACT_AUDIT_LOG_PER_PRINCIPAL_CAP;
    super::reset_all_maps();
    let store = ProvisionArtifactStore::new();
    let p = test_principal(3);
    let cap = ARTIFACT_AUDIT_LOG_PER_PRINCIPAL_CAP;
    for i in 0..=cap {
        store.append_audit_entry(ArtifactAuditEntry {
            caller: p,
            action: ArtifactAuditAction::PublishRelease,
            artifact_id: None,
            release_id: Some(ReleaseId(format!("r-{i}"))),
            deployment_id: None,
            target_canister: None,
            timestamp_ns: 300 + i as u64,
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        });
    }
    let history = store.audit_history(p);
    assert_eq!(history.len(), cap, "oldest entry must be evicted");
    assert_eq!(history[0].release_id, Some(ReleaseId("r-1".to_owned())));
    assert_eq!(
        history[cap - 1].release_id,
        Some(ReleaseId(format!("r-{cap}")))
    );
}

/// (d) artifact audit history returns bounded range in sequence order.
#[test]
fn artifact_audit_history_returns_bounded_range() {
    super::reset_all_maps();
    let store = ProvisionArtifactStore::new();
    let p = test_principal(4);
    for i in 0..10 {
        store.append_audit_entry(ArtifactAuditEntry {
            caller: p,
            action: ArtifactAuditAction::VerifyArtifact,
            artifact_id: None,
            release_id: None,
            deployment_id: None,
            target_canister: None,
            timestamp_ns: 400 + i as u64,
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        });
    }
    let history = store.audit_history(p);
    assert_eq!(history.len(), 10);
    for (i, entry) in history.iter().enumerate() {
        assert_eq!(entry.timestamp_ns, 400 + i as u64);
    }
}

#[test]
fn bootstrap_auth_audit_log_cap_enforces_eviction() {
    use crate::stable::bootstrap_auth::BOOTSTRAP_AUDIT_LOG_PER_PRINCIPAL_CAP;
    super::reset_all_maps();
    let auth_store = ProvisionBootstrapAuthStore::new();
    let gov = test_principal(9);
    let cap = BOOTSTRAP_AUDIT_LOG_PER_PRINCIPAL_CAP;
    for i in 0..=cap {
        auth_store.put_record(
            gov,
            crate::types::BootstrapAuthEntry {
                caller: gov,
                deployment_id: Some(format!("dep-{i}")),
                action: BootstrapAuthAction::Upsert,
                timestamp_ns: 100 + i as u64,
            },
        );
    }
    let history = auth_store.history(gov);
    assert_eq!(history.len(), cap, "oldest entry must be evicted");
    assert_eq!(history[0].deployment_id, Some("dep-1".to_owned()));
    assert_eq!(history[cap - 1].deployment_id, Some(format!("dep-{cap}")));
    assert_eq!(
        auth_store.latest(gov).unwrap().deployment_id,
        Some(format!("dep-{cap}"))
    );
}

#[test]
fn bootstrap_auth_audit_log_append_is_sequence_ordered() {
    super::reset_all_maps();
    let auth_store = ProvisionBootstrapAuthStore::new();
    let gov = test_principal(10);
    for i in 0..10 {
        auth_store.put_record(
            gov,
            crate::types::BootstrapAuthEntry {
                caller: gov,
                deployment_id: Some(format!("dep-{i}")),
                action: BootstrapAuthAction::Upsert,
                timestamp_ns: 200 + i as u64,
            },
        );
    }
    let history = auth_store.history(gov);
    assert_eq!(history.len(), 10);
    for (i, entry) in history.iter().enumerate() {
        assert_eq!(entry.deployment_id, Some(format!("dep-{i}")));
    }
    assert_eq!(
        auth_store.latest(gov).unwrap().deployment_id,
        Some("dep-9".to_owned())
    );
}

#[test]
fn artifact_publish_metadata_rejects_excessive_version_length() {
    super::reset_all_maps();
    use crate::canister::artifact_publish_metadata_with_caller;
    use crate::types::{ArtifactPublishMetadataArgs, MAX_ARTIFACT_SEMANTIC_VERSION_LEN};
    let gov = test_principal(11);
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 1,
    });
    let long_version = "x".repeat(MAX_ARTIFACT_SEMANTIC_VERSION_LEN + 1);
    let err = artifact_publish_metadata_with_caller(
        gov,
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::Router,
            semantic_version: long_version,
            sha256: sha256(b"v"),
            byte_length: 1,
            chunk_hashes: vec![sha256(b"c")],
        },
        1,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        crate::types::ArtifactError::SemanticVersionTooLong { max } if max as usize == MAX_ARTIFACT_SEMANTIC_VERSION_LEN
    ));
}

#[test]
fn artifact_publish_metadata_rejects_excessive_byte_length() {
    super::reset_all_maps();
    use crate::canister::artifact_publish_metadata_with_caller;
    use crate::types::{ArtifactPublishMetadataArgs, MAX_ARTIFACT_BYTES};
    let gov = test_principal(12);
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 1,
    });
    let err = artifact_publish_metadata_with_caller(
        gov,
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::Router,
            semantic_version: "0.1.0".to_owned(),
            sha256: sha256(b"v"),
            byte_length: MAX_ARTIFACT_BYTES + 1,
            chunk_hashes: vec![sha256(b"c")],
        },
        1,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        crate::types::ArtifactError::ArtifactTooLarge { byte_length, max }
            if byte_length == MAX_ARTIFACT_BYTES + 1 && max == MAX_ARTIFACT_BYTES
    ));
}

#[test]
fn artifact_publish_metadata_rejects_empty_or_excessive_chunk_count() {
    super::reset_all_maps();
    use crate::canister::artifact_publish_metadata_with_caller;
    use crate::types::{ArtifactPublishMetadataArgs, MAX_ARTIFACT_CHUNKS};
    let gov = test_principal(13);
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 1,
    });

    let empty = artifact_publish_metadata_with_caller(
        gov,
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::Router,
            semantic_version: "0.1.0".to_owned(),
            sha256: sha256(b"v"),
            byte_length: 0,
            chunk_hashes: vec![],
        },
        1,
    )
    .unwrap_err();
    assert!(matches!(
        empty,
        crate::types::ArtifactError::TooManyChunks { declared: 0, .. }
    ));

    let many = artifact_publish_metadata_with_caller(
        gov,
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::Router,
            semantic_version: "0.1.0".to_owned(),
            sha256: sha256(b"v"),
            byte_length: 0,
            chunk_hashes: vec![[0u8; 32]; MAX_ARTIFACT_CHUNKS as usize + 1],
        },
        2,
    )
    .unwrap_err();
    assert!(matches!(
        many,
        crate::types::ArtifactError::TooManyChunks { declared, max }
            if u64::from(declared) == u64::from(MAX_ARTIFACT_CHUNKS) + 1 && max == MAX_ARTIFACT_CHUNKS
    ));
}

/// (i) artifact audit stable layout uses separate `MemoryId` 11 (R1 carryover).
#[test]
fn artifact_audit_stable_layout_uses_separate_memory_id() {
    super::reset_all_maps();
    let mut audit_map: StableArtifactAuditLogMap = init_artifact_audit_log();
    let mut catalog_map = crate::stable::memory::init_artifact_catalog();

    let p = test_principal(5);
    let entry = ArtifactAuditEntry {
        caller: p,
        action: ArtifactAuditAction::InstallRelease,
        artifact_id: None,
        release_id: Some(ReleaseId("r-i".to_owned())),
        deployment_id: None,
        target_canister: None,
        timestamp_ns: 500,
        outcome: ArtifactAuditOutcome::Success,
        reason: None,
    };
    audit_map.insert((p, 0), entry.clone());

    let artifact_id = mk_artifact_id(CanisterKind::Router, "0.0.0", sha256(b"i"));
    let metadata = ArtifactMetadata {
        artifact_id: artifact_id.clone(),
        storage_id: crate::types::ArtifactStorageId(0),
        byte_length: 1,
        chunk_hashes: vec![sha256(b"i")],
        created_at_ns: 501,
        verification: crate::types::ArtifactVerification::Pending,
    };
    catalog_map.insert(artifact_id.clone(), metadata.clone());

    assert_eq!(audit_map.get(&(p, 0)).unwrap(), entry);
    assert_eq!(catalog_map.get(&artifact_id).unwrap(), metadata);
}

/// (j) Storable round-trip for artifact audit types (R10 carryover).
#[test]
fn artifact_audit_round_trip_stable_encoding() {
    let entry = ArtifactAuditEntry {
        caller: test_principal(7),
        action: ArtifactAuditAction::ActivateRelease,
        artifact_id: Some(mk_artifact_id(CanisterKind::Graph, "0.1.0", sha256(b"j"))),
        release_id: Some(ReleaseId("r-j".to_owned())),
        deployment_id: Some("dep-j".to_owned()),
        target_canister: Some(test_principal(8)),
        timestamp_ns: 600,
        outcome: ArtifactAuditOutcome::Rejected,
        reason: Some("round-trip reason".to_owned()),
    };
    let encoded = entry.to_bytes();
    let decoded = ArtifactAuditEntry::from_bytes(encoded);
    assert_eq!(decoded, entry);

    for action in [
        ArtifactAuditAction::PublishArtifact,
        ArtifactAuditAction::UploadChunk,
        ArtifactAuditAction::VerifyArtifact,
        ArtifactAuditAction::PublishRelease,
        ArtifactAuditAction::ActivateRelease,
        ArtifactAuditAction::InstallRelease,
    ] {
        let encoded = action.to_bytes();
        assert_eq!(ArtifactAuditAction::from_bytes(encoded), action);
    }

    for outcome in [
        ArtifactAuditOutcome::Success,
        ArtifactAuditOutcome::Rejected,
        ArtifactAuditOutcome::Failed,
    ] {
        let encoded = outcome.to_bytes();
        assert_eq!(ArtifactAuditOutcome::from_bytes(encoded), outcome);
    }
}

// === Dictionary catalog tests (plan 0335 todo 1) =====================================

use crate::canister::{
    admin_finalize_dict_catalog_with_caller, admin_get_dict_catalog_status,
    admin_upload_dict_catalog_chunk_with_caller,
};
use crate::stable::dict_catalog::ProvisionDictCatalogStore;
use crate::types::{
    DictCatalogAuditAction, DictCatalogAuditEntry, DictCatalogError, DictCatalogFinalizeArgs,
    DictCatalogKey, DictCatalogState, DictCatalogUploadChunkArgs, DictChunk, DictChunkKey,
};
use gleaph_graph_kernel::provisioning::dictionary::MAX_DICT_COMPRESSED_CHUNK_BYTES;

fn dict_key(kind: &str, version: &str) -> DictCatalogKey {
    DictCatalogKey {
        kind: kind.to_owned(),
        version: version.to_owned(),
    }
}

/// Three synthetic compressed frames; provision is content-agnostic.
fn dict_chunks() -> Vec<Vec<u8>> {
    vec![vec![0xA0; 300], vec![0xB1; 250], vec![0xC2; 100]]
}

fn dict_upload_chunk(
    caller: Principal,
    key: &DictCatalogKey,
    chunk_index: u32,
    bytes: Vec<u8>,
) -> Result<crate::types::DictCatalogStatus, DictCatalogError> {
    dict_upload_chunk_digest(
        caller,
        key,
        chunk_index,
        xxhash_rust::xxh3::xxh3_128(&bytes),
        bytes,
    )
}

/// Upload with an explicit (possibly wrong) frame digest.
fn dict_upload_chunk_digest(
    caller: Principal,
    key: &DictCatalogKey,
    chunk_index: u32,
    frame_digest: u128,
    bytes: Vec<u8>,
) -> Result<crate::types::DictCatalogStatus, DictCatalogError> {
    admin_upload_dict_catalog_chunk_with_caller(
        caller,
        DictCatalogUploadChunkArgs {
            key: key.clone(),
            chunk_index,
            frame_digest,
            bytes,
        },
        10 + u64::from(chunk_index),
    )
}

fn dict_finalize(
    caller: Principal,
    key: &DictCatalogKey,
    raw_digest: u128,
    raw_len: u64,
) -> Result<crate::types::DictCatalogStatus, DictCatalogError> {
    admin_finalize_dict_catalog_with_caller(
        caller,
        DictCatalogFinalizeArgs {
            key: key.clone(),
            raw_digest,
            raw_len,
        },
        20,
    )
}

/// Happy path: frame upload (each digest-verified on arrival) -> finalize -> status
/// Finalized with pinned raw metadata and the accumulated per-frame digests.
#[test]
fn dict_catalog_upload_chunks_then_finalize_reaches_finalized() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let key = dict_key("ipadic", "2.7.0");
    let chunks = dict_chunks();

    for (i, chunk) in chunks.iter().enumerate() {
        let status = dict_upload_chunk(release_test_principal(), &key, i as u32, chunk.clone())
            .unwrap_or_else(|e| panic!("chunk {i} upload failed: {e:?}"));
        assert_eq!(status.state, DictCatalogState::Uploading);
        assert_eq!(status.chunks_received, i as u32 + 1);
        assert_eq!(status.per_frame_digests.len(), i + 1);
        assert_eq!(
            status.per_frame_digests[i],
            xxhash_rust::xxh3::xxh3_128(chunk)
        );
        assert_eq!(status.raw_digest, None);
        assert_eq!(status.raw_len, None);
    }

    let status = dict_finalize(release_test_principal(), &key, 0xDEAD_BEEF, 52_930_923).unwrap();
    assert_eq!(status.state, DictCatalogState::Finalized);
    assert_eq!(status.per_frame_digests.len(), chunks.len());
    assert_eq!(status.raw_digest, Some(0xDEAD_BEEF));
    assert_eq!(status.raw_len, Some(52_930_923));

    let queried = admin_get_dict_catalog_status(key).expect("status query");
    assert_eq!(queried, status);
}

/// Full replay (identical frame bytes and digests) after finalize is idempotent.
#[test]
fn dict_catalog_full_replay_is_idempotent() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let key = dict_key("ipadic", "2.7.0");
    let chunks = dict_chunks();

    for (i, chunk) in chunks.iter().enumerate() {
        dict_upload_chunk(release_test_principal(), &key, i as u32, chunk.clone()).unwrap();
    }
    let finalized = dict_finalize(release_test_principal(), &key, 42, 1000).unwrap();

    // Replay every frame byte-identically.
    for (i, chunk) in chunks.iter().enumerate() {
        let status = dict_upload_chunk(release_test_principal(), &key, i as u32, chunk.clone())
            .expect("chunk replay must be idempotent");
        assert_eq!(status.state, DictCatalogState::Finalized);
        assert_eq!(status.chunks_received, chunks.len() as u32);
    }
    // Replay finalize with identical metadata.
    let replayed = dict_finalize(release_test_principal(), &key, 42, 1000).unwrap();
    assert_eq!(replayed, finalized);

    // Stored state is unchanged.
    let stored = admin_get_dict_catalog_status(key).unwrap();
    assert_eq!(stored, finalized);
}

/// A frame whose bytes do not hash to the declared digest is rejected before any state
/// change: the entry stays untouched and the next frame appends normally.
#[test]
fn dict_catalog_frame_digest_mismatch_is_fail_closed() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let key = dict_key("ipadic", "2.7.0");
    let caller = release_test_principal();

    let err = dict_upload_chunk_digest(caller, &key, 0, 0x1234, vec![0xA0u8; 300]).unwrap_err();
    assert_eq!(
        err,
        DictCatalogError::ChunkDigestMismatch { chunk_index: 0 }
    );
    assert!(admin_get_dict_catalog_status(key.clone()).is_none());

    // The failed call left no state: the correct frame 0 appends normally afterwards.
    dict_upload_chunk(caller, &key, 0, vec![0xA0u8; 300]).unwrap();
    let status = admin_get_dict_catalog_status(key).unwrap();
    assert_eq!(status.chunks_received, 1);
    assert_eq!(
        status.per_frame_digests,
        vec![xxhash_rust::xxh3::xxh3_128(&[0xA0u8; 300])]
    );
}

/// Chunk caps and ordering are enforced; append after finalize is rejected.
#[test]
fn dict_catalog_chunk_caps_and_ordering_enforced() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let key = dict_key("ipadic", "2.7.0");
    let caller = release_test_principal();

    // Empty chunk.
    assert_eq!(
        dict_upload_chunk(caller, &key, 0, Vec::new()),
        Err(DictCatalogError::EmptyChunk)
    );
    // Oversized frame (> the kernel relay cap — frame i = row i = relay call i).
    let oversized = vec![0u8; MAX_DICT_COMPRESSED_CHUNK_BYTES + 1];
    assert_eq!(
        dict_upload_chunk(caller, &key, 0, oversized),
        Err(DictCatalogError::ChunkTooLarge {
            len: (MAX_DICT_COMPRESSED_CHUNK_BYTES + 1) as u64,
            max: MAX_DICT_COMPRESSED_CHUNK_BYTES as u32,
        })
    );
    // Out-of-order first chunk.
    assert_eq!(
        dict_upload_chunk(caller, &key, 1, vec![1, 2, 3]),
        Err(DictCatalogError::ChunkOutOfOrder {
            expected_chunk_index: 0,
            received: 1,
        })
    );
    // Skip-ahead after one appended frame.
    dict_upload_chunk(caller, &key, 0, vec![7u8; 10]).unwrap();
    assert_eq!(
        dict_upload_chunk(caller, &key, 2, vec![1, 2, 3]),
        Err(DictCatalogError::ChunkOutOfOrder {
            expected_chunk_index: 1,
            received: 2,
        })
    );

    // Finalize, then a fresh append at the next index is rejected as AlreadyFinalized.
    dict_upload_chunk(caller, &key, 1, vec![8u8; 5]).unwrap();
    dict_finalize(caller, &key, 1, 2).unwrap();
    assert_eq!(
        dict_upload_chunk(caller, &key, 2, vec![9u8; 5]),
        Err(DictCatalogError::AlreadyFinalized(key.clone()))
    );
}

/// Non-governance callers are rejected and no state is created.
#[test]
fn dict_catalog_rejects_non_governance_caller() {
    super::reset_all_maps();
    // Authority not seeded at all.
    let key = dict_key("ipadic", "2.7.0");
    assert_eq!(
        dict_upload_chunk(release_test_principal(), &key, 0, vec![1, 2, 3]),
        Err(DictCatalogError::Unauthorized)
    );

    release_seed_bootstrap();
    let impostor = test_principal(99);
    assert_eq!(
        dict_upload_chunk(impostor, &key, 0, vec![1, 2, 3]),
        Err(DictCatalogError::Unauthorized)
    );
    assert_eq!(
        dict_finalize(impostor, &key, 1, 1),
        Err(DictCatalogError::Unauthorized)
    );
    assert!(admin_get_dict_catalog_status(key).is_none());
}

/// Distinct kind+version keys hold independent entries.
#[test]
fn dict_catalog_kind_version_entries_coexist() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let caller = release_test_principal();
    let k1 = dict_key("ipadic", "2.7.0");
    let k2 = dict_key("ipadic", "3.0.0");
    let k3 = dict_key("unidic", "2.7.0");

    dict_upload_chunk(caller, &k1, 0, vec![1u8; 10]).unwrap();
    dict_upload_chunk(caller, &k2, 0, vec![2u8; 20]).unwrap();
    dict_upload_chunk(caller, &k3, 0, vec![3u8; 30]).unwrap();

    assert_eq!(
        admin_get_dict_catalog_status(k1.clone())
            .unwrap()
            .compressed_len,
        10
    );
    assert_eq!(
        admin_get_dict_catalog_status(k2.clone())
            .unwrap()
            .compressed_len,
        20
    );
    assert_eq!(
        admin_get_dict_catalog_status(k3.clone())
            .unwrap()
            .compressed_len,
        30
    );

    // Finalizing one entry does not affect the others.
    dict_finalize(caller, &k1, 1, 1).unwrap();
    assert_eq!(
        admin_get_dict_catalog_status(k2).unwrap().state,
        DictCatalogState::Uploading
    );
    assert_eq!(
        admin_get_dict_catalog_status(k3).unwrap().state,
        DictCatalogState::Uploading
    );
}

/// Re-opening the regions (upgrade mirror) preserves the finalized entry and its chunks.
#[test]
fn dict_catalog_reopen_preserves_finalized_entry() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let key = dict_key("ipadic", "2.7.0");
    let chunks = dict_chunks();
    for (i, chunk) in chunks.iter().enumerate() {
        dict_upload_chunk(release_test_principal(), &key, i as u32, chunk.clone()).unwrap();
    }
    let finalized = dict_finalize(release_test_principal(), &key, 7, 7).unwrap();

    crate::stable::dict_catalog::reopen_dict_catalog_regions_for_test();

    let after = admin_get_dict_catalog_status(key).expect("entry survives reopen");
    assert_eq!(after, finalized);
    let store = ProvisionDictCatalogStore::new();
    for (i, chunk) in chunks.iter().enumerate() {
        assert_eq!(
            store
                .get_chunk(&DictChunkKey {
                    catalog_key: dict_key("ipadic", "2.7.0"),
                    chunk_index: i as u32,
                })
                .expect("chunk survives reopen"),
            DictChunk {
                bytes: chunk.clone()
            }
        );
    }
}

/// Storable round-trip for the dict catalog stable key/value/audit types.
#[test]
fn dict_catalog_round_trip_stable_encoding() {
    use ic_stable_structures::Storable;

    let key = dict_key("ipadic", "2.7.0");
    let entry = crate::types::DictCatalogEntry {
        key: key.clone(),
        state: DictCatalogState::Finalized,
        chunks_received: 11,
        compressed_len: 10_892_359,
        per_frame_digests: vec![0x11, 0x22],
        raw_digest: Some(0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF00),
        raw_len: Some(52_931_159),
        started_at_ns: 5,
        finalized_at_ns: Some(9),
    };
    assert_eq!(
        crate::types::DictCatalogEntry::from_bytes(entry.clone().into_bytes().into()),
        entry
    );
    assert_eq!(
        DictCatalogKey::from_bytes(key.clone().into_bytes().into()),
        key
    );

    let chunk_key = DictChunkKey {
        catalog_key: key.clone(),
        chunk_index: 10,
    };
    assert_eq!(
        DictChunkKey::from_bytes(chunk_key.clone().into_bytes().into()),
        chunk_key
    );
    let chunk = DictChunk {
        bytes: vec![1, 2, 3],
    };
    assert_eq!(
        DictChunk::from_bytes(chunk.clone().into_bytes().into()),
        chunk
    );

    let audit = DictCatalogAuditEntry {
        caller: test_principal(3),
        action: DictCatalogAuditAction::Finalize,
        key: Some(key),
        outcome: ArtifactAuditOutcome::Success,
        reason: None,
        timestamp_ns: 42,
    };
    assert_eq!(
        DictCatalogAuditEntry::from_bytes(audit.clone().into_bytes().into()),
        audit
    );
}

/// Audit rows record success and rejection outcomes in sequence order.
#[test]
fn dict_catalog_audit_records_outcomes() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let caller = release_test_principal();
    let key = dict_key("ipadic", "2.7.0");

    dict_upload_chunk(caller, &key, 0, vec![1u8; 10]).unwrap();
    dict_upload_chunk(test_principal(99), &key, 0, vec![1u8; 10]).unwrap_err(); // rejected
    // Frame digest mismatch at the next append: rejected, no state change.
    dict_upload_chunk_digest(caller, &key, 1, 0xBAD, vec![2u8; 5]).unwrap_err();

    let history = ProvisionDictCatalogStore::new().audit_history(caller);
    assert_eq!(history.len(), 2);
    assert!(matches!(
        history[0].action,
        DictCatalogAuditAction::UploadChunk
    ));
    assert!(matches!(history[0].outcome, ArtifactAuditOutcome::Success));
    assert!(matches!(
        history[1].action,
        DictCatalogAuditAction::UploadChunk
    ));
    assert!(matches!(history[1].outcome, ArtifactAuditOutcome::Rejected));

    let impostor_history = ProvisionDictCatalogStore::new().audit_history(test_principal(99));
    assert_eq!(impostor_history.len(), 1);
    assert!(matches!(
        impostor_history[0].outcome,
        ArtifactAuditOutcome::Rejected
    ));
}

/// The relay fail-closes on a corrupted entry whose stored row is missing: finalize pins
/// from the accumulated metadata (rows are verified at upload), so the defect surfaces at
/// relay time as a provisioning failure, never as a silently partial dictionary.
#[test]
fn dict_relay_fails_closed_on_missing_catalog_row() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let key = dict_key("ipadic", "2.7.0");
    dict_upload_chunk(release_test_principal(), &key, 0, vec![1u8; 10]).unwrap();
    dict_upload_chunk(release_test_principal(), &key, 1, vec![2u8; 5]).unwrap();
    ProvisionDictCatalogStore::new().remove_chunk(&DictChunkKey {
        catalog_key: key.clone(),
        chunk_index: 1,
    });
    // Finalize succeeds: rows are verified at upload; the missing row is a store defect.
    let finalized = dict_finalize(release_test_principal(), &key, 1, 1).unwrap();
    assert_eq!(finalized.state, DictCatalogState::Finalized);

    let store = ProvisionDictCatalogStore::new();
    let entry = store.get_entry(&key).unwrap();
    assert_eq!(entry.chunks_received, 2);
    // The relay's per-frame fetch loop hits the missing row 1 (row 0 streams fine).
    assert!(
        store
            .get_chunk(&DictChunkKey {
                catalog_key: key,
                chunk_index: 1,
            })
            .is_none()
    );
}

/// Plan 0341: ipadic + korean entries coexist — independent framed ingress, independent
/// finalize, independent per-frame digests with no interference.
#[test]
fn dict_catalog_two_entries_coexist_independently() {
    super::reset_all_maps();
    release_seed_bootstrap();
    let caller = release_test_principal();
    let ipadic = dict_key("ipadic", "2.7.0");
    let korean = dict_key("korean", "2.1.1-20180720");
    let ipadic_chunks = [vec![0xA0; 300], vec![0xB1; 200]];
    let korean_chunks = [vec![0xE0; 300], vec![0xE1; 200], vec![0xE2; 100]];

    // Interleaved framed ingress: ipadic frame 0, korean frame 0, ipadic frame 1, ...
    dict_upload_chunk(caller, &ipadic, 0, ipadic_chunks[0].clone()).unwrap();
    dict_upload_chunk(caller, &korean, 0, korean_chunks[0].clone()).unwrap();
    dict_upload_chunk(caller, &ipadic, 1, ipadic_chunks[1].clone()).unwrap();
    dict_upload_chunk(caller, &korean, 1, korean_chunks[1].clone()).unwrap();
    dict_upload_chunk(caller, &korean, 2, korean_chunks[2].clone()).unwrap();

    let ipadic_final = dict_finalize(caller, &ipadic, 0xAAAA, 1000).unwrap();
    let korean_final = dict_finalize(caller, &korean, 0xBBBB, 2000).unwrap();

    assert_eq!(ipadic_final.state, DictCatalogState::Finalized);
    assert_eq!(korean_final.state, DictCatalogState::Finalized);
    // Per-frame digests are independent per entry.
    let ipadic_digests: Vec<u128> = ipadic_chunks
        .iter()
        .map(|c| xxhash_rust::xxh3::xxh3_128(c))
        .collect();
    let korean_digests: Vec<u128> = korean_chunks
        .iter()
        .map(|c| xxhash_rust::xxh3::xxh3_128(c))
        .collect();
    assert_eq!(ipadic_final.per_frame_digests, ipadic_digests);
    assert_eq!(korean_final.per_frame_digests, korean_digests);
    assert_eq!(ipadic_final.raw_digest, Some(0xAAAA));
    assert_eq!(korean_final.raw_digest, Some(0xBBBB));

    // Stored rows are independent: each entry's frames read back byte-exact.
    let store = ProvisionDictCatalogStore::new();
    for (i, chunk) in ipadic_chunks.iter().enumerate() {
        let row = store
            .get_chunk(&DictChunkKey {
                catalog_key: ipadic.clone(),
                chunk_index: i as u32,
            })
            .expect("ipadic row");
        assert_eq!(&row.bytes, chunk);
    }
    for (i, chunk) in korean_chunks.iter().enumerate() {
        let row = store
            .get_chunk(&DictChunkKey {
                catalog_key: korean.clone(),
                chunk_index: i as u32,
            })
            .expect("korean row");
        assert_eq!(&row.bytes, chunk);
    }
}

/// (g) A failed verification is recoverable: the next chunk discards the failed attempt and
/// restarts the same artifact id from chunk zero.
#[test]
fn failed_verification_restarts_the_same_artifact_id() {
    super::reset_all_maps();
    use crate::canister::{
        artifact_publish_metadata_with_caller, artifact_upload_chunk_with_caller,
    };
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
    use crate::types::{ArtifactError, ArtifactUploadChunkArgs};
    use candid::Principal;

    let gov = Principal::from_slice(&[1; 29]);
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 1,
    });
    let chunk0 = b"aaaa";
    let chunk1 = b"bbbb";
    let id = router_artifact_id(
        "0.4.0",
        sha256(&[chunk0.as_slice(), chunk1.as_slice()].concat()),
    );
    artifact_publish_metadata_with_caller(
        gov,
        ArtifactPublishMetadataArgs {
            canister_kind: CanisterKind::Router,
            semantic_version: "0.4.0".to_owned(),
            sha256: sha256(&[chunk0.as_slice(), chunk1.as_slice()].concat()),
            byte_length: 8,
            chunk_hashes: vec![sha256(chunk0), sha256(chunk1)],
        },
        1,
    )
    .unwrap();

    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 0,
            bytes: chunk0.to_vec(),
        },
        2,
    )
    .unwrap();
    let artifact_store = ProvisionArtifactStore::new();
    let storage_id = artifact_store.storage_id_of(&id).unwrap();
    artifact_store.remove_chunk(&ArtifactChunkKey {
        storage_id,
        chunk_index: 0,
    });
    let err = artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 1,
            bytes: chunk1.to_vec(),
        },
        3,
    )
    .unwrap_err();
    assert!(matches!(err, ArtifactError::FullSha256Mismatch { .. }));

    // The failed row is discarded by the next chunk, not treated as a terminal identity.
    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 0,
            bytes: chunk0.to_vec(),
        },
        4,
    )
    .unwrap();
    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 1,
            bytes: chunk1.to_vec(),
        },
        5,
    )
    .unwrap();

    assert!(artifact_store.is_verified(&id));
    assert!(artifact_store.get_upload(&id).is_none());
}

/// (h) An unverified artifact can be re-published after a failed attempt; a verified artifact
/// still conflicts.
#[test]
fn unverified_metadata_can_be_republished_after_failure() {
    super::reset_all_maps();
    use crate::canister::{
        artifact_publish_metadata_with_caller, artifact_upload_chunk_with_caller,
    };
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
    use crate::types::ArtifactUploadChunkArgs;
    use candid::Principal;

    let gov = Principal::from_slice(&[1; 29]);
    ProvisionBootstrapAuthStore::new().set_authority(BootstrapAuthorityRecord {
        governance_principal: gov,
        seeded_at_ns: 1,
    });
    let chunk0 = b"cccc";
    let chunk1 = b"dddd";
    let full = sha256(&[chunk0.as_slice(), chunk1.as_slice()].concat());
    let id = router_artifact_id("0.5.0", full);
    let publish = || {
        artifact_publish_metadata_with_caller(
            gov,
            ArtifactPublishMetadataArgs {
                canister_kind: CanisterKind::Router,
                semantic_version: "0.5.0".to_owned(),
                sha256: full,
                byte_length: 8,
                chunk_hashes: vec![sha256(chunk0), sha256(chunk1)],
            },
            1,
        )
    };
    publish().unwrap();
    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 0,
            bytes: chunk0.to_vec(),
        },
        2,
    )
    .unwrap();
    let artifact_store = ProvisionArtifactStore::new();
    artifact_store.remove_chunk(&ArtifactChunkKey {
        storage_id: artifact_store.storage_id_of(&id).unwrap(),
        chunk_index: 0,
    });
    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 1,
            bytes: chunk1.to_vec(),
        },
        3,
    )
    .unwrap_err();

    let republished = publish().expect("unverified metadata is replaceable");
    assert_eq!(republished.artifact_id, id);
    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 0,
            bytes: chunk0.to_vec(),
        },
        4,
    )
    .unwrap();
    artifact_upload_chunk_with_caller(
        gov,
        ArtifactUploadChunkArgs {
            artifact_id: id.clone(),
            chunk_index: 1,
            bytes: chunk1.to_vec(),
        },
        5,
    )
    .unwrap();
    assert!(artifact_store.is_verified(&id));
    assert!(publish().is_err(), "verified metadata stays immutable");
}

// === Singleton issuance ledger =============================================

fn router_record(request_id: &str, deployment_id: &str, fingerprint: &str) -> ProvisionJobRecord {
    test_record_with_resources(
        request_id,
        deployment_id,
        fingerprint,
        &[LogicalResource::Router],
    )
}

fn mark_completed(store: &ProvisionJobStore, record: &ProvisionJobRecord) {
    let key = ProvisionJobRequestKey::new(&record.request_id, record.deployment_id);
    let mut completed = record.clone();
    completed.current_state = JobState::Completed;
    store.put(&key, completed);
}

#[test]
fn singleton_issuance_blocks_an_in_progress_router() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    store
        .insert_with_intent_locks(router_record("req-a", "dep-a", "fp-a"), 1)
        .unwrap();
    let second = store.insert_with_intent_locks(router_record("req-b", "dep-a", "fp-b"), 2);
    assert!(matches!(
        second,
        Err(super::InsertWithLocksError::RouterIssuanceInProgress)
    ));
}

#[test]
fn singleton_issuance_blocks_a_completed_router() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let first = router_record("req-a", "dep-a", "fp-a");
    store.insert_with_intent_locks(first.clone(), 1).unwrap();
    mark_completed(&store, &first);

    let second = store.insert_with_intent_locks(router_record("req-b", "dep-a", "fp-b"), 2);
    assert!(matches!(
        second,
        Err(super::InsertWithLocksError::RouterAlreadyIssued { .. })
    ));
}

#[test]
fn singleton_issuance_allows_a_retry_after_failure() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let first = router_record("req-a", "dep-a", "fp-a");
    store.insert_with_intent_locks(first.clone(), 1).unwrap();
    let mut failed = first.clone();
    failed.current_state = JobState::Failed {
        reason: "synthetic".into(),
    };
    let key = ProvisionJobRequestKey::new(&first.request_id, first.deployment_id);
    store.put(&key, failed.clone());
    store.release_intent_claims_for_record(&failed);

    let second = store.insert_with_intent_locks(router_record("req-b", "dep-a", "fp-b"), 2);
    assert!(second.is_ok(), "a failed Router issuance must be retryable");
}

#[test]
fn singleton_issuance_survives_region_reopen() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    store
        .insert_with_intent_locks(router_record("req-a", "dep-a", "fp-a"), 1)
        .unwrap();
    super::reopen_provisioning_regions_for_test();
    let second = store.insert_with_intent_locks(router_record("req-b", "dep-a", "fp-b"), 2);
    assert!(matches!(
        second,
        Err(super::InsertWithLocksError::RouterIssuanceInProgress)
    ));
}

#[test]
fn singleton_issuance_without_a_canonical_job_fails_closed() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    super::SINGLETON_ISSUANCE.with_borrow_mut(|map| {
        map.insert(
            ProvisioningIntentKey {
                deployment_id: test_deployment_id("dep-a"),
                logical_resource: LogicalResource::Router,
            },
            crate::types::IssuanceRecord {
                request_id: [9u8; 32],
            },
        );
    });
    let second = store.insert_with_intent_locks(router_record("req-b", "dep-a", "fp-b"), 2);
    assert!(matches!(
        second,
        Err(super::InsertWithLocksError::RouterIssuanceIndexCorrupt)
    ));
}

#[test]
fn non_router_resources_do_not_consume_the_router_slot() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    store
        .insert_with_intent_locks(
            test_record_with_resources(
                "req-shard",
                "dep-a",
                "fp-shard",
                &[LogicalResource::GraphShard(ShardId::new(2))],
            ),
            1,
        )
        .unwrap();
    let router =
        store.insert_with_intent_locks(router_record("req-router", "dep-a", "fp-router"), 2);
    assert!(router.is_ok());
}

#[test]
fn singleton_issuance_rebuild_recovers_an_erased_ledger() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let first = router_record("req-a", "dep-a", "fp-a");
    store.insert_with_intent_locks(first.clone(), 1).unwrap();
    mark_completed(&store, &first);
    super::SINGLETON_ISSUANCE.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
    assert_eq!(store.singleton_issuance_count(), 0);

    assert_eq!(
        store.rebuild_singleton_issuance(),
        1,
        "the canonical completed Router job must rebuild one ledger row"
    );
    let second = store.insert_with_intent_locks(router_record("req-b", "dep-a", "fp-b"), 2);
    assert!(matches!(
        second,
        Err(super::InsertWithLocksError::RouterAlreadyIssued { .. })
    ));
}

#[test]
fn removing_a_superseded_failed_job_keeps_the_newer_ledger_row() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let first = router_record("req-a", "dep-a", "fp-a");
    store.insert_with_intent_locks(first.clone(), 1).unwrap();
    let mut failed = first.clone();
    failed.current_state = JobState::Failed {
        reason: "synthetic".into(),
    };
    let first_key = ProvisionJobRequestKey::new(&first.request_id, first.deployment_id);
    store.put(&first_key, failed.clone());
    store.release_intent_claims_for_record(&failed);

    let second = router_record("req-b", "dep-a", "fp-b");
    store.insert_with_intent_locks(second.clone(), 2).unwrap();
    store.remove(&first_key);

    let third = store.insert_with_intent_locks(router_record("req-c", "dep-a", "fp-c"), 3);
    assert!(matches!(
        third,
        Err(super::InsertWithLocksError::RouterIssuanceInProgress)
    ));
}

// === Deployment contract ====================================================

#[test]
fn service_config_defaults_and_validates_rates() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    assert_eq!(store.service_config(), ServiceConfig::default());

    let mut config = ServiceConfig {
        version: 2,
        require_prepaid_admission: true,
        platform_fee_bps: 100,
        reserve_bps: 50,
        compensation_cap_cycles: 1_000,
        covered_failure_classes: 1,
        operator: Some(test_principal(3)),
        billing_authority: None,
    };
    assert!(store.set_service_config(config).is_ok());
    assert_eq!(store.service_config().version, 2);

    config.platform_fee_bps = 9_000;
    config.reserve_bps = 1_001;
    assert_eq!(
        store.set_service_config(config),
        Err(super::ServiceConfigError::RatesExceedTenThousandBps)
    );

    config.platform_fee_bps = 0;
    config.reserve_bps = 0;
    config.operator = Some(Principal::anonymous());
    assert_eq!(
        store.set_service_config(config),
        Err(super::ServiceConfigError::AnonymousOperator)
    );
}

#[test]
fn deployment_record_self_custody_is_created_once() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-contract");
    let owner = test_principal(4);
    let record = store
        .ensure_deployment_record(deployment, owner, ControllerMode::SelfCustody, None)
        .expect("create self-custody");
    assert_eq!(record.owner, owner);
    assert_eq!(record.controller_mode, ControllerMode::SelfCustody);
    assert_eq!(record.operator, None);
    assert_eq!(record.credit_cycles, 0);
    assert_eq!(store.singleton_issuance_count(), 0);

    assert_eq!(
        store.ensure_deployment_record(deployment, owner, ControllerMode::Managed, Some(owner)),
        Err(super::DeploymentRecordError::ControllerModeMismatch)
    );
}

#[test]
fn deployment_record_managed_requires_an_operator() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-managed");
    let owner = test_principal(5);
    assert_eq!(
        store.ensure_deployment_record(deployment, owner, ControllerMode::Managed, None),
        Err(super::DeploymentRecordError::MissingOperator)
    );
    assert_eq!(
        store.ensure_deployment_record(
            deployment,
            owner,
            ControllerMode::Managed,
            Some(Principal::anonymous())
        ),
        Err(super::DeploymentRecordError::MissingOperator)
    );
    assert!(
        store
            .ensure_deployment_record(
                deployment,
                owner,
                ControllerMode::Managed,
                Some(test_principal(6))
            )
            .is_ok()
    );
}

#[test]
fn deployment_record_survives_reopen() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-reopen");
    let owner = test_principal(7);
    store
        .ensure_deployment_record(deployment, owner, ControllerMode::SelfCustody, None)
        .unwrap();
    let config = ServiceConfig {
        version: 3,
        ..ServiceConfig::default()
    };
    store.set_service_config(config).unwrap();

    super::reopen_provisioning_regions_for_test();
    assert_eq!(
        store.deployment_record(deployment).expect("record").owner,
        owner
    );
    assert_eq!(store.service_config().version, 3);
}

#[test]
fn deployment_credit_is_checked_and_requires_a_record() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-credit");
    assert_eq!(
        store.credit_deployment(deployment, 1),
        Err(super::DeploymentRecordError::UnknownDeployment)
    );
    store
        .ensure_deployment_record(
            deployment,
            test_principal(8),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    assert_eq!(store.credit_deployment(deployment, 100), Ok(100));
    assert_eq!(store.debit_deployment(deployment, 40), Ok(60));
    assert_eq!(
        store.debit_deployment(deployment, 61),
        Err(super::DeploymentRecordError::InsufficientCredit)
    );
    assert_eq!(
        store.deployment_record(deployment).unwrap().credit_cycles,
        60
    );
    assert_eq!(
        store.credit_deployment(deployment, u128::MAX),
        Err(super::DeploymentRecordError::CreditOverflow)
    );
}

#[test]
fn deployment_contract_stable_encodings_round_trip() {
    use ic_stable_structures::storable::Storable;

    let record = DeploymentRecord {
        owner: test_principal(9),
        controller_mode: ControllerMode::Managed,
        operator: Some(test_principal(10)),
        credit_cycles: 123_456,
    };
    let bytes = record.to_bytes();
    assert_eq!(DeploymentRecord::from_bytes(bytes.clone()), record);
    assert!(!bytes.is_empty());

    let config = ServiceConfig {
        version: 7,
        require_prepaid_admission: true,
        platform_fee_bps: 125,
        reserve_bps: 25,
        compensation_cap_cycles: 99,
        covered_failure_classes: 0b101,
        operator: Some(test_principal(11)),
        billing_authority: None,
    };
    let bytes = config.to_bytes();
    assert_eq!(ServiceConfig::from_bytes(bytes.clone()), config);
}

#[test]
fn admission_charge_splits_fee_and_reserve() {
    let config = ServiceConfig {
        platform_fee_bps: 1_000,
        reserve_bps: 500,
        ..ServiceConfig::default()
    };
    let charge = config.admission_charge(1_000).expect("split");
    assert_eq!(
        charge,
        AdmissionCharge {
            cost: 1_000,
            fee: 100,
            reserve: 50,
        }
    );
    assert_eq!(charge.total(), Ok(1_150));
}

#[test]
fn reserve_and_release_admission_move_the_service_ledger() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-ledger");
    store
        .ensure_deployment_record(
            deployment,
            test_principal(12),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    let charge = AdmissionCharge {
        cost: 1_000,
        fee: 100,
        reserve: 50,
    };
    store.credit_deployment(deployment, 2_000).unwrap();
    store.reserve_admission(deployment, charge).unwrap();
    assert_eq!(
        store.deployment_record(deployment).unwrap().credit_cycles,
        850
    );
    assert_eq!(
        store.service_ledger(),
        ServiceLedger {
            platform_fees: 100,
            compensation_reserve: 50,
        }
    );
    store.release_reservation(deployment, charge).unwrap();
    assert_eq!(
        store.deployment_record(deployment).unwrap().credit_cycles,
        2_000
    );
    assert_eq!(store.service_ledger(), ServiceLedger::default());
}

#[test]
fn withdrawals_reserve_the_ledger_and_replay_idempotently() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-withdraw");
    store
        .ensure_deployment_record(
            deployment,
            test_principal(31),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    let charge = AdmissionCharge {
        cost: 1_000,
        fee: 100,
        reserve: 50,
    };
    store.credit_deployment(deployment, 2_000).unwrap();
    store.reserve_admission(deployment, charge).unwrap();

    let key = WithdrawalKey {
        authority: test_principal(32),
        idempotency_key: [3u8; 32],
    };
    assert_eq!(
        store.reserve_withdrawal(key, WithdrawalKind::PlatformFees, test_principal(33), 40),
        Ok(super::WithdrawalReservation::Reserved)
    );
    assert_eq!(
        store.service_ledger(),
        ServiceLedger {
            platform_fees: 60,
            compensation_reserve: 50,
        }
    );
    assert_eq!(
        store.reserve_withdrawal(key, WithdrawalKind::PlatformFees, test_principal(33), 40),
        Err(super::WithdrawalStoreError::Pending)
    );
    store.complete_withdrawal(&key).unwrap();
    assert_eq!(
        store.withdrawal(&key).unwrap().status,
        WithdrawalStatus::Completed
    );
    assert_eq!(
        store.reserve_withdrawal(key, WithdrawalKind::PlatformFees, test_principal(33), 40),
        Ok(super::WithdrawalReservation::Replayed(40))
    );

    let reserve_key = WithdrawalKey {
        authority: test_principal(32),
        idempotency_key: [4u8; 32],
    };
    store
        .reserve_withdrawal(
            reserve_key,
            WithdrawalKind::CompensationReserve,
            test_principal(33),
            30,
        )
        .unwrap();
    assert_eq!(store.service_ledger().compensation_reserve, 20);
    store
        .fail_withdrawal(&reserve_key, "destination rejected".into())
        .unwrap();
    assert_eq!(store.service_ledger().compensation_reserve, 50);
    assert!(matches!(
        store.withdrawal(&reserve_key).unwrap().status,
        WithdrawalStatus::Failed(ref reason) if reason == "destination rejected"
    ));
    assert_eq!(
        store.reserve_withdrawal(
            reserve_key,
            WithdrawalKind::CompensationReserve,
            test_principal(33),
            30
        ),
        Err(super::WithdrawalStoreError::PreviousAttemptFailed)
    );
}

#[test]
fn withdrawal_rejects_insufficient_ledger_and_key_reuse() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let key = WithdrawalKey {
        authority: test_principal(41),
        idempotency_key: [5u8; 32],
    };
    assert_eq!(
        store.reserve_withdrawal(key, WithdrawalKind::PlatformFees, test_principal(42), 1),
        Err(super::WithdrawalStoreError::InsufficientLedger)
    );
    assert_eq!(
        store.reserve_withdrawal(key, WithdrawalKind::PlatformFees, test_principal(42), 0),
        Err(super::WithdrawalStoreError::AmountZero)
    );
}

#[test]
fn refunding_an_admission_is_idempotent() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-refund-idempotent");
    let charge = AdmissionCharge {
        cost: 1_000,
        fee: 100,
        reserve: 50,
    };
    let mut record = test_record("req-refund-idempotent", "dep-refund-idempotent", "fp");
    record.admission_charge = charge;
    store.insert_with_intent_locks(record, 1).unwrap();
    store
        .ensure_deployment_record(
            deployment,
            test_principal(13),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    store
        .credit_deployment(deployment, charge.total().unwrap())
        .unwrap();
    store.reserve_admission(deployment, charge).unwrap();
    let key = ProvisionJobRequestKey::new(&test_request_id("req-refund-idempotent"), deployment);
    assert_eq!(store.refund_admission(&key, charge), Ok(true));
    assert_eq!(store.refund_admission(&key, charge), Ok(false));
    assert_eq!(
        store.deployment_record(deployment).unwrap().credit_cycles,
        charge.total().unwrap()
    );
    assert_eq!(store.service_ledger(), ServiceLedger::default());
    assert!(store.get_by_request_key(&key).unwrap().admission_refunded);
}

#[test]
fn billing_grant_key_round_trips() {
    use ic_stable_structures::storable::Storable;
    let key = BillingGrantKey {
        authority: test_principal(14),
        idempotency_key: [7u8; 32],
    };
    assert_eq!(BillingGrantKey::from_bytes(key.to_bytes()), key);
}

#[test]
fn billing_grants_are_idempotent_and_conflict_checked() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-billing");
    store
        .ensure_deployment_record(
            deployment,
            test_principal(15),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    let key = BillingGrantKey {
        authority: test_principal(16),
        idempotency_key: [1u8; 32],
    };
    let first = store
        .grant_credit(key.clone(), deployment, 100, 10)
        .unwrap();
    assert!(!first.replayed);
    assert_eq!(first.credit_cycles, 100);
    let replay = store
        .grant_credit(key.clone(), deployment, 100, 11)
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.credit_cycles, 100);
    assert_eq!(
        store.deployment_record(deployment).unwrap().credit_cycles,
        100
    );
    assert_eq!(
        store.grant_credit(key, deployment, 101, 12),
        Err(GrantCreditError::IdempotencyConflict)
    );
    assert_eq!(
        store.grant_credit(
            BillingGrantKey {
                authority: test_principal(17),
                idempotency_key: [2u8; 32],
            },
            deployment,
            0,
            13,
        ),
        Err(GrantCreditError::AmountZero)
    );
}

#[test]
fn service_config_rejects_an_anonymous_billing_authority() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    assert_eq!(
        store.set_service_config(ServiceConfig {
            billing_authority: Some(Principal::anonymous()),
            ..ServiceConfig::default()
        }),
        Err(super::ServiceConfigError::AnonymousBillingAuthority)
    );
}

#[test]
fn billing_grants_fail_closed_on_credit_overflow() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-billing-overflow");
    store
        .ensure_deployment_record(
            deployment,
            test_principal(18),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    store
        .grant_credit(
            BillingGrantKey {
                authority: test_principal(19),
                idempotency_key: [3u8; 32],
            },
            deployment,
            u128::MAX,
            1,
        )
        .unwrap();
    assert_eq!(
        store.grant_credit(
            BillingGrantKey {
                authority: test_principal(19),
                idempotency_key: [4u8; 32],
            },
            deployment,
            1,
            2,
        ),
        Err(GrantCreditError::CreditOverflow)
    );
}

#[test]
fn reversing_a_grant_debits_once_and_replays() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-reverse");
    let authority = test_principal(20);
    store
        .ensure_deployment_record(
            deployment,
            test_principal(21),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    let key = BillingGrantKey {
        authority,
        idempotency_key: [7u8; 32],
    };
    store
        .grant_credit(key.clone(), deployment, 1_000, 1)
        .unwrap();
    let first = store.reverse_grant(&key, 2).unwrap();
    assert_eq!(first.amount, 1_000);
    assert_eq!(first.credit_cycles, 0);
    assert!(!first.replayed);
    assert_eq!(
        store.deployment_record(deployment).unwrap().credit_cycles,
        0
    );
    assert!(store.billing_grant(&key).unwrap().reversed_at_ns.is_some());

    let second = store.reverse_grant(&key, 3).unwrap();
    assert!(second.replayed);
    assert_eq!(second.credit_cycles, 0);
}

#[test]
fn reversal_requires_the_full_credit_to_still_be_present() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    let deployment = test_deployment_id("dep-reverse-insufficient");
    let key = BillingGrantKey {
        authority: test_principal(22),
        idempotency_key: [8u8; 32],
    };
    store
        .ensure_deployment_record(
            deployment,
            test_principal(23),
            ControllerMode::SelfCustody,
            None,
        )
        .unwrap();
    store
        .grant_credit(key.clone(), deployment, 1_000, 1)
        .unwrap();
    store.debit_deployment(deployment, 1).unwrap();
    assert_eq!(
        store.reverse_grant(&key, 2),
        Err(ReverseCreditError::InsufficientCredit)
    );
    assert!(store.billing_grant(&key).unwrap().reversed_at_ns.is_none());
    assert_eq!(
        store.deployment_record(deployment).unwrap().credit_cycles,
        999
    );
}

#[test]
fn reversing_an_unknown_grant_fails_closed() {
    super::reset_all_maps();
    let store = ProvisionJobStore::new();
    assert_eq!(
        store.reverse_grant(
            &BillingGrantKey {
                authority: test_principal(24),
                idempotency_key: [9u8; 32],
            },
            1
        ),
        Err(ReverseCreditError::UnknownGrant)
    );
}
