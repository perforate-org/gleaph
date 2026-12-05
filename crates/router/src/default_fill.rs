//! Recovery lane for default fills (ADR 0149).
//!
//! The durable job lives in [`crate::facade::stable::default_fills`]. Each tick sends one bounded
//! step to every pending shard of the jobs it scans: `Advance` while the job fills, `Abort` once
//! the declaration was dropped. A shard leaves the pending list when it reports `Finished` or
//! `Aborted`, or when it no longer serves the graph; a failed call keeps it for the next lap. The
//! shard keeps its own position, so a lost reply only repeats a step that writes nothing twice.

use candid::Principal;
use gleaph_graph_kernel::federation::{
    DefaultFillAction, DefaultFillFinish, DefaultFillId, DefaultFillProgress, DefaultFillRequest,
    DefaultFillStep,
};

use crate::facade::stable::default_fills::{
    DefaultFillJob, DefaultFillStage, persist_pending, scan_after,
};

/// Vertices one shard looks at per step.
const FILL_STEP_VERTICES: u32 = 2048;

#[cfg(test)]
type StepOverrideFn =
    std::rc::Rc<dyn Fn(Principal, &DefaultFillStep) -> Result<DefaultFillProgress, String>>;

#[cfg(test)]
thread_local! {
    static STEP_OVERRIDE: std::cell::RefCell<Option<StepOverrideFn>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_step_override(f: Option<StepOverrideFn>) {
    STEP_OVERRIDE.with_borrow_mut(|slot| *slot = f);
}

async fn fill_step(
    shard: Principal,
    step: DefaultFillStep,
    job: &DefaultFillJob,
) -> Result<DefaultFillProgress, String> {
    #[cfg(test)]
    {
        let overridden = STEP_OVERRIDE.with_borrow(Clone::clone);
        if let Some(f) = overridden {
            return f(shard, &step);
        }
    }
    let catalog =
        crate::facade::stable::indexed_catalog::load_indexed_property_catalog(job.graph_id);
    crate::graph_client::default_fill_step(shard, DefaultFillRequest { step, catalog }).await
}

/// The graph shards that still serve `job`'s graph, or `None` when the graph is gone.
fn live_shards(job: &DefaultFillJob) -> Option<Vec<Principal>> {
    let shards =
        crate::facade::stable::graph_catalog::list_shards_for_graph_id(job.graph_id).ok()?;
    if shards.is_empty() {
        return None;
    }
    Some(
        shards
            .into_iter()
            .map(|shard| shard.graph_canister)
            .collect(),
    )
}

/// Sends one step of `job` to each pending shard and keeps those not done. Returns whether the
/// job still has work.
async fn advance(id: DefaultFillId, job: DefaultFillJob) -> bool {
    let Some(live) = live_shards(&job) else {
        persist_pending(id, Vec::new());
        return false;
    };
    let action = match job.stage {
        DefaultFillStage::Filling => DefaultFillAction::Advance {
            max_vertices: FILL_STEP_VERTICES,
        },
        DefaultFillStage::Aborting => DefaultFillAction::Abort,
    };
    let mut still_pending = Vec::with_capacity(job.pending.len());
    for shard in job
        .pending
        .iter()
        .copied()
        .filter(|shard| live.contains(shard))
    {
        let step = DefaultFillStep {
            fill: id,
            label: job.label,
            property: job.property,
            value: job.value.clone(),
            action,
        };
        match fill_step(shard, step, &job).await {
            Ok(DefaultFillProgress {
                finished: DefaultFillFinish::Finished | DefaultFillFinish::Aborted,
                ..
            }) => {}
            Ok(_) | Err(_) => still_pending.push(shard),
        }
    }
    let more = !still_pending.is_empty();
    persist_pending(id, still_pending);
    more
}

/// Runs one bounded sweep of the default-fill jobs after `cursor`. Returns the next cursor
/// (`None` once the jobs are exhausted) and whether any job still needs a later lap.
#[cfg_attr(
    not(any(target_family = "wasm", test)),
    allow(dead_code, reason = "driven by the wasm recovery timer")
)]
pub(crate) async fn run_default_fill_pass(
    cursor: Option<u64>,
    budget: usize,
) -> (Option<u64>, bool) {
    let (rows, last) = scan_after(cursor, budget);
    let lap_complete = rows.len() < budget;
    let mut found = false;
    for (id, job) in rows {
        if advance(id, job).await {
            found = true;
        }
    }
    (if lap_complete { None } else { last }, found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::default_fills::{clear_for_test, enqueue, lookup};
    use gleaph_graph_kernel::entry::{GraphId, PropertyId, VertexLabelId};

    struct OverrideGuard;
    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            set_step_override(None);
        }
    }

    fn job(graph_id: GraphId, pending: Vec<Principal>) -> DefaultFillJob {
        DefaultFillJob {
            graph_id,
            label: VertexLabelId::from_raw(1),
            property: PropertyId::from_raw(2),
            value: vec![0],
            stage: DefaultFillStage::Filling,
            pending,
        }
    }

    fn graph_with_one_shard() -> (GraphId, Principal) {
        use crate::facade::store::RouterStore;
        use crate::facade::store::tests::{graph_principal, register_test_graph, test_init_args};
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "fills.main");
        let graph_id =
            crate::facade::stable::graph_catalog::lookup_graph_id("fills.main").expect("graph");
        let shard = graph_principal(1);
        pollster::block_on(store.admin_register_shard(
            admin,
            crate::types::AdminRegisterShardArgs {
                shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
                graph_canister: shard,
                logical_graph_name: "fills.main".into(),
            },
        ))
        .expect("register shard");
        (graph_id, shard)
    }

    #[test]
    fn a_job_for_a_graph_without_shards_is_dropped() {
        pollster::block_on(async {
            clear_for_test();
            let id = enqueue(job(GraphId::from_raw(9_999), vec![Principal::anonymous()]));
            let (next, found) = run_default_fill_pass(None, 8).await;
            assert_eq!(next, None);
            assert!(!found);
            assert!(lookup(id).is_none());
        });
    }

    #[test]
    fn steps_follow_the_stage_and_keep_unfinished_shards() {
        pollster::block_on(async {
            clear_for_test();
            let _guard = OverrideGuard;
            let (graph_id, shard) = graph_with_one_shard();
            let id = enqueue(job(graph_id, vec![shard]));
            let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            {
                let seen = seen.clone();
                set_step_override(Some(std::rc::Rc::new(move |_, step| {
                    seen.borrow_mut().push(step.action);
                    Ok(DefaultFillProgress {
                        filled: 1,
                        finished: DefaultFillFinish::Continuing,
                    })
                })));
            }
            let (_, found) = run_default_fill_pass(None, 8).await;
            assert!(found, "a continuing shard keeps the job");
            assert_eq!(lookup(id).map(|job| job.pending), Some(vec![shard]));

            crate::facade::stable::default_fills::abort(
                graph_id,
                VertexLabelId::from_raw(1),
                PropertyId::from_raw(2),
            );
            set_step_override(Some(std::rc::Rc::new(move |_, step| {
                seen.borrow_mut().push(step.action);
                Ok(DefaultFillProgress {
                    filled: 0,
                    finished: DefaultFillFinish::Aborted,
                })
            })));
            let (_, found) = run_default_fill_pass(None, 8).await;
            assert!(!found);
            assert!(lookup(id).is_none(), "an aborted shard finishes the job");
        });
    }
}
