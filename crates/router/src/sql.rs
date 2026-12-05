//! SQL text as the GQL program it means (ADR 0145).
//!
//! `leaph-sql` lowers SQL to GQL; the result enters the same authorization, validation,
//! planning and dispatch as GQL text does, so SQL adds no execution path of its own.

use candid::Principal;
use gleaph_graph_kernel::entry::GraphId;
use leaph_gql::ast::{
    GqlProgram, GraphTypeDefinition, ObjectName, SimpleQueryStatement, Statement,
};
use leaph_gql::token::Span;
use leaph_gql::type_check::{NoSchema, PropertySchema};
use leaph_sql::Lowered;
use leaph_sql::schema::{ColumnDefault, Mode, OnDelete, SchemaChange, Shape, Uniqueness};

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
    let program = match leaph_sql::lower(sql, schema).map_err(invalid)? {
        Lowered::Gql(statement) => leaph_sql::program(statement),
        Lowered::Schema(change) => return schema_program(&change, default),
        _ => {
            return Err(RouterError::InvalidArgument(
                "unsupported SQL statement".into(),
            ));
        }
    };
    if typed.is_some() && names_graph(&program) {
        return lower(sql, &open);
    }
    Ok(program)
}

fn lower(sql: &str, schema: &dyn PropertySchema) -> Result<GqlProgram, RouterError> {
    leaph_sql::to_program(sql, schema).map_err(invalid)
}

fn invalid(error: leaph_sql::SqlError) -> RouterError {
    RouterError::InvalidArgument(error.to_string())
}

/// SQL DDL as `ALTER GRAPH <default graph> …`, which changes the type that graph has of its own
/// through the GQL catalog path (ADR 0146). The table properties Gleaph keeps nowhere yet are
/// refused rather than dropped.
fn schema_program(change: &SchemaChange, graph_id: GraphId) -> Result<GqlProgram, RouterError> {
    refuse_unkept(change)?;
    let name = crate::facade::stable::graph_catalog::graph_name(graph_id)
        .ok_or_else(|| RouterError::NotFound(format!("graph {graph_id} has no name")))?;
    let definition =
        crate::facade::stable::graph_type_catalog::parsed_graph_type_definition_for_graph_id(
            graph_id,
        )?
        .unwrap_or(GraphTypeDefinition {
            span: Span::DUMMY,
            elements: Vec::new(),
        });
    let graph = ObjectName::qualified(name.split('.').map(str::to_owned).collect());
    change.to_program(graph, &definition).map_err(invalid)
}

/// Refuses what a table declares that no Gleaph catalog keeps yet: a primary key, `UNIQUE`, a
/// generated default, `STRICT` and `ON DELETE CASCADE`.
fn refuse_unkept(change: &SchemaChange) -> Result<(), RouterError> {
    let unkept = |what: &str| {
        Err(RouterError::InvalidArgument(format!(
            "{what} is not kept by Gleaph yet; declare the table without it"
        )))
    };
    let columns = match change {
        SchemaChange::CreateTable(table) => {
            if table.primary_key().is_some() {
                return unkept("PRIMARY KEY");
            }
            if table.mode() == Mode::Strict {
                return unkept("STRICT");
            }
            if let Shape::Edge(edge) = table.shape()
                && edge.on_delete() == OnDelete::Cascade
            {
                return unkept("ON DELETE CASCADE");
            }
            table.columns()
        }
        SchemaChange::AddColumn(add) => std::slice::from_ref(add.column()),
        SchemaChange::DropColumn(_) | SchemaChange::DropTable(_) => &[],
        _ => return unkept("this schema change"),
    };
    for column in columns {
        if column.uniqueness() == Uniqueness::Unique {
            return unkept("UNIQUE");
        }
        if matches!(column.default(), Some(ColumnDefault::Generated(_))) {
            return unkept("a generated default (serial, gen_random_uuid())");
        }
    }
    Ok(())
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

    /// Lowers `sql` and applies it as the catalog path of the GQL ingress does.
    fn ddl(sql: &str, caller: Principal) -> Result<(), RouterError> {
        let lowered = program(sql, caller)?;
        let flags = leaph_gql::program_modification::classify_program(&lowered);
        assert!(flags.has_catalog_modification, "{sql}");
        let body = lowered
            .transaction_activity
            .expect("tx")
            .body
            .expect("body");
        assert!(
            crate::facade::stable::graph_type_catalog::block_is_catalog_ddl_only(&body),
            "{sql}"
        );
        crate::facade::stable::graph_type_catalog::apply_catalog_statement_block(&body, sql)
    }

    fn person_columns() -> Vec<String> {
        let graph_id = crate::facade::stable::graph_catalog::lookup_graph_id("g").expect("graph");
        crate::facade::stable::graph_type_catalog::try_property_schema_for_graph_id(graph_id)
            .expect("schema")
            .expect("typed")
            .node_property_types(&["person".to_owned()])
            .into_iter()
            .map(|(name, _, _)| name)
            .collect()
    }

    #[test]
    fn sql_ddl_gives_an_open_graph_a_type_of_its_own_and_changes_it() {
        let caller = setup(None);
        ddl("CREATE TABLE person (name text NOT NULL)", caller).expect("create");
        ddl("CREATE TABLE IF NOT EXISTS person (other text)", caller).expect("no-op");
        ddl("ALTER TABLE person ADD COLUMN age int8", caller).expect("add");
        assert_eq!(person_columns(), ["name", "age"]);
        ddl("ALTER TABLE person DROP COLUMN name", caller).expect("drop");
        assert_eq!(person_columns(), ["age"]);
        // The declared table now reads as any typed label does.
        let lowered = first(program("SELECT * FROM person", caller).expect("lower"));
        assert!(matches!(lowered, Statement::Query(_)));
        ddl("DROP TABLE person", caller).expect("drop table");
        assert!(person_columns().is_empty());
    }

    #[test]
    fn sql_ddl_refuses_a_graph_bound_to_a_shared_type() {
        let caller = setup(Some(
            "CREATE GRAPH TYPE gt { NODE Person LABEL Person { name STRING } } NEXT CREATE GRAPH g TYPED gt",
        ));
        let err = ddl("ALTER TABLE person ADD COLUMN age int8", caller)
            .expect_err("a named type is changed with ALTER GRAPH TYPE");
        assert!(err.to_string().contains("ALTER GRAPH TYPE"), "{err}");
    }

    #[test]
    fn sql_ddl_refuses_what_gleaph_does_not_keep_yet() {
        let caller = setup(None);
        for sql in [
            "CREATE TABLE person (id2 int8 PRIMARY KEY)",
            "CREATE TABLE person (email text UNIQUE)",
            "CREATE TABLE person (n serial)",
            "CREATE TABLE person (name text) STRICT",
            "CREATE TABLE city (population int8 STORAGE INLINE)",
        ] {
            assert!(ddl(sql, caller).is_err(), "{sql}");
        }
    }
}
