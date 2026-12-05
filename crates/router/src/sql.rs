//! SQL text as the GQL program it means (ADR 0144).
//!
//! `leaph-sql` lowers SQL to GQL; the result enters the same authorization, validation,
//! planning and dispatch as GQL text does, so SQL adds no execution path of its own.

use candid::Principal;
use leaph_gql::ast::{GqlProgram, SimpleQueryStatement, Statement};
use leaph_gql::type_check::{NoSchema, PropertySchema};

use crate::facade::store::RouterStore;
use crate::state::RouterError;

/// The GQL program that `sql` means for `caller`.
///
/// `leaph-sql` reads a label's declared columns from the schema (`SELECT *`, `INSERT` without a
/// column list, unqualified names over joins), and the schema belongs to the graph the
/// statement runs on. SQL carries no session commands, so that is the caller's default graph
/// unless the statement names its own (`graph.label`); the statement is lowered against the
/// default graph's typed schema when it has one, and again against an open schema when it turns
/// out to name another graph, whose typed schema still validates and plans it downstream.
pub(crate) fn program(sql: &str, caller: Principal) -> Result<GqlProgram, RouterError> {
    let open = NoSchema;
    let store = RouterStore::new();
    let default = crate::graph_context::resolve_default_graph_id(&store, caller)?;
    let mut typed = None;
    let schema = crate::facade::stable::graph_type_catalog::property_schema_for_planning(
        default, &open, &mut typed,
    )?;
    let program = lower(sql, schema)?;
    if typed.is_some() && names_graph(&program) {
        return lower(sql, &open);
    }
    Ok(program)
}

fn lower(sql: &str, schema: &dyn PropertySchema) -> Result<GqlProgram, RouterError> {
    leaph_sql::to_program(sql, schema).map_err(|e| RouterError::InvalidArgument(e.to_string()))
}

/// Whether the lowered statement focuses on a graph of its own (`USE graph`).
fn names_graph(program: &GqlProgram) -> bool {
    program
        .transaction_activity
        .as_ref()
        .and_then(|activity| activity.body.as_ref())
        .is_some_and(|block| match &block.first {
            Statement::Query(query) => query
                .left
                .parts
                .iter()
                .any(|part| matches!(part, SimpleQueryStatement::Focused { .. })),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::store::tests::{register_test_graph, test_init_args};
    use leaph_gql::ast::{ResultStatement, ReturnBody, StatementBlock};
    use leaph_gql::parser;

    fn block(gql: &str) -> StatementBlock {
        parser::parse(gql)
            .expect("parse")
            .transaction_activity
            .expect("tx")
            .body
            .expect("body")
    }

    fn first(program: GqlProgram) -> Statement {
        program
            .transaction_activity
            .expect("tx")
            .body
            .expect("body")
            .first
    }

    fn setup(ddl: Option<&str>) -> Principal {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        if let Some(ddl) = ddl {
            crate::facade::stable::graph_type_catalog::apply_catalog_statement_block(
                &block(ddl),
                ddl,
            )
            .expect("apply ddl");
        }
        admin
    }

    #[test]
    fn typed_graph_expands_star_from_its_schema() {
        let caller = setup(Some(
            "CREATE GRAPH g { NODE Person LABEL Person { name STRING, age INT64 } }",
        ));
        let lowered = first(program(r#"SELECT * FROM "Person""#, caller).expect("lower"));
        let Statement::Query(query) = lowered else {
            panic!("a SELECT lowers to a query");
        };
        let Some(ResultStatement::Return(returned)) = query.left.result else {
            panic!("a SELECT returns");
        };
        let ReturnBody::Items { items, .. } = returned.body else {
            panic!("a SELECT returns items");
        };
        let mut aliases: Vec<_> = items.into_iter().filter_map(|item| item.alias).collect();
        aliases.sort();
        assert_eq!(aliases, ["age", "name"]);
    }

    #[test]
    fn open_graph_refuses_star_but_reads_named_columns() {
        let caller = setup(None);
        let err = program(r#"SELECT * FROM "Person""#, caller).expect_err("no declared columns");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
        program(r#"SELECT name FROM "Person" WHERE age > 3"#, caller).expect("lower");
    }

    #[test]
    fn named_graph_keeps_the_open_lowering() {
        let caller = setup(None);
        let lowered = program(r#"SELECT name FROM g."Person""#, caller).expect("lower");
        assert!(names_graph(&lowered));
    }

    #[test]
    fn writes_lower_to_data_modification() {
        let caller = setup(None);
        for sql in [
            r#"INSERT INTO "Person" (name) VALUES ('Ann')"#,
            r#"UPDATE "Person" SET name = 'Bo' WHERE name = 'Ann'"#,
            r#"DELETE FROM "Person" WHERE name = 'Bo'"#,
            r#"UPDATE "Person" SET name = $name WHERE id = $id"#,
        ] {
            let lowered = program(sql, caller).expect(sql);
            let flags = leaph_gql::program_modification::classify_program(&lowered);
            assert!(flags.requires_write_path(), "{sql}");
        }
    }
}
