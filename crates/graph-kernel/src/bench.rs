//! PocketIC / `canbench` targets for the stable-memory layout (ADR 0007).
//!
//! Run from `crates/graph-kernel`: `canbench` (see `canbench.yml`).

use crate::bidirectional_catalog::{
    BidirectionalCatalog, DenseEdgeLabelPolicy, DenseMaxPlusOnePolicy,
};
use crate::entry::{EdgeLabelId, PropertyId, VertexLabelId};
use crate::stable_layout::{GRAPH_STABLE_LAYOUT, INDEX_STABLE_LAYOUT, ROUTER_STABLE_LAYOUT};
use canbench_rs::bench;
use ic_stable_structures::{
    BTreeMap, DefaultMemoryImpl,
    memory_manager::{MemoryId, MemoryManager, VirtualMemory},
};
use std::hint::black_box;

type Mem = VirtualMemory<DefaultMemoryImpl>;

fn touch_n_empty_maps(n: u8) {
    let manager = MemoryManager::init(DefaultMemoryImpl::default());
    let mut maps = Vec::with_capacity(n as usize);
    for i in 0..n {
        let mem = manager.get(MemoryId::new(i));
        maps.push(BTreeMap::<u64, u64, Mem>::init(mem));
    }
    for (idx, map) in maps.iter_mut().enumerate() {
        map.insert(black_box(idx as u64), black_box(idx as u64 + 1));
    }
    black_box(maps.len());
}

fn router_three_catalog_intern_round() {
    let manager = MemoryManager::init(DefaultMemoryImpl::default());
    let mut vertex = BidirectionalCatalog::<VertexLabelId, Mem, Mem, DenseMaxPlusOnePolicy>::init(
        manager.get(MemoryId::new(0)),
        manager.get(MemoryId::new(1)),
    );
    let mut edge = BidirectionalCatalog::<EdgeLabelId, Mem, Mem, DenseEdgeLabelPolicy>::init(
        manager.get(MemoryId::new(2)),
        manager.get(MemoryId::new(3)),
    );
    let mut property = BidirectionalCatalog::<PropertyId, Mem, Mem, DenseMaxPlusOnePolicy>::init(
        manager.get(MemoryId::new(4)),
        manager.get(MemoryId::new(5)),
    );

    for i in 0..32u32 {
        let name = format!("name_{i}");
        black_box(vertex.get_or_insert(&format!("v_{name}")).expect("vertex"));
        black_box(edge.get_or_insert(&format!("e_{name}")).expect("edge"));
        black_box(
            property
                .get_or_insert(&format!("p_{name}"))
                .expect("property"),
        );
    }
}

/// Cold `MemoryManager` + one `BTreeMap` init+insert per region of the graph-index layout.
#[bench(raw)]
fn bench_layout_memory_manager_cold_touch_index() -> canbench_rs::BenchResult {
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("layout_mm_touch");
        touch_n_empty_maps(INDEX_STABLE_LAYOUT.region_count() as u8);
    })
}

/// Same as [`bench_layout_memory_manager_cold_touch_index`] for the router layout.
#[bench(raw)]
fn bench_layout_memory_manager_cold_touch_router() -> canbench_rs::BenchResult {
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("layout_mm_touch");
        touch_n_empty_maps(ROUTER_STABLE_LAYOUT.region_count() as u8);
    })
}

/// Same as [`bench_layout_memory_manager_cold_touch_index`] for the graph layout.
#[bench(raw)]
fn bench_layout_memory_manager_cold_touch_graph() -> canbench_rs::BenchResult {
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("layout_mm_touch");
        touch_n_empty_maps(GRAPH_STABLE_LAYOUT.region_count() as u8);
    })
}

/// Router resolution path: three `BidirectionalCatalog` pairs (six `VirtualMemory` regions).
#[bench(raw)]
fn bench_layout_router_three_catalog_intern_6vm() -> canbench_rs::BenchResult {
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("layout_router_catalog_intern");
        router_three_catalog_intern_round();
    })
}

