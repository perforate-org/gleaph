//! Gleaph prepared-query code generation.
//!
//! The generator consumes a versioned, graph-scoped manifest. The manifest is deliberately
//! independent from Router stable storage and planner internals; a future Router metadata
//! endpoint can use the same wire shape as local generation snapshots.

#![expect(
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::format_push_string,
    clippy::match_same_arms,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::unnecessary_wraps,
    clippy::wildcard_enum_match_arm,
    unreachable_pub,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![warn(missing_docs)]

mod cli;
mod common;
mod ir;
mod javascript;
mod motoko;
mod rust;
mod typescript;

pub use ir::{CodegenIr, OperationIr};
pub use javascript::generate_javascript;
pub use motoko::generate_motoko;
pub use rust::canister::generate_rust_canister;
pub use rust::client::generate_rust;
pub use rust::format::{RustFormatMode, format_rust};
pub use typescript::generate_typescript;

pub use cli::{CodegenArgs, CodegenError, run};

use std::collections::BTreeSet;

pub use gleaph_prepared_api::{
    Column, GraphIdentity, MANIFEST_VERSION, OperationKind, Parameter, PreparedManifest,
    PreparedOperation, RecordField, ResultSchema, SemanticType, SortKey,
};

/// Validation or profile error encountered while loading a manifest.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ManifestError {
    /// The manifest was not valid JSON.
    #[error("manifest JSON is invalid: {0}")]
    Json(String),
    /// The manifest version is not supported by this crate.
    #[error("unsupported manifest version {0}; expected {MANIFEST_VERSION}")]
    UnsupportedVersion(u32),
    /// The graph identifier is empty or whitespace-only.
    #[error("graph id must not be empty")]
    EmptyGraphId,
    /// The manifest does not contain any operations.
    #[error("manifest must contain at least one operation")]
    EmptyOperations,
    /// An operation name is empty or whitespace-only.
    #[error("operation name must not be empty")]
    EmptyOperationName,
    /// Two operations use the same wire name.
    #[error("duplicate operation name {0:?}")]
    DuplicateOperation(String),
    /// Two operation names map to the same generated TypeScript identifier.
    #[error("operation names {first:?} and {second:?} produce the same TypeScript identifier")]
    DuplicateGeneratedIdentifier {
        /// First operation name that produced the generated identifier.
        first: String,
        /// Later operation name that produced the same generated identifier.
        second: String,
    },
    /// A parameter name is empty or whitespace-only.
    #[error("parameter name must not be empty in operation {0:?}")]
    EmptyParameterName(String),
    /// Two parameters in one operation use the same name.
    #[error("duplicate parameter {parameter:?} in operation {operation:?}")]
    DuplicateParameter {
        /// Operation containing the duplicate parameter.
        operation: String,
        /// Duplicate parameter name.
        parameter: String,
    },
    /// A result column name is empty or whitespace-only.
    #[error("column name must not be empty in operation {0:?}")]
    EmptyColumnName(String),
    /// Two result columns in one operation use the same name.
    #[error("duplicate result column {column:?} in operation {operation:?}")]
    DuplicateColumn {
        /// Operation containing the duplicate result column.
        operation: String,
        /// Duplicate result column name.
        column: String,
    },
    /// A sort key is empty or whitespace-only.
    #[error("sort key must not be empty in operation {0:?}")]
    EmptySortKey(String),
    /// Two sort keys in one operation use the same key.
    #[error("duplicate sort key {key:?} in operation {operation:?}")]
    DuplicateSortKey {
        /// Operation containing the duplicate sort key.
        operation: String,
        /// Duplicate sort-key identifier.
        key: String,
    },
    /// A record field name is empty or whitespace-only.
    #[error("record field name must not be empty in {0:?}")]
    EmptyRecordFieldName(String),
    /// Two fields in one record use the same name.
    #[error("duplicate record field {field:?} in {path:?}")]
    DuplicateRecordField {
        /// Path to the containing record.
        path: String,
        /// Duplicate field name.
        field: String,
    },
    /// Idempotency metadata was declared for a query operation.
    #[error("idempotency is only supported for update operation {0:?}")]
    IdempotencyOnQuery(String),
    /// The selected runtime profile does not implement a requested feature.
    #[error("selected runtime profile does not yet support {feature} for operation {operation:?}")]
    UnsupportedRuntimeFeature {
        /// Operation requesting the unsupported feature.
        operation: String,
        /// Name of the unsupported feature.
        feature: &'static str,
    },
}

