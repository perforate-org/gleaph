//! Core planner: converts a GQL AST into a [`PhysicalPlan`].
//!
//! The planner walks a [`LinearQueryStatement`] and emits a sequence of
//! [`PlanOp`] operators, choosing scans, expansions, filters, projections,
//! and aggregations based on the query structure and optional statistics.

use gleaph_gql::ast::*;
use gleaph_gql::type_check::{
    BindingKind, NoSchema, PropertySchema,
    infer_linear_query_binding_kinds_and_warnings_with_schema,
    infer_linear_query_binding_kinds_with_schema, infer_linear_query_binding_kinds_with_seed,
    infer_statement_block_binding_kinds_with_schema, type_check_statement_block_with_schema,
    type_check_statement_with_schema,
};
use std::collections::{BTreeMap, BTreeSet};

use crate::cost;
use crate::cse;
use crate::explain::explain_plan;
use crate::path_extensions::{PlanBuildOptions, REJECTING_PATH_EXTENSION_HANDLER};
use crate::plan::*;
use crate::pushdown;
use crate::semantic::{self, SemanticAnalysis, SemanticConstraint};
use crate::stats::GraphStats;

/// Why the planner could not build a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlannerError {
    /// Type checking reported a DML error that makes the plan invalid to execute.
    FatalDml(PlannerDiagnostic),
    /// The graph pattern uses a shape the planner does not support yet.
    UnsupportedPattern(String),
    /// A path-pattern extension clause the configured handler does not accept.
    UnsupportedExtension(String),
    /// The statement kind is not planned here (for example DDL or session commands).
    UnsupportedStatement(String),
    /// The statement is ill-formed under this planner's binding rules, so no plan exists for it.
    ///
    /// Distinct from the `Unsupported*` variants: those name work that a later slice may implement,
    /// while this one names a query the planner deliberately rejects instead of defining behaviour
    /// for it (for example a duplicate binding across `SELECT ... FROM` items).
    InvalidStatement(String),
}

impl std::fmt::Display for PlannerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FatalDml(diagnostic) => write!(
                f,
                "fatal DML diagnostic [{}] at {}..{}: {}",
                diagnostic.code, diagnostic.span.start, diagnostic.span.end, diagnostic.message
            ),
            Self::UnsupportedPattern(msg) => write!(f, "unsupported graph pattern: {msg}"),
            Self::UnsupportedExtension(msg) => {
                write!(f, "unsupported path pattern extension: {msg}")
            }
            Self::UnsupportedStatement(msg) => write!(f, "unsupported statement: {msg}"),
            Self::InvalidStatement(msg) => write!(f, "invalid statement: {msg}"),
        }
    }
}

impl std::error::Error for PlannerError {}

/// A built plan bundled with its summary and explain text.
#[derive(Clone, Debug)]
pub struct PlanBuildOutput {
    /// The physical plan.
    pub plan: PhysicalPlan,
    /// Counts and estimates derived from `plan`.
    pub summary: PlanSummary,
    /// Human-readable plan text from [`explain_plan`]. Empty when built via
    /// [`build_plan_output_for_execute`] / [`build_block_plan_output_for_execute`] (execute hot path).
    pub explain: String,
}

impl PlanBuildOutput {
    fn from_plan(plan: PhysicalPlan) -> Self {
        Self::from_plan_with_explain(plan, true)
    }

    fn from_plan_with_explain(plan: PhysicalPlan, include_explain: bool) -> Self {
        let summary = PlanSummary::from_plan(&plan);
        let explain = if include_explain {
            explain_plan(&plan)
        } else {
            String::new()
        };
        Self {
            plan,
            summary,
            explain,
        }
    }
}

/// Build a physical plan from a top-level statement with extension-aware options.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_statement_plan_with_options(
    stmt: &Statement,
    options: PlanBuildOptions<'_>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    if let Statement::Query(composite) = stmt {
        return build_composite_plan_with_schema_and_options(composite, options, schema);
    }

    let mut plan =
        build_statement_plan_with_binding_kinds_and_options(stmt, options, None, schema)?;
    apply_type_checker_dml_diagnostics(
        &mut plan.diagnostics,
        &type_check_statement_with_schema(stmt, schema),
    );
    validate_plan(plan)
}

/// Build a physical plan from a top-level statement.
///
/// Handles query statements (`Statement::Query`) and graph-bound `INSERT`
/// (`Statement::Insert`); ambient `SET`/`REMOVE`/`DELETE` and schema DDL are rejected rather
/// than planned as an empty plan.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_statement_plan(
    stmt: &Statement,
    stats: Option<&dyn GraphStats>,
) -> Result<PhysicalPlan, PlannerError> {
    build_statement_plan_with_schema(stmt, stats, &NoSchema)
}

/// Like [`build_statement_plan`], but uses `schema` for binding inference and DML/type diagnostics.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_statement_plan_with_schema(
    stmt: &Statement,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    if let Statement::Query(composite) = stmt {
        return build_composite_plan_with_schema(composite, stats, schema);
    }

    let mut plan = build_statement_plan_with_binding_kinds(stmt, stats, None, schema)?;
    apply_type_checker_dml_diagnostics(
        &mut plan.diagnostics,
        &type_check_statement_with_schema(stmt, schema),
    );
    validate_plan(plan)
}

