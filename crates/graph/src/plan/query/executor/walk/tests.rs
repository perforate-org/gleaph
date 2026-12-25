//! A walk across two shards, each shard on its own thread (the store is thread-local).

use std::collections::BTreeSet;
use std::sync::mpsc;
use std::thread;

use gleaph_graph_kernel::federation::GlobalVertexId;
use gleaph_graph_kernel::name_index::PropertyIndex;
use gleaph_graph_kernel::plan_exec::{ResolvedProperty, ResolvedPropertyTable};
use gleaph_graph_kernel::walk_wire::{WalkCandidateV1, WalkExitV1, WalkResumeV1, WalkRowsV1};

use super::super::test_support::*;
use crate::facade::RemoteEdgeEnds;
use crate::plan::query::{execute_plan_query_bindings_with_outcome, exits_to_wire, rows_from_wire};
use crate::plan::seed_anchor::SeededPlan;

type Job = Box<dyn FnOnce(&GraphStore) + Send>;

/// One shard of the graph, its store living on a thread of its own.
struct Shard {
    jobs: mpsc::Sender<Job>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Shard {
    fn new(shard: u32) -> Self {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let thread = thread::spawn(move || {
            let store = GraphStore::new();
            configure_test_federation_on(&store, ShardId::new(shard));
            for job in inbox {
                job(&store);
            }
        });
        Self {
            jobs,
            thread: Some(thread),
        }
    }

    fn run<R: Send + 'static>(&self, job: impl FnOnce(&GraphStore) -> R + Send + 'static) -> R {
        let (reply, answer) = mpsc::channel();
        self.jobs
            .send(Box::new(move |store| {
                let _ = reply.send(job(store));
            }))
            .expect("shard thread alive");
        answer.recv().expect("shard answered")
    }
}

impl Drop for Shard {
    fn drop(&mut self) {
        let (jobs, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.jobs, jobs));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn execution() -> GqlExecutionContext {
    let properties = ["name", "age", "distance"]
        .into_iter()
        .map(|name| ResolvedProperty {
            name: name.into(),
            id: crate::test_labels::property_id_for_name(name),
        })
        .collect();
    GqlExecutionContext {
        resolved_properties: Some(
            PropertyIndex::try_from(ResolvedPropertyTable {
                properties,
                declared_numbers: vec![],
            })
            .expect("table"),
        ),
        ..GqlExecutionContext::default()
    }
}

/// What one shard makes of `query`: its rows as values, and the rows it hands on.
fn run_query(
    store: &GraphStore,
    query: &str,
    resume: Option<WalkRowsV1>,
) -> (Vec<BTreeMap<String, Value>>, Vec<WalkExitV1>) {
    run_plan(store, &plan_gql(query), resume)
}

/// [`run_query`] for a plan already made.
fn run_plan(
    store: &GraphStore,
    plan: &leaph_gql_planner::PhysicalPlan,
    resume: Option<WalkRowsV1>,
) -> (Vec<BTreeMap<String, Value>>, Vec<WalkExitV1>) {
    let execution = execution();
    let start = match resume {
        Some(rows) => {
            let (at, rows, carry) =
                rows_from_wire(store, &execution, plan, rows).expect("rows decode");
            SeededPlan::resumed(plan.ops(), at, rows, carry).expect("resume point")
        }
        None => SeededPlan::plain(plan.ops(), vec![crate::plan::empty_row_for_plan(plan)])
            .walking(plan.ops()),
    };
    let outcome = pollster::block_on(execute_plan_query_bindings_with_outcome(
        store,
        start,
        &params(),
        None,
        execution.clone(),
    ))
    .expect("walk");
    let rows = crate::plan::materialize_plan_rows(
        store,
        &gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture(),
        execution.element_names(),
        &outcome.rows,
    )
    .expect("materialize");
    (rows, exits_to_wire(outcome.walk_exits).expect("exits"))
}

fn insert_person(store: &GraphStore, name: &str, age: i64) -> GlobalVertexId {
    let vertex = store
        .insert_vertex_named(
            ["Person"],
            [
                ("name", Value::Text(name.into())),
                ("age", Value::Int64(age)),
            ],
        )
        .expect("vertex");
    store.global_vertex_id(vertex).expect("global id")
}

/// A directed edge between vertices of two shards: its home copy and its mirror.
fn link(from: &Shard, to: &Shard, source: GlobalVertexId, target: GlobalVertexId) {
    link_with(from, to, (source, target), None);
}

/// [`link`] with a `distance` on the home copy.
fn link_with(
    from: &Shard,
    to: &Shard,
    (source, target): (GlobalVertexId, GlobalVertexId),
    distance: Option<u16>,
) {
    let write =
        move |store: &GraphStore,
              ends: fn(&GraphStore, GlobalVertexId, GlobalVertexId) -> RemoteEdgeEnds| {
            let bytes = distance.map(u16::to_le_bytes);
            store
                .insert_remote_edge(
                    ends(store, source, target),
                    distance.map(|_| road()),
                    bytes.as_ref().map_or(&[][..], |bytes| &bytes[..]),
                    Vec::new(),
                    0.into(),
                )
                .expect("remote edge");
        };
    from.run(move |store| {
        write(store, |store, source, target| RemoteEdgeEnds::Outgoing {
            source: store.resolve_local_vertex(source).expect("local source"),
            target,
        });
    });
    to.run(move |store| {
        write(store, |store, source, target| RemoteEdgeEnds::Incoming {
            source,
            target: store.resolve_local_vertex(target).expect("local target"),
        });
    });
}

/// How many of the shortest candidates for one search and destination the Router keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    One,
    All,
    Cheapest(usize),
    /// The `k` cheapest, gathered into one row on the shard that found the cheapest.
    Gathered(usize),
}

/// What the Router makes of `query`: the plan on every shard, then every exit followed, and the
/// shortest-path candidates settled once nothing else is left.
fn follow(home: &Shard, away: &Shard, query: &'static str) -> Vec<BTreeMap<String, Value>> {
    follow_keeping(home, away, query, Keep::One)
}

fn follow_keeping(
    home: &Shard,
    away: &Shard,
    query: &'static str,
    keep: Keep,
) -> Vec<BTreeMap<String, Value>> {
    let mut found = Vec::new();
    let mut pending = Vec::new();
    let mut held: Vec<WalkExitV1> = Vec::new();
    let mut pads: Vec<WalkExitV1> = Vec::new();
    let mut matched: BTreeSet<Vec<u8>> = BTreeSet::new();
    for shard in [home, away] {
        let (rows, exits) = shard.run(move |store| run_query(store, query, None));
        found.extend(rows);
        pending.extend(exits);
    }
    let mut rounds = 0;
    loop {
        if pending.is_empty() {
            if held.is_empty() && pads.is_empty() {
                break;
            }
            pending = settle(std::mem::take(&mut held), keep);
            pending.extend(unmatched(std::mem::take(&mut pads), &matched));
            matched.clear();
        }
        let Some(exit) = pending.pop() else {
            break;
        };
        match exit.rows.resume {
            WalkResumeV1::Candidate(_) => {
                held.push(exit);
                continue;
            }
            WalkResumeV1::Padding(_) => {
                pads.push(exit);
                continue;
            }
            WalkResumeV1::Matched(_) => {
                matched.extend(
                    exit.rows
                        .rows
                        .into_iter()
                        .filter_map(|row| row.optional_origin),
                );
                continue;
            }
            _ => {}
        }
        // What the Router makes of spread rows: joining rows for every other shard.
        let exit = match exit.rows.resume {
            WalkResumeV1::Spread(join) => WalkExitV1 {
                shard_id: if exit.shard_id == ShardId::new(0) {
                    ShardId::new(1)
                } else {
                    ShardId::new(0)
                },
                rows: WalkRowsV1 {
                    resume: WalkResumeV1::Joining(join),
                    rows: exit.rows.rows,
                    within: None,
                },
            },
            _ => exit,
        };
        rounds += 1;
        assert!(rounds < 16, "a walk ends");
        let shard = if exit.shard_id == ShardId::new(0) {
            home
        } else {
            away
        };
        let resume = exit.rows.clone();
        let (rows, exits) = shard.run(move |store| run_query(store, query, Some(resume)));
        found.extend(rows);
        pending.extend(exits);
    }
    found
}

