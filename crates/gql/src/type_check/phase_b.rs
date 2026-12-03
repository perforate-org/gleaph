use std::collections::BTreeMap;

use crate::ast::{GqlProgram, LinearQueryStatement, Statement, StatementBlock};

use super::env::TypeEnv;
use super::{
    BindingKind, EdgeTypeInfo, NoSchema, NodeTypeInfo, PathTypeInfo, PropertySchema, Type,
    check_linear_query, check_program, check_statement, constraint, infer_statement_output_types,
};

/// Run constraint-based (Phase B) type checking with schema awareness.
///
/// This collects typed constraints from all expressions, then solves them
/// in a separate pass. Warnings are prefixed with `[phase-b]` to distinguish
/// them from the direct-inference (Phase A) warnings.
pub fn type_check_phase_b(
    program: &GqlProgram,
    schema: &dyn PropertySchema,
) -> Vec<super::TypeWarning> {
    let mut env = TypeEnv::new(schema);
    check_program(&mut env, program);

    if let Some(ref ta) = program.transaction_activity
        && let Some(ref body) = ta.body
    {
        let mut cset = constraint::ConstraintSet::new();
        collect_constraints_from_block(&mut cset, &env, body);
        cset.solve(&mut env);
    }
    env.warnings
}

/// Infer value-parameter types from schema-aware expression constraints.
///
/// A parameter used with a typed graph property can inherit that property's type, for example
/// u.age = $age. Unconstrained parameters are omitted. Conflicting constraints are represented
/// as a union and remain the host's responsibility to accept or reject.
pub fn infer_parameter_types_with_schema(
    program: &GqlProgram,
    schema: &dyn PropertySchema,
) -> BTreeMap<String, Type> {
    let mut env = TypeEnv::new(schema);
    check_program(&mut env, program);
    let Some(transaction) = &program.transaction_activity else {
        return BTreeMap::new();
    };
    let Some(body) = &transaction.body else {
        return BTreeMap::new();
    };
    let mut constraints = constraint::ConstraintSet::new();
    collect_constraints_from_block(&mut constraints, &env, body);
    constraints.parameter_types().clone()
}

#[must_use]
pub fn infer_linear_query_binding_kinds(
    query: &LinearQueryStatement,
) -> BTreeMap<String, BindingKind> {
    infer_linear_query_binding_kinds_with_schema(query, &NoSchema)
}

pub fn infer_linear_query_binding_kinds_with_schema(
    query: &LinearQueryStatement,
    schema: &dyn PropertySchema,
) -> BTreeMap<String, BindingKind> {
    infer_linear_query_binding_kinds_with_seed(query, schema, &BTreeMap::new())
}

pub fn infer_linear_query_binding_kinds_with_seed(
    query: &LinearQueryStatement,
    schema: &dyn PropertySchema,
    seed: &BTreeMap<String, BindingKind>,
) -> BTreeMap<String, BindingKind> {
    let mut env = TypeEnv::new(schema);
    seed_env_with_binding_kinds(&mut env, seed);
    check_linear_query(&mut env, query);
    binding_kinds_from_env(&env)
}

/// Like [`infer_linear_query_binding_kinds`], but also returns type warnings from the same
/// `check_linear_query` pass so callers can avoid running it twice.
#[must_use]
pub fn infer_linear_query_binding_kinds_and_warnings(
    query: &LinearQueryStatement,
) -> (BTreeMap<String, BindingKind>, Vec<super::TypeWarning>) {
    infer_linear_query_binding_kinds_and_warnings_with_seed(query, &NoSchema, &BTreeMap::new())
}

pub fn infer_linear_query_binding_kinds_and_warnings_with_schema(
    query: &LinearQueryStatement,
    schema: &dyn PropertySchema,
) -> (BTreeMap<String, BindingKind>, Vec<super::TypeWarning>) {
    infer_linear_query_binding_kinds_and_warnings_with_seed(query, schema, &BTreeMap::new())
}

pub fn infer_linear_query_binding_kinds_and_warnings_with_seed(
    query: &LinearQueryStatement,
    schema: &dyn PropertySchema,
    seed: &BTreeMap<String, BindingKind>,
) -> (BTreeMap<String, BindingKind>, Vec<super::TypeWarning>) {
    let mut env = TypeEnv::new(schema);
    seed_env_with_binding_kinds(&mut env, seed);
    check_linear_query(&mut env, query);
    (binding_kinds_from_env(&env), env.warnings)
}

#[must_use]
pub fn infer_statement_block_binding_kinds(
    block: &StatementBlock,
) -> Vec<BTreeMap<String, BindingKind>> {
    infer_statement_block_binding_kinds_with_schema(block, &NoSchema)
}

pub fn infer_statement_block_binding_kinds_with_schema(
    block: &StatementBlock,
    schema: &dyn PropertySchema,
) -> Vec<BTreeMap<String, BindingKind>> {
    let mut env = TypeEnv::new(schema);
    let mut per_statement = Vec::with_capacity(1 + block.next.len());
    per_statement.push(binding_kinds_from_env(&env));

    check_statement(&mut env, &block.first);

    let mut prev_output_types = infer_statement_output_types(&env, &block.first);
    for next in &block.next {
        if let Some(ref yield_items) = next.yield_items {
            for yi in yield_items {
                let binding_name = yi.alias.as_deref().unwrap_or(&yi.name);
                let ty = prev_output_types
                    .iter()
                    .find(|(name, _)| name == &yi.name)
                    .map_or(Type::Unknown, |(_, t)| t.clone());
                env.bind(binding_name.to_string(), ty);
            }
        } else {
            // Without an explicit YIELD, every typed binding that survived the
            // previous statement remains in scope for the NEXT chain.  This is
            // the scoping rule that lets a later INSERT edge statement reuse
            // matched vertices as source/destination endpoints.
            let live: Vec<_> = env
                .bindings
                .iter()
                .map(|(name, ty)| (name.clone(), ty.clone()))
                .collect();
            for (name, ty) in live {
                env.bind(name, ty);
            }
        }

        per_statement.push(binding_kinds_from_env(&env));
        check_statement(&mut env, &next.statement);
        prev_output_types = infer_statement_output_types(&env, &next.statement);
    }

    per_statement
}

