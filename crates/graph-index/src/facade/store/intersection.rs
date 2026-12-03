//! Multi-property equality intersection across vertex and edge posting stores (ADR 0009).

use super::{IndexStore, ensure_intersection_specs, pack_edge_identity, pack_posting_vertex};
use crate::edge_key::EdgePostingKey;
use crate::facade::stable::{INDEX_EDGE_POSTINGS, INDEX_VERTEX_POSTINGS};
use crate::key::PostingKey;
use crate::state::IndexError;
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::{
    EdgePostingHit, IndexEqualSpec, IndexIntersectionRequest, IndexIntersectionResult,
    IndexSubject, IntersectionPostingCursor, LookupPropertyIntersectionPageRequest, PostingHit,
    PropertyIntersectionPage,
};
use nohash_hasher::IntSet;
use rapidhash::RapidHashSet;

impl IndexStore {
    /// Pages the intersection of equality specs: one spec is walked as a bounded page and every
    /// other spec is a full in-memory sieve. All-edge specs yield edges; otherwise the walk is a
    /// vertex spec, edge arms are projected to their owner vertices, and the page yields vertices.
    /// `req.specs` must not be empty.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::IndexValueKeyTooLarge`] when a spec or cursor value exceeds the index
    /// value key limit, and [`IndexError::InvalidIntersectionCursor`] when `req.after` is a vertex
    /// cursor for an edge walk or the reverse.
    pub fn lookup_property_intersection_page(
        &self,
        req: &LookupPropertyIntersectionPageRequest,
    ) -> Result<PropertyIntersectionPage, IndexError> {
        ensure_intersection_specs(&req.specs)?;
        if req
            .specs
            .iter()
            .all(|spec| matches!(spec.subject, IndexSubject::EdgeProperty { .. }))
        {
            return self.lookup_edge_intersection_page(req);
        }
        self.lookup_vertex_or_mixed_intersection_page(req)
    }

    /// Unpaged intersection of equality specs, materializing every arm. Fewer than two specs yield
    /// no hits; all-vertex and all-edge specs intersect directly, and mixed specs intersect on
    /// vertices with edge arms projected to their owner vertices.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::IndexValueKeyTooLarge`] when a spec value exceeds the index value key
    /// limit.
    pub fn lookup_intersection(
        &self,
        req: &IndexIntersectionRequest,
    ) -> Result<IndexIntersectionResult, IndexError> {
        ensure_intersection_specs(&req.specs)?;
        Ok(lookup_property_intersection(req))
    }

    fn lookup_edge_intersection_page(
        &self,
        req: &LookupPropertyIntersectionPageRequest,
    ) -> Result<PropertyIntersectionPage, IndexError> {
        let mut specs = req.specs.clone();
        specs.sort_by(|a, b| {
            a.physical_index_id
                .cmp(&b.physical_index_id)
                .then_with(|| a.property_id.cmp(&b.property_id))
                .then_with(|| a.value.cmp(&b.value))
        });
        let walk = &specs[0];
        let after = match &req.after {
            None => None,
            Some(IntersectionPostingCursor::Edge(cursor)) => Some(cursor.clone()),
            Some(IntersectionPostingCursor::Vertex(_)) => {
                return Err(IndexError::InvalidIntersectionCursor);
            }
        };
        let page =
            self.lookup_edge_equal_page(&gleaph_graph_kernel::index::LookupEdgeEqualPageRequest {
                physical_index_id: walk.physical_index_id,
                property_id: walk.property_id,
                value: walk.value.clone(),
                label_id: match walk.subject {
                    IndexSubject::EdgeProperty { label_id } => label_id,
                    IndexSubject::VertexProperty => unreachable!(),
                },
                after,
                limit: req.limit,
            })?;
        let sieves: Vec<_> = specs[1..].iter().map(collect_edge_arm).collect();
        let hits = page
            .hits
            .into_iter()
            .filter(|hit| {
                let identity = pack_edge_identity(
                    hit.shard_id,
                    hit.owner_vertex_id,
                    hit.label_id,
                    hit.slot_index,
                );
                sieves.iter().all(|set| set.contains(&identity))
            })
            .collect();
        Ok(PropertyIntersectionPage {
            hits: IndexIntersectionResult::Edges(hits),
            next: page.next.map(IntersectionPostingCursor::Edge),
            done: page.done,
        })
    }

