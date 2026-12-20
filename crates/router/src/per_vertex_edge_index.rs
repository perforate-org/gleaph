//! Recovery lane for per-vertex edge indexes (ADR 0173).
//!
//! The durable job lives in [`crate::facade::stable::per_vertex_edge_index_jobs`]. `CREATE INDEX`
//! and `DROP INDEX` write it and arm the lane; each tick then sends one bounded step to every
//! pending shard of the jobs it scans. A shard leaves the pending list when it reports `Finished`
//! or when it no longer serves the graph; a failed call keeps it for the next lap. The shard keeps
//! its own position, so a lost reply only repeats a step.

use candid::Principal;
use gleaph_graph_kernel::entry::{EdgeLabelId, GraphId, PropertyId};
use gleaph_graph_kernel::federation::{
    PerVertexEdgeIndexAction, PerVertexEdgeIndexProgress, PerVertexEdgeIndexRequest,
    PerVertexEdgeIndexStep,
};
use gleaph_graph_kernel::index::PhysicalIndexId;

use crate::facade::stable::per_vertex_edge_index_jobs::{
    PerVertexEdgeIndexJob, PerVertexEdgeIndexStage, persist_pending, put, scan_after,
};

/// Edges one shard posts per build step; whole owners are posted, so a step may pass it.
const BUILD_STEP_EDGES: u32 = 2048;
/// Postings one shard removes per drop step.
const DROP_STEP_POSTINGS: u32 = 4096;

/// The index whose job [`start`] writes.
pub(crate) struct PerVertexEdgeIndex {
    pub graph_id: GraphId,
    pub physical_index_id: PhysicalIndexId,
    pub label: EdgeLabelId,
    pub property: PropertyId,
}

/// Writes the job that builds (after `CREATE INDEX`) or drops (after `DROP INDEX`) `index` on
/// every shard that serves its graph now, and arms the recovery lane. A drop replaces a build
/// still running, with every shard pending again.
pub(crate) fn start(index: &PerVertexEdgeIndex, stage: PerVertexEdgeIndexStage) {
    let Ok(shards) = crate::facade::stable::graph_catalog::list_shards_for_graph_id(index.graph_id)
    else {
        return;
    };
    if shards.is_empty() {
        return;
    }
    put(
        index.physical_index_id,
        PerVertexEdgeIndexJob {
            graph_id: index.graph_id,
            label: index.label,
            property: index.property,
            stage,
            pending: shards
                .into_iter()
                .map(|shard| shard.graph_canister)
                .collect(),
        },
    );
    crate::recovery::arm_if_needed();
}

#[cfg(test)]
type StepOverrideFn = std::rc::Rc<
    dyn Fn(Principal, &PerVertexEdgeIndexStep) -> Result<PerVertexEdgeIndexProgress, String>,
>;