/// Like [`build_statement_plan`], but returns the plan with its summary and explain text.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_statement_plan_output(
    stmt: &Statement,
    stats: Option<&dyn GraphStats>,
) -> Result<PlanBuildOutput, PlannerError> {
    build_statement_plan(stmt, stats).map(PlanBuildOutput::from_plan)
}

/// Like [`build_statement_plan_with_schema`], but returns the plan with its summary and explain
/// text.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_statement_plan_output_with_schema(
    stmt: &Statement,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PlanBuildOutput, PlannerError> {
    build_statement_plan_with_schema(stmt, stats, schema).map(PlanBuildOutput::from_plan)
}

#[deny(clippy::wildcard_enum_match_arm)]
fn build_statement_plan_with_binding_kinds_and_options(
    stmt: &Statement,
    options: PlanBuildOptions<'_>,
    binding_kinds: Option<&BTreeMap<String, BindingKind>>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    match stmt {
        Statement::Query(composite) => build_composite_plan_with_binding_kinds_and_options(
            composite,
            options,
            binding_kinds,
            schema,
        ),
        Statement::Insert(insert_stmt) => {
            let empty_kinds = BTreeMap::new();
            let binding_kinds = binding_kinds.unwrap_or(&empty_kinds);
            let mut plan = PhysicalPlan::default();
            plan_insert(
                insert_stmt,
                binding_kinds,
                &mut plan.ops,
                &mut plan.annotations,
            );
            plan.annotations.optimizer.estimated_cost =
                Some(cost::estimate_cost(&plan.ops, options.stats));
            plan.annotations.optimizer.estimated_rows =
                Some(cost::estimate_rows(&plan.ops, options.stats));
            Ok(plan)
        }
        // Ambient DML has no MATCH to bind its targets, and this planner does not lower the
        // graph-less form. Planning an empty plan would drop the mutation, so reject it.
        Statement::Set(_) | Statement::Remove(_) | Statement::Delete(_) => {
            Err(PlannerError::UnsupportedStatement(
                "ambient SET/REMOVE/DELETE is not implemented; start the statement with MATCH (for example MATCH ... SET ...)".into(),
            ))
        }
        Statement::CreateSchema(_) | Statement::DropSchema(_) => {
            Err(PlannerError::UnsupportedStatement(
                "CREATE/DROP SCHEMA is not implemented".into(),
            ))
        }
        Statement::CreateGraph(_) | Statement::DropGraph(_) => Err(
            PlannerError::UnsupportedStatement(
                "CREATE/DROP GRAPH is handled by the Router ingress, not the plan builder".into(),
            ),
        ),
        Statement::CreateGraphType(_) | Statement::DropGraphType(_) => {
            Err(PlannerError::UnsupportedStatement(
                "CREATE/DROP GRAPH TYPE is not implemented".into(),
            ))
        }
        Statement::ExplainAuthorization(_) => Err(PlannerError::UnsupportedStatement(
            "EXPLAIN AUTHORIZATION is handled by the Router ingress, not the plan builder".into(),
        )),
        Statement::Session(_) => Err(PlannerError::UnsupportedStatement(
            "SESSION commands are handled by the Router ingress, not the plan builder".into(),
        )),
    }
}

#[deny(clippy::wildcard_enum_match_arm)]
fn build_statement_plan_with_binding_kinds(
    stmt: &Statement,
    stats: Option<&dyn GraphStats>,
    binding_kinds: Option<&BTreeMap<String, BindingKind>>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    match stmt {
        Statement::Query(composite) => {
            build_composite_plan_with_binding_kinds(composite, stats, binding_kinds, schema)
        }
        Statement::Insert(insert_stmt) => {
            let empty_kinds = BTreeMap::new();
            let binding_kinds = binding_kinds.unwrap_or(&empty_kinds);
            let mut plan = PhysicalPlan::default();
            plan_insert(
                insert_stmt,
                binding_kinds,
                &mut plan.ops,
                &mut plan.annotations,
            );
            plan.annotations.optimizer.estimated_cost = Some(cost::estimate_cost(&plan.ops, stats));
            plan.annotations.optimizer.estimated_rows = Some(cost::estimate_rows(&plan.ops, stats));
            Ok(plan)
        }
        // Ambient DML has no MATCH to bind its targets, and this planner does not lower the
        // graph-less form. Planning an empty plan would drop the mutation, so reject it.
        Statement::Set(_) | Statement::Remove(_) | Statement::Delete(_) => {
            Err(PlannerError::UnsupportedStatement(
                "ambient SET/REMOVE/DELETE is not implemented; start the statement with MATCH (for example MATCH ... SET ...)".into(),
            ))
        }
        Statement::CreateSchema(_) | Statement::DropSchema(_) => {
            Err(PlannerError::UnsupportedStatement(
                "CREATE/DROP SCHEMA is not implemented".into(),
            ))
        }
        Statement::CreateGraph(_) | Statement::DropGraph(_) => Err(
            PlannerError::UnsupportedStatement(
                "CREATE/DROP GRAPH is handled by the Router ingress, not the plan builder".into(),
            ),
        ),
        Statement::CreateGraphType(_) | Statement::DropGraphType(_) => {
            Err(PlannerError::UnsupportedStatement(
                "CREATE/DROP GRAPH TYPE is not implemented".into(),
            ))
        }
        Statement::ExplainAuthorization(_) => Err(PlannerError::UnsupportedStatement(
            "EXPLAIN AUTHORIZATION is handled by the Router ingress, not the plan builder".into(),
        )),
        Statement::Session(_) => Err(PlannerError::UnsupportedStatement(
            "SESSION commands are handled by the Router ingress, not the plan builder".into(),
        )),
    }
}

