//! Shared native/canbench oracle for one ordinary paired inline update.
//! Setup and every assertion stay outside the measured API call.

use super::helpers::lara_label;
use super::{EdgeHandle, GraphStore};
use gleaph_graph_kernel::entry::{EdgeDirectedness, EdgeLabelId};
use gleaph_graph_kernel::entry::{EdgeOrientation, VertexId, VertexRef};
use leaph_gql::Value;
use std::{collections::BTreeMap, hint::black_box};

#[cfg(all(feature = "canbench", target_family = "wasm"))]
type Measurement = canbench_rs::BenchResult;
#[cfg(not(all(feature = "canbench", target_family = "wasm")))]
type Measurement = ();

pub(super) fn install_w2_inline_property_profile(label_id: EdgeLabelId) {
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding::RawU16,
        },
    );
}

/// Third step: the real fixture's insert sequence, read back for neighbour/value agreement only.
#[test]
fn undirected_valued_insert_sequence_keeps_neighbours() {
    let store = GraphStore::new();
    let low = store.insert_vertex().expect("low");
    let high = store.insert_vertex().expect("high");
    let guard = store.insert_vertex().expect("guard");
    let label = crate::test_labels::edge_label_id_for_name("UndirectedSequenceNeighbour");
    install_w2_inline_property_profile(label);

    let insert = |src: VertexId, dst: VertexId, value: u16| {
        store
            .insert_undirected_edge_with_inline_property_bytes(
                src,
                dst,
                Some(label),
                &value.to_le_bytes(),
            )
            .expect("insert");
    };
    // 24 rows pass and 25 fail, so the trigger is the size of this sibling batch, not the
    // self-loop's own data.
    for value in 1000..1025u16 {
        insert(high, high, value);
    }
    for value in 2000..2008u16 {
        insert(low, low, value);
    }
    insert(high, low, 5000);
    insert(guard, guard, 6000);
    for value in 3000..3008u16 {
        insert(high, high, value);
    }
    for value in 4000..4008u16 {
        insert(low, low, value);
    }

    let read = |vertex: VertexId| {
        let mut rows: Vec<(u32, VertexId, u16)> = store
            .undirected_edges(vertex)
            .expect("rows")
            .into_iter()
            .map(|edge| {
                (
                    edge.edge_slot_index.raw(),
                    edge.neighbor_vid(),
                    u16::from_le_bytes(
                        <[u8; 2]>::try_from(edge.edge_inline_property_bytes()).expect("two bytes"),
                    ),
                )
            })
            .collect();
        rows.sort_unstable_by_key(|row| row.0);
        rows
    };

    // Read twice: a stored wrong neighbour is stable, a mapping artefact is not.
    assert_eq!(
        read(low),
        read(low),
        "the same read must return the same rows"
    );
    assert_eq!(
        read(high),
        read(high),
        "the same read must return the same rows"
    );

    for (vertex, other) in [(low, high), (high, low)] {
        for (slot, neighbour, value) in read(vertex) {
            if value == 5000 {
                assert_eq!(neighbour, other, "cross row at slot {slot}");
            } else if value == 6000 {
                assert_eq!(neighbour, guard, "guard row at slot {slot}");
            } else {
                assert_eq!(
                    neighbour, vertex,
                    "self-loop row at slot {slot} (value {value}) points at its owner"
                );
            }
        }
    }
}

