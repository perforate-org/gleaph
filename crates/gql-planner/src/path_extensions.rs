//! Generic path-pattern extension planning hooks.

use gleaph_gql::ast::{PathPatternExtension, PathPatternPrefix};
use gleaph_gql::types::{EdgeDirection, LabelExpr};

use crate::plan::{ShortestMode, ShortestPathCost, VarLenSpec};
use crate::planner::PlannerError;

/// Metadata for a single-edge path shape, when the planner can recognize one.
#[derive(Clone, Debug, PartialEq)]
pub struct SingleEdgePathInfo {
    /// Edge variable of the single edge, if the pattern names one.
    pub edge_var: Option<String>,
    /// Direction the edge is written in.
    pub direction: EdgeDirection,
    /// Simple edge label, when the label expression is one plain label.
    pub label: Option<String>,
    /// General edge label expression; set when `label` cannot express it.
    pub label_expr: Option<LabelExpr>,
    /// Variable-length bounds of the edge; `None` for exactly one hop.
    pub var_len: Option<VarLenSpec>,
}

/// Context passed to extension handlers during shortest-path planning.
pub struct PathPatternExtensionContext<'a> {
    /// The path pattern prefix (search mode such as `ANY SHORTEST`), if written.
    pub prefix: Option<&'a PathPatternPrefix>,
    /// The extension clauses attached to the path pattern, in source order.
    pub extensions: &'a [PathPatternExtension],
    /// Shortest-path mode the prefix asks for, if any.
    pub shortest_mode: Option<ShortestMode>,
    /// Shape of the path when it is a single edge; `None` for any other shape.
    pub single_edge: Option<SingleEdgePathInfo>,
}

/// Maps generic path-pattern extension clauses to planner semantics.
pub trait PathPatternExtensionHandler {
    /// Chooses the shortest-path cost model for a path pattern from its extension clauses.
    ///
    /// # Errors
    ///
    /// Returns [`PlannerError::UnsupportedExtension`] (or another [`PlannerError`]) when the handler
    /// does not accept an extension clause in `ctx.extensions`.
    fn plan_shortest_path_cost(
        &self,
        ctx: &PathPatternExtensionContext<'_>,
    ) -> Result<ShortestPathCost, PlannerError>;
}

/// Default handler: rejects any path-pattern extension clause.
pub struct RejectingPathExtensionHandler;

impl PathPatternExtensionHandler for RejectingPathExtensionHandler {
    fn plan_shortest_path_cost(
        &self,
        ctx: &PathPatternExtensionContext<'_>,
    ) -> Result<ShortestPathCost, PlannerError> {
        let Some(ext) = ctx.extensions.first() else {
            return Ok(ShortestPathCost::HopCount);
        };
        let name = ext.name.parts.join(".");
        Err(PlannerError::UnsupportedExtension(format!(
            "unsupported path pattern extension '{name}'"
        )))
    }
}

pub(crate) static REJECTING_PATH_EXTENSION_HANDLER: RejectingPathExtensionHandler =
    RejectingPathExtensionHandler;

/// Build options for physical plan construction.
#[derive(Clone, Copy)]
pub struct PlanBuildOptions<'a> {
    /// Graph statistics for cost-based choices; `None` falls back to heuristics.
    pub stats: Option<&'a dyn crate::stats::GraphStats>,
    /// Handler that maps path-pattern extension clauses to planner semantics.
    pub path_extensions: &'a dyn PathPatternExtensionHandler,
}

impl Default for PlanBuildOptions<'_> {
    fn default() -> Self {
        Self {
            stats: None,
            path_extensions: &REJECTING_PATH_EXTENSION_HANDLER,
        }
    }
}
