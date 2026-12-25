//! SQL text as the GQL program it means (ADR 0145).
//!
//! `leaph-sql` lowers SQL to GQL; the result enters the same authorization, validation,
//! planning and dispatch as GQL text does, so SQL adds no execution path of its own.

use candid::Principal;
use gleaph_graph_kernel::entry::GraphId;
use leaph_gql::ast::{
    AlterGraphTypeStatement, AlteredType, ElementKind, GqlProgram, GraphTypeAlteration,
    GraphTypeDefinition, ObjectName, SimpleQueryStatement, Statement,
};
use leaph_gql::token::Span;
use leaph_gql::type_check::{GraphTypePropertySchema, NoSchema, PropertySchema};
use leaph_sql::Lowered;
use leaph_sql::schema::{ColumnDefault, Mode, OnDelete, SchemaChange, Shape, Uniqueness};

use crate::facade::store::{RouterStore, UniqueKey};
use crate::state::RouterError;

/// The GQL program that `sql` means for `caller`.
///
/// `leaph-sql` reads a label's declared columns from the schema (`SELECT *`, `INSERT` without a
/// column list, unqualified names over joins), and the schema belongs to the graph the
/// statement runs on. SQL carries no session commands, so that is the caller's default graph
/// unless the statement names its own (`graph.label`); the statement is lowered against the
/// default graph's typed schema when it has one, and again against an open schema when it turns
/// out to name another graph, whose typed schema still validates and plans it downstream.
///
/// DDL also gives the unique constraints it declares or retires ([`Keys`]).
pub(crate) fn program(sql: &str, caller: Principal) -> Result<(GqlProgram, Keys), RouterError> {
    let open = NoSchema;
    let store = RouterStore::new();
    let default = crate::graph_context::resolve_default_graph_id(&store, caller)?;
    let typed =
        crate::facade::stable::graph_type_catalog::try_property_schema_for_graph_id(default)?
            .map(|schema| with_primary_keys(schema, &store, default));
    let schema: &dyn PropertySchema = match &typed {
        Some(typed) => typed,
        None => &open,
    };
    let program = match leaph_sql::lower(sql, schema).map_err(invalid)? {
        Lowered::Gql { statement, .. } => leaph_sql::program(statement),
        Lowered::Schema(change) => return schema_program(&change, default),
        _ => {
            return Err(RouterError::InvalidArgument(
                "unsupported SQL statement".into(),
            ));
        }
    };
    if typed.is_some() && names_graph(&program) {
        return Ok((lower(sql, &open)?, Keys::default()));
    }
    Ok((program, Keys::default()))
}

/// `schema` with the primary key of each label that has one, the unique constraint
/// `<label>_pkey` that SQL `CREATE TABLE` declares (ADR 0030), so an edge row can name its
/// endpoints by it.
fn with_primary_keys(
    schema: GraphTypePropertySchema,
    store: &RouterStore,
    graph_id: GraphId,
) -> GraphTypePropertySchema {
    schema
        .node_labels()
        .into_iter()
        .fold(schema, |schema, label| {
            match primary_key(store, graph_id, &label) {
                Some(property) => schema.with_node_key(label, property),
                None => schema,
            }
        })
}

/// The property the active constraint `<label>_pkey` covers, if there is one.
fn primary_key(store: &RouterStore, graph_id: GraphId, label: &str) -> Option<String> {
    use crate::facade::stable::constraint_catalog::{
        ConstraintLifecycle, find_unique_constraint_any_lifecycle,
    };
    let id = crate::facade::stable::constraint_name_catalog::lookup_constraint_name_id(
        graph_id,
        &format!("{label}_pkey"),
    )?;
    let record = find_unique_constraint_any_lifecycle(graph_id, id)
        .filter(|record| record.state == ConstraintLifecycle::Active)?;
    store
        .reverse_property_name(graph_id, record.property_id)
        .ok()
}

fn lower(sql: &str, schema: &dyn PropertySchema) -> Result<GqlProgram, RouterError> {
    leaph_sql::to_program(sql, schema).map_err(invalid)
}

fn invalid(error: leaph_sql::SqlError) -> RouterError {
    RouterError::InvalidArgument(error.to_string())
}