/// Second step of the reproduction: two vertices that each hold valued self-loops, joined by one
/// undirected edge - the row that lands in both buckets.
#[test]
fn undirected_cross_edge_between_valued_buckets_keeps_neighbours() {
    let store = GraphStore::new();
    let low = store.insert_vertex().expect("low");
    let high = store.insert_vertex().expect("high");
    let label = crate::test_labels::edge_label_id_for_name("UndirectedCrossNeighbour");
    install_w2_inline_property_profile(label);

    // 24 rows pass and 25 fail, so the trigger is the size of this sibling batch, not the
    // self-loop's own data.
    for value in 1000..1004u16 {
        store
            .insert_undirected_edge_with_inline_property_bytes(
                high,
                high,
                Some(label),
                &value.to_le_bytes(),
            )
            .expect("high self loop");
    }
    for value in 2000..2004u16 {
        store
            .insert_undirected_edge_with_inline_property_bytes(
                low,
                low,
                Some(label),
                &value.to_le_bytes(),
            )
            .expect("low self loop");
    }
    store
        .insert_undirected_edge_with_inline_property_bytes(
            high,
            low,
            Some(label),
            &5000u16.to_le_bytes(),
        )
        .expect("cross edge");

    let read = |vertex: VertexId| {
        let mut rows: Vec<(u32, VertexId, u16)> = store
            .undirected_edges(vertex)
            .expect("rows")
            .into_iter()
            .map(|edge| {
                (
                    edge.edge_slot_index.raw(),
                    edge.neighbor_vid(),
                    u16::from_le_bytes(
                        <[u8; 2]>::try_from(edge.edge_inline_property_bytes()).expect("two bytes"),
                    ),
                )
            })
            .collect();
        rows.sort_unstable_by_key(|row| row.0);
        rows
    };

    for (vertex, self_values, other, cross_value) in [
        (low, 2000u16..2004, high, 5000u16),
        (high, 1000u16..1004, low, 5000u16),
    ] {
        let rows = read(vertex);
        let mut seen_self = 0u16;
        let mut seen_cross = false;
        for (slot, neighbour, value) in rows {
            if value == cross_value {
                assert_eq!(
                    neighbour, other,
                    "cross row at slot {slot} points at the peer"
                );
                seen_cross = true;
            } else {
                assert_eq!(
                    neighbour, vertex,
                    "self-loop row at slot {slot} (value {value}) points at its owner"
                );
                assert_eq!(value, self_values.start + seen_self);
                seen_self += 1;
            }
        }
        assert!(seen_cross, "the cross row is present in both buckets");
    }
}

/// Minimal reproduction attempt for the one row that reads back with the right value and the wrong
/// neighbour: one vertex, undirected self-loops carrying inline values, read straight back.
#[test]
fn undirected_self_loops_with_inline_values_keep_their_neighbour() {
    let store = GraphStore::new();
    let v = store.insert_vertex().expect("vertex");
    let label_id = crate::test_labels::edge_label_id_for_name("UndirectedSelfLoopNeighbour");
    install_w2_inline_property_profile(label_id);

    for value in 1..=8u16 {
        store
            .insert_undirected_edge_with_inline_property_bytes(
                v,
                v,
                Some(label_id),
                &value.to_le_bytes(),
            )
            .expect("self loop");
    }

    let mut rows: Vec<_> = store
        .undirected_edges(v)
        .expect("undirected rows")
        .into_iter()
        .map(|edge| {
            (
                edge.edge_slot_index.raw(),
                edge.neighbor_vid(),
                <[u8; 2]>::try_from(edge.edge_inline_property_bytes()).expect("two bytes"),
            )
        })
        .collect();
    rows.sort_unstable_by_key(|row| row.0);
    for (index, (_, neighbour, bytes)) in rows.iter().enumerate() {
        assert_eq!(
            *neighbour, v,
            "row {index} is a self-loop and must point at its owner"
        );
        assert_eq!(
            u16::from_le_bytes(*bytes),
            index as u16 + 1,
            "row {index} keeps the value it was inserted with"
        );
    }
    assert_eq!(rows.len(), 8);
}