/// The shortest candidates per origin and destination, resumed after the search: what the
/// Router's settling does, with costs ordered as GQL numbers.
fn settle(held: Vec<WalkExitV1>, keep: Keep) -> Vec<WalkExitV1> {
    let order = |left: &Value, right: &Value| {
        leaph_gql::numeric_order::compare_normalized_numeric(left, right).expect("numeric costs")
    };
    let mut rows = Vec::new();
    for exit in held {
        let op = exit.rows.resume.op();
        for mut row in exit.rows.rows {
            let candidate = row.candidate.take().expect("candidate key");
            let cost = Value::from_binary_bytes(&candidate.cost).expect("cost decodes");
            rows.push((
                cost,
                (candidate.origin, candidate.dst),
                exit.shard_id,
                op,
                row,
            ));
        }
    }
    rows.sort_by(|left, right| order(&left.0, &right.0));
    let mut taken: BTreeMap<(Vec<u8>, GlobalVertexId), (usize, Value)> = BTreeMap::new();
    let mut gathered: BTreeMap<(Vec<u8>, GlobalVertexId), WalkExitV1> = BTreeMap::new();
    let mut out = Vec::new();
    for (cost, key, shard_id, op, row) in rows {
        let (count, least) = taken.entry(key.clone()).or_insert((0, cost.clone()));
        let keeps = match keep {
            Keep::One => *count < 1,
            Keep::All => order(least, &cost).is_eq(),
            Keep::Cheapest(k) | Keep::Gathered(k) => *count < k,
        };
        if !keeps {
            continue;
        }
        *count += 1;
        if let Keep::Gathered(_) = keep {
            let group = gathered.entry(key.clone()).or_insert_with(|| WalkExitV1 {
                shard_id,
                rows: WalkRowsV1 {
                    resume: WalkResumeV1::Grouping(op),
                    rows: Vec::new(),
                    within: None,
                },
            });
            let mut row = row;
            row.candidate = Some(WalkCandidateV1 {
                origin: key.0,
                dst: key.1,
                cost: Vec::new(),
            });
            group.rows.rows.push(row);
            continue;
        }
        out.push(WalkExitV1 {
            shard_id,
            rows: WalkRowsV1 {
                resume: WalkResumeV1::Before(op + 1),
                rows: vec![row],
                within: None,
            },
        });
    }
    out.extend(gathered.into_values());
    out
}

/// The padded rows of optional matches no shard matched, resumed after the optional match.
fn unmatched(pads: Vec<WalkExitV1>, matched: &BTreeSet<Vec<u8>>) -> Vec<WalkExitV1> {
    let mut out = Vec::new();
    for pad in pads {
        let op = pad.rows.resume.op();
        for mut row in pad.rows.rows {
            let origin = row.optional_origin.take().expect("padding origin");
            if !matched.contains(&origin) {
                out.push(WalkExitV1 {
                    shard_id: pad.shard_id,
                    rows: WalkRowsV1 {
                        resume: WalkResumeV1::Before(op + 1),
                        rows: vec![row],
                        within: None,
                    },
                });
            }
        }
    }
    out
}

fn local_edge(shard: &Shard, source: GlobalVertexId, target: GlobalVertexId) {
    local_edge_with(shard, (source, target), None);
}

fn local_edge_with(
    shard: &Shard,
    (source, target): (GlobalVertexId, GlobalVertexId),
    distance: Option<u16>,
) {
    shard.run(move |store| {
        let source = store.resolve_local_vertex(source).expect("source");
        let target = store.resolve_local_vertex(target).expect("target");
        match distance {
            Some(distance) => store
                .insert_directed_edge_with_inline_property_bytes(
                    source,
                    target,
                    Some(road()),
                    &distance.to_le_bytes(),
                )
                .map(|_| ()),
            None => store
                .insert_directed_edge_named(
                    source,
                    target,
                    None::<&str>,
                    Vec::<(&str, Value)>::new(),
                )
                .map(|_| ()),
        }
        .expect("local edge");
    });
}

/// An edge label whose edges hold an inline `distance` (a little-endian `u16`).
fn road() -> gleaph_graph_kernel::entry::EdgeLabelId {
    let label = crate::test_labels::edge_label_id_for_name("WalkRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label,
        gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding::RawU16,
        },
    );
    crate::test_labels::install_test_edge_inline_property(
        label,
        crate::test_labels::property_id_for_name("distance"),
    );
    label
}

fn count(row: &BTreeMap<String, Value>, column: &str) -> u64 {
    match row.get(column) {
        Some(Value::Int64(n)) => u64::try_from(*n).expect("count"),
        Some(Value::Uint64(n)) => *n,
        other => panic!("expected a count in {column}, got {other:?}"),
    }
}

fn text(row: &BTreeMap<String, Value>, column: &str) -> String {
    match row.get(column) {
        Some(Value::Text(text)) => text.clone(),
        other => panic!("expected text in {column}, got {other:?}"),
    }
}

#[test]
fn a_hop_onto_another_shard_finishes_there_with_what_the_row_carries() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let (bob, carl) = away.run(|store| {
        (
            insert_person(store, "bob", 5),
            insert_person(store, "carl", 1),
        )
    });
    let ann = home.run(|store| insert_person(store, "ann", 30));
    link(&home, &away, ann, bob);
    link(&home, &away, ann, carl);
    let query = "MATCH (a)-[e]->(b) WHERE b.age > 3 RETURN a.name AS an, b.name AS bn";

    let (rows, exits) = home.run(move |store| run_query(store, query, None));
    assert!(rows.is_empty(), "both destinations live on the other shard");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0].shard_id, ShardId::new(1));
    assert!(matches!(
        exits[0].rows.resume,
        WalkResumeV1::FinishingHop(_)
    ));
    assert_eq!(
        exits[0].rows.rows.len(),
        2,
        "the destination filter runs where it lives"
    );

    let resume = exits[0].rows.clone();
    let (rows, exits) = away.run(move |store| run_query(store, query, Some(resume)));
    assert!(exits.is_empty());
    assert_eq!(rows.len(), 1);
    assert_eq!(
        text(&rows[0], "an"),
        "ann",
        "the carried vertex reads its own property"
    );
    assert_eq!(text(&rows[0], "bn"), "bob");
}

