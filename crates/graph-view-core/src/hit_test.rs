//! Hit testing (§21).
//!
//! Hit testing uses two conceptual stages: a coarse spatial-index candidate
//! lookup (§20) followed by a precise geometry test. The synchronized runtime's
//! uniform-grid index narrows the candidate set to the primitives near the
//! pointer, then the precise node and edge tests run only on those candidates.

use glam::Vec2;
use std::hash::BuildHasher;

use crate::graph::{EdgeId, NodeId};
use crate::paint::PaintFrame;
use crate::runtime::{EdgePrep, SyncedGraphRuntime};
use crate::style::GraphStyle;
use crate::viewport::{Viewport, WorldBounds};

/// The result of a hit test.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HitTestResult {
    /// The hit node, if any.
    pub node: Option<NodeId>,
    /// The hit edge, if any.
    pub edge: Option<EdgeId>,
}

impl HitTestResult {
    /// Whether any primitive was hit.
    #[must_use]
    pub fn is_hit(&self) -> bool {
        self.node.is_some() || self.edge.is_some()
    }
}

/// Hit-test a screen point against the graph using the scene's spatial index.
///
/// Instead of scanning every node and edge, it queries the synchronized
/// runtime's uniform-grid spatial index for candidate nodes and edge bounding
/// boxes near the screen point, then runs a precise geometry test only on those
/// candidates. Node and edge identity, geometry, and the edge curve context all
/// come from the one immutable scene snapshot that the runtime proof borrows, so
/// the selectable geometry matches the drawn geometry exactly.
pub fn hit_test<NK, EK, N, E, S>(
    synced: &SyncedGraphRuntime<'_, NK, EK, N, E, S>,
    viewport: &Viewport,
    style: &GraphStyle,
    screen_point: Vec2,
    node_label: &dyn Fn(NodeId, &N) -> Option<String>,
    edges_hittable: bool,
) -> HitTestResult
where
    NK: Eq + std::hash::Hash,
    EK: Eq + std::hash::Hash,
    S: BuildHasher + Default + Clone + Sync,
{
    let scene = synced.scene;
    let graph = scene.graph();
    let node_position = &|id: NodeId| scene.node_position(id);
    let node_cluster_center = &|id: NodeId| scene.node_cluster_center(id);

    // The point's world position; candidate lookup works in world space, then
    // the precise geometry test is run in screen space against the transformed
    // candidates.
    let world_point = viewport.screen_to_world(screen_point);
    let zoom = viewport.zoom().max(f32::EPSILON);
    // The same clamped screen radius the paint layer draws with, so a marker
    // is hittable exactly where it is drawn.
    let node_radius_screen = style.node_screen_radius(zoom);
    // Candidate margin so an edge whose curve bows near the point is not missed
    // by the coarse grid; the precise test still filters exactly. The edge
    // threshold is a screen length converted into world units for the query,
    // and the floored node radius widens the pad so floored markers are
    // reachable by the node query.
    let margin = (style.node_radius * 2.0)
        .max((style.edge_width + 2.0) / zoom)
        .max(style.node_min_screen_radius * 2.0 / zoom);
    let bounds = WorldBounds {
        min: world_point - Vec2::splat(margin),
        max: world_point + Vec2::splat(margin),
    };

    // Precise node test over indexed candidates.
    let mut best_node: Option<(NodeId, f32)> = None;
    for id in synced.visible_nodes(&bounds, margin) {
        let Some(world) = node_position(id) else {
            continue;
        };
        let screen = viewport.world_to_screen(world);
        let dist = (screen - screen_point).length();
        if dist <= node_radius_screen && best_node.is_none_or(|(_, d)| dist < d) {
            best_node = Some((id, dist));
        }
    }
    if let Some((node, _)) = best_node {
        return HitTestResult {
            node: Some(node),
            edge: None,
        };
    }

    // §21: a frame draws either individual edges or an aggregate layer. That decision belongs to
    // the frame (it depends on the visible count, which the paint build computes), so the host
    // passes it here; when edges are aggregated, no edge can be named - nodes still can.
    if !edges_hittable {
        return HitTestResult {
            node: None,
            edge: None,
        };
    }

    // Precise edge test over indexed candidates. Reuse the zoom-invariant edge
    // preparation from the runtime so density, parallel groups, midpoints, and
    // normals are not rebuilt per mouse event.
    let prep: &EdgePrep<S> = synced.edges();
    let candidates = synced.visible_edge_candidates(&bounds, margin);

    // Cheap conservative reject before any curve work: drop candidates whose
    // indexed bounding box cannot come near the pointer. The box is the same
    // extent the spatial index trusts, so the surviving set is unchanged;
    // self-loops and oversized boxes carry an unbounded extent and always
    // survive to the precise test. The screen-space hit threshold widens the
    // box so wide-zoom pointers still see every near-miss curve.
    let edge_threshold = (style.edge_width * 0.5 + 2.0).max(3.0);
    let expand = margin.max(edge_threshold / viewport.zoom().max(f32::EPSILON));
    let candidates: Vec<usize> = candidates
        .into_iter()
        .filter(|&index| {
            let (lo, hi) = &prep.curve_bboxes[index];
            world_point.x >= lo.x - expand
                && world_point.x <= hi.x + expand
                && world_point.y >= lo.y - expand
                && world_point.y <= hi.y + expand
        })
        .collect();

    // The precise curve path for a candidate edge must match the curve the
    // paint layer drew this frame, so the field mirrors the paint layer's
    // construction exactly: world coordinates over the viewport's visible
    // bounds widened by the paint layer's collection margin, the same
    // world-anchored lattice, and the same zoom-derived clearance. Filtering
    // explicitly by that predicate also guards against `visible_nodes`
    // falling back to every node on degenerate queries — the field must
    // contain exactly what `endpoints_in_field` claims below.
    let view_visible = viewport.visible_world_bounds();
    let obstacle_radius = style.node_radius * 2.0 + crate::paint::OBSTACLE_RADIUS;
    let field_margin = style.node_radius * 2.0 + obstacle_radius;
    let obstacles_world: Vec<Vec2> = synced
        .visible_nodes(&view_visible, field_margin)
        .iter()
        .filter_map(|&id| node_position(id))
        .filter(|world| crate::paint::point_in_bounds(*world, &view_visible, field_margin))
        .collect();
    let obstacles_field = crate::paint::ObstacleField::new(&obstacles_world, obstacle_radius);

    // Signed density only for the candidate edges, cached per edge by the runtime.
    let signed_densities = prep.densities_for(&candidates);

    let mut best_edge: Option<(EdgeId, f32)> = None;
    for (position, &index) in candidates.iter().enumerate() {
        let id = prep.edge_ids[index];
        let edge = graph.edge(id).expect("edge exists");
        let path = crate::paint::edge_path(
            edge,
            &crate::paint::EdgeCurveContext {
                index,
                signed_density: signed_densities[position],
                has_reverse: &prep.has_reverse,
                parallel: &prep.parallel,
                obstacles: &obstacles_field,
                obstacle_radius,
                endpoints_in_field: (
                    crate::paint::point_in_bounds(prep.source[index], &view_visible, field_margin),
                    crate::paint::point_in_bounds(prep.target[index], &view_visible, field_margin),
                ),
                // The loop axis must match the painted path exactly (label
                // dodge included), or hover targets drift off the shape.
                self_loop_has_node_label: crate::paint::node_has_paint_label(
                    graph,
                    edge.source,
                    node_label,
                ),
            },
            graph,
            node_position,
            node_cluster_center,
            viewport,
            style,
        );
        let dist = path
            .iter()
            .map(|(p0, p1, p2)| distance_to_quadratic_bezier(screen_point, *p0, *p1, *p2))
            .fold(f32::INFINITY, f32::min);
        let threshold = (style.edge_width * 0.5 + 2.0).max(3.0);
        if dist <= threshold && best_edge.is_none_or(|(_, d)| dist < d) {
            best_edge = Some((id, dist));
        }
    }

    HitTestResult {
        node: None,
        edge: best_edge.map(|(e, _)| e),
    }
}