#[cfg_attr(
    not(all(feature = "canbench", target_family = "wasm")),
    expect(
        clippy::semicolon_if_nothing_returned,
        reason = "`Measurement` is `()` outside the wasm canbench build, where the tail is the bench result"
    )
)]
pub(super) fn check_undirected_inline_update_reuse(canonical_prefix: u16) -> Measurement {
    let store = GraphStore::new();
    let low = store.insert_vertex().expect("low");
    let high = store.insert_vertex().expect("high");
    let guard = store.insert_vertex().expect("guard");
    let label_id = crate::test_labels::edge_label_id_for_name("UpdateUndirectedValueBothRows");
    install_w2_inline_property_profile(label_id);
    let label = lara_label(label_id.pack(EdgeDirectedness::Undirected));
    let mut expected = BTreeMap::new();
    let mut insert = |src: VertexId, dst: VertexId, value: u16| {
        let handle = store
            .insert_undirected_edge_with_inline_property_bytes(
                src,
                dst,
                Some(label_id),
                &value.to_le_bytes(),
            )
            .expect("fixture edge");
        // The model records logical inputs, not rows read back from storage.
        for (owner, neighbor) in
            [(src, dst), (dst, src)]
                .into_iter()
                .take(if src == dst { 1 } else { 2 })
        {
            expected
                .entry(owner)
                .or_insert_with(Vec::new)
                .push((neighbor, value.to_le_bytes()));
        }
        handle
    };
    // An owner's rows as the store ranks them: by other end, then by value within each.
    let ranked = |rows: &Vec<(VertexId, [u8; 2])>| {
        let mut rows = rows.clone();
        rows.sort_unstable();
        let mut out: Vec<(u32, VertexId, [u8; 2])> = Vec::with_capacity(rows.len());
        for (neighbor, value) in rows {
            let rank = out
                .last()
                .filter(|row| row.1 == neighbor)
                .map_or(0, |row| row.0 + 1);
            out.push((rank, neighbor, value));
        }
        out
    };
    for i in 0..canonical_prefix {
        insert(high, high, 1000 + i);
    }
    for i in 0..8 {
        insert(low, low, 2000 + i);
    }
    let handle = insert(high, low, 5000);
    assert_eq!(handle.owner_vertex_id, high);
    assert_eq!(handle.slot_index.raw(), 0, "the only edge between its ends");
    insert(guard, guard, 6000);
    for i in 0..8 {
        insert(high, high, 3000 + i);
        insert(low, low, 4000 + i);
    }

    let read_rows = |vertex| {
        let mut rows: Vec<_> = store
            .undirected_edges(vertex)
            .unwrap()
            .into_iter()
            .map(|edge| {
                assert_eq!(edge.label_id, label.raw());
                (
                    edge.edge_slot_index.raw(),
                    edge.neighbor_vid(),
                    <[u8; 2]>::try_from(edge.edge_inline_property_bytes()).unwrap(),
                )
            })
            .collect();
        rows.sort_unstable_by_key(|row| (row.1, row.0));
        rows
    };
    for (&vertex, rows) in &expected {
        assert_eq!(read_rows(vertex), ranked(rows));
    }
    assert_eq!(read_rows(high).len(), usize::from(canonical_prefix) + 9);
    assert_eq!(read_rows(low).len(), 17);
    assert_eq!(read_rows(guard).len(), 1);

    let note = crate::test_labels::property_id_for_name("reuse_note");
    let unrelated = EdgeHandle::at_slot(high, label, VertexRef::local(high), 0);
    for (edge, text) in [(handle, "target"), (unrelated, "unrelated")] {
        store
            .set_edge_property(
                edge.occurrence(EdgeOrientation::Forward),
                note,
                Value::Text(text.into()),
            )
            .unwrap();
    }
    let update_handle = black_box(handle);
    let replacement = black_box([8, 0]);
    let update = || store.update_edge_inline_property_at_handle(update_handle, &replacement);
    #[cfg(all(feature = "canbench", target_family = "wasm"))]
    let (measurement, outcome) = {
        let mut outcome = None;
        // Only the API call and retaining its Result are timed, not its success assertion.
        let measurement = canbench_rs::bench_fn(|| outcome = Some(update()));
        (measurement, outcome.expect("one update invocation"))
    };
    #[cfg(not(all(feature = "canbench", target_family = "wasm")))]
    let (measurement, outcome) = ((), update());
    outcome.expect("paired update");

    // The update rewrites both halves' values; the edge is the only one between its ends, so
    // every row keeps its rank.
    for (owner, neighbor) in [(high, low), (low, high)] {
        for row in expected.get_mut(&owner).unwrap() {
            if row.0 == neighbor {
                row.1 = [8, 0];
            }
        }
    }
    for (&vertex, rows) in &expected {
        assert_eq!(read_rows(vertex), ranked(rows), "all rows at {vertex:?}");
    }
    for (edge, text) in [(handle, "target"), (unrelated, "unrelated")] {
        assert_eq!(
            store
                .edge_property(edge.occurrence(EdgeOrientation::Forward), note)
                .unwrap(),
            Some(Value::Text(text.into()))
        );
    }
    let counterpart = EdgeHandle::at_slot(low, label, VertexRef::local(high), 0);
    assert_eq!(
        store
            .edge_property(counterpart.occurrence(EdgeOrientation::Forward), note)
            .unwrap(),
        Some(Value::Text("target".into()))
    );

    let summary = format!(
        "UNDIRECTED_UPDATE prefix={canonical_prefix} slot={}",
        handle.slot_index.raw(),
    );
    #[cfg(all(feature = "canbench", target_family = "wasm"))]
    {
        assert_eq!(measurement.total.calls, 1);
        ic_cdk::println!(
            "{summary} instructions={} calls={} heap_pages={} stable_pages={}",
            measurement.total.instructions,
            measurement.total.calls,
            measurement.total.heap_increase,
            measurement.total.stable_memory_increase,
        );
    }
    #[cfg(not(all(feature = "canbench", target_family = "wasm")))]
    println!("{summary}");
    measurement
}

