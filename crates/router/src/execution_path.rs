//! GQL program kind vs IC call kind (query / update) validation.

use gleaph_graph_kernel::plan_exec::GqlExecutionMode;
use leaph_gql::program_modification::ProgramModificationFlags;

use crate::state::RouterError;

pub(crate) const REMEDY_WRITE_ON_QUERY: &str =
    "use gql_mutate (update call with a mutation request)";
const REMEDY_READ_ON_UPDATE: &str = "use gql_query (composite query call)";
const REMEDY_SQL_WRITE_ON_QUERY: &str = "use sql_mutate (update call with a mutation request)";
const REMEDY_SQL_READ_ON_UPDATE: &str = "use sql_query (composite query call)";
#[cfg(feature = "opencypher")]
const REMEDY_CYPHER_WRITE_ON_QUERY: &str =
    "use cypher_mutate (update call with a mutation request)";
#[cfg(feature = "opencypher")]
const REMEDY_CYPHER_READ_ON_UPDATE: &str = "use cypher_query (composite query call)";
const REMEDY_PREPARED_WRITE_ON_QUERY: &str =
    "use prepared_mutate (update call with a mutation request)";
const REMEDY_PREPARED_READ_ON_UPDATE: &str = "use prepared_query (composite query call)";

/// The language the text of an ad hoc call is written in. SQL and Cypher are read into the same
/// GQL program before anything else looks at it, so the languages differ only in how the text is
/// read and which entrypoints a mismatch error points back to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryLanguage {
    /// GQL text (`gql_query` / `gql_mutate`).
    Gql,
    /// SQL text (`sql_query` / `sql_mutate`), lowered by `leaph-sql`.
    Sql,
    /// openCypher text (`cypher_query` / `cypher_mutate`), read by `leaph_gql::parser::parse_cypher`.
    #[cfg(feature = "opencypher")]
    Cypher,
}

impl QueryLanguage {
    /// The remedies for a read sent to the update entrypoint and a write sent to the query one.
    fn remedies(self) -> (&'static str, &'static str) {
        match self {
            Self::Gql => (REMEDY_READ_ON_UPDATE, REMEDY_WRITE_ON_QUERY),
            Self::Sql => (REMEDY_SQL_READ_ON_UPDATE, REMEDY_SQL_WRITE_ON_QUERY),
            #[cfg(feature = "opencypher")]
            Self::Cypher => (REMEDY_CYPHER_READ_ON_UPDATE, REMEDY_CYPHER_WRITE_ON_QUERY),
        }
    }
}

/// Returns whether the program requires the update (write) canister path.
pub fn program_requires_write_path(flags: ProgramModificationFlags) -> bool {
    flags.requires_write_path()
}

/// Reject when `mode` and parsed program flags disagree.
pub fn check_execution_path(
    entrypoint: &str,
    mode: GqlExecutionMode,
    requires_write_path: bool,
    remedy_read_on_update: &'static str,
    remedy_write_on_query: &'static str,
) -> Result<(), RouterError> {
    let program_kind = if requires_write_path {
        "write"
    } else {
        "read-only"
    };
    match (mode, requires_write_path) {
        (GqlExecutionMode::Query, true) => Err(RouterError::ExecutionPathMismatch {
            entrypoint: entrypoint.to_string(),
            program_kind: program_kind.to_string(),
            call_kind: "query".to_string(),
            remedy: remedy_write_on_query.to_string(),
        }),
        (GqlExecutionMode::Update, false) => Err(RouterError::ExecutionPathMismatch {
            entrypoint: entrypoint.to_string(),
            program_kind: program_kind.to_string(),
            call_kind: "update".to_string(),
            remedy: remedy_read_on_update.to_string(),
        }),
        _ => Ok(()),
    }
}

pub fn check_adhoc_execution_path(
    entrypoint: &str,
    mode: GqlExecutionMode,
    flags: ProgramModificationFlags,
    language: QueryLanguage,
) -> Result<(), RouterError> {
    let (remedy_read_on_update, remedy_write_on_query) = language.remedies();
    check_execution_path(
        entrypoint,
        mode,
        program_requires_write_path(flags),
        remedy_read_on_update,
        remedy_write_on_query,
    )
}

