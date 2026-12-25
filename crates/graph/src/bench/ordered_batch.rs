//! Ordered-batch and Atomic-admission benchmarks for ADR 0060.
//!
//! The `Resumable` ordered-batch path executes operations in portions through
//! `resumable_prefix_len` (a `should_cutoff` check for each portion), while the `Atomic` path
//! executes the same operations as one bulk write.
//! The paired vertex benches below, whose portions are one vertex, quantify that loop's overhead at the same operation
//! count (256, matching the ordered edge benches in `batch_placement.rs`).
//!
//! The `Resumable` edge benches send a whole bulk-load chunk through the canister's entry point.
//!
//! The Atomic preflight bench verifies the admission effect on a 1024-operation request:
//! with the conservative seed estimate (`GRAPH_BATCH_INSTRUCTION_ESTIMATE_PER_OPERATION`
//! = 500M, admitting at most 70 operations) the preflight rejects it, while with a
//! measured per-operation estimate it admits it. `bench_atomic_insert_max_receipt`
//! measures receipt encoding only, which the preflight does not affect.

use crate::canister::handlers::{execute_ordered_edge_batch, resumable_prefix_len};
use crate::facade::GraphStore;
use crate::facade::mutation_executor::insert_vertices_with;
use canbench_rs::bench;
use gleaph_graph_kernel::entry::{
    EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile, EdgeLabelId, GraphId, PropertyId,
    VertexLabelId,
};
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::IndexedPropertyCatalog;
use gleaph_graph_kernel::plan_exec::{
    GraphOrderedEdgeBatchResult, GraphOrderedEdgeBatchResultV1, OrderedBatchExecutionModeV1,
    OrderedEdgeBatchGraphArgs, OrderedEdgeBatchGraphArgsV1, OrderedEdgeBatchGraphItemV1,
    OrderedEdgeBatchGraphRequest, OrderedEdgeBatchGraphRequestV1, OrderedEdgeTargetV1,
    ResolvedEdgeLabel, ResolvedLabelTable, ResolvedPropertyTable,
    ordered_edge_batch_graph_request_fingerprint,
};
use gleaph_graph_kernel::{
    GRAPH_BATCH_INSTRUCTION_ESTIMATE_PER_OPERATION, MAX_DYNAMIC_UPDATE_INSTRUCTIONS,
};
use gleaph_instruction_budget::preflight_operation_count;
use leaph_gql::Value;
use std::hint::black_box;
use std::num::NonZeroUsize;

const BENCH_VERTEX_LABEL: u16 = 90;
const BENCH_VERTEX_COUNT: usize = 256;
const BENCH_EDGE_COUNT: u32 = 1024;

fn vertex_fixture(count: usize) -> Vec<(Vec<VertexLabelId>, Vec<(PropertyId, Value)>)> {
    let label = VertexLabelId::from_raw(BENCH_VERTEX_LABEL);
    (0..count)
        .map(|_| (vec![label], Vec::<(PropertyId, Value)>::new()))
        .collect()
}

/// Whole-batch vertex insertion of 256 vertices in one call — the `Atomic` ordered-batch
/// write shape (ADR 0060).
#[cfg(feature = "canbench")]
#[bench(raw)]
fn bench_ordered_vertex_whole_batch_256() -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    let vertices = vertex_fixture(BENCH_VERTEX_COUNT);
    canbench_rs::bench_fn(|| {
        let ids =
            insert_vertices_with(black_box(&store), vertices.clone(), 0.into()).expect("insert");
        black_box(ids)
    })
}

/// The same 256 vertices inserted one at a time through the `Resumable` prefix loop
/// (`should_cutoff` per operation). The instruction source is a stub
/// that never exhausts the budget, so the loop runs to completion and the bench measures
/// the full op-by-op cost.
#[cfg(feature = "canbench")]
#[bench(raw)]
fn bench_ordered_vertex_resumable_prefix_256() -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    let vertices = vertex_fixture(BENCH_VERTEX_COUNT);
    canbench_rs::bench_fn(|| {
        let committed = resumable_prefix_len(
            vertices.len(),
            NonZeroUsize::MIN,
            || 0,
            |portion| {
                let ids = insert_vertices_with(&store, vertices[portion].to_vec(), 0.into())
                    .expect("insert one");
                black_box(ids);
            },
        );
        black_box(committed)
    })
}