/// SQL DDL as `ALTER GRAPH <default graph> …`, which changes the type that graph has of its own
/// through the GQL catalog path (ADR 0146), and the unique constraints it keeps for the primary
/// key and `UNIQUE` columns (ADR 0030). The table properties Gleaph keeps nowhere yet are refused
/// rather than dropped.
fn schema_program(
    change: &SchemaChange,
    graph_id: GraphId,
) -> Result<(GqlProgram, Keys), RouterError> {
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
    let alterations = change.alterations(&definition).map_err(invalid)?;
    let keys = Keys::of(change, &alterations, graph_id)?;
    let graph = ObjectName::qualified(name.split('.').map(str::to_owned).collect());
    let program = leaph_sql::program(Statement::AlterGraphType(AlterGraphTypeStatement {
        span: Span::DUMMY,
        target: AlteredType::OfGraph(graph),
        alterations,
    }));
    Ok((program, keys))
}

/// The unique constraints (ADR 0030) a SQL schema change declares and retires: a primary key or
/// `UNIQUE` column declares one, named as PostgreSQL names it (`<table>_pkey`,
/// `<table>_<column>_key`); dropping the column or its table retires every one on it.
///
/// Declaring needs the label to be new (declare-on-empty), so [`Keys::admit`] runs before the
/// graph type changes and [`Keys::settle`] after.
#[derive(Debug, Default)]
pub(crate) struct Keys {
    graph_id: Option<GraphId>,
    /// The label the declared constraints are on; one statement declares on one table.
    label: String,
    declared: Vec<Key>,
    retired: Vec<Retired>,
}

/// One unique constraint to declare on [`Keys::label`].
#[derive(Debug)]
struct Key {
    name: String,
    property: String,
}

/// What a dropped table or column retires.
#[derive(Debug)]
enum Retired {
    /// Every constraint on the label.
    Label(String),
    /// The constraints on one property of the label.
    Property { label: String, property: String },
}

impl Keys {
    fn of(
        change: &SchemaChange,
        alterations: &[GraphTypeAlteration],
        graph_id: GraphId,
    ) -> Result<Self, RouterError> {
        let mut keys = Self {
            graph_id: Some(graph_id),
            ..Self::default()
        };
        match change {
            // `IF NOT EXISTS` of a declared table changes nothing, so it declares nothing.
            SchemaChange::CreateTable(table) if !alterations.is_empty() => {
                let unique = table
                    .columns()
                    .iter()
                    .filter(|column| column.uniqueness() == Uniqueness::Unique);
                for column in unique {
                    if matches!(table.shape(), Shape::Edge(_)) {
                        return Err(unique_on_edge());
                    }
                    let name = if table.primary_key() == Some(column.name()) {
                        format!("{}_pkey", table.name())
                    } else {
                        format!("{}_{}_key", table.name(), column.name())
                    };
                    keys.label = table.name().to_owned();
                    keys.declared.push(Key {
                        name,
                        property: column.name().to_owned(),
                    });
                }
            }
            SchemaChange::AddColumn(add) if add.column().uniqueness() == Uniqueness::Unique => {
                for alteration in alterations {
                    if let GraphTypeAlteration::AddProperty { element, property } = alteration {
                        if element.kind == ElementKind::Edge {
                            return Err(unique_on_edge());
                        }
                        keys.label = element.name.clone();
                        keys.declared.push(Key {
                            name: format!("{}_{}_key", element.name, property.name),
                            property: property.name.clone(),
                        });
                    }
                }
            }
            _ => {}
        }
        for alteration in alterations {
            match alteration {
                GraphTypeAlteration::DropElement(element) if element.kind == ElementKind::Node => {
                    keys.retired.push(Retired::Label(element.name.clone()));
                }
                GraphTypeAlteration::DropProperty { element, property }
                    if element.kind == ElementKind::Node =>
                {
                    keys.retired.push(Retired::Property {
                        label: element.name.clone(),
                        property: property.clone(),
                    });
                }
                _ => {}
            }
        }
        Ok(keys)
    }