    fn lookup_vertex_or_mixed_intersection_page(
        &self,
        req: &LookupPropertyIntersectionPageRequest,
    ) -> Result<PropertyIntersectionPage, IndexError> {
        let mut specs = req.specs.clone();
        specs.sort_by(|a, b| {
            a.physical_index_id
                .cmp(&b.physical_index_id)
                .then_with(|| a.property_id.cmp(&b.property_id))
                .then_with(|| a.value.cmp(&b.value))
        });
        let walk_index = specs
            .iter()
            .position(|spec| matches!(spec.subject, IndexSubject::VertexProperty))
            .unwrap_or(0);
        let walk = &specs[walk_index];
        let after = match &req.after {
            None => None,
            Some(IntersectionPostingCursor::Vertex(cursor)) => Some(cursor.clone()),
            Some(IntersectionPostingCursor::Edge(_)) => {
                return Err(IndexError::InvalidIntersectionCursor);
            }
        };
        let page = self.lookup_equal_page(&gleaph_graph_kernel::index::LookupEqualPageRequest {
            physical_index_id: walk.physical_index_id,
            property_id: walk.property_id,
            value: walk.value.clone(),
            after,
            limit: req.limit,
        })?;
        let sieves: Vec<_> = specs
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != walk_index)
            .map(|(_, spec)| collect_vertex_projection_arm(spec))
            .collect();
        let hits = page
            .hits
            .into_iter()
            .filter(|hit| {
                let identity = pack_posting_vertex(hit.shard_id, hit.vertex_id);
                sieves.iter().all(|set| set.contains(&identity))
            })
            .collect();
        Ok(PropertyIntersectionPage {
            hits: IndexIntersectionResult::Vertices(hits),
            next: page.next.map(IntersectionPostingCursor::Vertex),
            done: page.done,
        })
    }
}

pub(crate) fn lookup_property_intersection(
    req: &IndexIntersectionRequest,
) -> IndexIntersectionResult {
    if req.specs.len() < 2 {
        return IndexIntersectionResult::Vertices(Vec::new());
    }
    let all_vertex = req
        .specs
        .iter()
        .all(|spec| matches!(spec.subject, IndexSubject::VertexProperty));
    let all_edge = req
        .specs
        .iter()
        .all(|spec| matches!(spec.subject, IndexSubject::EdgeProperty { .. }));

    if all_vertex {
        return IndexIntersectionResult::Vertices(vertex_intersection(&req.specs));
    }
    if all_edge {
        return IndexIntersectionResult::Edges(edge_intersection(&req.specs));
    }
    IndexIntersectionResult::Vertices(mixed_vertex_intersection(&req.specs))
}

fn vertex_intersection(specs: &[IndexEqualSpec]) -> Vec<PostingHit> {
    intersect_u64_sets(specs.iter().map(collect_vertex_arm).collect())
}

fn mixed_vertex_intersection(specs: &[IndexEqualSpec]) -> Vec<PostingHit> {
    intersect_u64_sets(specs.iter().map(collect_vertex_projection_arm).collect())
}

fn edge_intersection(specs: &[IndexEqualSpec]) -> Vec<EdgePostingHit> {
    intersect_u128_sets(specs.iter().map(collect_edge_arm).collect())
        .into_iter()
        .map(unpack_edge_identity)
        .collect()
}

fn collect_vertex_arm(spec: &IndexEqualSpec) -> IntSet<u64> {
    debug_assert!(matches!(spec.subject, IndexSubject::VertexProperty));
    let lo = PostingKey::prefix_lower(spec.physical_index_id, spec.property_id, &spec.value);
    let hi = PostingKey::prefix_upper(spec.physical_index_id, spec.property_id, &spec.value);
    let mut set = IntSet::default();
    INDEX_VERTEX_POSTINGS.with_borrow(|postings| {
        for key in postings.range(lo..=hi) {
            set.insert(pack_posting_vertex(key.shard_id, key.vertex_id));
        }
    });
    set
}

