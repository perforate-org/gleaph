//! Index posting hits → plan row bindings.

use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::PostingHit;

use crate::facade::GraphStore;
use crate::plan::{PlanBinding, query::PlanRow};

/// Bind hits on `local_shard_id` to local [`PlanBinding::Vertex`] rows.
///
/// Hits on a vertex that is deleted or being deleted bind nothing: the Property Index is a separate
/// canister and can still return postings the graph has already dropped.
pub(crate) fn bind_local_index_hits(
    store: &GraphStore,
    rows: &[PlanRow],
    variable: &str,
    hits: &[PostingHit],
    local_shard_id: ShardId,
) -> Vec<PlanRow> {
    let mut out = Vec::new();
    for row in rows {
        for hit in hits {
            if hit.shard_id != local_shard_id {
                continue;
            }
            let vertex_id = VertexId::from(hit.vertex_id);
            // The Property Index lags the graph: a hit can name a vertex deleted or being deleted.
            if !store.is_vertex_live(vertex_id) {
                continue;
            }
            out.extend(row.bind([(variable, PlanBinding::Vertex(vertex_id).into())]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::GraphStore;
    use crate::plan::query::empty_row_for_plan;
    use gleaph_gql::Value;

    #[test]
    fn bind_local_index_hits_skips_foreign_shard() {
        let store = GraphStore::new();
        let local_shard = ShardId::new(0);
        let vid = store
            .insert_vertex_named(["Local"], [("k", Value::Int64(1))])
            .expect("insert");
        let row = empty_row_for_plan(&gleaph_gql_planner::plan::PhysicalPlan::from_ops(vec![]));
        let hits = vec![
            PostingHit {
                shard_id: local_shard,
                vertex_id: u32::from(vid),
            },
            PostingHit {
                shard_id: ShardId::new(1),
                vertex_id: 99,
            },
        ];
        let out =
            bind_local_index_hits(&store, std::slice::from_ref(&row), "n", &hits, local_shard);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].get("n"),
            Some(PlanBinding::Vertex(id)) if *id == vid
        ));
    }

    /// The Property Index is updated asynchronously, so its hits can name a vertex that is
    /// deleted or being deleted. Such a hit binds nothing.
    #[test]
    fn bind_local_index_hits_skips_dead_vertices() {
        let store = GraphStore::new();
        let local_shard = ShardId::new(0);
        let live = store
            .insert_vertex_named(["Hit"], [("k", Value::Int64(1))])
            .expect("live");
        let deleted = store
            .insert_vertex_named(["Hit"], [("k", Value::Int64(1))])
            .expect("deleted");
        let detaching = store
            .insert_vertex_named(["Hit"], [("k", Value::Int64(1))])
            .expect("detaching");
        store.delete_vertex(deleted).expect("delete");
        crate::facade::topology::change::begin_vertex_delete(detaching).expect("begin delete");

        let row = empty_row_for_plan(&gleaph_gql_planner::plan::PhysicalPlan::from_ops(vec![]));
        let hits: Vec<PostingHit> = [live, deleted, detaching]
            .into_iter()
            .map(|vid| PostingHit {
                shard_id: local_shard,
                vertex_id: u32::from(vid),
            })
            .collect();
        let out =
            bind_local_index_hits(&store, std::slice::from_ref(&row), "n", &hits, local_shard);
        assert_eq!(out.len(), 1);
        assert!(matches!(
            out[0].get("n"),
            Some(PlanBinding::Vertex(id)) if *id == live
        ));
    }
}