// -----------------------------------------------------------------------------
// `seed_bindings_blob` codec: the shapes the Router sends.
// -----------------------------------------------------------------------------

mod seed_wire_benches {
    use crate::plan_exec::{
        LocalEdgePosting, SeedBindingEntry, SeedBindingsWire, SeedFloat64Binding, SeedRelationWire,
        SeedRowWire, SeedVertexBinding,
    };
    use crate::seed_wire::{decode_seed_bindings, encode_seed_bindings};
    use canbench_rs::bench;
    use std::hint::black_box;

    /// A fixed-vertex SET/REMOVE: the bound target alone.
    fn mutation_target() -> SeedBindingsWire {
        SeedBindingsWire::MutationTarget(SeedVertexBinding {
            variable: "v".into(),
            local_vertex_id: 4_096,
            required_vertex_label_ids: Vec::new(),
        })
    }

    /// A `SEARCH` top 32: one row per hit, its vertex and its score.
    fn search_rows_32() -> SeedBindingsWire {
        SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: (0..32u32)
                .map(|hit| SeedRowWire {
                    vertex_bindings: vec![SeedVertexBinding {
                        variable: "doc".into(),
                        local_vertex_id: 10_000 + hit * 37,
                        required_vertex_label_ids: vec![3],
                    }],
                    float64_bindings: vec![SeedFloat64Binding {
                        variable: "score".into(),
                        value: 1.0 / f64::from(hit + 1),
                    }],
                })
                .collect(),
            complete_prefix_rows: false,
        })
    }

    /// An index anchor resolved to 256 vertices and 64 edges of one shard.
    fn anchor_entries_256() -> SeedBindingsWire {
        SeedBindingsWire::Relation(SeedRelationWire {
            entries: vec![
                SeedBindingEntry {
                    variable: "u".into(),
                    local_vertex_ids: (0..256u32).map(|i| i * 13).collect(),
                    local_edge_postings: Vec::new(),
                },
                SeedBindingEntry {
                    variable: "e".into(),
                    local_vertex_ids: Vec::new(),
                    local_edge_postings: (0..64u32)
                        .map(|i| LocalEdgePosting {
                            owner_vertex_id: i * 7,
                            label_id: 2,
                            target: i * 7 + 1,
                            slot_index: i,
                        })
                        .collect(),
                },
            ],
            rows: Vec::new(),
            complete_prefix_rows: false,
        })
    }

    /// One operation's complete prefix of 2048 seed rows: a seed at the scale of a bulk read.
    fn complete_rows_2048() -> SeedBindingsWire {
        SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: (0..2048u32)
                .map(|row| SeedRowWire {
                    vertex_bindings: vec![SeedVertexBinding {
                        variable: "poster".into(),
                        local_vertex_id: row,
                        required_vertex_label_ids: Vec::new(),
                    }],
                    float64_bindings: Vec::new(),
                })
                .collect(),
            complete_prefix_rows: true,
        })
    }

    fn encode(seeds: SeedBindingsWire) -> canbench_rs::BenchResult {
        canbench_rs::bench_fn(|| {
            black_box(encode_seed_bindings(black_box(&seeds)));
        })
    }

    fn decode(seeds: SeedBindingsWire) -> canbench_rs::BenchResult {
        let bytes = encode_seed_bindings(&seeds);
        canbench_rs::bench_fn(|| {
            black_box(decode_seed_bindings(black_box(&bytes)).expect("decode seeds"));
        })
    }

    #[bench(raw)]
    fn bench_seed_wire_encode_mutation_target() -> canbench_rs::BenchResult {
        encode(mutation_target())
    }

    #[bench(raw)]
    fn bench_seed_wire_decode_mutation_target() -> canbench_rs::BenchResult {
        decode(mutation_target())
    }

    #[bench(raw)]
    fn bench_seed_wire_encode_search_rows_32() -> canbench_rs::BenchResult {
        encode(search_rows_32())
    }

    #[bench(raw)]
    fn bench_seed_wire_decode_search_rows_32() -> canbench_rs::BenchResult {
        decode(search_rows_32())
    }

    #[bench(raw)]
    fn bench_seed_wire_encode_anchor_entries_256() -> canbench_rs::BenchResult {
        encode(anchor_entries_256())
    }

    #[bench(raw)]
    fn bench_seed_wire_decode_anchor_entries_256() -> canbench_rs::BenchResult {
        decode(anchor_entries_256())
    }

    #[bench(raw)]
    fn bench_seed_wire_encode_complete_rows_2048() -> canbench_rs::BenchResult {
        encode(complete_rows_2048())
    }

    #[bench(raw)]
    fn bench_seed_wire_decode_complete_rows_2048() -> canbench_rs::BenchResult {
        decode(complete_rows_2048())
    }
}