/// Hit-test a canvas-local point against a delivered worker frame
/// (ADR 0076).
///
/// Worker-mode views have no synchronized main-thread scene read: their
/// selectable geometry is the last delivered [`PaintFrame`], whose node
/// positions, radii, and edge paths are exactly what was painted. The test
/// therefore runs purely on that snapshot with the same precedence and edge
/// threshold as the scene path — the nearest node whose drawn radius contains
/// the point wins; otherwise the nearest edge path within
/// `(edge_width / 2 + 2).max(3)` screen pixels. The snapshot can be at most
/// one frame stale during interaction, which ADR 0076 accepts for hover and
/// drag targeting.
pub fn hit_test_frame(frame: &PaintFrame, screen_point: Vec2, style: &GraphStyle) -> HitTestResult {
    let mut best_node: Option<(NodeId, f32)> = None;
    for node in &frame.nodes {
        let dist = (screen_point - node.position).length();
        if dist <= node.radius && best_node.is_none_or(|(_, best)| dist < best) {
            best_node = Some((node.id, dist));
        }
    }
    if let Some((node, _)) = best_node {
        return HitTestResult {
            node: Some(node),
            edge: None,
        };
    }

    let threshold = (style.edge_width * 0.5 + 2.0).max(3.0);
    let mut best_edge: Option<(EdgeId, f32)> = None;
    for edge in &frame.edges {
        let dist = edge
            .path
            .iter()
            .map(|(p0, p1, p2)| distance_to_quadratic_bezier(screen_point, *p0, *p1, *p2))
            .fold(f32::INFINITY, f32::min);
        if dist <= threshold && best_edge.is_none_or(|(_, best)| dist < best) {
            best_edge = Some((edge.id, dist));
        }
    }

    HitTestResult {
        node: None,
        edge: best_edge.map(|(edge, _)| edge),
    }
}