/// Build a physical plan from a full statement block, handling NEXT chains.
///
/// This processes `StatementBlock` which may contain NEXT-chained statements
/// with optional YIELD clauses that act as pipeline boundaries.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_block_plan(
    block: &StatementBlock,
    stats: Option<&dyn GraphStats>,
) -> Result<PhysicalPlan, PlannerError> {
    build_block_plan_with_schema(block, stats, &NoSchema)
}

/// Like [`build_block_plan`], but uses `schema` for binding inference and diagnostics.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_block_plan_with_schema(
    block: &StatementBlock,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    build_block_plan_with_schema_and_options(
        block,
        schema,
        PlanBuildOptions {
            stats,
            path_extensions: &REJECTING_PATH_EXTENSION_HANDLER,
        },
    )
}

/// Like [`build_block_plan_with_schema`], but accepts custom [`PlanBuildOptions`].
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_block_plan_with_schema_and_options(
    block: &StatementBlock,
    schema: &dyn PropertySchema,
    options: PlanBuildOptions<'_>,
) -> Result<PhysicalPlan, PlannerError> {
    let binding_kinds = infer_statement_block_binding_kinds_with_schema(block, schema);

    // Plan the first statement.
    let mut plan = build_statement_plan_with_binding_kinds_and_options(
        &block.first,
        options,
        binding_kinds.first(),
        schema,
    )?;

    // Process NEXT chains.
    for next in &block.next {
        // Emit Materialize if YIELD is present.
        if let Some(yield_items) = &next.yield_items {
            let columns: Vec<ProjectColumn> = yield_items
                .iter()
                .map(|yi| ProjectColumn {
                    expr: Expr::new(ExprKind::Variable(yi.name.clone())),
                    alias: yi.alias.as_ref().map(|a| Str::from(a.as_str())),
                })
                .collect();
            plan.ops.push(PlanOp::Materialize {
                columns,
                distinct: false,
            });
        } else {
            // Without YIELD the NEXT statement inherits every typed binding from the
            // previous statement, but the prior RETURN/SELECT projection may have
            // dropped non-returned variables from the physical row.  Re-insert those
            // graph bindings as hidden columns so the chained statement can still
            // resolve vertex/edge endpoints without recreating them.
            let next_index = index_for_next(&block.next, next);
            if let Some(next_kinds) = binding_kinds.get(next_index) {
                let hidden = statement_boundary_hidden_variables(next_kinds);
                extend_boundary_projection_with_hidden_variables(&mut plan.ops, &hidden);
            }
        }

        // Plan the chained statement and merge its ops.
        let chained = build_statement_plan_with_binding_kinds_and_options(
            &next.statement,
            options,
            binding_kinds.get(index_for_next(&block.next, next)),
            schema,
        )?;
        plan.ops.extend(chained.ops);

        // Merge annotations and update cost.
        plan.diagnostics
            .dml_errors
            .extend(chained.diagnostics.dml_errors);
        plan.diagnostics
            .dml_warnings
            .extend(chained.diagnostics.dml_warnings);
        plan.diagnostics
            .type_warnings
            .extend(chained.diagnostics.type_warnings);
    }

    // Re-estimate cost over the full plan using the same options stats.
    plan.annotations.optimizer.estimated_cost = Some(cost::estimate_cost(&plan.ops, options.stats));
    plan.annotations.optimizer.estimated_rows = Some(cost::estimate_rows(&plan.ops, options.stats));
    apply_type_checker_dml_diagnostics(
        &mut plan.diagnostics,
        &type_check_statement_block_with_schema(block, schema),
    );
    validate_plan(plan)
}

/// Like [`build_block_plan`], but returns the plan with its summary and explain text.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_block_plan_output(
    block: &StatementBlock,
    stats: Option<&dyn GraphStats>,
) -> Result<PlanBuildOutput, PlannerError> {
    build_block_plan(block, stats).map(PlanBuildOutput::from_plan)
}

/// Like [`build_block_plan_with_schema`], but returns the plan with its summary and explain text.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_block_plan_output_with_schema(
    block: &StatementBlock,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PlanBuildOutput, PlannerError> {
    build_block_plan_with_schema(block, stats, schema).map(PlanBuildOutput::from_plan)
}

