//! Graph styling (§26.2).
//!
//! Graph-specific appearance (node radius, fill, stroke, edge width, ...) is
//! distinct from GPUI element styling (§26.1). The style reuses GPUI types
//! in this crate's own [`Color`] and [`LabelStyle`] vocabulary, so a host converts at its boundary
//! instead of the core naming a toolkit. `gpui-graph` maps both onto GPUI's `Color`/`TextStyle`; a
//! Rune host maps them onto its own colour and text types.

use crate::color::{Color, LabelStyle, hsla};

/// The shape of a directed edge's arrowhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrowShape {
    /// A filled triangle pointing along the edge.
    Triangle,
    /// An open chevron (two lines) pointing along the edge.
    Line,
    /// A filled circle at the target end.
    Circle,
}

/// Graph-specific appearance settings (§26.2).
#[derive(Debug, Clone, PartialEq)]
pub struct GraphStyle {
    /// Node radius in world units; the on-screen radius scales with zoom.
    /// The canonical default of 3 keeps an isolated connected pair resting at
    /// one node diameter under the default `ForceAtlas2` calibration (§15.1).
    pub node_radius: f32,
    /// On-screen diameter in pixels below which a node renders simplified (fill
    /// only, no stroke).
    ///
    /// At small on-screen size a node's stroke is a sub-pixel ring that costs a
    /// quad primitive's stroke work for no visible outline, so dropping it keeps
    /// the node readable as a filled dot while reducing paint cost. A value of
    /// `0.0` (the default) disables the simplification and always draws the
    /// stroke. The threshold is a diameter, so a node whose visible diameter is
    /// at or below it renders fill-only.
    pub node_simplify_threshold: f32,
    /// Minimum on-screen radius in pixels below which a node never shrinks.
    ///
    /// Nodes are world-sized, so at deep zoom-out their on-screen radius
    /// approaches zero and the node vanishes. This floor keeps every node a
    /// visible marker dot and a hittable target once its world size drops
    /// below the floor. It applies to drawing and hit testing only; curve
    /// geometry stays in world units and is unaffected. A value of `0.0` (the
    /// default) disables the floor.
    pub node_min_screen_radius: f32,
    /// Maximum on-screen radius in pixels above which a node never grows.
    ///
    /// The mirror of [`Self::node_min_screen_radius`]: without a ceiling,
    /// zooming in balloons world-sized markers until they dwarf the
    /// screen-fixed label text they annotate. Above the cap a marker rests at
    /// a constant pixel size, matching classic screen-space graph UIs, while
    /// edge trimming uses the same clamped radius so curves stay attached.
    /// Curve shapes therefore gain a smooth zoom dependence past the cap
    /// (panning stays exactly invariant); there is no popping because the
    /// clamp is continuous. Defaults to `8.0` - about one and a half times
    /// typical label text height.
    pub node_max_screen_radius: f32,
    /// Node fill color.
    pub node_fill: Color,
    /// Node stroke width in pixels.
    pub node_stroke_width: f32,
    /// Node stroke color.
    pub node_stroke_color: Color,
    /// Node fill color when selected.
    pub node_fill_selected: Color,
    /// Node fill color when hovered.
    pub node_fill_hovered: Color,
    /// Node fill color under an `OverlayCategory::Emphasized` or `Accent` query
    /// overlay. Kept distinct from selection so query emphasis and selection
    /// compose without overwriting each other (§10).
    pub node_fill_overlay: Color,
    /// Node fill color under an `OverlayCategory::Dimmed` overlay.
    pub node_fill_muted: Color,
    /// Edge width in pixels.
    pub edge_width: f32,
    /// Edge color.
    pub edge_color: Color,
    /// Edge color when selected.
    pub edge_color_selected: Color,
    /// Edge color when hovered.
    pub edge_color_hovered: Color,
    /// Edge color under an `OverlayCategory::Emphasized` or `Accent` query
    /// overlay.
    pub edge_color_overlay: Color,
    /// Edge color under an `OverlayCategory::Dimmed` overlay.
    pub edge_color_muted: Color,
    /// Whether directed edges render an arrowhead.
    pub edge_arrow_enabled: bool,
    /// Arrowhead size in pixels (length along the edge).
    pub edge_arrow_size: f32,
    /// Arrowhead shape.
    pub edge_arrow_shape: ArrowShape,
    /// On-screen length in pixels below which a directed, non-self-loop edge's
    /// arrowhead is omitted.
    ///
    /// A very short edge carries no readable direction anyway, and each arrow is
    /// an independent painted primitive, so dropping these arrowheads removes
    /// GPU/primitive work in zoomed-out views where most edges are far shorter
    /// than the arrowhead itself. A value of `0.0` (the default) disables the
    /// simplification and always draws arrowheads for enabled directed edges.
    /// Self-loops are never omitted: their arrow is the only indication of
    /// direction and the loop has no short-chord case. The value should usually
    /// be at least `edge_arrow_size` so an omitted arrow is actually smaller
    /// than the edges that keep theirs.
    pub edge_arrow_min_length: f32,
    /// On-screen length in pixels below which a non-self-loop edge is omitted
    /// entirely, producing no edge or arrow primitive at all.
    ///
    /// An edge this short is visually a sub-pixel dot between two (already tiny)
    /// nodes, so painting it wastes a stroke primitive (and any arrowhead) with
    /// no readable geometry. A value of `0.0` (the default) disables the
    /// simplification and always paints eligible edges. Self-loops are never
    /// omitted. This is a distinct axis from [`Self::edge_straight_threshold`]
    /// (straighten but keep painting) and [`Self::edge_arrow_min_length`]
    /// (keep the edge but drop its arrow); it should usually be set below both
    /// so the view passes through straighten-then-arrow-then-omit as it zooms
    /// out.
    pub edge_min_length: f32,
    /// Text style for node and edge labels.
    pub label_style: LabelStyle,
    /// Vertical offset of a node label below the node, in pixels.
    pub label_offset: f32,
    /// Distance in pixels below which an edge label is hidden because it has
    /// drifted too close to a node center. This prevents a label from sitting
    /// on top of a node after sliding along its edge.
    pub edge_label_hide_distance: f32,
    /// Maximum number of node labels painted in one frame; `None` (the
    /// default) paints a label for every visible node that has one.
    ///
    /// Labels are screen-fixed text while nodes are world-sized, so a
    /// zoomed-out large graph asks for one label per visible node: at 10,000
    /// nodes that is tens of milliseconds of shaping and placement for text
    /// nobody can read. The budget makes the frame carry only the labels that
    /// matter. Each label is ranked by its element's state
    /// ([`crate::paint::LabelPriority`]: query result, query match, selection,
    /// hover, then ordinary context), and labels of equal rank keep the stable
    /// node order, so the same view keeps the same labels.
    ///
    /// Collision resolution and placement stay with the host: it is the only
    /// layer that can measure shaped text. The host should place labels in
    /// [`PaintLabel::priority`](crate::paint::PaintLabel::priority) order and
    /// drop the ones that collide, so the budget and the collision cull
    /// agree on what matters.
    pub label_budget: Option<usize>,
    /// Maximum number of edge labels painted in one frame; `None` (the
    /// default) paints every visible edge label.
    ///
    /// Ranked by the same [`crate::paint::LabelPriority`] order as
    /// [`Self::label_budget`], and placed by the host in that order.
    pub edge_label_budget: Option<usize>,
    /// Visible-edge count above which a frame carries an aggregated edge layer instead of
    /// individual edges. `None` (the default) always paints edges.
    ///
    /// Above the threshold the frame emits [`crate::paint::PaintEdgeSplat`]s — screen-space cells
    /// with an accumulated length — and no [`crate::paint::PaintEdge`]s. That is a frame-level
    /// switch, not a per-edge filter, because edges are hit-tested: §21's agreement becomes "what
    /// the frame contains is what hit-testing can name", so aggregated edges are not hittable and
    /// nodes remain so. Drawing 100k individual bows costs ~43 ms of frame build; the aggregate
    /// layer costs O(edges + cells) with no curve, density or obstacle work.
    pub edge_aggregate_threshold: Option<usize>,
    /// On-screen length in pixels below which a non-self-loop edge is rendered
    /// as a straight line instead of a density/cluster/obstacle-avoiding curve.
    ///
    /// When an edge is this short on screen its curvature and obstacle bow are
    /// visually indistinguishable from a straight line, so level-of-detail
    /// simplification drops the per-edge curve computation entirely. A value of
    /// `0.0` (the default) disables the simplification and always renders
    /// curves. Self-loops are never simplified.
    pub edge_straight_threshold: f32,
    /// On-screen length in pixels below which a non-self-loop edge is rendered
    /// as a straight line **while the user is interacting** (panning or
    /// zooming) and for a short settling period after the interaction ends.
    ///
    /// Interaction-time LOD keeps pan/zoom smooth on large graphs: while the
    /// camera is moving, per-edge curve computation is visually unnecessary and
    /// dominates the frame, so raising the straight threshold collapses every
    /// visible edge to a cheap straight segment. After the interaction stops,
    /// the frame continues to use this threshold for [`Self::edge_settle_time_ms`]
    /// so detail does not pop back the instant the camera stops; only once the
    /// settle elapses does the view return to [`Self::edge_straight_threshold`].
    ///
    /// A value of `0.0` (the default) disables interaction-time LOD entirely and
    /// the `edge_straight_threshold` is always used. When nonzero it should be
    /// larger than `edge_straight_threshold` to force more edges straight while
    /// moving. Self-loops are never simplified.
    pub edge_straight_threshold_while_interacting: f32,
    /// Duration, in milliseconds, that the straight-line threshold stays at
    /// [`Self::edge_straight_threshold_while_interacting`] after the last pan or
    /// zoom event, before settling back to [`Self::edge_straight_threshold`].
    ///
    /// This settling period adds hysteresis around the end of an interaction so
    /// detail does not pop back the moment the camera stops; a short settle lets
    /// the zoomed view stabilize in low detail before re-computing curves. It is
    /// ignored when `edge_straight_threshold_while_interacting` is `0.0`.
    pub edge_settle_time_ms: f32,
}