/// The Router's name lists indexed for a call: building the index, then 16,000 lookups each way
/// (naming the properties of returned elements, and reading `n.prop` per row).
mod name_index {
    use crate::entry::PropertyId;
    use crate::name_index::PropertyIndex;
    use crate::plan_exec::{ResolvedProperty, ResolvedPropertyTable};
    use canbench_rs::{bench, bench_fn};
    use std::hint::black_box;

    const LOOKUPS: u32 = 16_000;

    fn table(properties: u32) -> ResolvedPropertyTable {
        ResolvedPropertyTable {
            properties: (0..properties)
                .map(|i| ResolvedProperty {
                    name: format!("property_name_{i:05}"),
                    id: PropertyId::from_raw(i + 1),
                })
                .collect(),
            declared_numbers: vec![],
        }
    }

    fn index(properties: u32) -> PropertyIndex {
        PropertyIndex::try_from(table(properties)).unwrap_or_default()
    }

    fn build(properties: u32) -> canbench_rs::BenchResult {
        let table = table(properties);
        bench_fn(|| {
            black_box(PropertyIndex::try_from(black_box(table.clone())).ok());
        })
    }

    fn names_by_id(properties: u32) -> canbench_rs::BenchResult {
        let index = index(properties);
        bench_fn(|| {
            let mut total = 0usize;
            for lookup in 0..LOOKUPS {
                let id = PropertyId::from_raw(lookup % properties + 1);
                total += index.name(black_box(id)).map_or(0, str::len);
            }
            black_box(total);
        })
    }

    fn ids_by_name(properties: u32) -> canbench_rs::BenchResult {
        let index = index(properties);
        let names: Vec<String> = (0..16u32)
            .map(|i| format!("property_name_{:05}", (i * 7919) % properties))
            .collect();
        bench_fn(|| {
            let mut total = 0u32;
            for name in names.iter().cycle().take(LOOKUPS as usize) {
                total = total.wrapping_add(index.id(black_box(name)).map_or(0, PropertyId::raw));
            }
            black_box(total);
        })
    }

    #[bench(raw)]
    fn name_index_build_256() -> canbench_rs::BenchResult {
        build(256)
    }

    #[bench(raw)]
    fn name_index_build_4096() -> canbench_rs::BenchResult {
        build(4096)
    }

    #[bench(raw)]
    fn name_index_names_by_id_256() -> canbench_rs::BenchResult {
        names_by_id(256)
    }

    #[bench(raw)]
    fn name_index_names_by_id_4096() -> canbench_rs::BenchResult {
        names_by_id(4096)
    }

    #[bench(raw)]
    fn name_index_ids_by_name_256() -> canbench_rs::BenchResult {
        ids_by_name(256)
    }

    #[bench(raw)]
    fn name_index_ids_by_name_4096() -> canbench_rs::BenchResult {
        ids_by_name(4096)
    }
}