/// Build a physical plan from a linear query statement.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] when
/// the query uses a pattern or path extension the planner cannot plan,
/// [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules, and
/// [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_plan(
    query: &LinearQueryStatement,
    stats: Option<&dyn GraphStats>,
) -> Result<PhysicalPlan, PlannerError> {
    build_plan_with_schema(query, stats, &NoSchema)
}

/// Like [`build_plan`], but uses `schema` for binding inference and DML/type diagnostics.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] when
/// the query uses a pattern or path extension the planner cannot plan,
/// [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules, and
/// [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_plan_with_schema_and_options(
    query: &LinearQueryStatement,
    options: PlanBuildOptions<'_>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    let (binding_kinds, type_warnings) =
        infer_linear_query_binding_kinds_and_warnings_with_schema(query, schema);
    let mut plan = build_plan_core(
        query,
        &binding_kinds,
        schema,
        options,
        &SeededBindings::default(),
    )?;
    apply_type_checker_dml_diagnostics(&mut plan.diagnostics, &type_warnings);
    validate_plan(plan)
}

/// Like [`build_plan`], but uses `schema` for binding inference and DML/type diagnostics.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] when
/// the query uses a pattern or path extension the planner cannot plan,
/// [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules, and
/// [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_plan_with_schema(
    query: &LinearQueryStatement,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    let (binding_kinds, type_warnings) =
        infer_linear_query_binding_kinds_and_warnings_with_schema(query, schema);
    let mut plan = build_plan_core(
        query,
        &binding_kinds,
        schema,
        PlanBuildOptions {
            stats,
            path_extensions: &REJECTING_PATH_EXTENSION_HANDLER,
        },
        &SeededBindings::default(),
    )?;
    apply_type_checker_dml_diagnostics(&mut plan.diagnostics, &type_warnings);
    validate_plan(plan)
}

/// Like [`build_plan`], but returns the plan with its summary and explain text.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] when
/// the query uses a pattern or path extension the planner cannot plan,
/// [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules, and
/// [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_plan_output(
    query: &LinearQueryStatement,
    stats: Option<&dyn GraphStats>,
) -> Result<PlanBuildOutput, PlannerError> {
    build_plan(query, stats).map(PlanBuildOutput::from_plan)
}

/// Like [`build_plan_with_schema`], but returns the plan with its summary and explain text.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] when
/// the query uses a pattern or path extension the planner cannot plan,
/// [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules, and
/// [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_plan_output_with_schema(
    query: &LinearQueryStatement,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PlanBuildOutput, PlannerError> {
    build_plan_with_schema(query, stats, schema).map(PlanBuildOutput::from_plan)
}

/// Like [`build_plan_output`], but leaves [`PlanBuildOutput::explain`] empty so callers avoid
/// [`explain_plan`] formatting on every execute iteration.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] when
/// the query uses a pattern or path extension the planner cannot plan,
/// [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules, and
/// [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_plan_output_for_execute(
    query: &LinearQueryStatement,
    stats: Option<&dyn GraphStats>,
) -> Result<PlanBuildOutput, PlannerError> {
    build_plan(query, stats).map(|p| PlanBuildOutput::from_plan_with_explain(p, false))
}

/// Like [`build_plan_output_with_schema`], but leaves [`PlanBuildOutput::explain`] empty for
/// execute paths.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] when
/// the query uses a pattern or path extension the planner cannot plan,
/// [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules, and
/// [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_plan_output_for_execute_with_schema(
    query: &LinearQueryStatement,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PlanBuildOutput, PlannerError> {
    build_plan_with_schema(query, stats, schema)
        .map(|p| PlanBuildOutput::from_plan_with_explain(p, false))
}

/// Like [`build_block_plan_output`], but leaves [`PlanBuildOutput::explain`] empty for execute paths.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_block_plan_output_for_execute(
    block: &StatementBlock,
    stats: Option<&dyn GraphStats>,
) -> Result<PlanBuildOutput, PlannerError> {
    build_block_plan(block, stats).map(|p| PlanBuildOutput::from_plan_with_explain(p, false))
}

/// Like [`build_block_plan_output_with_schema`], but leaves [`PlanBuildOutput::explain`] empty
/// for execute paths.
///
/// # Errors
///
/// Returns [`PlannerError::UnsupportedStatement`] for statements the plan builder does not
/// handle (ambient `SET`/`REMOVE`/`DELETE`, schema DDL, session commands, ...),
/// [`PlannerError::UnsupportedPattern`] or [`PlannerError::UnsupportedExtension`] for a query it
/// cannot plan, [`PlannerError::InvalidStatement`] for a query it rejects by its binding rules,
/// and [`PlannerError::FatalDml`] when type checking reports a fatal DML diagnostic.
pub fn build_block_plan_output_for_execute_with_schema(
    block: &StatementBlock,
    stats: Option<&dyn GraphStats>,
    schema: &dyn PropertySchema,
) -> Result<PlanBuildOutput, PlannerError> {
    build_block_plan_with_schema(block, stats, schema)
        .map(|p| PlanBuildOutput::from_plan_with_explain(p, false))
}