impl Default for GraphStyle {
    fn default() -> Self {
        Self {
            node_radius: 3.0,
            node_simplify_threshold: 0.0,
            node_min_screen_radius: 1.5,
            node_max_screen_radius: 8.0,
            node_fill: hsla(0.6, 0.5, 0.6, 1.0),
            node_stroke_width: 1.0,
            node_stroke_color: hsla(0.0, 0.0, 0.1, 1.0),
            node_fill_selected: hsla(0.08, 0.7, 0.55, 1.0),
            node_fill_hovered: hsla(0.6, 0.5, 0.7, 1.0),
            node_fill_overlay: hsla(0.08, 0.7, 0.55, 1.0),
            node_fill_muted: hsla(0.6, 0.1, 0.6, 0.35),
            edge_width: 1.5,
            edge_color: hsla(0.0, 0.0, 0.5, 1.0),
            edge_color_selected: hsla(0.08, 0.7, 0.55, 1.0),
            edge_color_hovered: hsla(0.0, 0.0, 0.7, 1.0),
            edge_color_overlay: hsla(0.08, 0.7, 0.55, 1.0),
            edge_color_muted: hsla(0.0, 0.0, 0.5, 0.25),
            edge_arrow_enabled: true,
            edge_arrow_size: 8.0,
            edge_arrow_shape: ArrowShape::Triangle,
            edge_arrow_min_length: 0.0,
            edge_min_length: 0.0,
            label_style: LabelStyle::default(),
            label_offset: 0.0,
            edge_label_hide_distance: 20.0,
            label_budget: None,
            edge_label_budget: None,
            edge_aggregate_threshold: None,
            edge_straight_threshold: 0.0,
            edge_straight_threshold_while_interacting: 0.0,
            edge_settle_time_ms: 0.0,
        }
    }
}