/// Distance from a point to a quadratic Bézier curve, sampled at fixed steps.
fn distance_to_quadratic_bezier(p: Vec2, a: Vec2, control: Vec2, b: Vec2) -> f32 {
    const SAMPLES: usize = 16;
    let mut min = f32::INFINITY;
    let mut prev = a;
    for i in 1..=SAMPLES {
        let t = i as f32 / SAMPLES as f32;
        let inv = 1.0 - t;
        let point = inv * inv * a + 2.0 * inv * t * control + t * t * b;
        min = min.min(distance_to_segment(p, prev, point));
        prev = point;
    }
    min
}

/// Distance from a point to a line segment.
fn distance_to_segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b - a;
    let len_sq = ab.length_squared();
    if len_sq == 0.0 {
        return (p - a).length();
    }
    let t = ((p - a).dot(ab) / len_sq).clamp(0.0, 1.0);
    (p - (a + ab * t)).length()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::EdgeDirection;
    use crate::interaction::{Hover, Selection};
    use crate::patch::GraphBatch;
    use crate::scene::GraphScene;
    use crate::viewport::WorldBounds;

    /// Build a scene with nodes `a` (0,0) and `b` (100,0), a directed edge, and
    /// a self-loop on `a`, fitted to a viewport so everything is hittable.
    fn scene_setup() -> (GraphScene<&'static str, &'static str, (), ()>, Viewport) {
        let mut scene = GraphScene::new();
        scene.merge(
            GraphBatch::new()
                .node("a", ())
                .node("b", ())
                .edge("ab", "a", "b", EdgeDirection::Directed, ())
                .edge("loop", "a", "a", EdgeDirection::Directed, ()),
        );
        let a = scene.node_id(&"a").unwrap();
        let b = scene.node_id(&"b").unwrap();
        scene.set_position(a, Vec2::new(0.0, 0.0));
        scene.set_position(b, Vec2::new(100.0, 0.0));
        let mut vp = Viewport::new();
        vp.set_size(Vec2::new(200.0, 200.0));
        vp.fit_bounds(
            WorldBounds {
                min: Vec2::new(-10.0, -10.0),
                max: Vec2::new(110.0, 10.0),
            },
            0.0,
        );
        (scene, vp)
    }

    /// Run the indexed hit test at a world point, building the runtime from the
    /// scene and translating the point to screen space.
    fn hit_at(
        scene: &GraphScene<&'static str, &'static str, (), ()>,
        vp: &Viewport,
        world: Vec2,
    ) -> HitTestResult {
        let mut runtime = crate::runtime::GraphRuntime::new();
        let synced = scene.sync_runtime(&mut runtime);
        hit_test(
            &synced,
            vp,
            &GraphStyle::default(),
            vp.world_to_screen(world),
            &|_, (): &()| -> Option<String> { None },
            true,
        )
    }

    /// A zoomed-in view makes the candidate set a strict subset of the edges, so the density list
    /// is shorter than the edge list. Indexing it by edge index (the pre-fix code did) reads
    /// another edge's density - or out of bounds - and a panicked or wrong curve follows.
    #[test]
    fn a_zoomed_view_hit_tests_a_candidate_subset() {
        let mut scene: GraphScene<&'static str, &'static str, (), ()> = GraphScene::new();
        let mut batch = GraphBatch::new();
        for key in ["a", "b", "c", "d", "e", "f"] {
            batch = batch.node(key, ());
        }
        for (key, source, target) in [("ab", "a", "b"), ("cd", "c", "d"), ("ef", "e", "f")] {
            batch = batch.edge(key, source, target, EdgeDirection::Directed, ());
        }
        scene.merge(batch);
        // Three widely separated edges; a viewport around the first one culls the other two.
        for (key, position) in [
            ("a", Vec2::new(0.0, 0.0)),
            ("b", Vec2::new(10.0, 0.0)),
            ("c", Vec2::new(1000.0, 0.0)),
            ("d", Vec2::new(1010.0, 0.0)),
            ("e", Vec2::new(2000.0, 0.0)),
            ("f", Vec2::new(2010.0, 0.0)),
        ] {
            let id = scene.node_id(&key).unwrap();
            scene.set_position(id, position);
        }
        let mut vp = Viewport::new();
        vp.set_size(Vec2::new(200.0, 200.0));
        // The viewport is around the last edge, so the only candidate is edge index 2 while the
        // density list has one entry: an edge-index read would go out of bounds.
        vp.fit_bounds(
            WorldBounds {
                min: Vec2::new(1980.0, -20.0),
                max: Vec2::new(2030.0, 20.0),
            },
            0.0,
        );
        let result = hit_at(&scene, &vp, Vec2::new(2005.0, 0.0));
        assert_eq!(
            result.edge,
            Some(scene.edge_id(&"ef").unwrap()),
            "the visible edge is named and the culled ones cannot panic the density lookup"
        );
    }

    #[test]
    fn hits_node_at_center() {
        let (scene, vp) = scene_setup();
        let result = hit_at(&scene, &vp, Vec2::new(0.0, 0.0));
        assert!(result.node.is_some());
        assert!(result.edge.is_none());
    }

    #[test]
    fn hits_edge_midpoint() {
        let (scene, vp) = scene_setup();
        // A lone edge with no neighbors is straight, so its midpoint is at
        // (50, 0).
        let result = hit_at(&scene, &vp, Vec2::new(50.0, 0.0));
        assert!(result.edge.is_some());
        assert!(result.node.is_none());
    }

    #[test]
    fn misses_when_far_away() {
        let (scene, vp) = scene_setup();
        let result = hit_at(&scene, &vp, Vec2::new(50.0, 500.0));
        assert!(!result.is_hit());
    }

    #[test]
    fn node_takes_precedence_over_edge() {
        let (scene, vp) = scene_setup();
        // Point at node a's center, which is also on the edge.
        let result = hit_at(&scene, &vp, Vec2::new(0.0, 0.0));
        assert!(result.node.is_some());
        assert!(result.edge.is_none());
    }

    #[test]
    fn hits_curved_parallel_edge() {
        let mut scene = GraphScene::new();
        scene.merge(
            GraphBatch::new()
                .node("a", ())
                .node("b", ())
                .edge("e0", "a", "b", EdgeDirection::Directed, ())
                .edge("e1", "a", "b", EdgeDirection::Directed, ()),
        );
        let a = scene.node_id(&"a").unwrap();
        let b = scene.node_id(&"b").unwrap();
        scene.set_position(a, Vec2::new(0.0, 0.0));
        scene.set_position(b, Vec2::new(100.0, 0.0));
        let mut vp = Viewport::new();
        vp.set_size(Vec2::new(200.0, 200.0));
        vp.fit_bounds(
            WorldBounds {
                min: Vec2::new(-10.0, -10.0),
                max: Vec2::new(110.0, 10.0),
            },
            0.0,
        );
        // With two parallel edges between the same node pair their midpoints
        // coincide, so the perpendicular density is zero and only the fan offset
        // applies; the trimmed curve's midpoint sits near world (50, 14.4).
        let result = hit_at(&scene, &vp, Vec2::new(50.0, 14.4));
        assert!(
            result.edge.is_some(),
            "curved parallel edge should be hittable"
        );
    }

    #[test]
    fn hits_self_loop_onigiri() {
        // A self-loop-only scene: the onigiri base points straight up (no other
        // incident edges to bias its direction), so it sits above the node.
        let mut scene = GraphScene::new();
        scene.merge(GraphBatch::new().node("a", ()).edge(
            "loop",
            "a",
            "a",
            EdgeDirection::Directed,
            (),
        ));
        let a = scene.node_id(&"a").unwrap();
        scene.set_position(a, Vec2::new(0.0, 0.0));
        let mut vp = Viewport::new();
        vp.set_size(Vec2::new(200.0, 200.0));
        vp.fit_bounds(
            WorldBounds {
                min: Vec2::new(-50.0, -100.0),
                max: Vec2::new(50.0, 10.0),
            },
            0.0,
        );
        // The onigiri base sits 5.5 loop radii above the node center. Hit at
        // the base center.
        let style = GraphStyle::default();
        let scale = vp.zoom();
        let loop_r = (style.node_radius * scale).min(style.node_max_screen_radius);
        let node_screen = vp.world_to_screen(Vec2::new(0.0, 0.0));
        let screen = node_screen + Vec2::new(0.0, -5.5 * loop_r);
        let mut runtime = crate::runtime::GraphRuntime::new();
        let synced = scene.sync_runtime(&mut runtime);
        let result = hit_test(
            &synced,
            &vp,
            &GraphStyle::default(),
            screen,
            &|_, (): &()| -> Option<String> { None },
            true,
        );
        assert!(
            result.edge.is_some(),
            "self-loop onigiri should be hittable at its base"
        );
    }

    /// The delivered-frame counterpart of [`hit_at`]: build the paint frame
    /// the worker would ship for this scene and viewport, then hit-test it.
    fn frame_hit_at(
        scene: &GraphScene<&'static str, &'static str, (), ()>,
        vp: &Viewport,
        world: Vec2,
    ) -> HitTestResult {
        let style = GraphStyle::default();
        let mut runtime = crate::runtime::GraphRuntime::new();
        let synced = scene.sync_runtime(&mut runtime);
        let frame = crate::paint::build_indexed_paint_frame(crate::paint::IndexedPaintFrameInput {
            synced: &synced,
            node_label: &|_, (): &()| -> Option<String> { None },
            edge_label: &|_, (): &()| -> Option<String> { None },
            viewport: vp,
            style: &style,
            selection: &Selection::new(),
            hover: &Hover::default(),
            node_overlay: None,
            edge_overlay: None,
        });
        hit_test_frame(&frame, vp.world_to_screen(world), &style)
    }

    #[test]
    fn hit_test_frame_matches_the_scene_hit_test_within_the_frame() {
        // Every element of this scene is visible under the fitted viewport,
        // so the frame carries all selectable geometry. For probe points on
        // nodes, edges, and blank space, both paths must agree exactly —
        // same precedence, same threshold.
        let (scene, vp) = scene_setup();
        for world in [
            Vec2::new(0.0, 0.0),   // node a
            Vec2::new(100.0, 0.0), // node b
            Vec2::new(50.0, 0.0),  // straight edge midpoint
            Vec2::new(50.0, 40.0), // blank space inside the viewport
        ] {
            assert_eq!(
                frame_hit_at(&scene, &vp, world),
                hit_at(&scene, &vp, world),
                "frame and scene paths must agree at world {world:?}"
            );
        }

        // The self-loop's curved path is hittable through the frame at the
        // same point the scene path computes. The probe comes from the
        // frame's own loop path (its axis depends on the incident edges, so
        // predicting it here would duplicate the paint layer's math).
        let style = GraphStyle::default();
        let mut runtime = crate::runtime::GraphRuntime::new();
        let synced = scene.sync_runtime(&mut runtime);
        let frame = crate::paint::build_indexed_paint_frame(crate::paint::IndexedPaintFrameInput {
            synced: &synced,
            node_label: &|_, (): &()| -> Option<String> { None },
            edge_label: &|_, (): &()| -> Option<String> { None },
            viewport: &vp,
            style: &style,
            selection: &Selection::new(),
            hover: &Hover::default(),
            node_overlay: None,
            edge_overlay: None,
        });
        let loop_edge = frame
            .edges
            .iter()
            .find(|edge| edge.source == edge.target && !edge.path.is_empty())
            .expect("self-loop present in frame");
        let (p0, p1, p2) = loop_edge.path[0];
        // Quadratic Bézier midpoint.
        let mid = 0.25 * p0 + 0.5 * p1 + 0.25 * p2;
        assert_eq!(
            hit_test_frame(&frame, mid, &style),
            hit_test(
                &synced,
                &vp,
                &style,
                mid,
                &|_, (): &()| -> Option<String> { None },
                true
            ),
        );
        assert!(
            hit_test_frame(&frame, mid, &style).edge.is_some(),
            "the loop midpoint must actually be a hit"
        );
    }

    /// §21: with aggregated edges the frame names no edge, so hit testing must not either - while
    /// nodes stay hittable exactly as drawn.
    #[test]
    fn an_aggregated_frame_names_no_edge_but_still_names_a_node() {
        let (scene, vp) = scene_setup();
        let mut runtime = crate::runtime::GraphRuntime::new();
        let synced = scene.sync_runtime(&mut runtime);
        let style = GraphStyle::default();
        let node_world = Vec2::new(0.0, 0.0);
        let node_screen = vp.world_to_screen(node_world);

        let aggregated = hit_test(
            &synced,
            &vp,
            &style,
            node_screen,
            &|_, (): &()| -> Option<String> { None },
            false,
        );
        assert!(
            aggregated.node.is_some(),
            "nodes stay hittable when aggregated"
        );
        assert!(aggregated.edge.is_none());

        // A point on an edge midpoint: with edges hittable it finds one, and with them aggregated it
        // names nothing (the node margin is not that wide).
        let (scene, vp) = scene_setup();
        let mut runtime = crate::runtime::GraphRuntime::new();
        let synced = scene.sync_runtime(&mut runtime);
        let edge_hit = hit_test(
            &synced,
            &vp,
            &style,
            vp.world_to_screen(Vec2::new(20.0, 0.0)),
            &|_, (): &()| -> Option<String> { None },
            true,
        );
        if edge_hit.edge.is_some() {
            let aggregated = hit_test(
                &synced,
                &vp,
                &style,
                vp.world_to_screen(Vec2::new(20.0, 0.0)),
                &|_, (): &()| -> Option<String> { None },
                false,
            );
            assert!(
                aggregated.edge.is_none(),
                "an aggregated frame must not name an edge"
            );
        }
    }

    #[test]
    fn hit_test_frame_distinguishes_node_edge_and_blank() {
        let (scene, vp) = scene_setup();

        // Node center: the node wins and suppresses any edge beneath it.
        let node_hit = frame_hit_at(&scene, &vp, Vec2::new(100.0, 0.0));
        assert!(node_hit.node.is_some());
        assert!(node_hit.edge.is_none());

        // Edge midpoint away from every node: an edge, never a node.
        let edge_hit = frame_hit_at(&scene, &vp, Vec2::new(50.0, 0.0));
        assert!(edge_hit.node.is_none());
        assert!(edge_hit.edge.is_some());

        // Blank space: neither.
        let blank = frame_hit_at(&scene, &vp, Vec2::new(50.0, 40.0));
        assert!(blank.node.is_none());
        assert!(blank.edge.is_none());
        assert!(!blank.is_hit());

        // An empty frame hits nothing anywhere.
        let empty = crate::paint::PaintFrame::new();
        assert!(!hit_test_frame(&empty, Vec2::new(50.0, 50.0), &GraphStyle::default()).is_hit());
    }
}