fn collect_vertex_projection_arm(spec: &IndexEqualSpec) -> IntSet<u64> {
    match spec.subject {
        IndexSubject::VertexProperty => collect_vertex_arm(spec),
        IndexSubject::EdgeProperty { label_id } => collect_edge_owner_projection(spec, label_id),
    }
}

fn collect_edge_owner_projection(spec: &IndexEqualSpec, label_id: Option<u16>) -> IntSet<u64> {
    let (lo, hi) = edge_prefix_bounds(
        spec.physical_index_id,
        spec.property_id,
        &spec.value,
        label_id,
    );
    let mut set = IntSet::default();
    INDEX_EDGE_POSTINGS.with_borrow(|postings| {
        for key in postings.range(lo..=hi) {
            set.insert(pack_posting_vertex(key.shard_id, key.owner_vertex_id));
        }
    });
    set
}

fn collect_edge_arm(spec: &IndexEqualSpec) -> RapidHashSet<u128> {
    let IndexSubject::EdgeProperty { label_id } = spec.subject else {
        return RapidHashSet::default();
    };
    let (lo, hi) = edge_prefix_bounds(
        spec.physical_index_id,
        spec.property_id,
        &spec.value,
        label_id,
    );
    let mut set = RapidHashSet::default();
    INDEX_EDGE_POSTINGS.with_borrow(|postings| {
        for key in postings.range(lo..=hi) {
            set.insert(pack_edge_identity(
                key.shard_id,
                key.owner_vertex_id,
                key.label_id,
                key.slot_index,
            ));
        }
    });
    set
}

fn edge_prefix_bounds(
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    property_id: u32,
    value: &[u8],
    label_id: Option<u16>,
) -> (EdgePostingKey, EdgePostingKey) {
    match label_id {
        Some(label) => (
            EdgePostingKey::prefix_lower_labeled(physical_index_id, property_id, value, label),
            EdgePostingKey::prefix_upper_labeled(physical_index_id, property_id, value, label),
        ),
        None => (
            EdgePostingKey::prefix_lower(physical_index_id, property_id, value),
            EdgePostingKey::prefix_upper(physical_index_id, property_id, value),
        ),
    }
}

fn intersect_u64_sets(mut sets: Vec<IntSet<u64>>) -> Vec<PostingHit> {
    if sets.is_empty() {
        return Vec::new();
    }
    sets.sort_by_key(std::collections::HashSet::len);
    let mut intersection = sets[0].clone();
    for set in sets.iter().skip(1) {
        intersection = intersection.intersection(set).copied().collect();
        if intersection.is_empty() {
            return Vec::new();
        }
    }
    intersection
        .into_iter()
        .map(|packed| PostingHit {
            shard_id: ShardId::new((packed >> 32) as u32),
            vertex_id: (packed & 0xFFFF_FFFF) as u32,
        })
        .collect()
}

fn intersect_u128_sets(mut sets: Vec<RapidHashSet<u128>>) -> RapidHashSet<u128> {
    if sets.is_empty() {
        return RapidHashSet::default();
    }
    sets.sort_by_key(std::collections::HashSet::len);
    let mut intersection = sets[0].clone();
    for set in sets.iter().skip(1) {
        intersection = intersection.intersection(set).copied().collect();
        if intersection.is_empty() {
            return RapidHashSet::default();
        }
    }
    intersection
}

fn unpack_edge_identity(packed: u128) -> EdgePostingHit {
    EdgePostingHit {
        shard_id: ShardId::new((packed >> 96) as u32),
        owner_vertex_id: ((packed >> 64) & 0xFFFF_FFFF) as u32,
        label_id: ((packed >> 32) & 0xFFFF) as u16,
        slot_index: (packed & 0xFFFF_FFFF) as u32,
    }
}