/// Plans `query` as the body of an enclosing statement, starting from `seeded` bindings.
///
/// The seed is what makes the body's matching see the enclosing rows instead of scanning for names
/// that are already bound (ISO/IEC 39075:2024 14.12 rule 25 puts the incoming bindings in the scope).
pub(crate) fn build_plan_with_binding_kinds_and_options_seeded(
    query: &LinearQueryStatement,
    options: PlanBuildOptions<'_>,
    seed_binding_kinds: Option<&BTreeMap<String, BindingKind>>,
    schema: &dyn PropertySchema,
    seeded: &SeededBindings,
) -> Result<PhysicalPlan, PlannerError> {
    let binding_kinds = match seed_binding_kinds {
        Some(seed) => infer_linear_query_binding_kinds_with_seed(query, schema, seed),
        None => infer_linear_query_binding_kinds_with_schema(query, schema),
    };
    let plan = build_plan_core(query, &binding_kinds, schema, options, seeded)?;
    validate_plan(plan)
}

fn build_plan_with_binding_kinds(
    query: &LinearQueryStatement,
    stats: Option<&dyn GraphStats>,
    seed_binding_kinds: Option<&BTreeMap<String, BindingKind>>,
    schema: &dyn PropertySchema,
) -> Result<PhysicalPlan, PlannerError> {
    let binding_kinds = match seed_binding_kinds {
        Some(seed) => infer_linear_query_binding_kinds_with_seed(query, schema, seed),
        None => infer_linear_query_binding_kinds_with_schema(query, schema),
    };
    build_plan_core(
        query,
        &binding_kinds,
        schema,
        PlanBuildOptions {
            stats,
            path_extensions: &REJECTING_PATH_EXTENSION_HANDLER,
        },
        &SeededBindings::default(),
    )
}

/// Bindings an inner plan starts from.
///
/// A statement planned as another statement's sub-plan (the `CALL` rewrite of a `SELECT ... FROM`
/// source, ISO/IEC 39075:2024 14.12 rules 25-27) begins with the enclosing statement's rows, so its
/// matching must know those names are already bound instead of scanning for them again.
#[derive(Debug, Default)]
pub(crate) struct SeededBindings {
    /// Names bound on every row the plan starts with.
    pub bound: BTreeSet<String>,
    /// Names whose binding an enclosing `OPTIONAL` may null-pad.
    pub optional: BTreeSet<String>,
}