    /// The constraints to declare, as the store takes them.
    fn unique_keys(&self) -> Vec<UniqueKey<'_>> {
        self.declared
            .iter()
            .map(|key| UniqueKey {
                name: &key.name,
                property: &key.property,
            })
            .collect()
    }

    /// Refuses, before anything changes, a constraint that cannot be declared: its name is taken
    /// or its label is not new. Gleaph proves a label empty by its never having been named in
    /// data or another constraint (ADR 0030 declare-on-empty), so the keys of a table go in its
    /// `CREATE TABLE`.
    pub(crate) fn admit(&self) -> Result<(), RouterError> {
        let Some(graph_id) = self.graph_id.filter(|_| !self.declared.is_empty()) else {
            return Ok(());
        };
        RouterStore::new()
            .admit_unique_constraints(graph_id, &self.label, &self.unique_keys())
            .map_err(|error| match error {
                RouterError::Conflict(reason) => RouterError::Conflict(format!(
                    "{reason}; a primary key or UNIQUE column is declared in the CREATE TABLE of \
                     a table that has never held a row"
                )),
                other => other,
            })
    }

    /// Declares and retires the constraints once the graph type has changed, in the same
    /// message as [`Keys::admit`].
    pub(crate) fn settle(&self) -> Result<(), RouterError> {
        let Some(graph_id) = self.graph_id else {
            return Ok(());
        };
        let store = RouterStore::new();
        if !self.declared.is_empty() {
            store.commit_unique_constraints(graph_id, &self.label, &self.unique_keys())?;
        }
        let mut retired = 0;
        for retire in &self.retired {
            retired += match retire {
                Retired::Label(label) => {
                    store.begin_drop_unique_constraints_on(graph_id, label, None)?
                }
                Retired::Property { label, property } => {
                    store.begin_drop_unique_constraints_on(graph_id, label, Some(property))?
                }
            };
        }
        if retired > 0 {
            crate::recovery::arm_if_needed();
        }
        Ok(())
    }
}

fn unique_on_edge() -> RouterError {
    RouterError::InvalidArgument(
        "UNIQUE on an edge table is not kept by Gleaph; uniqueness is declared on vertex tables"
            .into(),
    )
}