#[cfg(test)]
thread_local! {
    static STEP_OVERRIDE: std::cell::RefCell<Option<StepOverrideFn>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_step_override(f: Option<StepOverrideFn>) {
    STEP_OVERRIDE.with_borrow_mut(|slot| *slot = f);
}

async fn index_step(
    shard: Principal,
    step: PerVertexEdgeIndexStep,
    graph_id: GraphId,
) -> Result<PerVertexEdgeIndexProgress, String> {
    #[cfg(test)]
    {
        let overridden = STEP_OVERRIDE.with_borrow(Clone::clone);
        if let Some(f) = overridden {
            return f(shard, &step);
        }
    }
    let catalog = crate::facade::stable::indexed_catalog::load_indexed_property_catalog(graph_id);
    crate::graph_client::per_vertex_edge_index_step(
        shard,
        PerVertexEdgeIndexRequest { step, catalog },
    )
    .await
}

/// The graph shards that still serve `graph_id`, or `None` when the graph is gone.
fn live_shards(graph_id: GraphId) -> Option<Vec<Principal>> {
    let shards = crate::facade::stable::graph_catalog::list_shards_for_graph_id(graph_id).ok()?;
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
async fn advance(index: PhysicalIndexId, job: PerVertexEdgeIndexJob) -> bool {
    let Some(live) = live_shards(job.graph_id) else {
        persist_pending(index, job.stage, Vec::new());
        return false;
    };
    let action = match job.stage {
        PerVertexEdgeIndexStage::Building => PerVertexEdgeIndexAction::Build {
            max_edges: BUILD_STEP_EDGES,
        },
        PerVertexEdgeIndexStage::Dropping => PerVertexEdgeIndexAction::Drop {
            max_postings: DROP_STEP_POSTINGS,
        },
    };
    let mut still_pending = Vec::with_capacity(job.pending.len());
    for shard in job
        .pending
        .iter()
        .copied()
        .filter(|shard| live.contains(shard))
    {
        let step = PerVertexEdgeIndexStep {
            physical_index_id: index,
            label: job.label,
            property: job.property,
            action,
        };
        match index_step(shard, step, job.graph_id).await {
            Ok(PerVertexEdgeIndexProgress::Finished) => {}
            Ok(PerVertexEdgeIndexProgress::Continuing) | Err(_) => still_pending.push(shard),
        }
    }
    let more = !still_pending.is_empty();
    persist_pending(index, job.stage, still_pending);
    more
}

/// Runs one bounded sweep of the per-vertex edge index jobs after `cursor`. Returns the next
/// cursor (`None` once the jobs are exhausted) and whether any job still needs a later lap.
#[cfg_attr(
    not(any(target_family = "wasm", test)),
    expect(dead_code, reason = "driven by the wasm recovery timer")
)]
pub(crate) async fn run_per_vertex_edge_index_pass(
    cursor: Option<u64>,
    budget: usize,
) -> (Option<u64>, bool) {
    let (rows, last) = scan_after(cursor, budget);
    let lap_complete = rows.len() < budget;
    let mut found = false;
    for (index, job) in rows {
        if advance(index, job).await {
            found = true;
        }
    }
    (if lap_complete { None } else { last }, found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::per_vertex_edge_index_jobs::{clear_for_test, lookup};

    struct OverrideGuard;
    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            set_step_override(None);
        }
    }

    fn graph_with_one_shard() -> (GraphId, Principal) {
        use crate::facade::store::RouterStore;
        use crate::facade::store::tests::{graph_principal, register_test_graph, test_init_args};
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "per_vertex.main");
        let graph_id = crate::facade::stable::graph_catalog::lookup_graph_id("per_vertex.main")
            .expect("graph");
        let shard = graph_principal(1);
        pollster::block_on(store.admin_register_shard(
            admin,
            crate::types::AdminRegisterShardArgs {
                shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
                graph_canister: shard,
                logical_graph_name: "per_vertex.main".into(),
            },
        ))
        .expect("register shard");
        (graph_id, shard)
    }

    fn index(graph_id: GraphId) -> PerVertexEdgeIndex {
        PerVertexEdgeIndex {
            graph_id,
            physical_index_id: PhysicalIndexId::new(11).expect("nonzero"),
            label: EdgeLabelId::from_raw(1),
            property: PropertyId::from_raw(2),
        }
    }

    #[test]
    fn a_job_for_a_graph_without_shards_is_not_written() {
        clear_for_test();
        let index = index(GraphId::from_raw(9_999));
        start(&index, PerVertexEdgeIndexStage::Building);
        assert!(lookup(index.physical_index_id).is_none());
    }

    #[test]
    fn steps_follow_the_stage_until_every_shard_finishes() {
        pollster::block_on(async {
            clear_for_test();
            let _guard = OverrideGuard;
            let (graph_id, shard) = graph_with_one_shard();
            let index = index(graph_id);
            start(&index, PerVertexEdgeIndexStage::Building);
            let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
            {
                let seen = seen.clone();
                set_step_override(Some(std::rc::Rc::new(move |_, step| {
                    seen.borrow_mut().push(step.action);
                    Ok(PerVertexEdgeIndexProgress::Continuing)
                })));
            }
            let (_, found) = run_per_vertex_edge_index_pass(None, 8).await;
            assert!(found, "a continuing shard keeps the job");
            assert_eq!(
                lookup(index.physical_index_id).map(|job| job.pending),
                Some(vec![shard])
            );

            start(&index, PerVertexEdgeIndexStage::Dropping);
            {
                let seen = seen.clone();
                set_step_override(Some(std::rc::Rc::new(move |_, step| {
                    seen.borrow_mut().push(step.action);
                    Ok(PerVertexEdgeIndexProgress::Finished)
                })));
            }
            let (_, found) = run_per_vertex_edge_index_pass(None, 8).await;
            assert!(!found);
            assert!(lookup(index.physical_index_id).is_none());
            assert_eq!(
                *seen.borrow(),
                vec![
                    PerVertexEdgeIndexAction::Build {
                        max_edges: BUILD_STEP_EDGES
                    },
                    PerVertexEdgeIndexAction::Drop {
                        max_postings: DROP_STEP_POSTINGS
                    },
                ]
            );
        });
    }
}