fn build_plan_core(
    query: &LinearQueryStatement,
    binding_kinds: &BTreeMap<String, BindingKind>,
    schema: &dyn PropertySchema,
    options: PlanBuildOptions<'_>,
    seeded: &SeededBindings,
) -> Result<PhysicalPlan, PlannerError> {
    let stats = options.stats;
    // Phase 1: Semantic analysis.
    let semantic = semantic::analyze(query);
    let referenced_vars = crate::variable_refs::linear_query_referenced_variables(query);

    // Pre-allocate: each query part typically produces 2-3 ops.
    let mut ops = Vec::with_capacity(query.parts.len() * 3 + 4);
    let mut annotations = PlanAnnotations::default();

    // Populate semantic annotations.
    populate_semantic_annotations(&semantic, &mut annotations, stats);

    // Detect conditional index scan candidates from semantic analysis.
    let conditional_candidates = detect_conditional_candidates(&semantic, stats);

    // Check for independent MATCH groups (bushy join opportunity).
    let groups = detect_independent_match_groups(&query.parts);
    // The planning inputs are fixed for the whole build; the entries take them as one value.
    let inputs = PlanInputs {
        stats,
        conditional_candidates: &conditional_candidates,
        binding_kinds,
        referenced_vars: &referenced_vars,
        schema,
        options,
    };
    if groups.len() > 1 {
        // Bushy join: build sub-plans for each group, then join.
        plan_bushy_join(
            &groups,
            &query.parts,
            inputs,
            PlanOutput {
                ops: &mut ops,
                annotations: &mut annotations,
            },
        )?;
    } else {
        // Sequential: process all parts in order (default behavior).
        let mut bound_node_vars = seeded.bound.clone();
        let mut optional_node_vars = seeded.optional.clone();
        for (stage, part) in query.parts.iter().enumerate() {
            plan_simple_statement(
                part,
                stage,
                inputs,
                PlanVars {
                    bound: &mut bound_node_vars,
                    optional: &mut optional_node_vars,
                },
                PlanOutput {
                    ops: &mut ops,
                    annotations: &mut annotations,
                },
            )?;
        }
    }

    // Process the result statement (RETURN / SELECT). The stage index is the next unused slot;
    // a `SELECT ... FROM` source plans its match in that stage.
    if let Some(result) = &query.result {
        plan_result_statement(
            result,
            query.parts.len(),
            inputs,
            PlanOutput {
                ops: &mut ops,
                annotations: &mut annotations,
            },
        )?;
    }

    // Phase 2: Optimizations.
    pushdown::apply_filter_pushdown(&mut ops, &mut annotations);
    pushdown::apply_predicate_reordering(&mut ops, &mut annotations, stats);
    pushdown::apply_ev_fusion(&mut ops, &mut annotations);
    pushdown::apply_late_project(&mut ops, &mut annotations);
    pushdown::apply_limit_pushdown(&mut ops, &mut annotations);
    pushdown::apply_topk_fusion(&mut ops, &mut annotations);
    // Full-text top-k: rewrite [TextScan-eligible seed, …, TopK { text_score DESC, k }]
    // into a single TextScan delivering deterministic (score DESC, key ASC) order.
    crate::text_scan::apply_text_topk_lowering(&mut ops, stats);
    // Candidate-scoped top-k (plan 0344): a traversal prefix binding the scored
    // variable keeps its rows; the TextScan becomes a ranking barrier AFTER the
    // prefix instead of a leading seed. Runs only when the leading lowering above
    // did not fire (it consumes the TopK it needs).
    crate::text_scan::apply_candidate_text_topk_lowering(&mut ops, stats);
    // Candidate-scoped threshold: a non-leading `WHERE text_score(…) cmp bound`
    // conjunct becomes a filtering barrier AFTER the prefix. Runs only when the
    // top-k lowering above did not fire (that shape carries no Filter).
    crate::text_scan::apply_candidate_text_threshold_lowering(&mut ops, stats);
    pushdown::apply_shortest_path_binding_pruning(&mut ops, &mut annotations);
    // Replace simple `Expand` cycles with a single `WorstCaseOptimalJoin` when safe.
    apply_wcoj_replacement(&mut ops, &mut annotations);
    crate::property_projection::apply_node_property_projections(&mut ops);

    // Phase 2b: Annotation-only analysis.
    cse::detect_common_subexpressions(&ops, &mut annotations);
    annotate_use_graph_pushdown(&ops, &mut annotations);
    set_reoptimization_hints(&ops, &mut annotations, stats);

    // Phase 3: Cost estimation.
    annotations.optimizer.estimated_cost = Some(cost::estimate_cost(&ops, stats));
    annotations.optimizer.estimated_rows = Some(cost::estimate_rows(&ops, stats));

    let output = crate::output_schema::derive_output_schema(&ops);
    let binding_layout = crate::binding_layout::derive_binding_layout(&ops);

    Ok(PhysicalPlan {
        ops,
        diagnostics: PlanDiagnostics::default(),
        annotations,
        output,
        binding_layout,
    })
}

fn annotate_use_graph_pushdown(ops: &[PlanOp], annotations: &mut PlanAnnotations) {
    annotations.optimizer.use_graph_pushdown.clear();
    collect_use_graph_pushdown(ops, &mut annotations.optimizer.use_graph_pushdown);
}

fn collect_use_graph_pushdown(ops: &[PlanOp], out: &mut Vec<UseGraphPushdownInfo>) {
    for op in ops {
        match op {
            PlanOp::UseGraph {
                graph_name,
                sub_plan: Some(sub_plan),
            } => {
                let graph_name = graph_name
                    .iter()
                    .map(AsRef::as_ref)
                    .collect::<Vec<_>>()
                    .join(".");
                out.push(analyze_remote_use_graph_pushdown(&graph_name, sub_plan));
                collect_use_graph_pushdown(sub_plan, out);
            }
            PlanOp::UseGraph { sub_plan: None, .. } => {}
            PlanOp::InlineProcedureCall { sub_plan, .. } => {
                collect_use_graph_pushdown(&sub_plan.ops, out);
            }
            PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right } => {
                collect_use_graph_pushdown(left, out);
                collect_use_graph_pushdown(right, out);
            }
            PlanOp::SetOperation { right, .. } => collect_use_graph_pushdown(&right.ops, out),
            PlanOp::OptionalMatch { sub_plan } => collect_use_graph_pushdown(sub_plan, out),
            PlanOp::SemiApply { sub_plan, .. } => collect_use_graph_pushdown(sub_plan, out),
            _ => {}
        }
    }
}

/// Reports whether the `USE GRAPH graph_name` sub-plan `sub_plan` can be pushed down to a remote
/// graph, and the reason when it cannot.
#[must_use]
pub fn analyze_remote_use_graph_pushdown(
    graph_name: &str,
    sub_plan: &[PlanOp],
) -> UseGraphPushdownInfo {
    match check_remote_use_graph_pushdown(sub_plan) {
        Ok(()) => UseGraphPushdownInfo {
            graph_name: graph_name.to_owned(),
            supported: true,
            reason: None,
        },
        Err(reason) => UseGraphPushdownInfo {
            graph_name: graph_name.to_owned(),
            supported: false,
            reason: Some(reason),
        },
    }
}