impl GraphStyle {
    /// Set the node radius.
    #[must_use]
    pub fn with_node_radius(mut self, radius: f32) -> Self {
        self.node_radius = radius;
        self
    }

    /// Set the on-screen diameter below which a node renders simplified (fill
    /// only). See [`Self::node_simplify_threshold`].
    #[must_use]
    pub fn with_node_simplify_threshold(mut self, diameter: f32) -> Self {
        self.node_simplify_threshold = diameter;
        self
    }

    /// Set the minimum on-screen node radius. See
    /// [`Self::node_min_screen_radius`].
    #[must_use]
    pub fn with_node_min_screen_radius(mut self, radius: f32) -> Self {
        self.node_min_screen_radius = radius;
        self
    }

    /// Set the maximum on-screen node radius. See
    /// [`Self::node_max_screen_radius`].
    #[must_use]
    pub fn with_node_max_screen_radius(mut self, radius: f32) -> Self {
        self.node_max_screen_radius = radius;
        self
    }

    /// The on-screen node radius at `zoom`: the world radius scaled by zoom,
    /// lifted by [`Self::node_min_screen_radius`] at deep zoom-out and capped
    /// by [`Self::node_max_screen_radius`] once zooming in would balloon the
    /// marker past its label. Drawing, hit testing, label anchors, and edge
    /// trimming all read this one value so they never disagree.
    #[must_use]
    pub fn node_screen_radius(&self, zoom: f32) -> f32 {
        // Sub-linear zoom response: a node stays readable when the camera pulls back without
        // growing into a disc when it pushes in. Scaling linearly made a fitted view spidery (nodes
        // at the minimum, edges carrying the picture) and a deep zoom dominated by circles; the
        // square root splits the difference, and the min/max bounds still clamp the extremes.
        (self.node_radius * zoom.max(0.0).sqrt())
            .max(self.node_min_screen_radius)
            .min(self.node_max_screen_radius)
    }