/// Refuses what a table declares that no Gleaph catalog keeps yet: a generated default, `STRICT`
/// and `ON DELETE CASCADE`.
fn refuse_unkept(change: &SchemaChange) -> Result<(), RouterError> {
    let unkept = |what: &str| {
        Err(RouterError::InvalidArgument(format!(
            "{what} is not kept by Gleaph yet; declare the table without it"
        )))
    };
    let columns = match change {
        SchemaChange::CreateTable(table) => {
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
    use crate::facade::stable::constraint_catalog::ConstraintLifecycle;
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
        let lowered = first(
            program(r#"SELECT * FROM "Person""#, caller)
                .expect("lower")
                .0,
        );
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
        assert_eq!(aliases, ["age", "id", "name"]);
    }

    #[test]
    fn open_graph_refuses_star_but_reads_named_columns() {
        let caller = setup(None);
        let err = program(r#"SELECT * FROM "Person""#, caller).expect_err("no declared columns");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
        program(r#"SELECT name FROM "Person" WHERE age > 3"#, caller).expect("lower");
    }

    #[test]
    fn graph_table_search_lowers_to_gql_search() {
        let caller = setup(None);
        let (lowered, _) = program(
            "SELECT title, similarity FROM GRAPH_TABLE (MATCH (d:Document) \
             SEARCH d IN (VECTOR INDEX document_embedding FOR $query LIMIT 5) SCORE AS similarity \
             COLUMNS (d.title AS title, similarity)) ORDER BY similarity DESC",
            caller,
        )
        .expect("lower");
        let Statement::Query(query) = first(lowered) else {
            panic!("a SELECT lowers to a query");
        };
        assert!(
            query
                .left
                .parts
                .iter()
                .any(|part| matches!(part, SimpleQueryStatement::Search(_)))
        );
    }

    #[test]
    fn named_graph_keeps_the_open_lowering() {
        let caller = setup(None);
        let (lowered, _) = program(r#"SELECT name FROM g."Person""#, caller).expect("lower");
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
            let (lowered, _) = program(sql, caller).expect(sql);
            let flags = leaph_gql::program_modification::classify_program(&lowered);
            assert!(flags.requires_write_path(), "{sql}");
        }
    }

    /// Lowers `sql` and applies it as the catalog path of the GQL ingress does.
    fn ddl(sql: &str, caller: Principal) -> Result<(), RouterError> {
        let (lowered, keys) = program(sql, caller)?;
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
        keys.admit()?;
        crate::facade::stable::graph_type_catalog::apply_catalog_statement_block(&body, sql)?;
        keys.settle()
    }

    /// The lifecycle of the unique constraint `name` of graph `g`, if any.
    fn constraint(name: &str) -> Option<ConstraintLifecycle> {
        let graph_id = crate::facade::stable::graph_catalog::lookup_graph_id("g").expect("graph");
        let id = crate::facade::stable::constraint_name_catalog::lookup_constraint_name_id(
            graph_id, name,
        )?;
        crate::facade::stable::constraint_catalog::find_unique_constraint_any_lifecycle(
            graph_id, id,
        )
        .map(|record| record.state)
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
        let lowered = first(program("SELECT * FROM person", caller).expect("lower").0);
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
            "CREATE TABLE person (n serial)",
            "CREATE TABLE person (name text) STRICT",
            "CREATE TABLE city (name text STORAGE INLINE)",
        ] {
            assert!(ddl(sql, caller).is_err(), "{sql}");
        }
    }

    /// A fixed-width column declared `STORAGE INLINE` keeps its values in a vertex column.
    #[test]
    fn sql_storage_inline_declares_a_vertex_column() {
        let caller = setup(None);
        ddl("CREATE TABLE city (population int8 STORAGE INLINE)", caller).expect("create");
    }

    #[test]
    fn sql_keys_are_unique_constraints() {
        let caller = setup(None);
        ddl(
            "CREATE TABLE person (email text PRIMARY KEY, handle text UNIQUE, name text)",
            caller,
        )
        .expect("create");
        assert_eq!(constraint("person_pkey"), Some(ConstraintLifecycle::Active));
        assert_eq!(
            constraint("person_handle_key"),
            Some(ConstraintLifecycle::Active)
        );
        // The table's keys interned its label, so a later UNIQUE column cannot prove it empty.
        ddl("ALTER TABLE person ADD COLUMN phone text UNIQUE", caller).expect_err("not new");
        assert_eq!(constraint("person_phone_key"), None);
        // A table that already exists declares nothing again.
        ddl(
            "CREATE TABLE IF NOT EXISTS person (email text PRIMARY KEY)",
            caller,
        )
        .expect("no-op");
        // Dropping a column retires its constraint; dropping the table retires the rest.
        ddl("ALTER TABLE person DROP COLUMN handle", caller).expect("drop column");
        assert_eq!(
            constraint("person_handle_key"),
            Some(ConstraintLifecycle::Dropping)
        );
        assert_eq!(constraint("person_pkey"), Some(ConstraintLifecycle::Active));
        ddl("DROP TABLE person", caller).expect("drop table");
        assert_eq!(
            constraint("person_pkey"),
            Some(ConstraintLifecycle::Dropping)
        );
    }

    #[test]
    fn sql_keys_need_a_table_that_never_held_a_row() {
        let caller = setup(None);
        RouterStore::new()
            .admin_intern_vertex_label(caller, "g", "person")
            .expect("intern");
        let err = ddl("CREATE TABLE person (email text PRIMARY KEY)", caller)
            .expect_err("declare-on-empty");
        assert!(err.to_string().contains("CREATE TABLE of a table"), "{err}");
        // Refused before the graph type changed.
        assert!(person_columns_or_none().is_none());
        ddl("CREATE TABLE person (email text)", caller).expect("without the key");
        let err = ddl("ALTER TABLE person ADD COLUMN handle text UNIQUE", caller)
            .expect_err("declare-on-empty");
        assert!(err.to_string().contains("CREATE TABLE of a table"), "{err}");
        assert_eq!(person_columns(), ["email"]);
    }

    #[test]
    fn sql_unique_on_an_edge_table_is_refused() {
        let caller = setup(None);
        ddl("CREATE TABLE person (name text)", caller).expect("person");
        let err = ddl(
            "CREATE EDGE TABLE knows (FROM person TO person, since int8 UNIQUE)",
            caller,
        )
        .expect_err("edge uniqueness");
        assert!(err.to_string().contains("edge table"), "{err}");
    }

    fn person_columns_or_none() -> Option<Vec<String>> {
        let graph_id = crate::facade::stable::graph_catalog::lookup_graph_id("g").expect("graph");
        crate::facade::stable::graph_type_catalog::try_property_schema_for_graph_id(graph_id)
            .expect("schema")
            .map(|schema| {
                schema
                    .node_property_types(&["person".to_owned()])
                    .into_iter()
                    .map(|(name, _, _)| name)
                    .collect()
            })
    }
}