fn check_remote_use_graph_pushdown(sub_plan: &[PlanOp]) -> Result<(), String> {
    if sub_plan.is_empty() {
        return Err("empty sub-plan".to_owned());
    }

    let consumed = match &sub_plan[0] {
        PlanOp::CallProcedure { .. } => 1,
        PlanOp::NodeScan { variable, .. } | PlanOp::IndexScan { variable, .. } => {
            consume_simple_expand_chain(sub_plan, 1, variable.as_ref())?
        }
        PlanOp::EdgeIndexScan { .. } => {
            let Some(PlanOp::EdgeBindEndpoints { far, .. }) = sub_plan.get(1) else {
                return Err(
                    "EDGE INDEX SCAN root requires EDGE BIND ENDPOINTS immediately after it"
                        .to_owned(),
                );
            };
            consume_simple_expand_chain(sub_plan, 2, far.as_ref())?
        }
        other => {
            return Err(format!(
                "unsupported remote USE GRAPH root op: {}",
                remote_use_graph_op_name(other)
            ));
        }
    };

    for op in &sub_plan[consumed..] {
        match op {
            PlanOp::Filter { .. }
            | PlanOp::PropertyFilter { .. }
            | PlanOp::Aggregate { .. }
            | PlanOp::Project { .. }
            | PlanOp::Sort { .. }
            | PlanOp::TopK { .. }
            | PlanOp::Limit { .. }
            // A shard can project its own binding table (ISO 16.3); the op shapes rows only.
            | PlanOp::KeepBindings { .. } => {}
            other => {
                return Err(format!(
                    "unsupported remote USE GRAPH op after root: {}",
                    remote_use_graph_op_name(other)
                ));
            }
        }
    }

    Ok(())
}

fn consume_simple_expand_chain(
    sub_plan: &[PlanOp],
    start_index: usize,
    start_src: &str,
) -> Result<usize, String> {
    let mut index = start_index;
    let mut current_src = start_src.to_owned();
    while let Some(op) = sub_plan.get(index) {
        match op {
            PlanOp::Expand {
                src,
                dst,
                label_expr,
                var_len,
                indexed_edge_equality,
                ..
            }
            | PlanOp::ExpandFilter {
                src,
                dst,
                label_expr,
                var_len,
                indexed_edge_equality,
                ..
            } if src.as_ref() == current_src => {
                if label_expr.is_some() || indexed_edge_equality.is_some() {
                    return Err(
                        "remote USE GRAPH expand chain supports only fixed 1-hop expansions without label expressions or indexed edge equality"
                            .to_owned(),
                    );
                }
                if let Some(vl) = var_len
                    && (vl.min != 1 || vl.max != Some(1))
                {
                    return Err(
                            "remote USE GRAPH expand chain supports only fixed 1-hop expansions without label expressions or indexed edge equality"
                                .to_owned(),
                        );
                }
                current_src = dst.as_ref().to_owned();
                index += 1;
            }
            _ => break,
        }
    }
    Ok(index)
}

fn remote_use_graph_op_name(op: &PlanOp) -> &'static str {
    match op {
        PlanOp::NodeScan { .. } => "NODE SCAN",
        PlanOp::IndexScan { .. } => "INDEX SCAN",
        PlanOp::TextScan { .. } => "TEXT SCAN",
        PlanOp::EdgeIndexScan { .. } => "EDGE INDEX SCAN",
        PlanOp::EdgeBindEndpoints { .. } => "EDGE BIND ENDPOINTS",
        PlanOp::ConditionalIndexScan { .. } => "CONDITIONAL INDEX SCAN",
        PlanOp::PropertyFilter { .. } => "PROPERTY FILTER",
        PlanOp::KeepBindings { .. } => "KEEP BINDINGS",
        PlanOp::Expand { .. } => "EXPAND",
        PlanOp::ExpandFilter { .. } => "EXPAND FILTER",
        PlanOp::ShortestPath { .. } => "SHORTEST PATH",
        PlanOp::Let { .. } => "LET",
        PlanOp::For { .. } => "FOR",
        PlanOp::Filter { .. } => "FILTER",
        PlanOp::Search { .. } => "SEARCH",
        PlanOp::CallProcedure { .. } => "CALL",
        PlanOp::InlineProcedureCall { .. } => "INLINE CALL",
        PlanOp::UseGraph { .. } => "USE GRAPH",
        PlanOp::HashJoin { .. } => "HASH JOIN",
        PlanOp::CartesianProduct { .. } => "CARTESIAN PRODUCT",
        PlanOp::Aggregate { .. } => "AGGREGATE",
        PlanOp::Project { .. } => "PROJECT",
        PlanOp::Sort { .. } => "SORT",
        PlanOp::Limit { .. } => "LIMIT",
        PlanOp::SetOperation { .. } => "SET OPERATION",
        PlanOp::OptionalMatch { .. } => "OPTIONAL MATCH",
        PlanOp::SemiApply { .. } => "SEMI APPLY",
        PlanOp::IndexIntersection { .. } => "INDEX INTERSECTION",
        PlanOp::WorstCaseOptimalJoin { .. } => "WORST-CASE OPTIMAL JOIN",
        PlanOp::TopK { .. } => "TOPK",
        PlanOp::Materialize { .. } => "MATERIALIZE",
        PlanOp::InsertVertex { .. } => "INSERT VERTEX",
        PlanOp::InsertEdge { .. } => "INSERT EDGE",
        PlanOp::SetProperties { .. } => "SET PROPERTIES",
        PlanOp::RemoveProperties { .. } => "REMOVE PROPERTIES",
        PlanOp::DeleteVertex { .. } => "DELETE VERTEX",
        PlanOp::DetachDeleteVertex { .. } => "DETACH DELETE VERTEX",
        PlanOp::DeleteEdge { .. } => "DELETE EDGE",
    }
}