#[cfg(all(feature = "canbench", target_family = "wasm"))]
#[canbench_rs::bench(raw)]
fn bench_graph_undirected_inline_update_fit_w2() -> canbench_rs::BenchResult {
    check_undirected_inline_update_reuse(32)
}

#[cfg(all(feature = "canbench", target_family = "wasm"))]
#[canbench_rs::bench(raw)]
fn bench_graph_undirected_inline_update_no_fit_w2() -> canbench_rs::BenchResult {
    check_undirected_inline_update_reuse(8)
}

/// A property test that must pass on the current code, so the addressing change has a net under
/// it. Values are ordinal-addressed today and will be slot-addressed after
/// the change; a test that only inserts and reads back cannot tell the two apart, so this one
/// interleaves deletes, refills of the holes they leave, updates, and maintenance passes.
#[test]
fn values_stay_with_their_rows_through_random_mutations() {
    const TARGETS: u32 = 5;
    const OPS: u32 = 240;

    let store = GraphStore::new();
    let source = store.insert_vertex().expect("source");
    let targets: Vec<VertexId> = (0..TARGETS)
        .map(|_| store.insert_vertex().expect("target"))
        .collect();
    let label = crate::test_labels::edge_label_id_for_name("SlotAddressedValues");
    install_w2_inline_property_profile(label);
    let wire = lara_label(label.pack(EdgeDirectedness::Directed));

    let mut model: BTreeMap<u32, u16> = BTreeMap::new();
    let mut state: u64 = 0x5eed_1234;
    let mut next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) as u32
    };

    let key_of = |target: u32| target;
    let value_of = |target: u32, salt: u32| -> u16 {
        // Distinct per (target, generation) so a value that stays behind would be detectable.
        (target as u16)
            .wrapping_mul(101)
            .wrapping_add((salt % 400) as u16)
    };
    let mut generation: BTreeMap<u32, u32> = BTreeMap::new();

    for op in 0..OPS {
        let target = next() % TARGETS;
        let _salt = next();
        match next() % 3 {
            // Insert or refill a hole.
            0 | 1 => {
                let generation = generation.entry(target).or_insert(0);
                *generation += 1;
                let value = value_of(target, *generation);
                if model.contains_key(&key_of(target)) {
                    let handle = store
                        .find_first_forward_handle(source, wire, |edge| {
                            edge.neighbor_vid() == targets[target as usize]
                        })
                        .expect("lookup")
                        .expect("the model says the edge exists");
                    store
                        .update_edge_inline_property_at_handle(handle, &value.to_le_bytes())
                        .expect("update");
                } else {
                    store
                        .insert_directed_edge_with_inline_property_bytes(
                            source,
                            targets[target as usize],
                            Some(label),
                            &value.to_le_bytes(),
                        )
                        .expect("insert");
                }
                model.insert(key_of(target), value);
            }
            // Delete, leaving a hole a later insert refills.
            _ => {
                if model.remove(&key_of(target)).is_some() {
                    let handle = store
                        .find_first_forward_handle(source, wire, |edge| {
                            edge.neighbor_vid() == targets[target as usize]
                        })
                        .expect("lookup")
                        .expect("the model says the edge exists");
                    store.delete_edge_by_handle(handle).expect("delete");
                }
                generation.remove(&target);
            }
        }

        if op % 40 == 39 {
            store
                .run_maintenance_best_effort(crate::facade::store::MaintenanceBudget {
                    max_instructions: 0,
                    reserve_instructions: 0,
                    max_steps: None,
                })
                .expect("maintenance");
        }

        // Every live row must read back exactly the value last written to it, and nothing else may
        // be visible.
        let mut seen: BTreeMap<u32, u16> = BTreeMap::new();
        for edge in store.directed_out_edges(source).expect("out edges") {
            let bytes: [u8; 2] = edge
                .inline_property
                .as_slice()
                .try_into()
                .expect("a width-2 value");
            let target = targets
                .iter()
                .position(|candidate| *candidate == edge.neighbor_vid())
                .expect("an edge to a known target") as u32;
            assert!(
                seen.insert(target, u16::from_le_bytes(bytes)).is_none(),
                "op {op}: the reader returned two rows for one edge"
            );
        }
        assert_eq!(
            seen, model,
            "op {op}: the values did not stay with their rows"
        );
    }
}