/// An `EXISTS` policy on a vertex the walk reaches runs on the shard the vertex lives on.
#[test]
fn a_probe_after_a_hop_runs_where_the_vertex_lives() {
    use leaph_gql_planner::plan::PlanOp;

    /// Keeps the `b` that has an outgoing edge.
    fn plan() -> leaph_gql_planner::PhysicalPlan {
        let probe = plan_gql("MATCH (b)-[e]->(c) RETURN b.name AS bn")
            .ops()
            .iter()
            .find(|op| matches!(op, PlanOp::Expand { .. }))
            .expect("expand")
            .clone();
        let mut ops = plan_gql("MATCH (a)-[e]->(b) RETURN a.name AS an, b.name AS bn")
            .ops()
            .to_vec();
        let site = ops
            .iter()
            .position(|op| matches!(op, PlanOp::Expand { .. }))
            .expect("expand");
        if let PlanOp::Expand {
            dst_property_projection,
            ..
        } = &mut ops[site]
        {
            *dst_property_projection = None;
        }
        ops.insert(
            site + 1,
            PlanOp::SemiApply {
                source: "b".into(),
                hops: Vec::new(),
                terminal_predicates: Vec::new(),
                sub_plan: vec![probe],
            },
        );
        leaph_gql_planner::PhysicalPlan::from_ops(ops)
    }

    let home = Shard::new(0);
    let away = Shard::new(1);
    let (bob, carl, dan) = away.run(|store| {
        (
            insert_person(store, "bob", 5),
            insert_person(store, "carl", 1),
            insert_person(store, "dan", 2),
        )
    });
    let ann = home.run(|store| insert_person(store, "ann", 30));
    link(&home, &away, ann, bob);
    link(&home, &away, ann, carl);
    local_edge(&away, bob, dan);

    let (rows, exits) = home.run(|store| run_plan(store, &plan(), None));
    assert!(rows.is_empty(), "both destinations live on the other shard");
    assert_eq!(exits.len(), 1);
    let resume = exits[0].rows.clone();
    let (rows, exits) = away.run(move |store| run_plan(store, &plan(), Some(resume)));
    assert!(exits.is_empty());
    assert_eq!(rows.len(), 1, "carl leads nowhere: {rows:?}");
    assert_eq!(text(&rows[0], "bn"), "bob");
}

#[test]
fn a_walk_that_returns_home_reads_its_vertices_in_place() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let bob = away.run(|store| insert_person(store, "bob", 5));
    let (ann, dora) = home.run(|store| {
        (
            insert_person(store, "ann", 30),
            insert_person(store, "dora", 40),
        )
    });
    link(&home, &away, ann, bob);
    link(&away, &home, bob, dora);
    let query = "MATCH (a)-[e]->(b)-[f]->(c) RETURN a.name AS an, b.name AS bn, c.name AS cn";

    let (rows, exits) = home.run(move |store| run_query(store, query, None));
    assert!(rows.is_empty());
    assert_eq!(exits.len(), 1);
    let resume = exits[0].rows.clone();

    let (rows, exits) = away.run(move |store| run_query(store, query, Some(resume)));
    assert!(rows.is_empty(), "the second hop lands back home");
    assert_eq!(exits.len(), 1);
    assert_eq!(exits[0].shard_id, ShardId::new(0));
    let resume = exits[0].rows.clone();

    let (rows, exits) = home.run(move |store| run_query(store, query, Some(resume)));
    assert!(exits.is_empty());
    assert_eq!(rows.len(), 1);
    assert_eq!(text(&rows[0], "an"), "ann");
    assert_eq!(text(&rows[0], "bn"), "bob");
    assert_eq!(text(&rows[0], "cn"), "dora");
}

#[test]
fn an_expand_from_a_carried_vertex_goes_back_to_its_shard() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let bob = away.run(|store| insert_person(store, "bob", 5));
    let ann = home.run(|store| insert_person(store, "ann", 30));
    link(&home, &away, ann, bob);
    home.run(move |store| {
        let dora = insert_person(store, "dora", 40);
        let ann = store.resolve_local_vertex(ann).expect("ann");
        let dora = store.resolve_local_vertex(dora).expect("dora");
        store
            .insert_directed_edge_named(ann, dora, None::<&str>, Vec::<(&str, Value)>::new())
            .expect("local edge");
    });
    // Both hops start at `a`: whichever end the plan starts from, the hop from `a` runs where `a`
    // lives.
    let query = "MATCH (b)<-[e]-(a)-[f]->(c) WHERE b.age < 10 RETURN b.name AS bn, c.name AS cn";

    let found: Vec<(String, String)> = follow(&home, &away, query)
        .iter()
        .map(|row| (text(row, "bn"), text(row, "cn")))
        .collect();
    assert!(found.iter().all(|(b, _)| b == "bob"), "{found:?}");
    assert!(
        found.contains(&("bob".to_owned(), "dora".to_owned())),
        "the second hop ran at `a`'s shard: {found:?}"
    );
}

#[test]
fn a_variable_length_path_walks_on_through_other_shards() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let bob = away.run(|store| insert_person(store, "bob", 5));
    let (ann, dora, eve, fay) = home.run(|store| {
        (
            insert_person(store, "ann", 30),
            insert_person(store, "dora", 40),
            insert_person(store, "eve", 20),
            insert_person(store, "fay", 50),
        )
    });
    local_edge(&home, ann, eve);
    link(&home, &away, ann, bob);
    link(&away, &home, bob, dora);
    local_edge(&home, dora, fay);
    // Back to where the path started: no vertex repeats on a path, here or across shards.
    local_edge(&home, dora, ann);
    let query = "MATCH p = (a)-[e]->{1,3}(c) WHERE a.name = 'ann' \
                 RETURN c.name AS cn, CARDINALITY(e) AS hops, p";

    let mut found: Vec<(String, u64)> = Vec::new();
    for row in follow(&home, &away, query) {
        let hops = count(&row, "hops");
        match row.get("p") {
            Some(Value::Path(elements)) => assert_eq!(
                u64::try_from(elements.len()).expect("len"),
                2 * hops + 1,
                "the path holds every vertex and edge, on both shards"
            ),
            other => panic!("expected a path, got {other:?}"),
        }
        found.push((text(&row, "cn"), hops));
    }
    found.sort();
    assert_eq!(
        found,
        vec![
            ("bob".to_owned(), 1),
            ("dora".to_owned(), 2),
            ("eve".to_owned(), 1),
            ("fay".to_owned(), 3),
        ]
    );
}

#[test]
fn a_variable_length_path_stops_at_its_bound_on_another_shard() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let (bob, carl) = away.run(|store| {
        (
            insert_person(store, "bob", 5),
            insert_person(store, "carl", 1),
        )
    });
    let ann = home.run(|store| insert_person(store, "ann", 30));
    link(&home, &away, ann, bob);
    local_edge(&away, bob, carl);
    let query = "MATCH (a)-[e]->{2,2}(c) WHERE a.name = 'ann' RETURN c.name AS cn";

    let (rows, exits) = home.run(move |store| run_query(store, query, None));
    assert!(rows.is_empty());
    assert_eq!(exits.len(), 1);
    assert!(matches!(exits[0].rows.resume, WalkResumeV1::Extending(_)));
    let trail = exits[0].rows.rows[0].trail.clone().expect("trail");
    assert_eq!(trail.arrival, bob);
    assert_eq!(trail.vertices, vec![ann]);

    let found: Vec<String> = follow(&home, &away, query)
        .iter()
        .map(|row| text(row, "cn"))
        .collect();
    assert_eq!(
        found,
        vec!["carl".to_owned()],
        "bob is one hop short of the bound"
    );
}