pub fn check_prepared_execution_path(
    entrypoint: &str,
    mode: GqlExecutionMode,
    requires_write_path: bool,
) -> Result<(), RouterError> {
    check_execution_path(
        entrypoint,
        mode,
        requires_write_path,
        REMEDY_PREPARED_READ_ON_UPDATE,
        REMEDY_PREPARED_WRITE_ON_QUERY,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql::program_modification::ProgramModificationFlags;

    #[test]
    fn rejects_write_program_on_query_call() {
        let flags = ProgramModificationFlags {
            has_data_modification: true,
            ..Default::default()
        };
        let err = check_adhoc_execution_path(
            "gql_query",
            GqlExecutionMode::Query,
            flags,
            QueryLanguage::Gql,
        )
        .expect_err("write on query");
        assert!(matches!(
            err,
            RouterError::ExecutionPathMismatch {
                entrypoint,
                program_kind,
                call_kind,
                ..
            } if entrypoint == "gql_query"
                && program_kind == "write"
                && call_kind == "query"
        ));
    }

    #[test]
    fn rejects_read_program_on_update_call() {
        let err = check_adhoc_execution_path(
            "gql_mutate",
            GqlExecutionMode::Update,
            ProgramModificationFlags::default(),
            QueryLanguage::Gql,
        )
        .expect_err("read on update");
        assert!(matches!(
            err,
            RouterError::ExecutionPathMismatch { call_kind, .. } if call_kind == "update"
        ));
    }

    #[test]
    fn sql_mismatch_points_back_to_the_sql_entrypoints() {
        let flags = ProgramModificationFlags {
            has_data_modification: true,
            ..Default::default()
        };
        let err = check_adhoc_execution_path(
            "sql_query",
            GqlExecutionMode::Query,
            flags,
            QueryLanguage::Sql,
        )
        .expect_err("write on query");
        assert!(matches!(
            err,
            RouterError::ExecutionPathMismatch { remedy, .. } if remedy.contains("sql_mutate")
        ));
        let err = check_adhoc_execution_path(
            "sql_mutate",
            GqlExecutionMode::Update,
            ProgramModificationFlags::default(),
            QueryLanguage::Sql,
        )
        .expect_err("read on update");
        assert!(matches!(
            err,
            RouterError::ExecutionPathMismatch { remedy, .. } if remedy.contains("sql_query")
        ));
    }

    #[cfg(feature = "opencypher")]
    #[test]
    fn cypher_mismatch_points_back_to_the_cypher_entrypoints() {
        let flags = ProgramModificationFlags {
            has_data_modification: true,
            ..Default::default()
        };
        let err = check_adhoc_execution_path(
            "cypher_query",
            GqlExecutionMode::Query,
            flags,
            QueryLanguage::Cypher,
        )
        .expect_err("write on query");
        assert!(matches!(
            err,
            RouterError::ExecutionPathMismatch { remedy, .. } if remedy.contains("cypher_mutate")
        ));
        let err = check_adhoc_execution_path(
            "cypher_mutate",
            GqlExecutionMode::Update,
            ProgramModificationFlags::default(),
            QueryLanguage::Cypher,
        )
        .expect_err("read on update");
        assert!(matches!(
            err,
            RouterError::ExecutionPathMismatch { remedy, .. } if remedy.contains("cypher_query")
        ));
    }

    #[test]
    fn prepared_rejects_write_plan_on_query_call() {
        let err = check_prepared_execution_path("prepared_query", GqlExecutionMode::Query, true)
            .expect_err("write on query");
        assert!(matches!(
            err,
            RouterError::ExecutionPathMismatch {
                entrypoint,
                program_kind,
                call_kind,
                ..
            } if entrypoint == "prepared_query"
                && program_kind == "write"
                && call_kind == "query"
        ));
    }
}