pub(super) fn binding_kinds_from_env(env: &TypeEnv<'_>) -> BTreeMap<String, BindingKind> {
    env.bindings
        .iter()
        .map(|(name, ty)| (name.clone(), super::binding_kind_from_type(ty)))
        .collect()
}

fn collect_constraints_from_block(
    cset: &mut constraint::ConstraintSet,
    env: &TypeEnv<'_>,
    block: &StatementBlock,
) {
    collect_constraints_from_statement(cset, env, &block.first);
    for next in &block.next {
        collect_constraints_from_statement(cset, env, &next.statement);
    }
}

fn collect_constraints_from_statement(
    cset: &mut constraint::ConstraintSet,
    env: &TypeEnv<'_>,
    stmt: &Statement,
) {
    if let Statement::Query(cq) = stmt {
        cset.collect_from_composite_query(env, cq);
    }
}

pub(super) fn seed_env_with_binding_kinds(
    env: &mut TypeEnv<'_>,
    seed: &BTreeMap<String, BindingKind>,
) {
    for (name, kind) in seed {
        env.bind(name.clone(), type_from_binding_kind(*kind));
    }
}

fn type_from_binding_kind(kind: BindingKind) -> Type {
    match kind {
        BindingKind::Node => Type::Node(NodeTypeInfo::from_labels(Vec::new())),
        BindingKind::Edge => Type::Edge(EdgeTypeInfo::from_label(None)),
        BindingKind::Path => Type::Path(PathTypeInfo::default()),
        BindingKind::Value | BindingKind::Unknown => Type::Unknown,
    }
}

#[cfg(test)]
mod parameter_inference_tests {
    use super::*;
    use crate::ast::{Keyword, ValueType};

    struct UserSchema;

    impl PropertySchema for UserSchema {
        fn node_property_types(&self, labels: &[String]) -> Vec<(String, ValueType, bool)> {
            if labels.iter().any(|label| label == "User") {
                vec![(
                    "age".into(),
                    ValueType::Int32 {
                        keyword: Keyword::new("INT32"),
                    },
                    true,
                )]
            } else if labels.iter().any(|label| label == "Genre") {
                vec![(
                    "name".into(),
                    ValueType::String {
                        min_length: None,
                        max_length: None,
                    },
                    true,
                )]
            } else if labels.iter().any(|label| label == "Film") {
                vec![(
                    "synopsis".into(),
                    ValueType::String {
                        min_length: None,
                        max_length: None,
                    },
                    false,
                )]
            } else {
                vec![]
            }
        }

        fn edge_property_types(&self, label: &str) -> Vec<(String, ValueType, bool)> {
            if label == "RATED" {
                vec![(
                    "score".into(),
                    ValueType::Float64 {
                        keyword: Keyword::new("FLOAT64"),
                    },
                    true,
                )]
            } else {
                vec![]
            }
        }
    }

    #[test]
    fn infers_parameter_type_from_typed_node_property() {
        let program = crate::parser::parse("MATCH (u:User) WHERE u.age = $age RETURN u.age")
            .expect("query should parse");
        let inferred = infer_parameter_types_with_schema(&program, &UserSchema);
        assert_eq!(
            inferred.get("age"),
            Some(&Type::NonNull(Box::new(Type::Scalar(ValueType::Int32 {
                keyword: Keyword::new("INT32"),
            }))))
        );
    }

    #[test]
    fn infers_parameter_type_from_inline_node_property() {
        // The pattern's inline property map binds the parameter exactly like a WHERE equality.
        let program = crate::parser::parse("MATCH (g:Genre {name: $genre}) RETURN g.name")
            .expect("query should parse");
        let inferred = infer_parameter_types_with_schema(&program, &UserSchema);
        assert_eq!(
            inferred.get("genre"),
            Some(&Type::NonNull(Box::new(Type::Scalar(ValueType::String {
                min_length: None,
                max_length: None,
            }))))
        );
    }

    #[test]
    fn inline_node_property_parameter_is_nullable_when_the_property_is() {
        let program = crate::parser::parse("MATCH (f:Film {synopsis: $topic}) RETURN f.synopsis")
            .expect("query should parse");
        let inferred = infer_parameter_types_with_schema(&program, &UserSchema);
        assert_eq!(
            inferred.get("topic"),
            Some(&Type::Scalar(ValueType::String {
                min_length: None,
                max_length: None,
            }))
        );
    }

    #[test]
    fn infers_parameter_type_from_inline_edge_property() {
        let program =
            crate::parser::parse("MATCH (a:User)-[e:RATED {score: $score}]->(b:User) RETURN b.age")
                .expect("query should parse");
        let inferred = infer_parameter_types_with_schema(&program, &UserSchema);
        assert_eq!(
            inferred.get("score"),
            Some(&Type::NonNull(Box::new(Type::Scalar(ValueType::Float64 {
                keyword: Keyword::new("FLOAT64"),
            }))))
        );
    }

    #[test]
    fn inline_property_of_an_unknown_property_is_not_invented() {
        let program = crate::parser::parse("MATCH (g:Genre {unknown: $x}) RETURN g.name")
            .expect("query should parse");
        let inferred = infer_parameter_types_with_schema(&program, &UserSchema);
        assert!(!inferred.contains_key("x"));
    }
}