/// Parse and validate a local manifest snapshot.
///
/// # Errors
///
/// Returns [`ManifestError::Json`] when `input` is not a valid manifest document, and any error
/// from [`validate_manifest`].
pub fn parse_manifest(input: &str) -> Result<PreparedManifest, ManifestError> {
    let manifest: PreparedManifest =
        serde_json::from_str(input).map_err(|e| ManifestError::Json(e.to_string()))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Validate the manifest before it reaches a renderer.
///
/// # Errors
///
/// Returns the first [`ManifestError`] found: an unsupported manifest version, an empty graph id
/// or operation list, an empty or duplicate operation name, a generated-name collision, or an
/// invalid parameter, column, sort or runtime-metadata declaration.
pub fn validate_manifest(manifest: &PreparedManifest) -> Result<(), ManifestError> {
    if manifest.manifest_version != MANIFEST_VERSION {
        return Err(ManifestError::UnsupportedVersion(manifest.manifest_version));
    }
    if manifest.graph.id.trim().is_empty() {
        return Err(ManifestError::EmptyGraphId);
    }
    if manifest.operations.is_empty() {
        return Err(ManifestError::EmptyOperations);
    }

    let mut operation_names = BTreeSet::new();
    let mut generated_names: Vec<(String, String)> = Vec::new();
    for operation in &manifest.operations {
        if operation.name.trim().is_empty() {
            return Err(ManifestError::EmptyOperationName);
        }
        if !operation_names.insert(&operation.name) {
            return Err(ManifestError::DuplicateOperation(operation.name.clone()));
        }
        let generated_name = common::pascal_case(&operation.name);
        if let Some(first) = generated_names
            .iter()
            .find(|(name, _)| *name == generated_name)
        {
            return Err(ManifestError::DuplicateGeneratedIdentifier {
                first: first.1.clone(),
                second: operation.name.clone(),
            });
        }
        generated_names.push((generated_name, operation.name.clone()));
        if operation.supports_idempotency && operation.kind != OperationKind::Update {
            return Err(ManifestError::IdempotencyOnQuery(operation.name.clone()));
        }

        let mut parameter_names = BTreeSet::new();
        for parameter in &operation.parameters {
            if parameter.name.trim().is_empty() {
                return Err(ManifestError::EmptyParameterName(operation.name.clone()));
            }
            if !parameter_names.insert(&parameter.name) {
                return Err(ManifestError::DuplicateParameter {
                    operation: operation.name.clone(),
                    parameter: parameter.name.clone(),
                });
            }
        }

        let mut column_names = BTreeSet::new();
        for column in &operation.result.columns {
            if column.name.trim().is_empty() {
                return Err(ManifestError::EmptyColumnName(operation.name.clone()));
            }
            if !column_names.insert(&column.name) {
                return Err(ManifestError::DuplicateColumn {
                    operation: operation.name.clone(),
                    column: column.name.clone(),
                });
            }
        }

        for parameter in &operation.parameters {
            validate_semantic_type(
                &parameter.semantic_type,
                &format!(
                    "operation {:?} parameter {:?}",
                    operation.name, parameter.name
                ),
            )?;
        }
        for column in &operation.result.columns {
            validate_semantic_type(
                &column.semantic_type,
                &format!("operation {:?} column {:?}", operation.name, column.name),
            )?;
        }

        let mut sort_keys = BTreeSet::new();
        for sort in &operation.allowed_sorts {
            if sort.key.trim().is_empty() {
                return Err(ManifestError::EmptySortKey(operation.name.clone()));
            }
            if !sort_keys.insert(&sort.key) {
                return Err(ManifestError::DuplicateSortKey {
                    operation: operation.name.clone(),
                    key: sort.key.clone(),
                });
            }
        }
    }
    Ok(())
}

fn validate_semantic_type(semantic_type: &SemanticType, path: &str) -> Result<(), ManifestError> {
    match semantic_type {
        SemanticType::List { element } => validate_semantic_type(element, path),
        SemanticType::Record { fields } => {
            let mut names = BTreeSet::new();
            for field in fields {
                if field.name.trim().is_empty() {
                    return Err(ManifestError::EmptyRecordFieldName(path.to_owned()));
                }
                if !names.insert(&field.name) {
                    return Err(ManifestError::DuplicateRecordField {
                        path: path.to_owned(),
                        field: field.name.clone(),
                    });
                }
                validate_semantic_type(
                    &field.semantic_type,
                    &format!("{path} record field {:?}", field.name),
                )?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> PreparedManifest {
        PreparedManifest {
            manifest_version: MANIFEST_VERSION,
            graph: GraphIdentity {
                id: "default".into(),
                name: None,
            },
            operations: vec![PreparedOperation {
                name: "find-users".into(),
                description: Some("Find users by their search term.".into()),
                kind: OperationKind::Query,
                parameters: vec![Parameter {
                    name: "term".into(),
                    description: Some("Text to search for.".into()),
                    required: true,
                    nullable: false,
                    semantic_type: SemanticType::Text,
                    resolver: None,
                }],
                result: ResultSchema {
                    columns: vec![Column {
                        name: "user_name".into(),
                        semantic_type: SemanticType::Text,
                        nullable: false,
                    }],
                },
                supports_consistency: false,
                supports_idempotency: false,
                allowed_sorts: vec![],
                text_fusion: None,
            }],
        }
    }

    fn compact(source: &str) -> String {
        source.split_whitespace().collect()
    }

    fn contains_compact(source: &str, expected: &str) -> bool {
        compact(source).contains(&compact(expected))
    }

    #[test]
    fn parses_and_validates_manifest() {
        let input = serde_json::to_string(&manifest()).unwrap();
        assert_eq!(parse_manifest(&input).unwrap(), manifest());
    }

    #[test]
    fn exact_manifest_schema_uses_version_one() {
        assert_eq!(MANIFEST_VERSION, 1);

        let mut value = manifest();
        value.manifest_version = 2;
        assert_eq!(
            validate_manifest(&value),
            Err(ManifestError::UnsupportedVersion(2))
        );
    }

    #[test]
    fn rejects_duplicate_operation_names() {
        let mut value = manifest();
        value.operations.push(value.operations[0].clone());
        assert_eq!(
            validate_manifest(&value),
            Err(ManifestError::DuplicateOperation("find-users".into()))
        );
    }

    #[test]
    fn generates_typed_adapter_using_sdk_runtime() {
        let output = generate_typescript(&manifest()).unwrap();
        assert!(output.contains("export interface FindUsersParams"));
        assert!(output.contains("this.preparedQuery(\"find-users\""));
        assert!(output.contains(
            "decodeRows(response.rows, FIND_USERS_COLUMNS) as unknown as FindUsersRow[]"
        ));
        assert!(output.contains("const FIND_USERS_COLUMNS: PreparedManifestColumn[] = ["));
        assert!(output.contains("export class PreparedGleaphClient extends GleaphClientWrapper"));
        assert!(output.contains(
            "export function withPreparedQueries(client: GleaphClient): PreparedGleaphClient"
        ));
        assert!(output.contains(
            "export async function createPreparedGleaphClient(options: GleaphTransportOptions): Promise<PreparedGleaphClient>"
        ));
        assert!(output.contains(
            "export function createPreparedGleaphClientFromTransport(transport: GleaphTransport): PreparedGleaphClient"
        ));
        assert!(!output.contains("PreparedSortSpec"));
        assert!(!output.contains("ApiPathElement"));
        assert!(!output.contains("ic-agent"));
    }

    #[test]
    fn generates_runtime_javascript_without_type_syntax() {
        let output = generate_javascript(&manifest()).unwrap();
        assert!(output.contains("export function withPreparedQueries(client)"));
        assert!(output.contains("this.preparedQuery(\"find-users\""));
        assert!(output.contains("export class PreparedGleaphClient extends GleaphClientWrapper"));
        assert!(output.contains("export async function createPreparedGleaphClient(options)"));
        assert!(
            output.contains("export function createPreparedGleaphClientFromTransport(transport)")
        );
        assert!(!output.contains("interface FindUsersParams"));
        assert!(!output.contains(" as const"));
    }

    #[test]
    fn typescript_imports_follow_manifest_usage() {
        let mut value = manifest();
        let plain = generate_typescript(&value).unwrap();
        assert!(!plain.contains("PreparedSortSpec"));
        assert!(!plain.contains("ApiPathElement"));

        value.operations[0].allowed_sorts.push(SortKey {
            key: "user_name".into(),
            label: None,
        });
        value.operations[0].parameters[0].semantic_type = SemanticType::List {
            element: Box::new(SemanticType::Path),
        };
        let used = generate_typescript(&value).unwrap();
        assert!(used.contains("PreparedSortSpec"));
        assert!(used.contains("ApiPathElement"));
    }

    #[test]
    fn generates_rust_client_uses_prepared_ext_boundary() {
        let mut value = manifest();
        value.operations[0].parameters.clear();
        value.operations[0].allowed_sorts.push(SortKey {
            key: "user_name".into(),
            label: None,
        });
        let output = generate_rust(&value).unwrap();
        assert!(output.contains("pub struct FindUsersParams"));
        assert!(output.contains("pub struct FindUsersRow"));
        assert!(output.contains("pub trait PreparedExt"));
        assert!(output.contains("impl PreparedExt for gleaph_sdk::GleaphClient<Prepared>"));
        assert!(output.contains(".prepared_query(\"find-users\""));
        assert!(!output.contains("PreparedExecutor"));
        assert!(!output.contains("PreparedQueries"));
        assert!(!output.contains("ic-agent"));
    }

    #[test]
    fn generates_rust_canister_profile_with_prepared_operations() {
        let mut value = manifest();
        value.operations[0].result.columns[0].semantic_type = SemanticType::Record {
            fields: vec![RecordField {
                name: "display".into(),
                semantic_type: SemanticType::Text,
                nullable: false,
            }],
        };
        let output = generate_rust_canister(&value).unwrap();
        assert!(output.contains("pub trait PreparedExt"));
        assert!(output.contains("pub struct Prepared;"));
        assert!(output.contains("impl PreparedExt for gleaph_cdk::GleaphClient<Prepared>"));
        assert!(output.contains("use gleaph_cdk::GqlParams"));
        assert!(
            output.contains(
                "pub fn into_gql_params(self) -> Result<GqlParams, gleaph_cdk::CallError>"
            )
        );
        assert!(output.contains("fn find_users("));
        assert!(output.contains(
            "impl Future<Output = Result<PreparedResponse<FindUsersRow>, gleaph_cdk::CallError>> + Send;"
        ));
        assert!(output.contains(".prepared_query(\"find-users\""));
        assert!(!output.contains("use serde::"));
        assert!(output.contains("gleaph_cdk::serde_json::Value"));
        assert!(!output.contains("use serde_json"));
        assert!(!output.contains("ic-agent"));
    }

    #[test]
    fn generates_update_operations_wrap_prepared_mutate() {
        let mut value = manifest();
        value.operations[0].kind = OperationKind::Update;
        let output = generate_rust_canister(&value).unwrap();
        assert!(!output.contains("client_mutation_key"));
        assert!(output.contains(".prepared_mutate(\"find-users\", params, request)"));
        assert!(
            output.contains(
                "params: FindUsersParams,\n        request: gleaph_cdk::MutationRequest,"
            )
        );
    }

    #[test]
    fn generates_motoko_canister_facade_with_typed_operation_boundary() {
        let output = generate_motoko(&manifest()).unwrap();
        assert!(output.contains("public type FindUsersParams ="));
        assert!(output.contains("term : Text;"));
        assert!(output.contains("public type FindUsersExecutor ="));
        assert!(output.contains("executeQuery : (Text, FindUsersParams)"));
        assert!(output.contains("public class FindUsersQueries"));
        assert!(output.contains("/// Find users by their search term."));
        assert!(output.contains("/// Text to search for."));
        assert!(!output.contains("import Principal \"mo:core/Principal\";"));

        let mut principal_manifest = manifest();
        principal_manifest.operations[0].parameters[0].semantic_type = SemanticType::Principal;
        let principal_output = generate_motoko(&principal_manifest).unwrap();
        assert!(principal_output.contains("import Principal \"mo:core/Principal\";"));
    }

    #[test]
    fn generates_serde_row_decoding_in_canister_profile() {
        let output = generate_rust_canister(&manifest()).unwrap();
        assert!(output.contains("decode_serde_rows::<FindUsersRow>"));
        assert!(output.contains(
            "rows: result\n                .decode_serde_rows::<FindUsersRow>()?\n                .unwrap_or_default(),"
        ));
    }

    #[test]
    fn generates_record_columns_as_open_json_maps() {
        let mut value = manifest();
        value.operations[0].result.columns[0].semantic_type = SemanticType::Record {
            fields: vec![RecordField {
                name: "display".into(),
                semantic_type: SemanticType::Text,
                nullable: false,
            }],
        };

        let output = generate_rust_canister(&value).unwrap();
        assert!(output.contains(
            "pub user_name: std::collections::BTreeMap<String, gleaph_cdk::serde_json::Value>"
        ));
        assert!(output.contains("gleaph_cdk::serde_json::Value"));
    }

    #[test]
    fn generates_cdk_float_types_for_rust_canister_profile() {
        let mut value = manifest();
        value.operations[0].parameters = vec![
            Parameter {
                name: "quad".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Float128,
                resolver: None,
            },
            Parameter {
                name: "oct".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Float256,
                resolver: None,
            },
            Parameter {
                name: "signed".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Int256,
                resolver: None,
            },
            Parameter {
                name: "unsigned".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Uint256,
                resolver: None,
            },
            Parameter {
                name: "price".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Decimal,
                resolver: None,
            },
        ];
        value.operations[0].result.columns = vec![
            Column {
                name: "quad".into(),
                semantic_type: SemanticType::Float128,
                nullable: false,
            },
            Column {
                name: "oct".into(),
                semantic_type: SemanticType::Float256,
                nullable: true,
            },
        ];
        let output = generate_rust_canister(&value).unwrap();
        assert!(output.contains("pub quad: f128"));
        assert!(output.contains("pub oct: gleaph_cdk::GqlFloat256"));
        assert!(output.contains("pub signed: gleaph_cdk::GqlInt256"));
        assert!(output.contains("pub unsigned: gleaph_cdk::GqlUint256"));
        assert!(output.contains("pub price: gleaph_cdk::GqlDecimal"));
        assert!(output.contains("pub quad: gleaph_cdk::Float128"));
        assert!(output.contains("pub oct: Option<gleaph_cdk::Float256>"));
        assert!(output.contains("GqlValue::Float128(self.quad)"));
        assert!(output.contains("GqlValue::Float256(self.oct)"));
        assert!(output.contains("GqlValue::from(self.signed)"));
        assert!(output.contains("GqlValue::from(self.unsigned)"));
        assert!(output.contains("GqlValue::from(self.price)"));
        assert!(output.contains("#[serde(crate = \"gleaph_cdk::serde\")]"));
        assert!(output.contains("#[candid_path(\"gleaph_cdk::candid\")]"));
        assert!(output.contains("use gleaph_cdk::candid::CandidType"));
        assert!(
            output.contains(
                "pub fn into_gql_params(self) -> Result<GqlParams, gleaph_cdk::CallError>"
            )
        );
    }

    #[test]
    fn generates_record_params_as_shared_gql_records() {
        let mut value = manifest();
        value.operations[0].parameters[0].semantic_type = SemanticType::Record {
            fields: vec![RecordField {
                name: "term".into(),
                semantic_type: SemanticType::Text,
                nullable: false,
            }],
        };
        let output = generate_rust_canister(&value).unwrap();
        assert!(output.contains("pub term: gleaph_cdk::GqlRecord"));
        assert!(output.contains("GqlValue::Record(self.term)"));
        assert!(contains_compact(
            &output,
            "self.prepared_query(\"find-users\"",
        ));
    }

    #[test]
    fn generates_principal_and_path_gql_param_conversions() {
        let mut value = manifest();
        value.operations[0].parameters = vec![
            Parameter {
                name: "owner".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Principal,
                resolver: None,
            },
            Parameter {
                name: "route".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Path,
                resolver: None,
            },
        ];
        let output = generate_rust_canister(&value).unwrap();
        assert!(output.contains("pub owner: gleaph_cdk::candid::Principal"));
        assert!(
            output
                .contains("GqlValue::Extension(Box::new(gleaph_cdk::PrincipalValue(self.owner)))")
        );
        assert!(output.contains(
            "GqlValue::Path(self.route.into_iter().map(gleaph_cdk::PathElement::into_gql).collect())"
        ));
        assert!(output.contains("pub route: Vec<gleaph_cdk::PathElement>"));
    }

    #[test]
    fn generates_temporal_and_list_gql_param_conversions() {
        let mut value = manifest();
        value.operations[0].parameters = vec![
            Parameter {
                name: "created_at".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::DateTime,
                resolver: None,
            },
            Parameter {
                name: "local_created_at".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::LocalDateTime,
                resolver: None,
            },
            Parameter {
                name: "window".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::ZonedDateTime,
                resolver: None,
            },
            Parameter {
                name: "duration".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Duration,
                resolver: None,
            },
            Parameter {
                name: "ids".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::List {
                    element: Box::new(SemanticType::Int32),
                },
                resolver: None,
            },
        ];
        let output = generate_rust_canister(&value).unwrap();
        assert!(output.contains("GqlValue::from(self.created_at)"));
        assert!(output.contains("GqlValue::from(self.local_created_at)"));
        assert!(output.contains("GqlValue::from(self.window)"));
        assert!(output.contains("GqlValue::from(self.duration)"));
        assert!(output.contains("pub created_at: gleaph_cdk::GqlDateTime"));
        assert!(output.contains("pub local_created_at: gleaph_cdk::GqlLocalDateTime"));
        assert!(output.contains("pub window: gleaph_cdk::GqlZonedDateTime"));
        assert!(output.contains("pub duration: gleaph_cdk::GqlDuration"));
        assert!(contains_compact(
            &output,
            "GqlValue::List(self.ids.into_iter().map(|value| GqlValue::Int32(value))",
        ));
    }

    #[test]
    fn generates_temporal_and_constructed_row_fields() {
        let mut value = manifest();
        value.operations[0].result.columns = vec![
            Column {
                name: "created_at".into(),
                semantic_type: SemanticType::DateTime,
                nullable: false,
            },
            Column {
                name: "owner".into(),
                semantic_type: SemanticType::Principal,
                nullable: false,
            },
            Column {
                name: "route".into(),
                semantic_type: SemanticType::Path,
                nullable: false,
            },
            Column {
                name: "ids".into(),
                semantic_type: SemanticType::List {
                    element: Box::new(SemanticType::Int32),
                },
                nullable: false,
            },
            Column {
                name: "deleted_at".into(),
                semantic_type: SemanticType::Null,
                nullable: false,
            },
        ];
        let output = generate_rust_canister(&value).unwrap();
        assert!(output.contains("pub created_at: gleaph_cdk::GqlDateTime"));
        assert!(output.contains("pub owner: gleaph_cdk::candid::Principal"));
        assert!(output.contains("pub route: Vec<gleaph_cdk::PathElement>"));
        assert!(output.contains("pub ids: Vec<i32>"));
        assert!(output.contains("pub deleted_at: ()"));
    }

    #[test]
    fn normalizes_operation_names_once_for_all_profiles() {
        let ir = ir::normalize_manifest(&manifest()).unwrap();
        let operation = &ir.operations[0];
        assert_eq!(operation.wire_name, "find-users");
        assert_eq!(operation.type_name, "FindUsers");
        assert_eq!(operation.params_type_name, "FindUsersParams");
        assert_eq!(operation.row_type_name, "FindUsersRow");
    }

    #[test]
    fn preserves_exact_scalar_variants_in_all_profiles() {
        let mut value = manifest();
        value.operations[0].parameters = vec![
            Parameter {
                name: "small".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Int8,
                resolver: None,
            },
            Parameter {
                name: "wide_float".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Float128,
                resolver: None,
            },
        ];
        value.operations[0].result.columns[0].semantic_type = SemanticType::Uint32;

        let typescript = generate_typescript(&value).unwrap();
        assert!(typescript.contains("small: number"));
        assert!(typescript.contains("wide_float: GqlFloat128"));
        assert!(typescript.contains("user_name: number"));

        let javascript = generate_javascript(&value).unwrap();
        assert!(javascript.contains("toApiValue(params[\"small\"], \"Int8\")"));
        assert!(javascript.contains("toApiValue(params[\"wide_float\"], \"Float128\")"));

        let rust = generate_rust(&value).unwrap();
        assert!(rust.contains("pub small: i8"));
        assert!(rust.contains("pub wide_float: f128"));
        assert!(rust.contains("pub user_name: u32"));
    }

    #[test]
    fn supports_temporal_path_and_record_types_in_all_profiles() {
        let mut value = manifest();
        value.operations[0].parameters = vec![
            Parameter {
                name: "local_time".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::LocalTime,
                resolver: None,
            },
            Parameter {
                name: "when".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::ZonedDateTime,
                resolver: None,
            },
            Parameter {
                name: "metadata".into(),
                description: None,
                required: true,
                nullable: false,
                semantic_type: SemanticType::Record {
                    fields: vec![
                        RecordField {
                            name: "created_at".into(),
                            semantic_type: SemanticType::DateTime,
                            nullable: false,
                        },
                        RecordField {
                            name: "path".into(),
                            semantic_type: SemanticType::Path,
                            nullable: true,
                        },
                    ],
                },
                resolver: None,
            },
        ];
        value.operations[0].result.columns = vec![
            Column {
                name: "local".into(),
                semantic_type: SemanticType::LocalDateTime,
                nullable: false,
            },
            Column {
                name: "duration".into(),
                semantic_type: SemanticType::Duration,
                nullable: false,
            },
            Column {
                name: "zoned_time".into(),
                semantic_type: SemanticType::ZonedTime,
                nullable: false,
            },
        ];

        let typescript = generate_typescript(&value).unwrap();
        assert!(typescript.contains("local_time: Temporal.PlainTime"));
        assert!(typescript.contains("when: Temporal.ZonedDateTime"));
        assert!(
            typescript.contains(
                "metadata: { created_at: Temporal.Instant; path: ApiPathElement[] | null }"
            )
        );
        assert!(typescript.contains("local: Temporal.PlainDateTime"));
        assert!(typescript.contains("duration: Temporal.Duration"));
        assert!(typescript.contains("zoned_time: GqlZonedTime"));

        let javascript = generate_javascript(&value).unwrap();
        assert!(javascript.contains("toApiValue(params[\"local_time\"], \"LocalTime\")"));
        assert!(javascript.contains("toApiValue(params[\"when\"], \"ZonedDateTime\")"));
        assert!(
            javascript.contains("toApiValue(params[\"metadata\"][\"created_at\"], \"DateTime\")")
        );
        assert!(javascript.contains("toApiValue(params[\"metadata\"][\"path\"], \"Path\")"));

        let rust = generate_rust(&value).unwrap();
        assert!(rust.contains("pub local_time: gleaph_sdk::GqlLocalTime"));
        assert!(rust.contains("pub when: gleaph_sdk::GqlZonedDateTime"));
        assert!(rust.contains("pub metadata: gleaph_sdk::GqlRecord"));
        assert!(rust.contains("pub local: gleaph_sdk::GqlLocalDateTime"));
        assert!(rust.contains("pub duration: gleaph_sdk::GqlDuration"));
        assert!(rust.contains("pub zoned_time: gleaph_sdk::GqlZonedTime"));
        assert!(!rust.contains("\n+"));
    }

    #[test]
    fn emits_operation_and_parameter_documentation_in_all_profiles() {
        let value = manifest();
        let typescript = generate_typescript(&value).unwrap();
        assert!(typescript.contains("/**\n * Find users by their search term.\n */"));
        assert!(typescript.contains("/**\n   * Text to search for.\n   */"));

        let javascript = generate_javascript(&value).unwrap();
        assert!(javascript.contains("/**\n   * Find users by their search term.\n   */"));

        let rust = generate_rust(&value).unwrap();
        assert!(rust.contains("/// Find users by their search term."));
        assert!(rust.contains("/// Text to search for."));

        let rust_canister = generate_rust_canister(&value).unwrap();
        assert!(rust_canister.contains("/// Find users by their search term."));
        assert!(rust_canister.contains("/// Text to search for."));
    }

    #[test]
    fn rejects_duplicate_nested_record_fields() {
        let mut value = manifest();
        value.operations[0].parameters[0].semantic_type = SemanticType::Record {
            fields: vec![
                RecordField {
                    name: "value".into(),
                    semantic_type: SemanticType::Int32,
                    nullable: false,
                },
                RecordField {
                    name: "value".into(),
                    semantic_type: SemanticType::Int32,
                    nullable: false,
                },
            ],
        };
        assert!(matches!(
            validate_manifest(&value),
            Err(ManifestError::DuplicateRecordField { field, .. }) if field == "value"
        ));
    }
}