    /// Set the node fill color.
    #[must_use]
    pub fn with_node_fill(mut self, fill: Color) -> Self {
        self.node_fill = fill;
        self
    }

    /// Set the node fill color when hovered.
    #[must_use]
    pub fn with_node_fill_hovered(mut self, fill: Color) -> Self {
        self.node_fill_hovered = fill;
        self
    }

    /// Set the node fill color when selected.
    #[must_use]
    pub fn with_node_fill_selected(mut self, fill: Color) -> Self {
        self.node_fill_selected = fill;
        self
    }

    /// Set the node fill color under an emphasized or accent overlay.
    #[must_use]
    pub fn with_node_fill_overlay(mut self, fill: Color) -> Self {
        self.node_fill_overlay = fill;
        self
    }

    /// Set the node fill color under a dimmed overlay.
    #[must_use]
    pub fn with_node_fill_muted(mut self, fill: Color) -> Self {
        self.node_fill_muted = fill;
        self
    }

    /// Set the node stroke width.
    #[must_use]
    pub fn with_node_stroke_width(mut self, width: f32) -> Self {
        self.node_stroke_width = width;
        self
    }

    /// Set the node stroke color.
    #[must_use]
    pub fn with_node_stroke_color(mut self, color: Color) -> Self {
        self.node_stroke_color = color;
        self
    }

    /// Set the edge width.
    #[must_use]
    pub fn with_edge_width(mut self, width: f32) -> Self {
        self.edge_width = width;
        self
    }

    /// Set the edge color.
    #[must_use]
    pub fn with_edge_color(mut self, color: Color) -> Self {
        self.edge_color = color;
        self
    }

    /// Set the edge color when hovered.
    #[must_use]
    pub fn with_edge_color_hovered(mut self, color: Color) -> Self {
        self.edge_color_hovered = color;
        self
    }

    /// Set the edge color when selected.
    #[must_use]
    pub fn with_edge_color_selected(mut self, color: Color) -> Self {
        self.edge_color_selected = color;
        self
    }

