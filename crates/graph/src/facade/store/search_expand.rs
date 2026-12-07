//! `SEARCH … EXPAND TO` (ADR 0156): the walk from a search's hits over this shard's edges.

use gleaph_graph_kernel::entry::{VertexId, VertexLabelId};
use gleaph_graph_kernel::search_expand::{
    Neighborhood, SearchExpandArgs, SearchExpandResult, expand,
};

use super::GraphStore;
use super::error::GraphStoreError;
use super::pending_purge::vertex_hidden_by_pending_purge;
use crate::facade::topology::read::{neighbors_capped, total_degree};

/// This shard's edges as the walk reads them: a vertex that is gone or being detached has no
/// neighbours and no degree.
struct ShardNeighborhood<'a> {
    store: &'a GraphStore,
    target: VertexLabelId,
    scratch: Vec<VertexId>,
}

impl ShardNeighborhood<'_> {
    fn live(&self, vertex: u32) -> Option<VertexId> {
        let vertex = VertexId::from(vertex);
        (self.store.vertex_exists(vertex) && !vertex_hidden_by_pending_purge(vertex))
            .then_some(vertex)
    }
}

impl Neighborhood for ShardNeighborhood<'_> {
    type Error = GraphStoreError;

    fn neighbors(
        &mut self,
        vertex: u32,
        cap: u32,
        out: &mut Vec<u32>,
    ) -> Result<Option<u32>, GraphStoreError> {
        let Some(vertex) = self.live(vertex) else {
            return Ok(None);
        };
        self.scratch.clear();
        neighbors_capped(vertex, cap, &mut self.scratch)?;
        out.extend(self.scratch.iter().map(|&neighbor| u32::from(neighbor)));
        Ok(Some(total_degree(vertex)?))
    }

    fn degree(&mut self, vertex: u32) -> Result<Option<u32>, GraphStoreError> {
        match self.live(vertex) {
            Some(vertex) => Ok(Some(total_degree(vertex)?)),
            None => Ok(None),
        }
    }

    fn has_target_label(&mut self, vertex: u32) -> bool {
        self.live(vertex)
            .is_some_and(|vertex| self.store.vertex_has_label(vertex, self.target))
    }
}

impl GraphStore {
    /// Walks from the hits in `args` and returns the reached vertices of its target label.
    ///
    /// # Errors
    ///
    /// The first storage error the walk meets.
    pub fn search_expand(
        &self,
        args: &SearchExpandArgs,
    ) -> Result<SearchExpandResult, GraphStoreError> {
        let mut graph = ShardNeighborhood {
            store: self,
            target: VertexLabelId::from_raw(args.target_label_id),
            scratch: Vec::new(),
        };
        expand(&args.hits, args.hops, &mut graph)
    }
}

#[cfg(test)]
mod tests {
    use gleaph_graph_kernel::search_expand::{ExpandHit, ExpandHops, SearchExpandArgs};

    use super::GraphStore;

    #[test]
    fn the_walk_reaches_target_vertices_over_both_edge_directions() {
        let store = GraphStore::new();
        let paper = crate::test_labels::vertex_label_id_for_name("ExpandPaper");
        let doc = store.insert_vertex().expect("doc");
        let cited = store.insert_vertex().expect("cited");
        let citing = store.insert_vertex().expect("citing");
        let far = store.insert_vertex().expect("far");
        let other = store.insert_vertex().expect("other");
        for vertex in [cited, citing, far] {
            store.add_vertex_label(vertex, paper).expect("label");
        }
        store.insert_directed_edge(doc, cited, None).expect("edge");
        store.insert_directed_edge(citing, doc, None).expect("edge");
        store.insert_directed_edge(cited, far, None).expect("edge");
        store.insert_directed_edge(doc, other, None).expect("edge");

        let args = |hops| SearchExpandArgs {
            hits: vec![ExpandHit {
                local_vertex_id: u32::from(doc),
                score: 1.0,
            }],
            target_label_id: paper.raw(),
            hops,
        };
        let one = store
            .search_expand(&args(Some(ExpandHops::One)))
            .expect("walk");
        let mut reached: Vec<u32> = one.candidates.iter().map(|c| c.local_vertex_id).collect();
        reached.sort_unstable();
        // The unlabeled neighbour and the hit itself are not papers, and one hop expands only
        // the seed, so `far` is never seen.
        assert_eq!(reached, vec![u32::from(cited), u32::from(citing)]);
        assert!(
            one.candidates
                .iter()
                .all(|c| c.adjacent && c.pagerank > 0.0)
        );
        assert!(!one.truncated);

        let two = store
            .search_expand(&args(Some(ExpandHops::Two)))
            .expect("walk");
        let far_hit = two
            .candidates
            .iter()
            .find(|c| c.local_vertex_id == u32::from(far))
            .expect("two hops reach far");
        assert!(!far_hit.adjacent);
        assert!(far_hit.pagerank > 0.0);
    }
}