/// ann's shard holds a three-hop path to dora; the two-hop one runs through bob on the other.
fn shortest_fixture() -> (Shard, Shard, GlobalVertexId, GlobalVertexId, GlobalVertexId) {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let bob = away.run(|store| insert_person(store, "bob", 5));
    let (ann, dora, eve, fay) = home.run(|store| {
        (
            insert_person(store, "ann", 30),
            insert_person(store, "dora", 40),
            insert_person(store, "eve", 20),
            insert_person(store, "fay", 50),
        )
    });
    local_edge(&home, ann, eve);
    local_edge(&home, eve, fay);
    local_edge(&home, fay, dora);
    link(&home, &away, ann, bob);
    link(&away, &home, bob, dora);
    (home, away, ann, dora, bob)
}

fn path_hops(row: &BTreeMap<String, Value>) -> usize {
    match row.get("p") {
        Some(Value::Path(elements)) => elements.len() / 2,
        other => panic!("expected a path, got {other:?}"),
    }
}

#[test]
fn the_shortest_path_may_run_through_another_shard() {
    let (home, away, _, _, _) = shortest_fixture();
    let query = "MATCH p = ANY SHORTEST (a)-[e]->{1,5}(c) \
                 WHERE a.name = 'ann' AND c.name = 'dora' RETURN p";
    let rows = follow(&home, &away, query);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        path_hops(&rows[0]),
        2,
        "through bob, not the three hops at home"
    );
}

#[test]
fn all_shortest_paths_gather_from_every_shard() {
    let (home, away, ann, dora, _) = shortest_fixture();
    let gus = home.run(|store| insert_person(store, "gus", 60));
    local_edge(&home, ann, gus);
    local_edge(&home, gus, dora);
    let query = "MATCH p = ALL SHORTEST (a)-[e]->{1,5}(c) \
                 WHERE a.name = 'ann' AND c.name = 'dora' RETURN p";
    let rows = follow_keeping(&home, &away, query, Keep::All);
    assert_eq!(rows.len(), 2, "through bob and through gus: {rows:?}");
    assert!(rows.iter().all(|row| path_hops(row) == 2));
}

#[test]
fn a_shortest_path_reaches_a_destination_on_another_shard() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let (bob, carl) = away.run(|store| {
        (
            insert_person(store, "bob", 5),
            insert_person(store, "carl", 1),
        )
    });
    let ann = home.run(|store| insert_person(store, "ann", 30));
    link(&home, &away, ann, bob);
    local_edge(&away, bob, carl);
    let query = "MATCH p = ANY SHORTEST (a)-[e]->{1,5}(c) \
                 WHERE a.name = 'ann' AND c.name = 'carl' RETURN a.name AS an, p";
    let rows = follow(&home, &away, query);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        text(&rows[0], "an"),
        "ann",
        "the origin is carried to the destination"
    );
    assert_eq!(path_hops(&rows[0]), 2);
}

#[test]
fn the_cheapest_path_may_take_more_hops_through_another_shard() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let bob = away.run(|store| insert_person(store, "bob", 5));
    let (ann, dora) = home.run(|store| {
        (
            insert_person(store, "ann", 30),
            insert_person(store, "dora", 40),
        )
    });
    local_edge_with(&home, (ann, dora), Some(10));
    link_with(&home, &away, (ann, bob), Some(1));
    link_with(&away, &home, (bob, dora), Some(2));
    let query = "MATCH p = ANY SHORTEST (a)-[e:WalkRoad]->{1,5}(c) COST BY e.distance \
                 WHERE a.name = 'ann' AND c.name = 'dora' RETURN p";
    let rows = follow(&home, &away, query);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        path_hops(&rows[0]),
        2,
        "1 + 2 through bob beats the direct 10"
    );
}

#[test]
fn k_shortest_paths_gather_from_every_shard() {
    let (home, away, _, _, _) = shortest_fixture();
    let query = "MATCH p = SHORTEST 2 (a)-[e]->{1,5}(c) \
                 WHERE a.name = 'ann' AND c.name = 'dora' RETURN p";
    let rows = follow_keeping(&home, &away, query, Keep::Cheapest(2));
    let mut hops: Vec<usize> = rows.iter().map(path_hops).collect();
    hops.sort_unstable();
    assert_eq!(
        hops,
        vec![2, 3],
        "through bob, then the long way at home: {rows:?}"
    );
}

#[test]
fn a_lower_bound_finds_the_longer_paths_through_another_shard() {
    let (home, away, _, dora, bob) = shortest_fixture();
    let ian = away.run(|store| insert_person(store, "ian", 7));
    local_edge(&away, bob, ian);
    link(&away, &home, ian, dora);
    let query = "MATCH p = ALL SHORTEST (a)-[e]->{3,5}(c) \
                 WHERE a.name = 'ann' AND c.name = 'dora' RETURN p";
    let rows = follow_keeping(&home, &away, query, Keep::All);
    assert_eq!(
        rows.len(),
        2,
        "through eve and fay, and through bob and ian: {rows:?}"
    );
    assert!(rows.iter().all(|row| path_hops(row) == 3));
}

#[test]
fn k_shortest_paths_from_every_shard_gather_into_one_row() {
    let (home, away, _, _, _) = shortest_fixture();
    let query = "MATCH p = SHORTEST 2 GROUP (a)-[e]->{1,5}(c) \
                 WHERE a.name = 'ann' AND c.name = 'dora' RETURN p";
    let rows = follow_keeping(&home, &away, query, Keep::Gathered(2));
    assert_eq!(rows.len(), 1, "one row for the search: {rows:?}");
    let Some(Value::List(paths)) = rows[0].get("p") else {
        panic!("expected a list of paths: {rows:?}");
    };
    let mut hops: Vec<usize> = paths
        .iter()
        .map(|path| match path {
            Value::Path(elements) => elements.len() / 2,
            other => panic!("expected a path, got {other:?}"),
        })
        .collect();
    hops.sort_unstable();
    assert_eq!(hops, vec![2, 3]);
}

fn join_fixture() -> (Shard, Shard) {
    let home = Shard::new(0);
    let away = Shard::new(1);
    home.run(|store| {
        insert_person(store, "ann", 30);
        insert_person(store, "dora", 40);
    });
    away.run(|store| {
        insert_person(store, "bob", 5);
    });
    (home, away)
}

#[test]
fn disconnected_patterns_meet_vertices_on_every_shard() {
    let (home, away) = join_fixture();
    let query = "MATCH (a), (c) WHERE a.name = 'ann' AND c.name = 'bob' \
                 RETURN a.name AS an, c.name AS cn";
    let rows = follow(&home, &away, query);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(text(&rows[0], "an"), "ann");
    assert_eq!(text(&rows[0], "cn"), "bob");
}

#[test]
fn a_join_across_shards_pairs_every_row_once() {
    let (home, away) = join_fixture();
    let query = "MATCH (a), (c) RETURN a.name AS an, c.name AS cn";
    let rows = follow(&home, &away, query);
    let mut pairs: Vec<(String, String)> = rows
        .iter()
        .map(|row| (text(row, "an"), text(row, "cn")))
        .collect();
    pairs.sort();
    let names = ["ann", "bob", "dora"];
    let mut expected: Vec<(String, String)> = names
        .iter()
        .flat_map(|a| {
            names
                .iter()
                .map(move |c| ((*a).to_owned(), (*c).to_owned()))
        })
        .collect();
    expected.sort();
    assert_eq!(pairs, expected);
}

