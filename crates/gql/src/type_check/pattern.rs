//! Extract variable bindings from MATCH graph patterns.

use crate::ast::*;
use crate::token::Span;
use crate::types::{EdgeDirection, LabelExpr};

use super::diagnostics::{DML005_INSERT_EDGE_DIRECTION, DML006_MATCH_EDGE_DIRECTION};
use super::env::{TypeEnv, WarningKind, WarningProvenance};
use super::schema::PropertySchema;
use super::types::{EdgeTypeInfo, NodeTypeInfo, PathTypeInfo, Type};

/// Extract bindings from a `GraphPattern` and insert them into `env`.
pub(crate) fn build_env_from_graph_pattern(
    env: &mut TypeEnv<'_>,
    gp: &GraphPattern,
    optional: bool,
) {
    for path in &gp.paths {
        if let Some(ref var) = path.variable {
            let info = path_type_info_from_prefix(path);
            if optional {
                env.optional_vars.insert(var.clone());
            }
            env.bind(var.clone(), Type::Path(info));
        }
        extract_from_path_expr(env, &path.expr, optional, false);
    }
    // After all bindings are established, check endpoint constraints.
    for path in &gp.paths {
        check_endpoint_constraints_in_path_expr(env, &path.expr);
    }
}

fn path_type_info_from_prefix(_path: &PathPattern) -> PathTypeInfo {
    PathTypeInfo::unbounded() // TODO
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn extract_from_path_expr(
    env: &mut TypeEnv<'_>,
    expr: &PathPatternExpr,
    optional: bool,
    group: bool,
) {
    match expr {
        PathPatternExpr::Term(term) => extract_from_path_term(env, term, optional, group),
        PathPatternExpr::MultisetAlternation(terms) | PathPatternExpr::PatternUnion(terms) => {
            for term in terms {
                extract_from_path_term(env, term, optional, group);
            }
        }
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn extract_from_path_term(env: &mut TypeEnv<'_>, term: &PathTerm, optional: bool, group: bool) {
    for factor in &term.factors {
        extract_from_path_primary(env, &factor.primary, optional, &factor.quantifier, group);
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn extract_from_path_primary(
    env: &mut TypeEnv<'_>,
    primary: &PathPrimary,
    optional: bool,
    quantifier: &Option<PathQuantifier>,
    group: bool,
) {
    match primary {
        PathPrimary::Node(node) => bind_node(env, node, optional, group),
        // A quantified edge term itself (`-[e:CITES]->{1,3}`) is a group hop: the runtime
        // binds the edge variable to the whole trail (EdgeGroup), so the type-checker env
        // must bind it as a list — exactly like a quantified parenthesized sub-pattern.
        PathPrimary::Edge(edge) => bind_edge(
            env,
            edge,
            optional,
            quantifier,
            group || quantifier.is_some(),
        ),
        PathPrimary::Parenthesized { expr, variable, .. } => {
            let is_quantified = quantifier.is_some();
            if let Some(var) = variable {
                if optional {
                    env.optional_vars.insert(var.clone());
                }
                env.bind(var.clone(), Type::Path(PathTypeInfo::unbounded()));
            }
            // Variables inside a quantified parenthesized pattern become group variables (List).
            extract_from_path_expr(env, expr, optional, group || is_quantified);
        }
        PathPrimary::Simplified(_) => {
            // Simplified patterns have no variable bindings.
        }
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn bind_node(env: &mut TypeEnv<'_>, node: &NodePattern, optional: bool, group: bool) {
    let Some(ref var) = node.variable else {
        return;
    };
    let labels = extract_label_names(node.label.as_ref());
    let already_bound = !matches!(env.get(var), Type::Unknown);
    if labels.is_empty() && already_bound {
        // An unlabeled node reference to an already-bound variable (e.g. an OPTIONAL MATCH
        // anchor like `(p)-[:REPLY_TO]->...`) references the in-scope variable: it must
        // neither overwrite the existing binding nor become optional (the anchor exists
        // regardless of whether the OPTIONAL MATCH matches), so later property accesses
        // keep their schema types and non-nullability.
        return;
    }
    if optional {
        env.optional_vars.insert(var.clone());
    }
    let properties = if labels.is_empty() {
        Vec::new()
    } else {
        env.schema.node_property_types(&labels)
    };
    let label_sets = if labels.is_empty() {
        Vec::new()
    } else {
        vec![labels]
    };
    let ty = Type::Node(NodeTypeInfo {
        label_sets,
        properties,
    });
    env.bind(
        var.clone(),
        if group {
            Type::TypedList(Box::new(ty))
        } else {
            ty
        },
    );
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn bind_edge(
    env: &mut TypeEnv<'_>,
    edge: &EdgePattern,
    optional: bool,
    _quantifier: &Option<PathQuantifier>,
    group: bool,
) {
    let Some(ref var) = edge.variable else {
        return;
    };
    let label = extract_single_label(&edge.label);
    let already_bound = !matches!(env.get(var), Type::Unknown);
    if label.is_none() && already_bound {
        // Mirrors bind_node: an unlabeled edge reference to an already-bound variable is an
        // OPTIONAL MATCH anchor, not a new binding, so keep the existing type and do not
        // mark the variable optional.
        return;
    }
    if optional {
        env.optional_vars.insert(var.clone());
    }

    // NOTE: a quantified edge variable no longer binds as a Path. Since the runtime gained
    // group-variable bindings (GAP-2026-08-26-001), the executor hands the variable to
    // expressions as an EdgeGroup — the whole hop trail as a list of edges in traversal
    // order — so the binding below is `TypedList(Edge)`. Path types belong to explicitly
    // declared path variables (`p = (...)`), which the caller binds before this walk.

    let (endpoints, properties) = if let Some(ref l) = label {
        (
            env.schema.edge_endpoint_types(l),
            env.schema.edge_property_types(l),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let undirected = label
        .as_ref()
        .and_then(|l| env.schema.edge_is_undirected(l));
    let ty = Type::Edge(EdgeTypeInfo {
        label,
        endpoints,
        properties,
        undirected,
    });
    env.bind(
        var.clone(),
        if group {
            Type::TypedList(Box::new(ty))
        } else {
            ty
        },
    );
}

/// Extract concrete label names from a `LabelExpr`.
/// For simple Name labels and AND combinations, returns the label strings.
/// For complex expressions (OR, NOT, Wildcard), returns empty.
pub(super) fn extract_label_names(label_expr: Option<&LabelExpr>) -> Vec<String> {
    label_expr.and_then(collect_and_labels).unwrap_or_default()
}

/// Recursively collect label names from AND expressions.
fn collect_and_labels(expr: &LabelExpr) -> Option<Vec<String>> {
    match expr {
        LabelExpr::Name(name) => Some(vec![name.clone()]),
        LabelExpr::And(a, b) => {
            let mut labels = collect_and_labels(a)?;
            labels.extend(collect_and_labels(b)?);
            Some(labels)
        }
        // OR, NOT, Wildcard — cannot extract concrete labels.
        _ => None,
    }
}

/// Extract a single label name, if the expression is a simple Name.
fn extract_single_label(label_expr: &Option<LabelExpr>) -> Option<String> {
    match label_expr {
        Some(LabelExpr::Name(name)) => Some(name.clone()),
        _ => None,
    }
}

// ── Endpoint constraint checking ──

/// Walk a path expression and check edge endpoint constraints for Node-Edge-Node triples.
fn check_endpoint_constraints_in_path_expr(env: &mut TypeEnv<'_>, expr: &PathPatternExpr) {
    match expr {
        PathPatternExpr::Term(term) => check_endpoint_constraints_in_term(env, term),
        PathPatternExpr::MultisetAlternation(terms) | PathPatternExpr::PatternUnion(terms) => {
            for term in terms {
                check_endpoint_constraints_in_term(env, term);
            }
        }
    }
}

fn check_endpoint_constraints_in_term(env: &mut TypeEnv<'_>, term: &PathTerm) {
    let factors = &term.factors;
    // Walk triples: factors[i] = Node, factors[i+1] = Edge, factors[i+2] = Node.
    if factors.len() < 3 {
        return;
    }
    for window in factors.windows(3) {
        let (node_a, edge_f, node_b) = (&window[0].primary, &window[1].primary, &window[2].primary);
        let (Some(np_a), Some(ep), Some(np_b)) =
            (as_node(node_a), as_edge(edge_f), as_node(node_b))
        else {
            continue;
        };
        let edge_label = match extract_single_label(&ep.label) {
            Some(l) => l,
            None => continue,
        };
        let constraints = env.schema.edge_endpoint_types(&edge_label);
        if constraints.is_empty() {
            continue; // No schema constraint → open-world, skip.
        }
        let labels_a = extract_label_names(np_a.label.as_ref());
        let labels_b = extract_label_names(np_b.label.as_ref());
        if labels_a.is_empty() && labels_b.is_empty() {
            continue; // No labels on either endpoint → cannot falsify.
        }
        let direction = &ep.direction;
        if !any_endpoint_satisfies(env.schema, &constraints, &labels_a, &labels_b, direction) {
            env.warnings.push(super::env::TypeWarning {
                code: None,
                message: format!(
                    "edge `:{edge_label}` cannot connect {from} to {to} (schema constraint violation)",
                    from = format_labels(&labels_a),
                    to = format_labels(&labels_b),
                ),
                kind: WarningKind::ImpossiblePattern,
                span: Some(ep.span),
                provenance: Some(WarningProvenance::EndpointCheck { edge_label }),
            });
        }
    }
    // Recurse into parenthesized sub-patterns.
    for factor in factors {
        if let PathPrimary::Parenthesized { expr, .. } = &factor.primary {
            check_endpoint_constraints_in_path_expr(env, expr);
        }
    }
}

fn as_node(primary: &PathPrimary) -> Option<&NodePattern> {
    match primary {
        PathPrimary::Node(n) => Some(n),
        _ => None,
    }
}

fn as_edge(primary: &PathPrimary) -> Option<&EdgePattern> {
    match primary {
        PathPrimary::Edge(e) => Some(e),
        _ => None,
    }
}

/// Check if any schema endpoint constraint is satisfiable given the pattern labels and direction.
///
/// Pattern labels are resolved through the SAME label-resolution function the schema used to
/// build its constraint pairs (`resolve_node_type_labels` — node type names, aliases, and
/// declared labels all resolve to their runtime label sets). A pattern label outside the graph
/// type vocabulary resolves to `None` and cannot falsify the constraint (open-world: the runtime
/// permits labels the graph type does not declare), so only schema-known labels participate in
/// the impossibility check.
///
/// For directed edges (`->`), `(from_labels, to_labels)` maps to `(a_labels, b_labels)`.
/// For reverse (`<-`), it maps to `(b_labels, a_labels)`.
/// For undirected/any-direction, either orientation is tried.
fn any_endpoint_satisfies(
    schema: &dyn PropertySchema,
    constraints: &[(Vec<String>, Vec<String>)],
    labels_a: &[String],
    labels_b: &[String],
    direction: &EdgeDirection,
) -> bool {
    let forward = || {
        constraints.iter().any(|(from, to)| {
            labels_subset_matches(schema, labels_a, from)
                && labels_subset_matches(schema, labels_b, to)
        })
    };
    let reverse = || {
        constraints.iter().any(|(from, to)| {
            labels_subset_matches(schema, labels_b, from)
                && labels_subset_matches(schema, labels_a, to)
        })
    };
    match direction {
        EdgeDirection::PointingRight => forward(),
        EdgeDirection::PointingLeft => reverse(),
        // Undirected / bidirectional / any: try both orientations.
        EdgeDirection::Undirected
        | EdgeDirection::LeftOrRight
        | EdgeDirection::AnyDirection
        | EdgeDirection::LeftOrUndirected
        | EdgeDirection::UndirectedOrRight => forward() || reverse(),
    }
}

/// Check if the pattern labels are compatible with the constraint label set.
/// Empty pattern labels means "unconstrained" → always compatible.
/// Empty constraint labels means the constraint doesn't restrict labels → compatible.
/// Each pattern label resolves through the schema's label-resolution map; a resolvable label
/// is compatible iff the constraint admits one of the runtime labels it denotes, and an
/// unresolvable label is open-world compatible.
fn labels_subset_matches(
    schema: &dyn PropertySchema,
    pattern_labels: &[String],
    constraint_labels: &[String],
) -> bool {
    if pattern_labels.is_empty() {
        return true; // No labels specified → unconstrained, compatible.
    }
    if constraint_labels.is_empty() {
        return true; // Constraint doesn't restrict labels → compatible.
    }
    pattern_labels
        .iter()
        .all(|pl| match schema.resolve_node_type_labels(pl) {
            // Schema-known label: the constraint must admit one of the runtime labels it denotes.
            Some(runtime_labels) => runtime_labels
                .iter()
                .any(|rl| constraint_labels.contains(rl)),
            // Unknown to the schema → open-world, cannot falsify.
            None => true,
        })
}

fn format_labels(labels: &[String]) -> String {
    if labels.is_empty() {
        "(unlabeled)".to_string()
    } else {
        format!(":{}", labels.join(":"))
    }
}

/// Whether `direction` is forbidden for an edge with this schema directedness.
fn edge_direction_conflicts_schema(schema_undirected: bool, direction: &EdgeDirection) -> bool {
    if schema_undirected {
        matches!(
            direction,
            EdgeDirection::PointingRight | EdgeDirection::PointingLeft
        )
    } else {
        matches!(direction, EdgeDirection::Undirected)
    }
}

fn warn_schema_edge_direction_if_needed(
    env: &mut TypeEnv<'_>,
    label: &str,
    direction: &EdgeDirection,
    span: Span,
    is_insert: bool,
) {
    let Some(schema_undirected) = env.schema.edge_is_undirected(label) else {
        return;
    };
    if !edge_direction_conflicts_schema(schema_undirected, direction) {
        return;
    }
    let ctx = if is_insert { "INSERT" } else { "MATCH pattern" };
    let message = if schema_undirected {
        format!(
            "{ctx}: edge `:{label}` is UNDIRECTED in the graph schema but the pattern uses a directed arrow; use `~[{label}]~` or an incident direction"
        )
    } else {
        format!(
            "{ctx}: edge `:{label}` is DIRECTED in the graph schema but the pattern uses `~[{label}]~`; use `->` or `<-`"
        )
    };
    let code = if is_insert {
        DML005_INSERT_EDGE_DIRECTION
    } else {
        DML006_MATCH_EDGE_DIRECTION
    };
    env.warn_at_with_code(
        WarningKind::SchemaEdgeDirectionMismatch,
        code,
        message,
        span,
    );
}

/// Validate INSERT edge arrows against schema for single-label edges.
pub(crate) fn check_insert_path_schema_edge_direction(
    env: &mut TypeEnv<'_>,
    path: &InsertPathPattern,
) {
    for el in &path.elements {
        if let InsertElement::Edge(e) = el
            && e.labels.len() == 1
        {
            warn_schema_edge_direction_if_needed(env, &e.labels[0], &e.direction, e.span, true);
        }
    }
}

/// Validate MATCH edge directions against schema for single-label edges.
pub(crate) fn check_graph_pattern_schema_edge_direction(env: &mut TypeEnv<'_>, gp: &GraphPattern) {
    for path in &gp.paths {
        check_path_expr_schema_edge_direction(env, &path.expr);
    }
}

fn check_path_expr_schema_edge_direction(env: &mut TypeEnv<'_>, expr: &PathPatternExpr) {
    match expr {
        PathPatternExpr::Term(term) => check_path_term_schema_edge_direction(env, term),
        PathPatternExpr::MultisetAlternation(terms) | PathPatternExpr::PatternUnion(terms) => {
            for term in terms {
                check_path_term_schema_edge_direction(env, term);
            }
        }
    }
}

fn check_path_term_schema_edge_direction(env: &mut TypeEnv<'_>, term: &PathTerm) {
    for factor in &term.factors {
        if let PathPrimary::Edge(ep) = &factor.primary
            && let Some(l) = extract_single_label(&ep.label)
        {
            warn_schema_edge_direction_if_needed(env, &l, &ep.direction, ep.span, false);
        }
        if let PathPrimary::Parenthesized { expr, .. } = &factor.primary {
            check_path_expr_schema_edge_direction(env, expr);
        }
    }
}
