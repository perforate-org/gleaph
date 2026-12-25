//! Gleaph router canister — federation control plane (graph registry, shard registry).
//!
//! This crate root keeps only canister bootstrap (`init` / `post_upgrade`), the module
//! declarations, and the Candid export. The public surface lives in the [`api`] layer modules
//! (`client` / `control` / `federation`) per ADR 0056.

#![expect(
    clippy::allow_attributes,
    clippy::as_conversions,
    clippy::assigning_clones,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::default_trait_access,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::format_push_string,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::manual_let_else,
    clippy::match_same_arms,
    clippy::missing_panics_doc,
    clippy::needless_pass_by_value,
    clippy::partial_pub_fields,
    clippy::ref_option,
    clippy::struct_excessive_bools,
    clippy::struct_field_names,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref,
    clippy::unnecessary_wraps,
    clippy::unused_async,
    clippy::unused_self,
    clippy::unwrap_used,
    clippy::used_underscore_binding,
    clippy::wildcard_enum_match_arm,
    unreachable_pub,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    not(target_family = "wasm"),
    expect(
        clippy::large_futures,
        clippy::unused_async_trait_impl,
        reason = "native builds stub the inter-canister calls the wasm build awaits, and 64-bit \
                  futures are larger"
    )
)]
#![cfg_attr(
    test,
    expect(
        clippy::cast_possible_wrap,
        clippy::float_cmp,
        clippy::format_collect,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![cfg_attr(
    not(test),
    expect(
        clippy::enum_glob_use,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

#[cfg(feature = "canbench")]
mod bench;

#[cfg(feature = "canbench")]
mod bench_prepared;

#[cfg(feature = "pocket-ic-e2e")]
mod test_fault;

mod api;
mod authz;
mod batch_wave;
mod bulk_ingest_finalize;
mod bulk_load;
mod constraint_ddl;
mod constraint_drop;
mod decimal_scales;
mod deepening;
mod default_fill;
mod edge_backfill;
mod edge_index_direction;
mod effect_recovery;
mod execution_path;
/// Router state facade: administrative capabilities, stable-memory tables and the store
/// that owns registry, catalog, session and idempotency state.
pub mod facade;
mod federation;
mod general_routing;
mod gql;
mod gql_grants;
mod gql_search;
mod gql_snippet;
mod gql_text_scan;
mod graph_client;
mod graph_context;
mod index_catalog;
#[cfg_attr(
    not(target_family = "wasm"),
    expect(dead_code, reason = "index client issues IC calls only on wasm")
)]
mod index_client;
mod index_ddl;
mod index_lookup;
mod index_page;
mod index_retirement;
mod index_route;
mod index_sync;
pub mod init;
#[cfg(feature = "batch-instr-log")]
pub(crate) mod instr_log;
#[cfg(not(feature = "batch-instr-log"))]
mod instr_log;
mod label_backfill;
mod label_stats_projection;
mod per_vertex_edge_index;
mod plan_subplans;
mod planner_stats;
mod policy_pushdown;
mod prepared;
mod prepared_documentation;
mod provisioning;
mod query_embedding;
mod rbac;
mod reclaim;
mod recovery;
mod retention;
mod seed;
mod sql;
pub mod state;
mod text_sync;
pub mod types;
mod use_graph;
mod use_graph_wire;
mod vector_sync;
mod vertex_property_backfill;

pub use gleaph_router_wire::{Answer, DebugInterpretation, Interpretation};

use facade::store::RouterStore;
pub use init::{RouterInitArgs, RouterUpgradeArgs};
pub use state::RouterError;

#[cfg(test)]
use candid::Decode;
use candid::Principal;
use ic_cdk_macros::{init, post_upgrade};

use crate::facade::auth;

/// Live Router update-message instruction usage. Wasm builds read the IC call-context
/// counter; host builds (unit tests) return 0, so budget guards never trip natively.
fn current_instruction_counter() -> u64 {
    gleaph_instruction_budget::call_context_instruction_counter()
}

#[init]
fn init(args: RouterInitArgs) {
    // Preflight: reject invalid bootstrap principals before clearing/writing any Router stable
    // state, so a failed init never mutates state and never depends on IC trap rollback.
    if let Err(e) =
        auth::validate_bootstrap_principals(args.issuing_principal, &args.initial_admins)
    {
        ic_cdk::trap(e.to_string());
    }
    RouterStore::new().init_from_args(&args);
    if let Err(e) = auth::bootstrap_canister_auth(args.issuing_principal, &args.initial_admins) {
        ic_cdk::trap(e.to_string());
    }
    if let Err(e) = init::validate_provision_principal(&args.provision_canister) {
        ic_cdk::trap(format!("init: {e}"));
    }
    let runtime_config = facade::stable::router_config::RouterRuntimeConfig {
        provision_canister: args.provision_canister,
        inference_canister: None,
        hash_map_seed_secret: None,
    };
    facade::stable::router_config::set(&runtime_config);
    facade::stable::router_config::save(&runtime_config);
    // ADR 0029: arm the autonomous saga recovery driver (no-op until there is work).
    recovery::arm_if_needed();
    recovery::arm_watchdog();
    // ADR 0083: arm the autonomous expired-grant retention GC (always-on heartbeat,
    // bounded sweep per tick behind a heap-resident cursor).
    retention::arm_if_needed();
    retention::arm_watchdog();
}

#[post_upgrade]
fn post_upgrade(args: Option<RouterUpgradeArgs>) {
    let args = args.unwrap_or_default();
    let durable = facade::stable::router_config::load();
    let provision_canister =
        match resolve_provision_canister_for_upgrade(args.provision_canister, &durable) {
            Ok(p) => p,
            Err(e) => ic_cdk::trap(format!("post_upgrade: {e}")),
        };
    // Provision override args change only the Provision binding; the inference binding and the
    // hash-map seed secret are preserved from the durable record.
    let runtime_config = facade::stable::router_config::RouterRuntimeConfig {
        provision_canister,
        ..durable
    };
    facade::stable::router_config::set(&runtime_config);

    // Timers do not survive an upgrade; re-arm the recovery driver so non-terminal sagas
    // persisted across the upgrade still converge (ADR 0029).
    recovery::arm_if_needed();
    recovery::arm_watchdog();
    // Timers do not survive an upgrade; the retention GC re-arms here too. Its heap
    // cursor restarts from the beginning of the keyspace, which is safe because a
    // sweep pass is idempotent (ADR 0083).
    retention::arm_if_needed();
    retention::arm_watchdog();
    facade::stable::graph_type_catalog::rebuild_caches_after_upgrade();
    prepared::rebuild_prepared_caches_after_upgrade();
}

/// Decode Router upgrade args from Candid bytes.
///
/// Empty arg data is accepted as the stable "preserve durable configuration" form.
/// A non-empty payload must decode as [`RouterUpgradeArgs`]; anything else traps so
/// an operator cannot accidentally feed init args into an upgrade.
#[cfg(test)]
pub(crate) fn decode_upgrade_args(arg_data: &[u8]) -> Option<RouterUpgradeArgs> {
    if arg_data.is_empty() {
        return None;
    }
    match candid::Decode!(arg_data, RouterUpgradeArgs) {
        Ok(args) => Some(args),
        Err(_) => ic_cdk::trap("post_upgrade: invalid upgrade args"),
    }
}

pub(crate) fn resolve_provision_canister_for_upgrade(
    override_arg: Option<Principal>,
    durable: &facade::stable::router_config::RouterRuntimeConfig,
) -> Result<Option<Principal>, &'static str> {
    // The durable ROUTER_RUNTIME_CONFIG stable region is the SSOT for the provision-canister
    // binding. Upgrade args with `provision_canister: Some(p)` are an explicit operator override;
    // `None` means "preserve the durable binding". An invalid override is rejected with an
    // error and the durable binding is preserved.
    match override_arg {
        Some(p) => {
            init::validate_provision_principal(&Some(p))?;
            facade::stable::router_config::save(
                &facade::stable::router_config::RouterRuntimeConfig {
                    provision_canister: Some(p),
                    ..durable.clone()
                },
            );
            Ok(Some(p))
        }
        None => Ok(durable.provision_canister),
    }
}

/// Candid export, kept in its own module so the `get_candid_pointer` it generates stays out of the
/// crate's documented surface.
mod candid_export {
    use super::{
        Answer, DebugInterpretation, Interpretation, Principal, RouterError, RouterInitArgs, types,
    };

    ic_cdk::export_candid!();

    /// This canister's Candid service description.
    #[cfg(test)]
    pub(super) fn service() -> String {
        __export_service()
    }
}

#[cfg(test)]
mod candid_tests {
    use candid_parser::{IDLProg, check_prog};

    #[test]
    fn router_export_service_exposes_public_ask_surface() {
        let generated = super::candid_export::service();
        for method in [
            "ask : (text, text, ReadMode) -> (Result_Ask_AskError)",
            "interpret : (text, text) -> (Result_Interpretation_AskError)",
        ] {
            assert!(
                generated.contains(method)
                    || generated.contains(method.split(" : ").next().unwrap()),
                "generated Candid is missing {method}"
            );
        }
        for old in [
            "route_general",
            "admin_general_route_raw",
            "admin_enable_graph_inference",
        ] {
            assert!(
                !generated.contains(old),
                "old public method {old} is still exported"
            );
        }
    }

    #[test]
    fn router_export_service_has_no_inbound_router_ack() {
        let generated = super::candid_export::service();
        let ast: IDLProg = generated.parse().expect("generated Router Candid parses");
        let mut env = candid::TypeEnv::new();
        let actor = check_prog(&mut env, &ast)
            .expect("generated Router Candid is valid")
            .expect("Router exports a service");
        let methods = env.as_service(&actor).expect("Router actor service");
        let names: Vec<&str> = methods.iter().map(|(name, _)| name.as_str()).collect();
        assert!(
            !names.contains(&"router_ack"),
            "unexpected methods: {names:?}"
        );
    }
}

#[cfg(test)]
mod provision_config_upgrade_tests {
    use super::*;
    use crate::facade::stable::router_config::RouterRuntimeConfig;
    use crate::facade::stable::router_config::{load, save};
    use crate::init::validate_provision_principal;

    fn canonical_principal() -> Principal {
        Principal::self_authenticating([1; 32])
    }

    #[test]
    fn test_validate_provision_principal_accepts_none_and_non_anonymous() {
        assert!(validate_provision_principal(&None).is_ok());
        assert!(
            validate_provision_principal(&Some(Principal::self_authenticating([2; 32]))).is_ok()
        );
        assert_eq!(
            validate_provision_principal(&Some(Principal::anonymous())),
            Err("provision_canister cannot be anonymous")
        );
    }

    #[test]
    fn test_post_upgrade_anonymous_override_rejected_preserves_canonical() {
        // Seed a canonical durable binding.
        let canonical = canonical_principal();
        let canonical_config = RouterRuntimeConfig {
            provision_canister: Some(canonical),
            inference_canister: None,
            hash_map_seed_secret: None,
        };
        save(&canonical_config);
        let durable = load();

        // An anonymous override must be rejected: the resolver returns Err, the durable
        // record is preserved, and post_upgrade would trap.
        let result = resolve_provision_canister_for_upgrade(Some(Principal::anonymous()), &durable);
        assert_eq!(result, Err("provision_canister cannot be anonymous"));
        assert_eq!(
            load(),
            durable,
            "durable record must not be overwritten by an invalid override"
        );
    }

    #[test]
    fn test_post_upgrade_valid_override_updates_canonical() {
        let canonical = canonical_principal();
        let replacement = Principal::self_authenticating([7; 32]);
        save(&RouterRuntimeConfig {
            provision_canister: Some(canonical),
            inference_canister: None,
            hash_map_seed_secret: None,
        });

        let durable = load();
        let result = resolve_provision_canister_for_upgrade(Some(replacement), &durable).unwrap();
        assert_eq!(result, Some(replacement));
        assert_eq!(
            load(),
            RouterRuntimeConfig {
                provision_canister: Some(replacement),
                inference_canister: None,
                hash_map_seed_secret: None,
            }
        );
    }

    #[test]
    fn test_post_upgrade_override_preserves_inference_binding() {
        let canonical = canonical_principal();
        let inference = Principal::self_authenticating([9; 32]);
        let replacement = Principal::self_authenticating([7; 32]);
        save(&RouterRuntimeConfig {
            provision_canister: Some(canonical),
            inference_canister: Some(inference),
            hash_map_seed_secret: None,
        });

        let durable = load();
        let result = resolve_provision_canister_for_upgrade(Some(replacement), &durable).unwrap();
        assert_eq!(result, Some(replacement));
        assert_eq!(
            load(),
            RouterRuntimeConfig {
                provision_canister: Some(replacement),
                inference_canister: Some(inference),
                hash_map_seed_secret: None,
            },
            "a Provision override must not drop the inference binding"
        );
    }

    #[test]
    fn test_post_upgrade_override_preserves_hash_map_seed_secret() {
        let replacement = Principal::self_authenticating([7; 32]);
        save(&RouterRuntimeConfig {
            provision_canister: Some(canonical_principal()),
            inference_canister: None,
            hash_map_seed_secret: Some([3; 32]),
        });

        let durable = load();
        resolve_provision_canister_for_upgrade(Some(replacement), &durable).unwrap();
        assert_eq!(
            load().hash_map_seed_secret,
            Some([3; 32]),
            "a Provision override must keep the seed secret, or replays derive other install args"
        );
    }

    #[test]
    fn test_post_upgrade_none_override_uses_durable() {
        let canonical = canonical_principal();
        save(&RouterRuntimeConfig {
            provision_canister: Some(canonical),
            inference_canister: None,
            hash_map_seed_secret: None,
        });

        let result = resolve_provision_canister_for_upgrade(None, &load()).unwrap();
        assert_eq!(result, Some(canonical));
    }

    mod upgrade_arg_decode_tests {
        use super::*;
        use crate::init::RouterInitArgs;
        use candid::Encode;

        #[test]
        fn valid_upgrade_args_decodes() {
            let principal = Principal::self_authenticating([1; 32]);
            let bytes = Encode!(&RouterUpgradeArgs {
                provision_canister: Some(principal),
            })
            .expect("encode");
            let decoded = decode_upgrade_args(&bytes).expect("decoded");
            assert_eq!(decoded.provision_canister, Some(principal));
        }

        #[test]
        fn absent_provision_decodes_to_none_override() {
            let bytes = Encode!(&RouterUpgradeArgs {
                provision_canister: None,
            })
            .expect("encode");
            let decoded = decode_upgrade_args(&bytes).expect("decoded");
            assert_eq!(decoded.provision_canister, None);
        }

        #[test]
        fn router_init_args_decode_ignores_init_only_fields() {
            // Candid record subtyping lets a RouterInitArgs payload decode as
            // RouterUpgradeArgs: extra fields (issuing_principal, initial_admins)
            // are ignored. Only the provision_canister override matters.
            let admin = Principal::self_authenticating([2; 32]);
            let provision = Principal::self_authenticating([3; 32]);
            let bytes = Encode!(&RouterInitArgs {
                issuing_principal: admin,
                initial_admins: vec![],
                provision_canister: Some(provision),
            })
            .expect("encode");
            let decoded = decode_upgrade_args(&bytes).expect("decoded");
            assert_eq!(decoded.provision_canister, Some(provision));
        }
    }
}