#[test]
fn a_second_match_meets_vertices_on_every_shard() {
    let (home, away) = join_fixture();
    let query = "MATCH (a) WHERE a.name = 'bob' MATCH (c) WHERE c.name = 'dora' \
                 RETURN a.name AS an, c.name AS cn";
    let rows = follow(&home, &away, query);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(text(&rows[0], "an"), "bob");
    assert_eq!(text(&rows[0], "cn"), "dora");
}

#[test]
fn three_disconnected_patterns_meet_across_shards() {
    let (home, away) = join_fixture();
    let query = "MATCH (a), (b), (c) WHERE a.name = 'ann' AND b.name = 'bob' AND c.name = 'dora' \
                 RETURN a.name AS an, b.name AS bn, c.name AS cn";
    let rows = follow(&home, &away, query);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(text(&rows[0], "bn"), "bob");
}

#[test]
fn three_patterns_across_shards_pair_every_row_once() {
    let (home, away) = join_fixture();
    let query = "MATCH (a), (b), (c) RETURN a.name AS an, b.name AS bn, c.name AS cn";
    let rows = follow(&home, &away, query);
    let distinct: BTreeSet<(String, String, String)> = rows
        .iter()
        .map(|row| (text(row, "an"), text(row, "bn"), text(row, "cn")))
        .collect();
    assert_eq!(rows.len(), 27, "every triple once");
    assert_eq!(distinct.len(), 27);
}

/// `ann` and `dora` at home, `bob` (5) and `carl` (50) away; `ann` knows `bob` and `carl`.
fn optional_fixture() -> (Shard, Shard, GlobalVertexId) {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let (ann, _) = home.run(|store| {
        (
            insert_person(store, "ann", 30),
            insert_person(store, "dora", 40),
        )
    });
    let (bob, carl) = away.run(|store| {
        (
            insert_person(store, "bob", 5),
            insert_person(store, "carl", 50),
        )
    });
    link(&home, &away, ann, bob);
    link(&home, &away, ann, carl);
    (home, away, bob)
}

fn optional_pairs(rows: &[BTreeMap<String, Value>]) -> Vec<(String, Option<String>)> {
    let mut pairs: Vec<(String, Option<String>)> = rows
        .iter()
        .map(|row| {
            let b = match row.get("bn") {
                Some(Value::Text(name)) => Some(name.clone()),
                Some(Value::Null) | None => None,
                other => panic!("expected a name or null, got {other:?}"),
            };
            (text(row, "an"), b)
        })
        .collect();
    pairs.sort();
    pairs
}

#[test]
fn an_optional_match_completes_on_another_shard_without_padding() {
    let (home, away, _) = optional_fixture();
    let query = "MATCH (a) WHERE a.age > 20 AND a.age < 45 \
                 OPTIONAL MATCH (a)-[e]->(b) WHERE b.age < 10 \
                 RETURN a.name AS an, b.name AS bn";
    let pairs = optional_pairs(&follow(&home, &away, query));
    assert_eq!(
        pairs,
        vec![
            ("ann".to_owned(), Some("bob".to_owned())),
            ("dora".to_owned(), None),
        ]
    );
}

#[test]
fn an_optional_match_no_shard_matched_pads_its_row_once() {
    let (home, away, _) = optional_fixture();
    let query = "MATCH (a) WHERE a.name = 'ann' \
                 OPTIONAL MATCH (a)-[e]->(b) WHERE b.age > 100 \
                 RETURN a.name AS an, b.name AS bn";
    let (rows, exits) = home.run(move |store| run_query(store, query, None));
    assert!(
        rows.is_empty(),
        "the pattern went on to the other shard: {rows:?}"
    );
    assert!(
        exits
            .iter()
            .any(|exit| matches!(exit.rows.resume, WalkResumeV1::Padding(_))),
        "the padded row waits at the Router"
    );
    let pairs = optional_pairs(&follow(&home, &away, query));
    assert_eq!(pairs, vec![("ann".to_owned(), None)]);
}

#[test]
fn an_optional_match_keeps_every_match_from_every_shard() {
    let (home, away, _) = optional_fixture();
    let query = "MATCH (a) WHERE a.name = 'ann' \
                 OPTIONAL MATCH (a)-[e]->(b) \
                 RETURN a.name AS an, b.name AS bn";
    let pairs = optional_pairs(&follow(&home, &away, query));
    assert_eq!(
        pairs,
        vec![
            ("ann".to_owned(), Some("bob".to_owned())),
            ("ann".to_owned(), Some("carl".to_owned())),
        ]
    );
}

#[test]
fn an_optional_pattern_walks_back_home_and_goes_on_after() {
    let (home, away, bob) = optional_fixture();
    // bob knows eve at home: the pattern leaves home and comes back.
    let eve = home.run(|store| insert_person(store, "eve", 20));
    link(&away, &home, bob, eve);
    let query = "MATCH (a) WHERE a.name = 'ann' \
                 OPTIONAL MATCH (a)-[e]->(b)-[f]->(c) \
                 RETURN a.name AS an, b.name AS bn, c.name AS cn";
    let rows = follow(&home, &away, query);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(text(&rows[0], "bn"), "bob");
    assert_eq!(text(&rows[0], "cn"), "eve");
}

/// One shard's run of a wire plan for `query`, as the Router asks for it.
fn run_wire(
    store: &GraphStore,
    query: &str,
    mode: crate::gql_run::GqlCanisterExecutionMode,
    (seeds, mutation_id, walk): (
        Option<gleaph_graph_kernel::plan_exec::SeedBindingsWire>,
        Option<u64>,
        Option<crate::gql_run::WireWalk>,
    ),
) -> Result<crate::gql_run::WirePlanRunResult, String> {
    use crate::gql_run::{JournalMode, WirePlanRun};
    let plan = plan_gql(query);
    let params = params();
    let journal = match mutation_id {
        Some(_) => JournalMode::CompleteOnly,
        None => JournalMode::Disabled,
    };
    pollster::block_on(crate::gql_run::run_wire_plans_last_read_row_count(
        WirePlanRun {
            store,
            parameters: &params,
            mode,
            index: None,
            execution: execution(),
            seeds,
            mutation_id: mutation_id.map(Into::into),
            walk,
        },
        std::slice::from_ref(&plan),
        true,
        journal,
    ))
    .map_err(|error| error.to_string())
}

/// What the Router makes of a write whose read prefix walks across shards (ADR 0168): the prefix
/// walked on every shard with nothing written, then each shard's rows written there.
fn write_across(home: &Shard, away: &Shard, query: &'static str) -> Result<(), String> {
    write_across_as(home, away, query, 7)
}