    /// Set the edge color under an emphasized or accent overlay.
    #[must_use]
    pub fn with_edge_color_overlay(mut self, color: Color) -> Self {
        self.edge_color_overlay = color;
        self
    }

    /// Set the edge color under a dimmed overlay.
    #[must_use]
    pub fn with_edge_color_muted(mut self, color: Color) -> Self {
        self.edge_color_muted = color;
        self
    }

    /// Set whether directed edges render an arrowhead.
    #[must_use]
    pub fn with_edge_arrow_enabled(mut self, enabled: bool) -> Self {
        self.edge_arrow_enabled = enabled;
        self
    }

    /// Set the arrowhead size in pixels.
    #[must_use]
    pub fn with_edge_arrow_size(mut self, size: f32) -> Self {
        self.edge_arrow_size = size;
        self
    }

    /// Set the arrowhead shape.
    #[must_use]
    pub fn with_edge_arrow_shape(mut self, shape: ArrowShape) -> Self {
        self.edge_arrow_shape = shape;
        self
    }

    /// Set the minimum on-screen edge length below which a directed,
    /// non-self-loop edge's arrowhead is omitted. See
    /// [`Self::edge_arrow_min_length`].
    #[must_use]
    pub fn with_edge_arrow_min_length(mut self, pixels: f32) -> Self {
        self.edge_arrow_min_length = pixels;
        self
    }

    /// Set the on-screen length below which a non-self-loop edge is omitted
    /// entirely. See [`Self::edge_min_length`].
    #[must_use]
    pub fn with_edge_min_length(mut self, pixels: f32) -> Self {
        self.edge_min_length = pixels;
        self
    }

    /// Set the label text style.
    #[must_use]
    pub fn with_label_style(mut self, style: LabelStyle) -> Self {
        self.label_style = style;
        self
    }

    /// Set the node label vertical offset in pixels.
    #[must_use]
    pub fn with_label_offset(mut self, offset: f32) -> Self {
        self.label_offset = offset;
        self
    }

    /// Set the distance below which an edge label is hidden because it has
    /// drifted too close to a node center.
    #[must_use]
    pub fn with_edge_label_hide_distance(mut self, distance: f32) -> Self {
        self.edge_label_hide_distance = distance;
        self
    }

    /// Set the maximum number of node labels painted per frame. See
    /// [`Self::label_budget`].
    #[must_use]
    pub fn with_label_budget(mut self, budget: Option<usize>) -> Self {
        self.label_budget = budget;
        self
    }

    /// Set the maximum number of edge labels painted per frame. See
    /// [`Self::edge_label_budget`].
    #[must_use]
    pub fn with_edge_aggregate_threshold(mut self, threshold: Option<usize>) -> Self {
        self.edge_aggregate_threshold = threshold;
        self
    }

    /// The threshold to hand a frame build, given whether the previous frame aggregated edges.
    ///
    /// The two values differ by an eighth of the configured threshold, which is the hysteresis
    /// band: entering aggregation needs the visible set to exceed the threshold, leaving it needs
    /// the set to fall a noticeable step below. Without the band, a graph hovering at the threshold
    /// switches representation - and therefore re-lays out its whole edge layer - on every small
    /// camera or layout change.
    #[must_use]
    pub fn aggregate_threshold_for(&self, currently_aggregated: bool) -> Option<usize> {
        let enter = self.edge_aggregate_threshold?;
        if !currently_aggregated || enter <= 1 {
            return Some(enter);
        }
        let band = (enter / 8).max(1);
        Some(enter - band)
    }

    #[must_use]
    pub fn with_edge_label_budget(mut self, budget: Option<usize>) -> Self {
        self.edge_label_budget = budget;
        self
    }

    /// Set the on-screen length below which a non-self-loop edge is rendered as
    /// a straight line instead of a curve. `0.0` disables the simplification.
    #[must_use]
    pub fn with_edge_straight_threshold(mut self, pixels: f32) -> Self {
        self.edge_straight_threshold = pixels;
        self
    }