/// Populate plan annotations from semantic analysis.
fn populate_semantic_annotations(
    semantic: &SemanticAnalysis,
    annotations: &mut PlanAnnotations,
    stats: Option<&dyn GraphStats>,
) {
    // Collect property accesses.
    let mut all_props: Vec<Str> = Vec::new();
    let mut where_props: Vec<Str> = Vec::new();
    let mut indexable_props: Vec<Str> = Vec::new();
    let mut has_aggregate = false;

    for constraint in &semantic.constraints {
        match constraint {
            SemanticConstraint::PropertyAccess {
                var,
                property,
                in_where,
            } => {
                let key: Str = format!("{var}.{property}").into();
                all_props.push(key.clone());
                if *in_where {
                    where_props.push(key);
                }
            }
            SemanticConstraint::WhereEqualityPredicate { var, property, .. } => {
                if let Some(stats) = stats
                    && stats.is_vertex_property_indexed(property)
                {
                    indexable_props.push(format!("{var}.{property}").into());
                }
            }
            SemanticConstraint::AggregateCall { .. } => {
                has_aggregate = true;
            }
            _ => {}
        }
    }

    annotations.semantic.property_accesses = if all_props.is_empty() {
        None
    } else {
        Some(all_props)
    };
    annotations.semantic.where_property_accesses = if where_props.is_empty() {
        None
    } else {
        Some(where_props)
    };
    annotations.semantic.indexable_properties = if indexable_props.is_empty() {
        None
    } else {
        Some(indexable_props)
    };
    annotations.semantic.has_aggregate = has_aggregate;

    // Copy narrowing facts.
    if !semantic.narrowing_facts.is_empty() {
        annotations.semantic.narrowing_facts = Some(semantic.narrowing_facts.clone());
    }
}

/// Variables that must survive a NEXT boundary without an explicit YIELD so that
/// chained DML statements can resolve graph element endpoints by identity rather
/// than by value.
fn statement_boundary_hidden_variables(
    next_kinds: &BTreeMap<String, BindingKind>,
) -> BTreeSet<String> {
    next_kinds
        .iter()
        .filter(|(_, kind)| {
            matches!(
                kind,
                BindingKind::Node | BindingKind::Edge | BindingKind::Path
            )
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Patch the last projection-like operator at the end of the accumulated plan so
/// that typed graph bindings needed by the next statement are not dropped from
/// the physical row.  This preserves vertex/edge identity across NEXT without
/// converting the bindings to plain `Value`.
fn extend_boundary_projection_with_hidden_variables(ops: &mut [PlanOp], hidden: &BTreeSet<String>) {
    if hidden.is_empty() {
        return;
    }
    if let Some(last_op) = ops.last_mut() {
        let columns = match last_op {
            PlanOp::Project { columns, .. } | PlanOp::Materialize { columns, .. } => columns,
            _ => return,
        };
        let existing: BTreeSet<String> = columns
            .iter()
            .filter_map(|col| {
                if let ExprKind::Variable(var) = &col.expr.kind {
                    Some(var.clone())
                } else {
                    None
                }
            })
            .collect();
        for var in hidden {
            if existing.contains(var) {
                continue;
            }
            columns.push(ProjectColumn {
                expr: Expr::new(ExprKind::Variable(var.clone())),
                alias: None,
            });
        }
    }
}

fn index_for_next(nexts: &[NextStatement], current: &NextStatement) -> usize {
    nexts
        .iter()
        .position(|item| std::ptr::eq(item, current))
        .map(|idx| idx + 1)
        .expect("next statement belongs to block")
}

mod dml;
mod join;
mod match_plan;
mod optimize;

use dml::plan_insert;
use join::{detect_independent_match_groups, plan_bushy_join};
use match_plan::{
    PlanInputs, PlanOutput, PlanVars, detect_conditional_candidates, plan_result_statement,
    plan_simple_statement,
};
use optimize::{apply_wcoj_replacement, set_reoptimization_hints};

#[cfg(test)]
mod tests;

mod composite;
mod validate;

pub(crate) use composite::build_composite_plan_with_binding_kinds;
pub use composite::{
    build_composite_plan, build_composite_plan_output, build_composite_plan_output_with_schema,
    build_composite_plan_with_schema, build_composite_plan_with_schema_and_options,
};
pub(crate) use composite::{
    build_composite_plan_seeded, build_composite_plan_with_binding_kinds_and_options,
};
pub(crate) use validate::{apply_type_checker_dml_diagnostics, validate_plan};