/// [`write_across`] as the mutation `mutation`.
fn write_across_as(
    home: &Shard,
    away: &Shard,
    query: &'static str,
    mutation: u64,
) -> Result<(), String> {
    use crate::gql_run::{GqlCanisterExecutionMode, WireWalk};
    let run = |store: &GraphStore, query: &str, mode, args| {
        run_wire(store, query, mode, args).map(|run| run.walk_exits)
    };
    let shard_of = |id: ShardId| if id == ShardId::new(0) { home } else { away };
    let mut pending = Vec::new();
    for shard in [home, away] {
        pending.extend(shard.run(move |store| {
            run(
                store,
                query,
                GqlCanisterExecutionMode::CompositeQuery,
                (None, None, Some(WireWalk::BeforeWrite(None))),
            )
        })?);
    }
    let mut writes: BTreeMap<u32, Vec<gleaph_graph_kernel::walk_wire::WalkRowV1>> = BTreeMap::new();
    let mut rounds = 0;
    // What the Router does with an optional pattern's rows (ADR 0167): pads wait until every walk
    // has ended, and go on only when no shard matched them.
    let mut pads: Vec<WalkExitV1> = Vec::new();
    let mut matched: BTreeSet<Vec<u8>> = BTreeSet::new();
    loop {
        if pending.is_empty() {
            pending = unmatched(std::mem::take(&mut pads), &matched);
            matched.clear();
        }
        let Some(exit) = pending.pop() else {
            break;
        };
        match exit.rows.resume {
            WalkResumeV1::Writing(_) => {
                writes
                    .entry(exit.shard_id.raw())
                    .or_default()
                    .extend(exit.rows.rows);
                continue;
            }
            WalkResumeV1::Padding(_) => {
                pads.push(exit);
                continue;
            }
            WalkResumeV1::Matched(_) => {
                matched.extend(
                    exit.rows
                        .rows
                        .into_iter()
                        .filter_map(|row| row.optional_origin),
                );
                continue;
            }
            _ => {}
        }
        // What the Router makes of spread rows: joining rows for the other shard.
        let exit = match exit.rows.resume {
            WalkResumeV1::Spread(join) => WalkExitV1 {
                shard_id: ShardId::new(1 - exit.shard_id.raw()),
                rows: WalkRowsV1 {
                    resume: WalkResumeV1::Joining(join),
                    rows: exit.rows.rows,
                    within: None,
                },
            },
            _ => exit,
        };
        rounds += 1;
        assert!(rounds < 16, "a walk ends");
        let rows = exit.rows;
        pending.extend(shard_of(exit.shard_id).run(move |store| {
            run(
                store,
                query,
                GqlCanisterExecutionMode::CompositeQuery,
                (None, None, Some(WireWalk::BeforeWrite(Some(rows)))),
            )
        })?);
    }
    let at = WalkResumeV1::Writing(
        u32::try_from(crate::plan::mutation::read_prefix_len(
            plan_gql(query).ops(),
        ))
        .expect("op"),
    );
    for (shard, rows) in writes {
        let blob = gleaph_graph_kernel::walk_wire::encode_walk_rows(&WalkRowsV1 {
            resume: at,
            rows,
            within: None,
        })?;
        let seeds = gleaph_graph_kernel::plan_exec::SeedBindingsWire::Walked(blob);
        let exits = shard_of(ShardId::new(shard)).run(move |store| {
            run(
                store,
                query,
                GqlCanisterExecutionMode::Update,
                (Some(seeds), Some(mutation), None),
            )
        })?;
        assert!(exits.is_empty(), "a write hands nothing on");
    }
    Ok(())
}

/// `ann` (30) at home knows `bob` (5) away.
fn write_fixture() -> (Shard, Shard) {
    let home = Shard::new(0);
    let away = Shard::new(1);
    let bob = away.run(|store| insert_person(store, "bob", 5));
    let ann = home.run(|store| insert_person(store, "ann", 30));
    link(&home, &away, ann, bob);
    (home, away)
}

fn age_of(shard: &Shard, name: &'static str) -> i64 {
    let query: &'static str = match name {
        "ann" => "MATCH (p) WHERE p.name = 'ann' RETURN p.age AS age",
        _ => "MATCH (p) WHERE p.name = 'bob' RETURN p.age AS age",
    };
    let (rows, _) = shard.run(move |store| run_query(store, query, None));
    match rows.first().and_then(|row| row.get("age")) {
        Some(Value::Int64(age)) => *age,
        other => panic!("expected {name}'s age, got {other:?}"),
    }
}

#[test]
fn a_write_after_a_walk_sets_the_vertex_on_its_own_shard() {
    let (home, away) = write_fixture();
    write_across(
        &home,
        &away,
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' SET b.age = 99",
    )
    .expect("write");
    assert_eq!(age_of(&away, "bob"), 99);
    assert_eq!(age_of(&home, "ann"), 30);
}

#[test]
fn a_written_value_reads_what_the_walk_carried() {
    let (home, away) = write_fixture();
    write_across(
        &home,
        &away,
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' SET b.age = a.age + 1",
    )
    .expect("write");
    assert_eq!(age_of(&away, "bob"), 31);
}

#[test]
fn a_row_writes_where_its_written_vertex_lives_not_where_it_ended() {
    let (home, away) = write_fixture();
    write_across(
        &home,
        &away,
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' AND b.age < 10 SET a.age = b.age",
    )
    .expect("write");
    assert_eq!(age_of(&home, "ann"), 5);
    assert_eq!(age_of(&away, "bob"), 5);
}

#[test]
fn a_row_that_writes_two_shards_is_written_by_each() {
    let (home, away) = write_fixture();
    write_across(
        &home,
        &away,
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' SET a.age = 1, b.age = 2",
    )
    .expect("write");
    assert_eq!(age_of(&home, "ann"), 1);
    assert_eq!(age_of(&away, "bob"), 2);
}

#[test]
fn a_row_that_writes_two_shards_and_inserts_a_vertex_is_refused_before_anything_is_written() {
    let (home, away) = write_fixture();
    let refused = write_across(
        &home,
        &away,
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' SET a.age = 1, b.age = 2 \
         INSERT (:Person {name: 'zed', age: 9})",
    );
    assert!(
        refused
            .as_ref()
            .is_err_and(|error| error.contains("cannot insert a vertex")),
        "{refused:?}"
    );
    assert_eq!(age_of(&home, "ann"), 30);
    assert_eq!(age_of(&away, "bob"), 5);
}

#[test]
fn both_ends_of_an_edge_between_shards_are_deleted_by_their_shards() {
    let (home, away) = write_fixture();
    write_across(
        &home,
        &away,
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' DETACH DELETE a, b",
    )
    .expect("delete");
    let names = |shard: &Shard| {
        shard
            .run(|store| run_query(store, "MATCH (p) RETURN p.name AS name", None))
            .0
            .len()
    };
    assert_eq!(names(&home), 0);
    assert_eq!(names(&away), 0);
}

#[test]
fn only_a_write_whose_prefix_may_cross_and_whose_tail_takes_rows_walks_first() {
    use gleaph_gql_integration::write_walk::walks_before_write;
    let walks = |query: &str| walks_before_write(plan_gql(query).ops()).is_some();
    assert!(walks(
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' SET b.age = 1"
    ));
    assert!(walks("MATCH (a), (b) WHERE a.name = 'ann' DELETE b"));
    assert!(
        !walks("MATCH (a) WHERE a.name = 'ann' SET a.age = 1"),
        "nothing crosses"
    );
    assert!(!walks("INSERT (:Person {name: 'eve'})"), "no read prefix");
    assert!(
        !walks("MATCH (a)-[e]->(b) MERGE (b)-[:KNOWS]->(:Person {name: 'zed'})"),
        "a tail that matches a pattern of its own stays on its shard"
    );
}