    /// Set the straight-line threshold used while the user is interacting
    /// (panning/zooming) and for the settle period after it stops. `0.0` disables
    /// interaction-time LOD. See [`Self::edge_straight_threshold_while_interacting`].
    #[must_use]
    pub fn with_edge_straight_threshold_while_interacting(mut self, pixels: f32) -> Self {
        self.edge_straight_threshold_while_interacting = pixels;
        self
    }

    /// Set the settle period, in milliseconds, during which the interaction-time
    /// straight threshold stays active after the last pan/zoom event.
    #[must_use]
    pub fn with_edge_settle_time(mut self, milliseconds: f32) -> Self {
        self.edge_settle_time_ms = milliseconds;
        self
    }

    /// Serialize every style field the worker-side frame build consumes into
    /// little-endian request bytes (ADR 0076).
    ///
    /// `label_style` is deliberately absent: label text is measured and
    /// painted on the main thread (window text system), and the frame builder
    /// never reads it, so the worker reconstructs the default. The optional
    /// label budgets follow the flags as `u32`s (`u32::MAX` means `None`),
    /// because a float slot has no spare value for "unset" that a budget of
    /// zero would not collide with. Otherwise field order mirrors declaration
    /// order minus `label_style`; this codec lives here, next to the fields, so
    /// adding a field forces revisiting its wire form.
    pub(crate) fn encode_request_bytes(&self, out: &mut Vec<u8>) {
        for value in [
            self.node_radius,
            self.node_simplify_threshold,
            self.node_min_screen_radius,
            self.node_max_screen_radius,
            self.node_fill.h,
            self.node_fill.s,
            self.node_fill.l,
            self.node_fill.a,
            self.node_stroke_width,
            self.node_stroke_color.h,
            self.node_stroke_color.s,
            self.node_stroke_color.l,
            self.node_stroke_color.a,
            self.node_fill_selected.h,
            self.node_fill_selected.s,
            self.node_fill_selected.l,
            self.node_fill_selected.a,
            self.node_fill_hovered.h,
            self.node_fill_hovered.s,
            self.node_fill_hovered.l,
            self.node_fill_hovered.a,
            self.node_fill_overlay.h,
            self.node_fill_overlay.s,
            self.node_fill_overlay.l,
            self.node_fill_overlay.a,
            self.node_fill_muted.h,
            self.node_fill_muted.s,
            self.node_fill_muted.l,
            self.node_fill_muted.a,
            self.edge_width,
            self.edge_color.h,
            self.edge_color.s,
            self.edge_color.l,
            self.edge_color.a,
            self.edge_color_selected.h,
            self.edge_color_selected.s,
            self.edge_color_selected.l,
            self.edge_color_selected.a,
            self.edge_color_hovered.h,
            self.edge_color_hovered.s,
            self.edge_color_hovered.l,
            self.edge_color_hovered.a,
            self.edge_color_overlay.h,
            self.edge_color_overlay.s,
            self.edge_color_overlay.l,
            self.edge_color_overlay.a,
            self.edge_color_muted.h,
            self.edge_color_muted.s,
            self.edge_color_muted.l,
            self.edge_color_muted.a,
            self.edge_arrow_size,
            self.edge_arrow_min_length,
            self.edge_min_length,
            self.label_offset,
            self.edge_label_hide_distance,
            self.edge_straight_threshold,
            self.edge_straight_threshold_while_interacting,
            self.edge_settle_time_ms,
        ] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.push(u8::from(self.edge_arrow_enabled));
        out.push(match self.edge_arrow_shape {
            ArrowShape::Triangle => 0,
            ArrowShape::Line => 1,
            ArrowShape::Circle => 2,
        });
        for budget in [
            self.label_budget,
            self.edge_label_budget,
            self.edge_aggregate_threshold,
        ] {
            let value = budget.map_or(u32::MAX, |count| u32::try_from(count).unwrap_or(u32::MAX));
            out.extend_from_slice(&value.to_le_bytes());
        }
    }