/// The minimal shape the property test failed on before any addressing change: deleting a
/// row that precedes another, then updating the later row's value, writes the value to the wrong row.
#[test]
fn inline_update_after_a_delete_writes_the_right_row() {
    let store = GraphStore::new();
    let source = store.insert_vertex().expect("source");
    let v0 = store.insert_vertex().expect("v0");
    let v1 = store.insert_vertex().expect("v1");
    let v2 = store.insert_vertex().expect("v2");
    let v3 = store.insert_vertex().expect("v3");
    let label = crate::test_labels::edge_label_id_for_name("UpdateAfterDelete");
    install_w2_inline_property_profile(label);
    let wire = lara_label(label.pack(EdgeDirectedness::Directed));

    let insert = |target: VertexId, value: u16| {
        store
            .insert_directed_edge_with_inline_property_bytes(
                source,
                target,
                Some(label),
                &value.to_le_bytes(),
            )
            .expect("insert");
    };
    let handle_to = |target: VertexId| {
        store
            .find_first_forward_handle(source, wire, |edge| edge.neighbor_vid() == target)
            .expect("lookup")
            .expect("edge exists")
    };

    insert(v3, 304);
    insert(v1, 102);
    insert(v2, 203);
    insert(v0, 1);

    store
        .update_edge_inline_property_at_handle(handle_to(v2), &204u16.to_le_bytes())
        .expect("update v2");
    store
        .delete_edge_by_handle(handle_to(v1))
        .expect("delete v1");
    store
        .update_edge_inline_property_at_handle(handle_to(v2), &205u16.to_le_bytes())
        .expect("update v2 again");

    let mut seen: Vec<(VertexId, u16)> = store
        .directed_out_edges(source)
        .expect("out edges")
        .into_iter()
        .map(|edge| {
            (
                edge.neighbor_vid(),
                u16::from_le_bytes(edge.inline_property.as_slice().try_into().expect("width 2")),
            )
        })
        .collect();
    seen.sort_unstable_by_key(|(vid, _)| u32::from(*vid));
    assert_eq!(
        seen,
        vec![(v0, 1), (v2, 205), (v3, 304)],
        "each row reads back the value last written to it"
    );
}