#[test]
fn an_edge_inserted_between_shards_is_written_home_and_mirrored() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    away.run(|store| insert_person(store, "bob", 5));
    home.run(|store| insert_person(store, "ann", 30));
    write_across(
        &home,
        &away,
        "MATCH (a), (b) WHERE a.name = 'ann' AND b.name = 'bob' INSERT (a)-[:KNOWS]->(b)",
    )
    .expect("write");
    // What the Router delivers after the write: the mirror the home copy pinned.
    let copies = home.run(|store| store.remote_copies_page(7.into(), None, 16));
    assert_eq!(copies.len(), 1, "the home copy pins one mirror");
    away.run(move |store| {
        let applied = store.apply_remote_copies(ShardId::new(0), &copies);
        assert!(
            applied.iter().all(|applied| matches!(
                applied,
                gleaph_graph_kernel::federation::RemoteCopyApplied::Written
            )),
            "{applied:?}"
        );
    });
    let forward: Vec<String> = follow(
        &home,
        &away,
        "MATCH (a)-[e]->(b) WHERE a.name = 'ann' RETURN b.name AS bn",
    )
    .iter()
    .map(|row| text(row, "bn"))
    .collect();
    assert_eq!(forward, vec!["bob".to_owned()]);
    let backward: Vec<String> = follow(
        &home,
        &away,
        "MATCH (b)<-[e]-(a) WHERE b.name = 'bob' RETURN a.name AS an",
    )
    .iter()
    .map(|row| text(row, "an"))
    .collect();
    assert_eq!(backward, vec!["ann".to_owned()]);
}

#[test]
fn an_edge_into_this_shard_is_inserted_on_its_source_shard() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    away.run(|store| insert_person(store, "bob", 5));
    home.run(|store| insert_person(store, "ann", 30));
    write_across(
        &home,
        &away,
        "MATCH (a), (b) WHERE a.name = 'ann' AND b.name = 'bob' INSERT (a)<-[:KNOWS]-(b)",
    )
    .expect("write");
    assert!(
        home.run(|store| store.remote_copies_page(7.into(), None, 16))
            .is_empty(),
        "the home copy lives with the source"
    );
    assert_eq!(
        away.run(|store| store.remote_copies_page(7.into(), None, 16))
            .len(),
        1
    );
}

/// What the Router makes of a vertex `MERGE` across `shards` (ADR 0170): every shard probed for
/// the rows that match it, then each shard's share written there; the last shard is the latest.
fn merge_across(shards: &[&Shard], query: &'static str) -> Result<(), String> {
    use crate::gql_run::{GqlCanisterExecutionMode, WireWalk};
    use gleaph_graph_kernel::plan_exec::{MergeShareV1, SeedBindingsWire};
    let mut probes = Vec::new();
    for (id, shard) in (0_u32..).zip(shards) {
        let run = shard.run(move |store| {
            run_wire(
                store,
                query,
                GqlCanisterExecutionMode::CompositeQuery,
                (None, None, Some(WireWalk::MergeProbe)),
            )
        })?;
        let rows = gleaph_gql_ic::GqlWireRows::decode_blob(&run.rows_blob.ok_or("probe rows")?)
            .map_err(|error| error.to_string())?;
        let matched = rows
            .rows
            .iter()
            .map(|row| {
                row.columns.iter().any(|(name, value)| {
                    name == gleaph_graph_kernel::walk_wire::MERGE_PROBE_MATCHED
                        && *value == gleaph_gql_ic::GqlWireValue::Bool(true)
                })
            })
            .collect();
        probes.push((ShardId::new(id), matched));
    }
    // Each write is a mutation of its own: a repeated id replays the first one's journal.
    static MUTATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);
    let mutation = MUTATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let latest = ShardId::new(u32::try_from(shards.len() - 1).expect("shards"));
    for (shard, share) in MergeShareV1::shares(&probes, latest)? {
        let index = usize::try_from(shard.raw()).expect("shard");
        shards[index].run(move |store| {
            run_wire(
                store,
                query,
                GqlCanisterExecutionMode::Update,
                (Some(SeedBindingsWire::Merging(share)), Some(mutation), None),
            )
        })?;
    }
    Ok(())
}

/// The ages of the people called `name` on `shard`, in no order.
fn ages_named(shard: &Shard, name: &'static str) -> Vec<i64> {
    let query: &'static str = match name {
        "ann" => "MATCH (p:Person) WHERE p.name = 'ann' RETURN p.age AS age",
        "bob" => "MATCH (p:Person) WHERE p.name = 'bob' RETURN p.age AS age",
        _ => "MATCH (p:Person) WHERE p.name = 'cat' RETURN p.age AS age",
    };
    let (rows, _) = shard.run(move |store| run_query(store, query, None));
    let mut ages: Vec<i64> = rows
        .iter()
        .map(|row| match row.get("age") {
            Some(Value::Int64(age)) => *age,
            other => panic!("expected an age, got {other:?}"),
        })
        .collect();
    ages.sort_unstable();
    ages
}

/// `ann` (30) on the older shard; the newer shard is empty.
fn merge_fixture() -> (Shard, Shard) {
    let old = Shard::new(0);
    let latest = Shard::new(1);
    old.run(|store| insert_person(store, "ann", 30));
    (old, latest)
}

#[test]
fn a_merge_matched_on_an_older_shard_updates_it_and_creates_nothing() {
    let (old, latest) = merge_fixture();
    merge_across(
        &[&old, &latest],
        "MERGE (p:Person {name: 'ann'}) ON CREATE SET p.age = 1 ON MATCH SET p.age = 31",
    )
    .expect("merge");
    assert_eq!(ages_named(&old, "ann"), vec![31]);
    assert_eq!(ages_named(&latest, "ann"), Vec::<i64>::new());
}

#[test]
fn a_merge_no_shard_matched_creates_once_on_the_latest_shard() {
    let (old, latest) = merge_fixture();
    merge_across(
        &[&old, &latest],
        "MERGE (p:Person {name: 'bob'}) ON CREATE SET p.age = 1 ON MATCH SET p.age = 2",
    )
    .expect("merge");
    assert_eq!(ages_named(&old, "bob"), Vec::<i64>::new());
    assert_eq!(ages_named(&latest, "bob"), vec![1]);
    // Merged again, it matches where it was created.
    merge_across(
        &[&old, &latest],
        "MERGE (p:Person {name: 'bob'}) ON CREATE SET p.age = 1 ON MATCH SET p.age = 2",
    )
    .expect("merge again");
    assert_eq!(ages_named(&latest, "bob"), vec![2]);
}

#[test]
fn merged_rows_create_only_what_no_shard_holds_and_a_repeated_key_once() {
    let (old, latest) = merge_fixture();
    merge_across(
        &[&old, &latest],
        "FOR name IN ['ann', 'cat', 'cat'] \
         MERGE (p:Person {name: name}) ON CREATE SET p.age = 1 ON MATCH SET p.age = p.age + 10",
    )
    .expect("merge");
    assert_eq!(ages_named(&old, "ann"), vec![40]);
    assert_eq!(ages_named(&latest, "ann"), Vec::<i64>::new());
    // The second `cat` matches the first one's creation.
    assert_eq!(ages_named(&latest, "cat"), vec![11]);
    assert_eq!(ages_named(&old, "cat"), Vec::<i64>::new());
}

/// Deliver the mirrors the home copies `mutation` wrote on `from` pinned to `to`.
fn deliver_mirrors(from: &Shard, to: &Shard, from_id: u32, mutation: u64) {
    let copies = from.run(move |store| store.remote_copies_page(mutation.into(), None, 16));
    to.run(move |store| {
        let applied = store.apply_remote_copies(ShardId::new(from_id), &copies);
        assert!(
            applied.iter().all(|applied| matches!(
                applied,
                gleaph_graph_kernel::federation::RemoteCopyApplied::Written
            )),
            "{applied:?}"
        );
    });
}