    /// Append an optional budget as a `u32` (`u32::MAX` means `None`). See
    /// [`Self::encode_request_bytes`].
    fn read_request_budget(
        bytes: &mut &[u8],
    ) -> Result<Option<usize>, crate::frame_source::WireFormatError> {
        use crate::frame_source::WireFormatError;
        if bytes.len() < 4 {
            return Err(WireFormatError::Truncated {
                needed: 4,
                remaining: bytes.len(),
            });
        }
        let (head, tail) = bytes.split_at(4);
        *bytes = tail;
        let value = u32::from_le_bytes(head.try_into().expect("four bytes"));
        Ok((value != u32::MAX).then_some(value as usize))
    }

    /// Inverse of [`Self::encode_request_bytes`]. `label_style` comes back as
    /// the default for the reason documented there; everything else restores
    /// exactly.
    pub(crate) fn decode_request_bytes(
        bytes: &mut &[u8],
    ) -> Result<Self, crate::frame_source::WireFormatError> {
        use crate::frame_source::WireFormatError;

        let mut floats = [0.0f32; 58];
        for slot in &mut floats {
            if bytes.len() < 4 {
                return Err(WireFormatError::Truncated {
                    needed: 4,
                    remaining: bytes.len(),
                });
            }
            let (head, tail) = bytes.split_at(4);
            *slot = f32::from_le_bytes(head.try_into().expect("four bytes"));
            *bytes = tail;
        }
        let read_flag = |bytes: &mut &[u8]| -> Result<bool, WireFormatError> {
            if bytes.is_empty() {
                return Err(WireFormatError::Truncated {
                    needed: 1,
                    remaining: 0,
                });
            }
            let flag = bytes[0];
            if flag > 1 {
                return Err(WireFormatError::BadDiscriminant {
                    field: "style edge-arrow enabled",
                    value: flag,
                });
            }
            *bytes = &bytes[1..];
            Ok(flag == 1)
        };
        let edge_arrow_enabled = read_flag(bytes)?;
        let arrow_byte = if bytes.is_empty() {
            return Err(WireFormatError::Truncated {
                needed: 1,
                remaining: 0,
            });
        } else {
            bytes[0]
        };
        *bytes = &bytes[1..];
        let edge_arrow_shape = match arrow_byte {
            0 => ArrowShape::Triangle,
            1 => ArrowShape::Line,
            2 => ArrowShape::Circle,
            other => {
                return Err(WireFormatError::BadDiscriminant {
                    field: "style arrow shape",
                    value: other,
                });
            }
        };

        let label_budget = Self::read_request_budget(bytes)?;
        let edge_label_budget = Self::read_request_budget(bytes)?;
        let edge_aggregate_threshold = Self::read_request_budget(bytes)?;

        let mut f = floats.into_iter();
        // Unwraps below are total: every read has a matching slot above.
        fn hsla(f: &mut impl Iterator<Item = f32>) -> Color {
            Color {
                h: f.next().unwrap(),
                s: f.next().unwrap(),
                l: f.next().unwrap(),
                a: f.next().unwrap(),
            }
        }

        Ok(Self {
            node_radius: f.next().unwrap(),
            node_simplify_threshold: f.next().unwrap(),
            node_min_screen_radius: f.next().unwrap(),
            node_max_screen_radius: f.next().unwrap(),
            node_fill: hsla(&mut f),
            node_stroke_width: f.next().unwrap(),
            node_stroke_color: hsla(&mut f),
            node_fill_selected: hsla(&mut f),
            node_fill_hovered: hsla(&mut f),
            node_fill_overlay: hsla(&mut f),
            node_fill_muted: hsla(&mut f),
            edge_width: f.next().unwrap(),
            edge_color: hsla(&mut f),
            edge_color_selected: hsla(&mut f),
            edge_color_hovered: hsla(&mut f),
            edge_color_overlay: hsla(&mut f),
            edge_color_muted: hsla(&mut f),
            edge_arrow_enabled,
            edge_arrow_size: f.next().unwrap(),
            edge_arrow_shape,
            edge_arrow_min_length: f.next().unwrap(),
            edge_min_length: f.next().unwrap(),
            label_style: LabelStyle::default(),
            label_offset: f.next().unwrap(),
            edge_label_hide_distance: f.next().unwrap(),
            label_budget,
            edge_label_budget,
            edge_aggregate_threshold,
            edge_straight_threshold: f.next().unwrap(),
            edge_straight_threshold_while_interacting: f.next().unwrap(),
            edge_settle_time_ms: f.next().unwrap(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hysteresis: entering needs the full threshold, staying needs the set to fall an eighth below
    /// it, so a graph sitting at the boundary does not flip representation every frame.
    #[test]
    fn the_aggregate_threshold_has_a_hysteresis_band() {
        let style = GraphStyle {
            edge_aggregate_threshold: Some(80_000),
            ..GraphStyle::default()
        };
        assert_eq!(style.aggregate_threshold_for(false), Some(80_000));
        assert_eq!(
            style.aggregate_threshold_for(true),
            Some(70_000),
            "an aggregated frame leaves only below 70k"
        );
        // No band is possible at or below one, so the threshold is returned unchanged.
        let tiny = GraphStyle {
            edge_aggregate_threshold: Some(1),
            ..GraphStyle::default()
        };
        assert_eq!(tiny.aggregate_threshold_for(true), Some(1));
        let off = GraphStyle::default();
        assert_eq!(off.aggregate_threshold_for(true), None);
    }

    /// The request codec is the worker's only view of the style: a field that rides there must come
    /// back byte-identically, including the optional thresholds.
    #[test]
    fn the_request_codec_round_trips_the_aggregate_threshold() {
        let style = GraphStyle {
            label_budget: Some(7),
            edge_label_budget: Some(3),
            edge_aggregate_threshold: Some(50_000),
            ..GraphStyle::default()
        };
        let mut bytes = Vec::new();
        style.encode_request_bytes(&mut bytes);
        let mut cursor = &bytes[..];
        let decoded = GraphStyle::decode_request_bytes(&mut cursor).expect("decodes");
        assert_eq!(decoded.label_budget, Some(7));
        assert_eq!(decoded.edge_label_budget, Some(3));
        assert_eq!(decoded.edge_aggregate_threshold, Some(50_000));

        let unbounded = GraphStyle::default();
        let mut bytes = Vec::new();
        unbounded.encode_request_bytes(&mut bytes);
        let mut cursor = &bytes[..];
        let decoded = GraphStyle::decode_request_bytes(&mut cursor).expect("decodes");
        assert_eq!(decoded.edge_aggregate_threshold, None);
    }

    #[test]
    fn screen_radius_clamps_to_floor_and_cap() {
        // Pin the clamp math on an explicit style so tuning the canonical
        // defaults never changes what this test measures.
        let style = GraphStyle {
            node_min_screen_radius: 0.0,
            node_max_screen_radius: 8.0,
            ..GraphStyle::default()
        };
        assert_eq!(style.node_screen_radius(1.0), 3.0);
        // Past the ceiling the marker stops growing.
        assert_eq!(style.node_screen_radius(10.0), 8.0);
        // Zoom response is the square root of the zoom: at a tenth of the zoom the marker is a
        // third of its 1x size (0.3^0.5), not a tenth of it - that is what keeps a fitted view
        // readable.
        assert!((style.node_screen_radius(0.1) - 3.0 * 0.1f32.sqrt()).abs() < 1e-4);

        // A configured floor lifts deep-zoom-out markers.
        let floored = style.with_node_min_screen_radius(2.0);
        assert_eq!(floored.node_screen_radius(0.1), 2.0);

        // An inverted configuration is degenerate but deterministic: the cap
        // wins, and nothing panics.
        let inverted = floored.with_node_max_screen_radius(2.0);
        assert_eq!(inverted.node_screen_radius(10.0), 2.0);
    }
}