/// Atomic-mode preflight admission for a 1024-operation request at both estimates. The
/// seed estimate rejects it; a measured per-operation estimate admits it. The assertion
/// pair pins the ADR 0060 claim that admission changes with the measured estimate while
/// the receipt-encoding cost (see `bench_atomic_insert_max_receipt`) does not.
#[cfg(feature = "canbench")]
#[bench(raw)]
fn bench_atomic_insert_1024_preflight_effect() -> canbench_rs::BenchResult {
    const MAX_VERTEX_OPERATIONS: usize = 1024;
    const MEASURED_PER_OP_ESTIMATE: u64 = 30_000_000;
    canbench_rs::bench_fn(|| {
        let seed = preflight_operation_count(
            black_box(MAX_VERTEX_OPERATIONS),
            GRAPH_BATCH_INSTRUCTION_ESTIMATE_PER_OPERATION,
            MAX_DYNAMIC_UPDATE_INSTRUCTIONS,
        );
        assert!(
            seed.is_err(),
            "the 500M seed estimate must reject a 1024-operation request"
        );
        let measured = preflight_operation_count(
            black_box(MAX_VERTEX_OPERATIONS),
            MEASURED_PER_OP_ESTIMATE,
            MAX_DYNAMIC_UPDATE_INSTRUCTIONS,
        );
        assert!(
            measured.is_ok(),
            "a measured estimate below 35B/1024 must admit 1024 operations"
        );
        black_box((seed, measured))
    })
}

/// The ends of each edge of a chunk.
fn bench_edge_ends(shape: EdgeShape) -> Vec<(u32, u32)> {
    (0..BENCH_EDGE_COUNT)
        .map(|index| match shape {
            EdgeShape::Pairs => (index, index + BENCH_EDGE_COUNT),
            EdgeShape::FanOut => (0, index + 1),
            // A multiplicative hash of the index: sources and targets in no order.
            EdgeShape::Scattered => {
                let hash = u64::from(index).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                (
                    (hash >> 54) as u32,
                    BENCH_EDGE_COUNT + ((hash >> 20) as u32) % BENCH_EDGE_COUNT,
                )
            }
        })
        .collect()
}

/// How a chunk's edges lie among the vertices.
#[derive(Clone, Copy)]
enum EdgeShape {
    /// Each edge joins two vertices no other does.
    Pairs,
    /// One source.
    FanOut,
    /// Sources and targets drawn from 1,024 each.
    Scattered,
}

/// A `Resumable` chunk of 1,024 edges as the Router sends one, run by the canister's entry point:
/// decoding, checks, the edges, the receipt and the journal.
fn bench_resumable_edges(shape: EdgeShape, width: u16) -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    for _ in 0..2 * BENCH_EDGE_COUNT {
        store.insert_vertex().expect("vertex");
    }
    let label = EdgeLabelId::from_raw(90 + width);
    let profile = match width {
        0 => EdgeInlinePropertyProfile::no_inline_property(),
        _ => EdgeInlinePropertyProfile {
            byte_width: width,
            encoding: EdgeInlinePropertyEncoding::RawU64,
        },
    };
    let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
        graph_id: GraphId::from_raw(1),
        target_shard_id: ShardId::new(0),
        target_graph_canister: ic_cdk::api::canister_self(),
        resolved_labels: ResolvedLabelTable {
            edge: vec![ResolvedEdgeLabel::new("BENCH_ORDERED", label, profile)],
            ..ResolvedLabelTable::default()
        },
        resolved_properties: ResolvedPropertyTable::default(),
        items: bench_edge_ends(shape)
            .into_iter()
            .map(|(source, target)| OrderedEdgeBatchGraphItemV1 {
                source_local_vertex_id: source.into(),
                target: OrderedEdgeTargetV1::Local(target.into()),
                directed: true,
                catalog_edge_label_id: Some(label),
                inline_property_bytes: vec![(source % 7) as u8; usize::from(width)],
                resolved_initial_edge_properties: Vec::new(),
            })
            .collect(),
    });
    let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
        mutation_id: 90_001.into(),
        graph_request_fingerprint: ordered_edge_batch_graph_request_fingerprint(&request)
            .expect("fingerprint"),
        execution_mode: OrderedBatchExecutionModeV1::Resumable,
        indexed_property_catalog: IndexedPropertyCatalog::default(),
        request,
    });
    canbench_rs::bench_fn(|| {
        let GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(receipt)) =
            pollster::block_on(execute_ordered_edge_batch(black_box(args))).expect("edge chunk")
        else {
            panic!("expected a completed receipt");
        };
        assert_eq!(receipt.logical_edge_count, u64::from(BENCH_EDGE_COUNT));
    })
}

#[bench(raw)]
fn bench_ordered_edge_resumable_pairs_1024_w0() -> canbench_rs::BenchResult {
    bench_resumable_edges(EdgeShape::Pairs, 0)
}

#[bench(raw)]
fn bench_ordered_edge_resumable_fan_out_1024_w0() -> canbench_rs::BenchResult {
    bench_resumable_edges(EdgeShape::FanOut, 0)
}

#[bench(raw)]
fn bench_ordered_edge_resumable_scattered_1024_w0() -> canbench_rs::BenchResult {
    bench_resumable_edges(EdgeShape::Scattered, 0)
}

#[bench(raw)]
fn bench_ordered_edge_resumable_scattered_1024_w8() -> canbench_rs::BenchResult {
    bench_resumable_edges(EdgeShape::Scattered, 8)
}