/// The names `ann` reaches by `KNOWS`, read across both shards.
fn known_by_ann(home: &Shard, away: &Shard) -> Vec<String> {
    follow(
        home,
        away,
        "MATCH (a)-[e:KNOWS]->(b) WHERE a.name = 'ann' RETURN b.name AS bn",
    )
    .iter()
    .map(|row| text(row, "bn"))
    .collect()
}

#[test]
fn an_edge_merged_between_shards_is_created_once_on_its_home_shard() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    away.run(|store| insert_person(store, "bob", 5));
    home.run(|store| insert_person(store, "ann", 30));
    let query = "MATCH (a), (b) WHERE a.name = 'ann' AND b.name = 'bob' \
                 MERGE (a)-[r:KNOWS]->(b)";
    write_across_as(&home, &away, query, 21).expect("merge creates");
    deliver_mirrors(&home, &away, 0, 21);
    assert_eq!(known_by_ann(&home, &away), vec!["bob".to_owned()]);
    write_across_as(&home, &away, query, 22).expect("merge matches");
    assert!(
        home.run(|store| store.remote_copies_page(22.into(), None, 16))
            .is_empty(),
        "a matched edge pins no new mirror"
    );
    assert_eq!(known_by_ann(&home, &away), vec!["bob".to_owned()]);
}

#[test]
fn an_edge_merged_from_a_vertex_another_shard_carried_is_read_from_the_held_end() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    away.run(|store| insert_person(store, "bob", 5));
    home.run(|store| insert_person(store, "ann", 30));
    // bob -> ann: its home is bob's shard, where ann is carried.
    let query = "MATCH (a), (b) WHERE a.name = 'ann' AND b.name = 'bob' \
                 MERGE (a)<-[r:KNOWS]-(b)";
    write_across_as(&home, &away, query, 31).expect("merge creates");
    assert_eq!(
        away.run(|store| store.remote_copies_page(31.into(), None, 16))
            .len(),
        1,
        "the home copy lives with the source"
    );
    deliver_mirrors(&away, &home, 1, 31);
    write_across_as(&home, &away, query, 32).expect("merge matches");
    assert!(
        away.run(|store| store.remote_copies_page(32.into(), None, 16))
            .is_empty(),
        "the second MERGE matched the edge"
    );
    let knowers: Vec<String> = follow(
        &home,
        &away,
        "MATCH (b)-[e:KNOWS]->(a) WHERE b.name = 'bob' RETURN a.name AS an",
    )
    .iter()
    .map(|row| text(row, "an"))
    .collect();
    assert_eq!(knowers, vec!["ann".to_owned()]);
}

#[test]
fn an_edge_merge_whose_row_writes_another_shard_too_is_refused_before_anything_is_written() {
    let home = Shard::new(0);
    let away = Shard::new(1);
    away.run(|store| insert_person(store, "bob", 5));
    home.run(|store| insert_person(store, "ann", 30));
    let error = write_across(
        &home,
        &away,
        "MATCH (a), (b) WHERE a.name = 'ann' AND b.name = 'bob' \
         MERGE (a)-[r:KNOWS]->(b) ON CREATE SET b.age = 6",
    )
    .expect_err("refused");
    assert!(error.contains("home shard"), "{error}");
    assert!(known_by_ann(&home, &away).is_empty());
    assert_eq!(age_of(&away, "bob"), 5);
}

/// The ages of the people `ann` reaches by `KNOWS` who are called `name`, read across both shards.
fn ages_known_by_ann(home: &Shard, away: &Shard, name: &'static str) -> Vec<i64> {
    let query: &'static str = match name {
        "bob" => {
            "MATCH (a)-[e:KNOWS]->(b) WHERE a.name = 'ann' AND b.name = 'bob' RETURN b.age AS age"
        }
        "cat" => {
            "MATCH (a)-[e:KNOWS]->(b) WHERE a.name = 'ann' AND b.name = 'cat' RETURN b.age AS age"
        }
        _ => "MATCH (a)-[e:KNOWS]->(b) WHERE a.name = 'ann' AND b.name = 'dan' RETURN b.age AS age",
    };
    let mut ages: Vec<i64> = follow(home, away, query)
        .iter()
        .map(|row| match row.get("age") {
            Some(Value::Int64(age)) => *age,
            other => panic!("expected an age, got {other:?}"),
        })
        .collect();
    ages.sort_unstable();
    ages
}

/// `ann` (30) at home knows `bob` (5) away by a `KNOWS` edge.
fn new_end_fixture() -> (Shard, Shard) {
    let home = Shard::new(0);
    let away = Shard::new(1);
    away.run(|store| insert_person(store, "bob", 5));
    home.run(|store| insert_person(store, "ann", 30));
    write_across_as(
        &home,
        &away,
        "MATCH (a), (b) WHERE a.name = 'ann' AND b.name = 'bob' INSERT (a)-[:KNOWS]->(b)",
        40,
    )
    .expect("knows");
    deliver_mirrors(&home, &away, 0, 40);
    (home, away)
}

#[test]
fn a_merge_whose_far_end_matched_on_another_shard_creates_nothing() {
    let (home, away) = new_end_fixture();
    write_across_as(
        &home,
        &away,
        "MATCH (a) WHERE a.name = 'ann' \
         MERGE (a)-[r:KNOWS]->(b:Person {name: 'bob'}) ON CREATE SET b.age = 1 ON MATCH SET b.age = 6",
        41,
    )
    .expect("merge matches away");
    assert_eq!(ages_known_by_ann(&home, &away, "bob"), vec![6]);
    assert_eq!(ages_named(&home, "bob"), Vec::<i64>::new());
}

#[test]
fn a_merge_no_shard_matched_creates_its_far_end_with_the_near_end_once() {
    let (home, away) = new_end_fixture();
    let query = "MATCH (a) WHERE a.name = 'ann' \
                 MERGE (a)-[r:KNOWS]->(b:Person {name: 'cat'}) ON CREATE SET b.age = 1 ON MATCH SET b.age = 2";
    write_across_as(&home, &away, query, 51).expect("merge creates");
    assert_eq!(ages_named(&home, "cat"), vec![1], "created beside ann");
    assert_eq!(ages_named(&away, "cat"), Vec::<i64>::new());
    write_across_as(&home, &away, query, 52).expect("merge matches");
    assert_eq!(ages_known_by_ann(&home, &away, "cat"), vec![2]);
}

#[test]
fn merged_rows_with_a_repeated_far_end_create_it_once() {
    let (home, away) = new_end_fixture();
    write_across_as(
        &home,
        &away,
        "FOR name IN ['dan', 'dan'] MATCH (a) WHERE a.name = 'ann' \
         MERGE (a)-[r:KNOWS]->(b:Person {name: name}) ON CREATE SET b.age = 1 ON MATCH SET b.age = b.age + 10",
        61,
    )
    .expect("merge");
    assert_eq!(ages_known_by_ann(&home, &away, "dan"), vec![11]);
}

#[test]
fn rows_every_shard_yields_alike_meet_each_shards_vertices_once() {
    let (home, away) = new_end_fixture();
    let mut names: Vec<String> = follow(
        &home,
        &away,
        "FOR name IN ['dan', 'eve'] MATCH (a) WHERE a.age > 1 RETURN name AS n, a.name AS an",
    )
    .iter()
    .map(|row| format!("{}-{}", text(row, "n"), text(row, "an")))
    .collect();
    names.sort();
    assert_eq!(names, ["dan-ann", "dan-bob", "eve-ann", "eve-bob"]);
}
