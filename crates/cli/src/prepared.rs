//! `gleaph prepared` — file-based prepared-query registration.
//!
//! Owns the `prepared/` artifact format (one `<name>.gql` per operation, optional `<name>.toml`
//! sidecar), local validation, and the Router transport for `plan` / `status` / `apply` /
//! `drop`. The CLI authors only the name, the kind (classified from the source), and explicit
//! sidecar fields; the Router completes parameter and result metadata and remains the final
//! validator.

use std::collections::BTreeSet;
use std::fs;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use gleaph_gql_ic_wire::{DecimalScale, GqlWireRows, GqlWireValue};
use gleaph_gql_params::{GqlParams, GqlValue, encode_gql_params, gql_param_value};
use gleaph_graph_kernel::federation::RouterError;
use gleaph_graph_kernel::plan_exec::{GqlQueryResult, MutationToken, ReadMode};
use gleaph_prepared_api::{
    OperationKind, PreparedManifest, PreparedOperation, PreparedOperationRecord,
    PreparedRegistration, PreparedSortSpec, ResultSchema, SortKey,
};
use gleaph_prepared_runtime::parse_prepared_source;
use gleaph_router_wire::gql_wire_value_to_json;
use leaph_gql::ast::{
    CompositeQueryExpr, Expr, ExprKind, GqlProgram, GraphPattern, GroupByClause, InsertElement,
    InsertPathPattern, InsertStatement, LimitClause, LinearQueryStatement, OffsetClause,
    OrderByClause, PathPatternExpr, PathPrimary, PathTerm, ProcedureBindingInitializer,
    PropertySetting, ResultStatement, ReturnBody, SelectBody, SelectQuerySpecification,
    SelectSource, SelectStatement, SetItem, SetStatement, SimpleQueryStatement, Statement,
};
use leaph_gql_planner::for_each_immediate_child_expr;
use serde::{Deserialize, Serialize};

use crate::remote::RemoteTransport;

/// Maximum prepared-source size, matching the migration statement bound (65,536 bytes).
pub const MAX_PREPARED_SOURCE_BYTES: usize = 65_536;

/// Maximum operations per `prepare` batch. Owned by the shared prepared-query contract so the
/// Router's admission check and this chunking loop cannot drift.
pub use gleaph_prepared_api::MAX_PREPARED_BATCH;

/// Default artifact directory name.
pub const DEFAULT_PREPARED_DIR: &str = "prepared";

/// Prepared-query directory selection shared by the subcommands.
#[derive(Clone, Debug, clap::Args)]
pub struct PreparedDirArgs {
    /// Prepared-query directory; defaults to `./prepared` (configurable via `[dirs]` in
    /// `gleaph.toml`).
    #[arg(long, value_name = "PATH")]
    pub dir: Option<PathBuf>,
}

const GQL_EXTENSION: &str = ".gql";
const TOML_EXTENSION: &str = ".toml";

/// Strict explicit-metadata sidecar (`<name>.toml`).
///
/// Parameter types and the result schema are NOT authorable here; the Router completes them from
/// the program.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedSidecar {
    /// Explicit operation description. When absent, `///` doc comments on the source apply.
    pub description: Option<String>,
    /// Sort keys accepted by the operation.
    #[serde(default)]
    pub allowed_sorts: Vec<SortKey>,
    /// Whether the operation accepts a consistency option.
    #[serde(default)]
    pub supports_consistency: bool,
    /// Whether the operation accepts an idempotency option.
    #[serde(default)]
    pub supports_idempotency: bool,
}

/// One `/// @expand <param> <min>..<max>` registration-time expansion directive.
///
/// The directive is authored in the source doc comment so the templated query and its bound live
/// together. Expansion happens before parsing: the portable GQL parser only ever sees integer
/// literals.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpansionDirective {
    /// Parameter name used in the source, without the `$`.
    pub param: String,
    /// Smallest value (inclusive).
    pub min: u32,
    /// Largest value (inclusive).
    pub max: u32,
}

/// Concatenate the leading `///` doc comment lines of a prepared source.
#[must_use]
pub fn leading_doc_comment(source: &str) -> Option<String> {
    let mut lines = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("///") else {
            break;
        };
        let rest = rest.strip_prefix(' ').unwrap_or(rest);
        lines.push(rest.trim_end().to_owned());
    }
    if lines.is_empty() {
        return None;
    }
    let joined = lines.join(" ");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// One `/// @text-fusion <property>,<property>[,...]` directive: the scanned property first,
/// followed by the properties whose text-index scores are summed into it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextFusionDirective {
    /// Property names in fusion order; the first is the scanned property.
    pub properties: Vec<String>,
}

/// Parse the optional `@text-fusion` directive in the leading doc comment.
///
/// # Errors
///
/// Returns [`PreparedError::Gql`] when the directive repeats, names fewer than two properties,
/// or has an invalid or duplicate property name.
pub fn text_fusion_directive(source: &str) -> Result<Option<TextFusionDirective>, PreparedError> {
    let mut found = None;
    for line in source.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("///") else {
            break;
        };
        let rest = rest.trim();
        let Some(spec) = rest.strip_prefix("@text-fusion ") else {
            continue;
        };
        if found.is_some() {
            return Err(PreparedError::Gql(
                "@text-fusion appears more than once in the leading doc comment".into(),
            ));
        }
        let properties: Vec<String> = spec.split(',').map(|part| part.trim().to_owned()).collect();
        if properties.len() < 2 || properties.iter().any(String::is_empty) {
            return Err(PreparedError::Gql(format!(
                "@text-fusion expects at least two comma-separated property names, got {spec:?}"
            )));
        }
        for property in &properties {
            if !property
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                return Err(PreparedError::Gql(format!(
                    "@text-fusion property name is invalid: {property:?}"
                )));
            }
        }
        if properties.len() != properties.iter().collect::<BTreeSet<_>>().len() {
            return Err(PreparedError::Gql(
                "@text-fusion property list contains duplicates".into(),
            ));
        }
        found = Some(TextFusionDirective { properties });
    }
    Ok(found)
}

/// Parse every `@expand` directive in the leading doc comment.
///
/// # Errors
///
/// Returns [`PreparedError::Gql`] when a directive is malformed, its parameter name is invalid,
/// or its range is empty or spans more than 100 values.
pub fn expansion_directives(source: &str) -> Result<Vec<ExpansionDirective>, PreparedError> {
    let mut directives = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("///") else {
            break;
        };
        let Some(spec) = rest.trim().strip_prefix("@expand ") else {
            continue;
        };
        let mut parts = spec.split_whitespace();
        let (Some(param), Some(bounds), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(PreparedError::Gql(format!(
                "@expand expects `<param> <min>..<max>`, got {spec:?}"
            )));
        };
        if param.is_empty() || !param.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(PreparedError::Gql(format!(
                "@expand parameter name is invalid: {param:?}"
            )));
        }
        let Some((min, max)) = bounds.split_once("..") else {
            return Err(PreparedError::Gql(format!(
                "@expand bounds must be `<min>..<max>`, got {bounds:?}"
            )));
        };
        let min: u32 = min
            .parse()
            .map_err(|_| PreparedError::Gql(format!("@expand min is not an integer: {min:?}")))?;
        let max: u32 = max
            .parse()
            .map_err(|_| PreparedError::Gql(format!("@expand max is not an integer: {max:?}")))?;
        if max < min {
            return Err(PreparedError::Gql(format!(
                "@expand range is empty: {min}..{max}"
            )));
        }
        if max - min > 100 {
            return Err(PreparedError::Gql(format!(
                "@expand range is too wide: {min}..{max}"
            )));
        }
        directives.push(ExpansionDirective {
            param: param.to_owned(),
            min,
            max,
        });
    }
    Ok(directives)
}

fn substitute_parameter(source: &str, param: &str, value: u32) -> String {
    let needle = format!("${param}");
    let mut output = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(position) = rest.find(&needle) {
        output.push_str(&rest[..position]);
        let after = &rest[position + needle.len()..];
        if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
            // `$depth_extra` is a different parameter; do not rewrite it.
            output.push_str(&needle);
        } else {
            output.push_str(&value.to_string());
        }
        rest = after;
    }
    output.push_str(rest);
    output
}

/// Operation prose without registration directives (`@expand`, `@text-fusion`).
#[must_use]
pub fn description_without_directives(source: &str) -> Option<String> {
    leading_doc_comment(&strip_expansion_directives(source))
}

fn strip_expansion_directives(source: &str) -> String {
    source
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            let Some(rest) = trimmed.strip_prefix("///") else {
                return true;
            };
            !rest.trim().starts_with("@expand ") && !rest.trim().starts_with("@text-fusion ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Expand one templated artifact into the concrete variants its `@expand` directive declares.
///
/// An artifact without a directive is returned unchanged. Standard GQL parsers never see the
/// parameter form: expansion substitutes integer literals before validation and registration.
///
/// # Errors
///
/// Returns [`PreparedError::Gql`] when the directives are invalid, more than one is present, the
/// parameter does not occur in the source, or a variant does not validate, and
/// [`PreparedError::Name`] when a variant name is invalid.
pub fn expand_artifact(
    artifact: PreparedOperationArtifact,
) -> Result<Vec<PreparedOperationArtifact>, PreparedError> {
    expand_raw(RawArtifact {
        name: artifact.name,
        source: artifact.source,
        sidecar: artifact.sidecar,
    })?
    .into_iter()
    .map(classify_artifact)
    .collect()
}

fn expand_raw(raw: RawArtifact) -> Result<Vec<RawArtifact>, PreparedError> {
    let directives = expansion_directives(&raw.source)?;
    if directives.is_empty() {
        return Ok(vec![raw]);
    }
    if directives.len() > 1 {
        return Err(PreparedError::Gql(format!(
            "@expand supports one parameter per operation; {} found in {}",
            directives.len(),
            raw.name
        )));
    }
    let directive = &directives[0];
    let needle = format!("${}", directive.param);
    if !raw.source.contains(&needle) {
        return Err(PreparedError::Gql(format!(
            "@expand parameter ${} does not appear in {}",
            directive.param, raw.name
        )));
    }
    let stripped_source = strip_expansion_directives(&raw.source);
    // The directive is registration metadata, not part of the operation description.
    let base_description = raw
        .sidecar
        .description
        .clone()
        .or_else(|| leading_doc_comment(&stripped_source))
        .unwrap_or_default();
    let mut variants = Vec::with_capacity((directive.max - directive.min + 1) as usize);
    for value in directive.min..=directive.max {
        let name = format!("{}-{}-{}", raw.name, directive.param, value);
        validate_name(&name)?;
        let mut sidecar = raw.sidecar.clone();
        if !base_description.is_empty() {
            sidecar.description = Some(format!(
                "{base_description} ({} = {value})",
                directive.param
            ));
        }
        variants.push(RawArtifact {
            name,
            source: substitute_parameter(&stripped_source, &directive.param, value),
            sidecar,
        });
    }
    Ok(variants)
}

/// Discover and expand every local prepared operation.
///
/// Registration commands (`plan`/`status`/`apply`) use this view; the natural-language router
/// keeps using the unexpanded [`discover`] view and maps depth/hop slots to the registered
/// variant names.
///
/// # Errors
///
/// Returns [`PreparedError::Io`] or [`PreparedError::Directory`] when the directory cannot be
/// read or holds unexpected entries, [`PreparedError::Name`] for an invalid operation name,
/// [`PreparedError::Sidecar`] for an invalid `.toml` sidecar, and [`PreparedError::Gql`] when a
/// source or one of its directives is invalid.
/// Expansion fails as [`expand_artifact`] does.
pub fn discover_expanded(root: &Path) -> Result<Vec<PreparedOperationArtifact>, PreparedError> {
    let mut expanded = Vec::new();
    for raw in read_artifacts(root)? {
        for variant in expand_raw(raw)? {
            expanded.push(classify_artifact(variant)?);
        }
    }
    expanded.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(expanded)
}

/// One locally validated prepared operation.
#[derive(Clone, Debug)]
pub struct PreparedOperationArtifact {
    /// Operation name; equal to the file stem.
    pub name: String,
    /// Exact UTF-8 source read from `<name>.gql`.
    pub source: String,
    /// Explicit sidecar fields (defaults when no `.toml` is present).
    pub sidecar: PreparedSidecar,
    /// Execution kind classified locally from the source.
    pub kind: OperationKind,
    /// Optional cross-index text-score fusion directive.
    pub text_fusion: Option<TextFusionDirective>,
}

/// Failure while reading, validating, or registering local prepared operations.
#[derive(Debug, thiserror::Error)]
pub enum PreparedError {
    /// Filesystem error.
    #[error("io error: {0}")]
    Io(String),
    /// The prepared root or one of its entries is invalid.
    #[error("invalid prepared directory {path}: {reason}")]
    Directory {
        /// The offending path.
        path: String,
        /// What is wrong with it.
        reason: String,
    },
    /// An operation name does not match `[a-z][a-z0-9-]*`.
    #[error("invalid prepared operation name {0:?}; expected [a-z][a-z0-9-]*")]
    Name(String),
    /// A GQL source or one of its doc-comment directives is invalid.
    #[error("invalid prepared GQL: {0}")]
    Gql(String),
    /// A `.toml` sidecar is invalid.
    #[error("invalid prepared sidecar: {0}")]
    Sidecar(String),
    /// Connecting to the Router failed, a call failed, or the Router rejected it.
    #[error("remote: {0}")]
    Remote(String),
    /// Invalid run arguments, a publication target that is not found, or a result that cannot be
    /// decoded or rendered.
    #[error("{0}")]
    Message(String),
}

impl From<std::io::Error> for PreparedError {
    fn from(error: std::io::Error) -> Self {
        PreparedError::Io(error.to_string())
    }
}

/// Router prepared-catalog transport. The outer `Result` is a transport failure; the inner
/// `Result` is the decoded Router envelope, so `NotFound` stays distinguishable.
pub trait PreparedTransport {
    /// Read one stored operation (`get_prepared`); the Router answers `NotFound` when absent.
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn get_prepared(
        &mut self,
        name: &str,
    ) -> Result<Result<PreparedOperationRecord, RouterError>, String>;
    /// List the metadata-bearing stored operations (`list_prepared`).
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn list_prepared(&mut self) -> Result<Result<PreparedManifest, RouterError>, String>;
    /// Register or replace one all-or-nothing batch of operations (`prepare`).
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn prepare(
        &mut self,
        operations: &[PreparedRegistration],
    ) -> Result<Result<(), RouterError>, String>;
    /// Remove one stored operation (`drop_prepared`).
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn drop_prepared(&mut self, name: &str) -> Result<Result<(), RouterError>, String>;
    /// Execute one registered read-only operation through the composite-query
    /// `prepared_query` entrypoint. `sort` is intentionally absent (no `--sort` surface).
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn run_query(
        &mut self,
        name: &str,
        params: Vec<u8>,
        read_mode: &ReadMode,
    ) -> Result<Result<GqlQueryResult, RouterError>, String>;
    /// Execute one standalone authorization statement through the generic `gql_mutate`
    /// entrypoint (GRANT/REVOKE ride the host control path; there is no dedicated
    /// publication endpoint). The payload result carries no rows.
    ///
    /// # Errors
    ///
    /// Returns a message when the call fails or the response does not decode.
    fn authorization_statement(
        &mut self,
        statement: &str,
    ) -> Result<Result<(), RouterError>, String>;
}

/// Router transport over the shared IC-agent remote.
pub struct RouterPreparedTransport {
    remote: RemoteTransport,
}

impl RouterPreparedTransport {
    /// Build a transport using the same network and identity conventions as `migration`.
    ///
    /// # Errors
    ///
    /// Returns [`PreparedError::Remote`] when the transport cannot be built.
    pub fn connect(
        canister: &str,
        network: &str,
        identity: Option<&Path>,
        fetch_root_key: bool,
        project_root: Option<&Path>,
    ) -> Result<Self, PreparedError> {
        let remote =
            RemoteTransport::connect(canister, network, identity, fetch_root_key, project_root)
                .map_err(PreparedError::Remote)?;
        Ok(Self { remote })
    }
}

impl PreparedTransport for RouterPreparedTransport {
    fn get_prepared(
        &mut self,
        name: &str,
    ) -> Result<Result<PreparedOperationRecord, RouterError>, String> {
        self.remote.query("get_prepared", &name.to_string())
    }

    fn list_prepared(&mut self) -> Result<Result<PreparedManifest, RouterError>, String> {
        self.remote.query("list_prepared", &Option::<String>::None)
    }

    fn prepare(
        &mut self,
        operations: &[PreparedRegistration],
    ) -> Result<Result<(), RouterError>, String> {
        self.remote.update("prepare", &operations.to_vec())
    }

    fn drop_prepared(&mut self, name: &str) -> Result<Result<(), RouterError>, String> {
        self.remote.update("drop_prepared", &name.to_string())
    }

    fn run_query(
        &mut self,
        name: &str,
        params: Vec<u8>,
        read_mode: &ReadMode,
    ) -> Result<Result<GqlQueryResult, RouterError>, String> {
        // `prepared_query` takes four separate Candid arguments; a tuple passed as one value
        // would encode as a single record, so this must use the multi-argument variant.
        self.remote.query_args(
            "prepared_query",
            (
                &name.to_string(),
                &params,
                &Option::<Vec<PreparedSortSpec>>::None,
                read_mode,
            ),
        )
    }

    fn authorization_statement(
        &mut self,
        statement: &str,
    ) -> Result<Result<(), RouterError>, String> {
        // `gql_mutate` takes three separate Candid arguments (query text, parameter blob,
        // mutation request); the statement carries no parameters. Publication statements are
        // declarative, so a later re-run converges to the same grants.
        let request = self.remote.next_mutation_request()?;
        let decoded: Result<GqlQueryResult, RouterError> = self.remote.update_args(
            "gql_mutate",
            (&statement.to_string(), &Vec::<u8>::new(), &request),
        )?;
        Ok(decoded.map(|_| ()))
    }
}

/// Discover and validate every operation in the `prepared/` directory.
///
/// The directory may contain only `<name>.gql` sources and optional `<name>.toml` sidecars;
/// symlinks, subdirectories, and any other file are rejected. A sidecar without its matching
/// source is rejected.
/// One source read from disk before parse-time classification.
#[derive(Clone, Debug)]
struct RawArtifact {
    name: String,
    source: String,
    sidecar: PreparedSidecar,
}

fn read_artifacts(root: &Path) -> Result<Vec<RawArtifact>, PreparedError> {
    let root_meta = fs::symlink_metadata(root).map_err(PreparedError::from)?;
    if !root_meta.is_dir() {
        return Err(PreparedError::Directory {
            path: root.display().to_string(),
            reason: "prepared root is not a directory".into(),
        });
    }

    let mut entries = BTreeSet::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| PreparedError::Directory {
            path: entry.path().display().to_string(),
            reason: "entry name is not valid UTF-8".into(),
        })?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.file_type().is_symlink() {
            return Err(PreparedError::Directory {
                path: entry.path().display().to_string(),
                reason: "symlinks are not allowed".into(),
            });
        }
        if !metadata.is_file() {
            return Err(PreparedError::Directory {
                path: entry.path().display().to_string(),
                reason: "prepared root may contain only operation files".into(),
            });
        }
        if !entries.insert(name.to_owned()) {
            return Err(PreparedError::Directory {
                path: entry.path().display().to_string(),
                reason: format!("duplicate entry {name:?}"),
            });
        }
    }

    for name in &entries {
        if let Some(stem) = name.strip_suffix(GQL_EXTENSION) {
            validate_name(stem)?;
        } else if let Some(stem) = name.strip_suffix(TOML_EXTENSION) {
            validate_name(stem)?;
            if !entries.contains(&format!("{stem}{GQL_EXTENSION}")) {
                return Err(PreparedError::Directory {
                    path: root.display().to_string(),
                    reason: format!("sidecar {name:?} has no matching source"),
                });
            }
        } else {
            return Err(PreparedError::Directory {
                path: root.display().to_string(),
                reason: format!("unexpected file {name:?}"),
            });
        }
    }

    let mut artifacts = Vec::new();
    for name in &entries {
        let Some(stem) = name.strip_suffix(GQL_EXTENSION) else {
            continue;
        };
        let sidecar = if entries.contains(&format!("{stem}{TOML_EXTENSION}")) {
            let text = fs::read_to_string(root.join(format!("{stem}{TOML_EXTENSION}")))
                .map_err(PreparedError::from)?;
            toml::from_str::<PreparedSidecar>(&text)
                .map_err(|error| PreparedError::Sidecar(error.to_string()))?
        } else {
            PreparedSidecar::default()
        };
        let bytes = read_source_checked(&root.join(name))?;
        let source = String::from_utf8(bytes)
            .map_err(|error| PreparedError::Gql(format!("source is not UTF-8: {error}")))?;
        artifacts.push(RawArtifact {
            name: stem.to_owned(),
            source,
            sidecar,
        });
    }
    artifacts.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(artifacts)
}

fn classify_artifact(raw: RawArtifact) -> Result<PreparedOperationArtifact, PreparedError> {
    let parsed = parse_prepared_source(&raw.source)
        .map_err(|error| PreparedError::Gql(error.to_string()))?;
    let kind = if parsed.requires_write_path {
        OperationKind::Update
    } else {
        OperationKind::Query
    };
    let text_fusion = text_fusion_directive(&raw.source)?;
    Ok(PreparedOperationArtifact {
        name: raw.name,
        source: raw.source,
        sidecar: raw.sidecar,
        kind,
        text_fusion,
    })
}

/// Read and classify every local prepared operation without expanding `@expand` templates.
///
/// # Errors
///
/// Returns [`PreparedError::Io`] or [`PreparedError::Directory`] when the directory cannot be
/// read or holds unexpected entries, [`PreparedError::Name`] for an invalid operation name,
/// [`PreparedError::Sidecar`] for an invalid `.toml` sidecar, and [`PreparedError::Gql`] when a
/// source or one of its directives is invalid.
pub fn discover(root: &Path) -> Result<Vec<PreparedOperationArtifact>, PreparedError> {
    read_artifacts(root)?
        .into_iter()
        .map(classify_artifact)
        .collect()
}

/// Convert one local artifact to the Router registration envelope.
///
/// The envelope **always** carries `metadata: Some(...)`: `list_prepared` (the codegen input)
/// surfaces metadata-bearing records only, and the Router completes parameters and result
/// columns.
#[must_use]
pub fn build_registration(artifact: &PreparedOperationArtifact) -> PreparedRegistration {
    PreparedRegistration {
        name: artifact.name.clone(),
        query: artifact.source.clone(),
        metadata: Some(PreparedOperation {
            name: artifact.name.clone(),
            description: artifact.sidecar.description.clone(),
            kind: artifact.kind,
            parameters: vec![],
            result: ResultSchema { columns: vec![] },
            supports_consistency: artifact.sidecar.supports_consistency,
            supports_idempotency: artifact.sidecar.supports_idempotency,
            allowed_sorts: artifact.sidecar.allowed_sorts.clone(),
            text_fusion: artifact
                .text_fusion
                .as_ref()
                .map(|directive| directive.properties.clone()),
        }),
    }
}

/// Scaffold a new `<name>.gql` source atomically (fails if the file already exists).
///
/// # Errors
///
/// Returns [`PreparedError::Name`] for an invalid name, [`PreparedError::Directory`] when the
/// root is a symlink or not a directory or the operation already exists, and
/// [`PreparedError::Io`] when the root or file cannot be created or written.
pub fn new(
    root: &Path,
    name: &str,
    description: &str,
) -> Result<PreparedOperationArtifact, PreparedError> {
    validate_name(name)?;
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(PreparedError::Directory {
                path: root.display().to_string(),
                reason: "prepared root must not be a symlink".into(),
            });
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(PreparedError::Directory {
                path: root.display().to_string(),
                reason: "prepared root is not a directory".into(),
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(root)?;
        }
        Err(error) => return Err(error.into()),
    }
    let description = if description.is_empty() {
        format!("Prepared query {name}")
    } else {
        description.to_owned()
    };
    let source = format!("/// {description}\nMATCH (n) RETURN n\n");
    let path = root.join(format!("{name}{GQL_EXTENSION}"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|error| {
            if error.kind() == ErrorKind::AlreadyExists {
                PreparedError::Directory {
                    path: path.display().to_string(),
                    reason: "operation already exists".into(),
                }
            } else {
                PreparedError::from(error)
            }
        })?;
    file.write_all(source.as_bytes())?;
    file.sync_all()?;
    let text_fusion = text_fusion_directive(&source)?;
    Ok(PreparedOperationArtifact {
        name: name.to_owned(),
        source,
        sidecar: PreparedSidecar::default(),
        kind: OperationKind::Query,
        text_fusion,
    })
}

/// Validate and print the local prepared directory without any remote call.
///
/// # Errors
///
/// Fails as [`discover_expanded`] does.
pub fn plan(root: &Path) -> Result<Vec<PreparedOperationArtifact>, PreparedError> {
    let artifacts = discover_expanded(root)?;
    warn_artifacts(&artifacts);
    Ok(artifacts)
}

/// Per-operation comparison of the local directory against Router storage.
pub struct PreparedStatus {
    /// Operations whose stored query and explicit sidecar fields match the local artifact.
    pub up_to_date: Vec<String>,
    /// Operations absent from Router storage.
    pub missing: Vec<String>,
    /// Operations whose stored query or explicit sidecar fields differ.
    pub drift: Vec<String>,
    /// Operations on the Router that are not in the local directory (metadata-bearing only).
    pub remote_only: Vec<String>,
}

/// Compare the local prepared directory with Router storage.
///
/// Router-completed fields (parameters, result columns) are derived and never diffed; only the
/// query bytes and the explicitly authored sidecar fields are compared.
///
/// # Errors
///
/// Fails as [`discover_expanded`] does for the local view; returns [`PreparedError::Remote`]
/// when a call fails or the Router rejects it with anything other than `NotFound`.
pub fn status<T: PreparedTransport>(
    root: &Path,
    transport: &mut T,
) -> Result<PreparedStatus, PreparedError> {
    let local = discover_expanded(root)?;
    let local_names: BTreeSet<String> =
        local.iter().map(|artifact| artifact.name.clone()).collect();
    let mut status = PreparedStatus {
        up_to_date: Vec::new(),
        missing: Vec::new(),
        drift: Vec::new(),
        remote_only: Vec::new(),
    };
    for artifact in &local {
        match transport
            .get_prepared(&artifact.name)
            .map_err(PreparedError::Remote)?
        {
            Err(RouterError::NotFound(_)) => status.missing.push(artifact.name.clone()),
            Err(error) => {
                return Err(PreparedError::Remote(format!(
                    "Router rejected get_prepared: {error:?}"
                )));
            }
            Ok(record) => {
                if prepared_drift(artifact, &record) {
                    status.drift.push(artifact.name.clone());
                } else {
                    status.up_to_date.push(artifact.name.clone());
                }
            }
        }
    }
    match transport.list_prepared().map_err(PreparedError::Remote)? {
        Ok(manifest) => {
            for operation in manifest.operations {
                if !local_names.contains(&operation.name) {
                    status.remote_only.push(operation.name);
                }
            }
        }
        Err(RouterError::NotFound(_)) => {}
        Err(error) => {
            return Err(PreparedError::Remote(format!(
                "Router rejected list_prepared: {error:?}"
            )));
        }
    }
    status.remote_only.sort();
    Ok(status)
}

/// Register every local operation through Router in bounded all-or-nothing batches.
///
/// A missing or empty `prepared/` directory is a no-op. Chunks of 32 mirror the Router batch
/// bound; a chunk failure propagates the Router error (which names the failing operation) and a
/// re-run converges because the upsert is idempotent.
///
/// # Errors
///
/// Fails as [`discover_expanded`] does, returns [`PreparedError::Directory`] when the root is not
/// a directory, and [`PreparedError::Remote`] when a call fails or the Router rejects a batch;
/// batches registered before the failure stay registered.
pub fn apply<T: PreparedTransport>(
    root: &Path,
    transport: &mut T,
) -> Result<PreparedApplyOutcome, PreparedError> {
    let artifacts = match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.is_dir() => {
            let discovered = discover_expanded(root)?;
            warn_artifacts(&discovered);
            discovered
        }
        Ok(_) => {
            return Err(PreparedError::Directory {
                path: root.display().to_string(),
                reason: "prepared root is not a directory".into(),
            });
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error.into()),
    };
    let mut registered = Vec::new();
    for chunk in artifacts.chunks(MAX_PREPARED_BATCH) {
        let operations: Vec<PreparedRegistration> = chunk.iter().map(build_registration).collect();
        match transport
            .prepare(&operations)
            .map_err(PreparedError::Remote)?
        {
            Ok(()) => registered.extend(chunk.iter().map(|artifact| artifact.name.clone())),
            Err(error) => {
                return Err(PreparedError::Remote(format!(
                    "Router rejected prepare: {error:?}"
                )));
            }
        }
    }
    Ok(PreparedApplyOutcome { registered })
}

/// Result of one `apply` run.
#[derive(Debug)]
pub struct PreparedApplyOutcome {
    /// Operations registered by this run.
    pub registered: Vec<String>,
}

/// Remove one named prepared operation from Router storage.
///
/// # Errors
///
/// Returns [`PreparedError::Name`] for an invalid name and [`PreparedError::Remote`] when the
/// call fails or the Router rejects it (including an unknown operation).
pub fn drop<T: PreparedTransport>(name: &str, transport: &mut T) -> Result<(), PreparedError> {
    validate_name(name)?;
    match transport
        .drop_prepared(name)
        .map_err(PreparedError::Remote)?
    {
        Ok(()) => Ok(()),
        Err(error) => Err(PreparedError::Remote(format!(
            "Router rejected drop_prepared: {error:?}"
        ))),
    }
}

// ──── prepared publish / unpublish (PUBLIC publication) ────

/// Build the PUBLIC publication statement for one prepared operation.
///
/// Grammar verified against the Router grant execution tests (`gql_grants.rs`
/// `publication_tests::owner_publishes_public_row_and_revoke_removes_exactly_it`): a grant
/// binds `TO PUBLIC`, a revoke removes with `FROM PUBLIC`, and revoking an absent row is an
/// exact-key `RouterError::NotFound`.
///
/// The op name is emitted as a double-quoted identifier. Prepared-op names are kebab-case and
/// the bare lexer splits them at `-`, which rejected every real demo op live
/// (GAP-2026-08-24-005); the quoted form rides `expect_ident`'s `QuotedIdent` arm and parses
/// identically for hyphen-free names.
fn publication_statement(name: &str, publish: bool) -> Result<String, PreparedError> {
    validate_name(name)?;
    Ok(if publish {
        format!("GRANT EXECUTE ON PREPARED QUERY \"{name}\" TO PUBLIC")
    } else {
        format!("REVOKE EXECUTE ON PREPARED QUERY \"{name}\" FROM PUBLIC")
    })
}

/// Grant PUBLIC execute on one registered prepared operation.
///
/// The caller must own the op's bound graph or hold `PREPARE_REGISTER`, and the op's stored
/// requirement set must be covered by the caller's effective privileges — both enforced by
/// the Router before its single-row write, so this surface adds no local authorization
/// logic.
///
/// # Errors
///
/// Returns [`PreparedError::Name`] for an invalid name, [`PreparedError::Message`] when the
/// Router answers `NotFound`, and [`PreparedError::Remote`] when the call fails or the Router
/// rejects it otherwise.
pub fn publish<T: PreparedTransport>(name: &str, transport: &mut T) -> Result<(), PreparedError> {
    send_authorization(name, true, transport)
}

/// Remove the PUBLIC execute grant, restoring default-deny for the operation.
///
/// # Errors
///
/// Fails as [`publish`] does; `NotFound` here also covers an operation that is not published.
pub fn unpublish<T: PreparedTransport>(name: &str, transport: &mut T) -> Result<(), PreparedError> {
    send_authorization(name, false, transport)
}

/// Send one publication statement through the authorization entrypoint. Router's typed
/// rejections stay observable: `NotFound` names exactly what is missing (the op or the
/// stored grant row); any other rejection is reported verbatim.
fn send_authorization<T: PreparedTransport>(
    name: &str,
    publish: bool,
    transport: &mut T,
) -> Result<(), PreparedError> {
    let verb = if publish { "publish" } else { "unpublish" };
    let statement = publication_statement(name, publish)?;
    match transport
        .authorization_statement(&statement)
        .map_err(PreparedError::Remote)?
    {
        Ok(()) => Ok(()),
        Err(RouterError::NotFound(reason)) => Err(PreparedError::Message(format!(
            "{verb} failed for {name:?}: not found: {reason}"
        ))),
        Err(error) => Err(PreparedError::Remote(format!(
            "Router rejected {verb} for {name:?}: {error:?}"
        ))),
    }
}

// ──── prepared run ────

/// Parse repeatable `--param NAME=VALUE` arguments into ordered named parameters.
///
/// `VALUE` is one JSON scalar or array (shell quoting supplies the JSON quotes for text).
/// Duplicate names and unparsable values are rejected before any network call.
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when a pair has no `=`, an empty or repeated name, or a
/// value that is not a JSON scalar or array.
pub fn parse_run_params(pairs: &[String]) -> Result<GqlParams, PreparedError> {
    let mut params: GqlParams = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let Some((name, value_text)) = pair.split_once('=') else {
            return Err(PreparedError::Message(format!(
                "--param expects NAME=VALUE, got {pair:?}"
            )));
        };
        if name.is_empty() {
            return Err(PreparedError::Message(format!(
                "--param name must not be empty, got {pair:?}"
            )));
        }
        if params.iter().any(|(existing, _)| existing == name) {
            return Err(PreparedError::Message(format!(
                "duplicate --param name {name:?}"
            )));
        }
        let value: serde_json::Value =
            serde_json::from_str(value_text.trim()).map_err(|error| {
                PreparedError::Message(format!(
                    "--param {name}={value_text:?} is not a JSON scalar or array: {error}"
                ))
            })?;
        params.push((name.to_owned(), gql_param_from_json(name, &value)?));
    }
    Ok(params)
}

/// Parse repeatable `--param-bytes NAME=BASE64` arguments into ordered binary parameters.
///
/// Binary parameters are how a caller supplies a `Value::Bytes` vector (for example a
/// multilingual embedding) without inventing a JSON encoding for it.
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when a pair has no `=`, an empty or repeated name, or a
/// value that is not standard base64.
pub fn parse_run_param_bytes(pairs: &[String]) -> Result<GqlParams, PreparedError> {
    use base64::Engine;
    let mut params: GqlParams = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let Some((name, value_text)) = pair.split_once('=') else {
            return Err(PreparedError::Message(format!(
                "--param-bytes expects NAME=BASE64, got {pair:?}"
            )));
        };
        if name.is_empty() {
            return Err(PreparedError::Message(format!(
                "--param-bytes name must not be empty, got {pair:?}"
            )));
        }
        if params.iter().any(|(existing, _)| existing == name) {
            return Err(PreparedError::Message(format!(
                "duplicate --param-bytes name {name:?}"
            )));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(value_text.trim())
            .map_err(|error| {
                PreparedError::Message(format!(
                    "--param-bytes {name} is not standard base64: {error}"
                ))
            })?;
        params.push((name.to_owned(), GqlValue::Bytes(bytes)));
    }
    Ok(params)
}

/// Map one JSON scalar or array into a logical GQL parameter value. Objects are rejected:
/// the run surface accepts scalars and arrays only.
fn gql_param_from_json(name: &str, value: &serde_json::Value) -> Result<GqlValue, PreparedError> {
    let value = match value {
        serde_json::Value::Null => GqlValue::Null,
        serde_json::Value::Bool(inner) => gql_param_value(*inner),
        serde_json::Value::Number(number) => {
            if let Some(signed) = number.as_i64() {
                gql_param_value(signed)
            } else if let Some(unsigned) = number.as_u64() {
                gql_param_value(unsigned)
            } else {
                let float = number.as_f64().ok_or_else(|| {
                    PreparedError::Message(format!("--param {name} is not a representable number"))
                })?;
                gql_param_value(float)
            }
        }
        serde_json::Value::String(inner) => gql_param_value(inner.clone()),
        serde_json::Value::Array(items) => GqlValue::List(
            items
                .iter()
                .map(|item| gql_param_from_json(name, item))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        serde_json::Value::Object(_) => {
            return Err(PreparedError::Message(format!(
                "--param {name}: objects are not accepted; use a JSON scalar or array"
            )));
        }
    };
    Ok(value)
}

/// Encode parsed parameters with the shared `gleaph-gql-params` compact-binary encoder — the
/// exact bytes the Router decodes with `decode_gql_params_blob`.
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when the encoder rejects the parameters.
pub fn encode_run_params(params: GqlParams) -> Result<Vec<u8>, PreparedError> {
    encode_gql_params(params)
        .map_err(|error| PreparedError::Message(format!("parameter encoding failed: {error}")))
}

/// Resolve the read-consistency contract from `--read-mode`: `eventual`, or
/// `at-least <TOKEN>` where TOKEN is the mutation token JSON issued by an idempotent write.
///
/// # Errors
///
/// Returns [`PreparedError::Message`] for an empty or unknown mode, a missing or extra argument,
/// or a token that is not `MutationToken` JSON.
pub fn parse_read_mode(spec: &[String]) -> Result<ReadMode, PreparedError> {
    let spec: Vec<&str> = spec.iter().map(String::as_str).collect();
    match spec.as_slice() {
        ["eventual"] => Ok(ReadMode::Eventual),
        ["at-least"] => Err(PreparedError::Message(
            "--read-mode at-least requires a mutation token argument".into(),
        )),
        ["eventual", extra] => Err(PreparedError::Message(format!(
            "--read-mode eventual takes no extra argument, got {extra:?}"
        ))),
        ["at-least", token] => {
            let token: MutationToken = serde_json::from_str(token.trim()).map_err(|error| {
                PreparedError::Message(format!(
                    "--read-mode at-least token is not valid MutationToken JSON: {error}"
                ))
            })?;
            Ok(ReadMode::AtLeast(token))
        }
        [] => Err(PreparedError::Message(
            "--read-mode requires a value; expected \"eventual\" or \"at-least <TOKEN>\"".into(),
        )),
        [mode, ..] => Err(PreparedError::Message(format!(
            "unknown --read-mode {mode:?}; expected \"eventual\" or \"at-least\""
        ))),
    }
}

/// Execute one registered read-only prepared operation through the transport.
///
/// The Router `NotFound` verdict for an unknown operation surfaces its message verbatim.
///
/// # Errors
///
/// Returns [`PreparedError::Name`] for an invalid name and [`PreparedError::Remote`] when the
/// call fails or the Router rejects it.
pub fn run<T: PreparedTransport>(
    name: &str,
    params_blob: Vec<u8>,
    read_mode: ReadMode,
    transport: &mut T,
) -> Result<GqlQueryResult, PreparedError> {
    validate_name(name)?;
    match transport
        .run_query(name, params_blob, &read_mode)
        .map_err(PreparedError::Remote)?
    {
        Ok(result) => Ok(result),
        Err(error) => Err(PreparedError::Remote(format!(
            "Router rejected prepared_query: {error}"
        ))),
    }
}

/// Decode the compact rows blob shared by prepared results and `ask` answers.
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when the blob does not decode.
pub fn decode_rows_blob(blob: &[u8]) -> Result<GqlWireRows, PreparedError> {
    GqlWireRows::decode_blob(blob)
        .map_err(|error| PreparedError::Message(format!("decode rows blob: {error}")))
}

/// Render result rows as a simple aligned table (`""` when no rows were materialized).
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when the rows blob does not decode or a value cannot be
/// rendered.
pub fn render_rows_table(result: &GqlQueryResult) -> Result<String, PreparedError> {
    let Some(blob) = &result.rows_blob else {
        return Ok(String::new());
    };
    let wire = decode_rows_blob(blob)?;
    render_wire_rows_table(&wire, result.decimal_scales.as_deref().unwrap_or_default())
}

/// Render decoded wire rows as a simple aligned table (`""` when there are no rows), the decimals
/// of a column that `scales` names with that many digits after the point.
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when a value cannot be rendered as JSON.
pub fn render_wire_rows_table(
    wire: &GqlWireRows,
    scales: &[DecimalScale],
) -> Result<String, PreparedError> {
    if wire.rows.is_empty() {
        return Ok(String::new());
    }
    // Column order follows the first row; later rows may only add columns, which extend the
    // header rather than being dropped silently.
    let mut header: Vec<String> = Vec::new();
    let mut cells: Vec<Vec<String>> = Vec::with_capacity(wire.rows.len());
    for row in &wire.rows {
        let mut row_cells = Vec::with_capacity(row.columns.len());
        for (name, value) in &row.columns {
            if !header.iter().any(|existing| existing == name) {
                header.push(name.clone());
            }
            row_cells.push(match DecimalScale::shown(scales, name, value) {
                Some(text) => text,
                None => cell_string(value)?,
            });
        }
        // Pad rows that omit trailing columns so every cell row matches the header width.
        while row_cells.len() < header.len() {
            row_cells.push(String::new());
        }
        cells.push(row_cells);
    }
    let mut widths = vec![0usize; header.len()];
    for (index, name) in header.iter().enumerate() {
        widths[index] = name.chars().count();
    }
    for row in &cells {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.chars().count());
        }
    }
    let pad = |text: &str, width: usize| -> String {
        let mut out = String::from(text);
        let used = text.chars().count();
        out.extend(std::iter::repeat_n(' ', width - used));
        out
    };
    let mut lines = Vec::with_capacity(cells.len() + 1);
    let header_line: Vec<String> = header
        .iter()
        .enumerate()
        .map(|(index, name)| pad(name, widths[index]))
        .collect();
    lines.push(header_line.join("  "));
    for row in &cells {
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(index, cell)| pad(cell, widths[index]))
            .collect();
        lines.push(line.join("  "));
    }
    Ok(lines.join("\n"))
}

/// Render decoded wire rows as ordered JSON objects, the decimals of a column that `scales` names
/// with that many digits after the point.
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when a value cannot be rendered as JSON.
pub fn wire_rows_json(
    wire: &GqlWireRows,
    scales: &[DecimalScale],
) -> Result<Vec<serde_json::Value>, PreparedError> {
    wire.rows
        .iter()
        .map(|row| {
            let mut object = serde_json::Map::new();
            for (name, value) in &row.columns {
                let json = match DecimalScale::shown(scales, name, value) {
                    Some(text) => serde_json::Value::String(text),
                    None => gql_wire_value_to_json(value.clone()).map_err(|error| {
                        PreparedError::Message(format!("render result value: {error}"))
                    })?,
                };
                object.insert(name.clone(), json);
            }
            Ok(serde_json::Value::Object(object))
        })
        .collect()
}

fn cell_string(value: &GqlWireValue) -> Result<String, PreparedError> {
    let json = gql_wire_value_to_json(value.clone())
        .map_err(|error| PreparedError::Message(format!("render result value: {error}")))?;
    Ok(match json {
        serde_json::Value::String(text) => text,
        other => other.to_string(),
    })
}

/// Render the raw result payload as pretty-printed JSON (`--json`).
///
/// # Errors
///
/// Returns [`PreparedError::Message`] when the result cannot be serialized.
pub fn render_json(result: &GqlQueryResult) -> Result<String, PreparedError> {
    serde_json::to_string_pretty(result)
        .map_err(|error| PreparedError::Message(format!("serialize result: {error}")))
}

// ──── edge element-id projection guidance (plan / apply / run) ────

/// Emit the edge element-id projection warning for every local artifact to stderr.
///
/// Guidance only: it never changes the command outcome, and stdout stays untouched so
/// machine-readable output is unaffected.
fn warn_artifacts(artifacts: &[PreparedOperationArtifact]) {
    for artifact in artifacts {
        warn_if_projects_edge_element_ids(&artifact.name, &artifact.source);
    }
}

/// Print the element-id projection warning for one operation source, when its projections
/// include `ELEMENT_ID(<edge variable>)` over a MATCH-bound edge variable.
///
/// Shared by `plan` / `apply` (which own discovered artifacts) and by `run`'s caller (which
/// resolves the prepared directory and supplies the locally authored source). Best-effort:
/// an unparseable source is silent here because `discover` and the Router already reject it.
pub fn warn_if_projects_edge_element_ids(op: &str, source: &str) {
    let vars = projected_edge_element_ids(source);
    if !vars.is_empty() {
        eprint!("{}", edge_element_id_warning(op, &vars));
    }
}

/// The warning block for one offending operation: one head line (singular or plural edge
/// variables), then two indented guidance lines. Kept free of storage-internal detail —
/// this text is user-facing on stderr.
fn edge_element_id_warning(op: &str, vars: &BTreeSet<String>) -> String {
    let head = match vars.len() {
        1 => format!(
            "warning: '{op}' projects ELEMENT_ID on edge variable '{}'.",
            vars.iter().next().expect("non-empty")
        ),
        _ => format!(
            "warning: '{op}' projects ELEMENT_ID on edge variables: {}.",
            vars.iter().cloned().collect::<Vec<_>>().join(", ")
        ),
    };
    format!(
        "{head}\n  Edge element ids are not stable identifiers and may change over time.\n  \
         Prefer returning endpoint properties or hop counts instead.\n"
    )
}

/// Edge variables whose value the source projects via `ELEMENT_ID(...)`: the intersection of
/// MATCH-bound edge variables with `ELEMENT_ID` arguments anywhere in the program. Empty when
/// the source cannot be parsed (validation owns that failure).
fn projected_edge_element_ids(source: &str) -> BTreeSet<String> {
    let Ok(parsed) = parse_prepared_source(source) else {
        return BTreeSet::new();
    };
    let mut scan = ProjectionScan::default();
    scan_program(&mut scan, &parsed.program);
    scan.edge_vars
        .intersection(&scan.element_id_args)
        .cloned()
        .collect()
}

/// Variables seen while walking one operation's AST: those bound at MATCH-pattern edge
/// positions, and those whose value any `ELEMENT_ID(...)` call projects. Both sets are
/// collected program-wide before intersecting; a variable reference is scope-checked by
/// validation, so a name in both sets is always a real edge-id projection.
#[derive(Default)]
struct ProjectionScan {
    edge_vars: BTreeSet<String>,
    element_id_args: BTreeSet<String>,
}

fn scan_program(scan: &mut ProjectionScan, program: &GqlProgram) {
    if let Some(body) = program
        .transaction_activity
        .as_ref()
        .and_then(|tx| tx.body.as_ref())
    {
        for statement in body.iter_statements() {
            scan_statement(scan, statement);
        }
    }
}

fn scan_statement(scan: &mut ProjectionScan, statement: &Statement) {
    match statement {
        Statement::Query(query) => scan_composite(scan, query),
        Statement::Insert(insert) => scan_insert(scan, insert),
        Statement::Set(set) => scan_set(scan, set),
        Statement::Delete(delete) => delete.items.iter().for_each(|e| scan_expr(scan, e)),
        // REMOVE names existing properties/labels; DDL, session commands, and the
        // EXPLAIN AUTHORIZATION diagnostic carries no element-id reads or
        // pattern bindings.
        Statement::Remove(_)
        | Statement::CreateSchema(_)
        | Statement::DropSchema(_)
        | Statement::CreateGraph(_)
        | Statement::DropGraph(_)
        | Statement::CreateGraphType(_)
        | Statement::DropGraphType(_)
        | Statement::AlterGraphType(_)
        | Statement::Session(_) => {}
        // This crate always enables `leaph-gql/gleaph`, so the diagnostic statement
        // exists here unconditionally; it names no element ids or bindings.
        Statement::ExplainAuthorization(_) => {}
    }
}

fn scan_composite(scan: &mut ProjectionScan, query: &CompositeQueryExpr) {
    scan_linear(scan, &query.left);
    for (_, linear) in &query.rest {
        scan_linear(scan, linear);
    }
}

fn scan_linear(scan: &mut ProjectionScan, linear: &LinearQueryStatement) {
    for binding in &linear.prefix_bindings {
        match &binding.initializer {
            ProcedureBindingInitializer::Query(query) => scan_composite(scan, query),
            ProcedureBindingInitializer::Expr(expr) => scan_expr(scan, expr),
            ProcedureBindingInitializer::Object(_) => {}
        }
    }
    for part in &linear.parts {
        scan_simple_part(scan, part);
    }
    match &linear.result {
        Some(ResultStatement::Return(returned)) => scan_return_body(scan, &returned.body),
        Some(ResultStatement::Select(selected)) => scan_select(scan, selected),
        Some(ResultStatement::Finish) | None => {}
    }
}

fn scan_simple_part(scan: &mut ProjectionScan, part: &SimpleQueryStatement) {
    match part {
        SimpleQueryStatement::Match(matched) => scan_graph_pattern(scan, &matched.pattern),
        SimpleQueryStatement::Filter(filtered) => scan_expr(scan, &filtered.condition),
        SimpleQueryStatement::Let(let_stmt) => let_stmt
            .bindings
            .iter()
            .for_each(|b| scan_expr(scan, &b.value)),
        SimpleQueryStatement::For(for_stmt) => scan_expr(scan, &for_stmt.list),
        SimpleQueryStatement::Search(search) => {
            scan_expr(scan, search.provider.query());
            scan_expr(scan, search.provider.limit());
            if let Some(filter) = search.provider.filter() {
                scan_expr(scan, filter);
            }
        }
        // Authorization statements are control-plane rows; they project nothing.
        SimpleQueryStatement::Grant(_) | SimpleQueryStatement::Revoke(_) => {}
        SimpleQueryStatement::OrderBy(order) => order
            .items
            .iter()
            .for_each(|item| scan_expr(scan, &item.expr)),
        SimpleQueryStatement::Limit(limit) => scan_expr(scan, &limit.count),
        SimpleQueryStatement::Offset(offset) => scan_expr(scan, &offset.count),
        SimpleQueryStatement::CallProcedure(call) => {
            call.args.iter().for_each(|arg| scan_expr(scan, arg));
        }
        SimpleQueryStatement::InlineProcedureCall(inline) => scan_composite(scan, &inline.body),
        SimpleQueryStatement::Focused { body, .. } => {
            if let Some(body) = body {
                scan_simple_part(scan, body);
            }
        }
        SimpleQueryStatement::Insert(insert) => scan_insert(scan, insert),
        SimpleQueryStatement::Merge(merge) => {
            scan_insert_path(scan, &merge.pattern);
            scan_set_items(scan, &merge.on_match);
            scan_set_items(scan, &merge.on_create);
        }
        SimpleQueryStatement::Set(set) => scan_set(scan, set),
        SimpleQueryStatement::Remove(_) => {}
        SimpleQueryStatement::Delete(delete) => {
            delete.items.iter().for_each(|e| scan_expr(scan, e));
        }
    }
}

fn scan_insert(scan: &mut ProjectionScan, insert: &InsertStatement) {
    for pattern in &insert.patterns {
        scan_insert_path(scan, pattern);
    }
}

fn scan_insert_path(scan: &mut ProjectionScan, pattern: &InsertPathPattern) {
    for element in &pattern.elements {
        let properties = match element {
            InsertElement::Node(node) => &node.properties,
            InsertElement::Edge(edge) => &edge.properties,
        };
        for setting in properties {
            scan_expr(scan, &setting.value);
        }
    }
}

fn scan_set(scan: &mut ProjectionScan, set: &SetStatement) {
    scan_set_items(scan, &set.items);
}

fn scan_set_items(scan: &mut ProjectionScan, items: &[SetItem]) {
    for item in items {
        match item {
            SetItem::Property { value, .. } | SetItem::AllProperties { value, .. } => {
                scan_expr(scan, value);
            }
            SetItem::Label { .. } => {}
        }
    }
}

fn scan_graph_pattern(scan: &mut ProjectionScan, pattern: &GraphPattern) {
    for path in &pattern.paths {
        path.extensions
            .iter()
            .for_each(|extension| scan_expr(scan, &extension.expr));
        scan_path_expr(scan, &path.expr);
    }
    if let Some(where_clause) = &pattern.where_clause {
        scan_expr(scan, where_clause);
    }
}

fn scan_path_expr(scan: &mut ProjectionScan, expr: &PathPatternExpr) {
    match expr {
        PathPatternExpr::Term(term) => scan_path_term(scan, term),
        PathPatternExpr::MultisetAlternation(terms) | PathPatternExpr::PatternUnion(terms) => {
            for term in terms {
                scan_path_term(scan, term);
            }
        }
    }
}

fn scan_path_term(scan: &mut ProjectionScan, term: &PathTerm) {
    term.factors
        .iter()
        .for_each(|factor| scan_path_primary(scan, &factor.primary));
}

fn scan_path_primary(scan: &mut ProjectionScan, primary: &PathPrimary) {
    match primary {
        PathPrimary::Node(node) => {
            scan_element_pattern(
                scan,
                node.properties.as_slice(),
                node.where_clause.as_deref(),
            );
        }
        PathPrimary::Edge(edge) => {
            // The MATCH-pattern edge position: this binding names an edge element id.
            scan_element_pattern(
                scan,
                edge.properties.as_slice(),
                edge.where_clause.as_deref(),
            );
            if let Some(variable) = &edge.variable {
                scan.edge_vars.insert(variable.clone());
            }
        }
        PathPrimary::Parenthesized {
            expr, where_clause, ..
        } => {
            scan_path_expr(scan, expr);
            if let Some(where_clause) = where_clause {
                scan_expr(scan, where_clause);
            }
        }
        PathPrimary::Simplified(_) => {}
    }
}

/// Shared node/edge-pattern walk: inline property values and inline WHERE conditions.
fn scan_element_pattern(
    scan: &mut ProjectionScan,
    properties: &[PropertySetting],
    where_clause: Option<&Expr>,
) {
    for setting in properties {
        scan_expr(scan, &setting.value);
    }
    if let Some(where_clause) = where_clause {
        scan_expr(scan, where_clause);
    }
}

fn scan_return_body(scan: &mut ProjectionScan, body: &ReturnBody) {
    match body {
        ReturnBody::Star => {}
        // Cypher-dialect construct; the cli enables leaph-gql's cypher feature.
        ReturnBody::NoBindings => {}
        ReturnBody::Items {
            items,
            group_by,
            having,
            order_by,
            limit,
            offset,
        } => {
            for item in items {
                scan_expr(scan, &item.expr);
            }
            scan_query_tail(
                scan,
                group_by.as_ref(),
                having.as_ref(),
                order_by.as_ref(),
                limit.as_ref(),
                offset.as_ref(),
            );
        }
    }
}

fn scan_select(scan: &mut ProjectionScan, selected: &SelectStatement) {
    match &selected.source {
        Some(SelectSource::GraphMatchList(matches)) => matches.iter().for_each(|m| {
            scan_graph_pattern(scan, &m.match_statement.pattern);
        }),
        Some(SelectSource::QuerySpecification(spec)) => match spec {
            SelectQuerySpecification::Nested(query) => scan_composite(scan, query),
            SelectQuerySpecification::GraphNested { query, .. } => scan_composite(scan, query),
        },
        None => {}
    }
    match &selected.body {
        SelectBody::Star {
            group_by,
            having,
            order_by,
            limit,
            offset,
        } => scan_query_tail(
            scan,
            group_by.as_ref(),
            having.as_ref(),
            order_by.as_ref(),
            limit.as_ref(),
            offset.as_ref(),
        ),
        SelectBody::Items {
            items,
            group_by,
            having,
            order_by,
            limit,
            offset,
        } => {
            for item in items {
                scan_expr(scan, &item.expr);
            }
            scan_query_tail(
                scan,
                group_by.as_ref(),
                having.as_ref(),
                order_by.as_ref(),
                limit.as_ref(),
                offset.as_ref(),
            );
        }
    }
}

fn scan_query_tail(
    scan: &mut ProjectionScan,
    group_by: Option<&GroupByClause>,
    having: Option<&Expr>,
    order_by: Option<&OrderByClause>,
    limit: Option<&LimitClause>,
    offset: Option<&OffsetClause>,
) {
    if let Some(group_by) = group_by {
        group_by.items.iter().for_each(|e| scan_expr(scan, e));
    }
    if let Some(having) = having {
        scan_expr(scan, having);
    }
    if let Some(order_by) = order_by {
        order_by
            .items
            .iter()
            .for_each(|item| scan_expr(scan, &item.expr));
    }
    if let Some(limit) = limit {
        scan_expr(scan, &limit.count);
    }
    if let Some(offset) = offset {
        scan_expr(scan, &offset.count);
    }
}

fn scan_expr(scan: &mut ProjectionScan, expr: &Expr) {
    match &expr.kind {
        ExprKind::ElementId(argument) => {
            let mut inner = argument;
            while let ExprKind::Paren(parenthesized) = &inner.kind {
                inner = parenthesized;
            }
            if let ExprKind::Variable(variable) = &inner.kind {
                scan.element_id_args.insert(variable.clone());
            }
        }
        // Subqueries carry their own patterns and bindings; the canonical child walker
        // stops at their boundary, so descend explicitly.
        ExprKind::ExistsSubquery(query) | ExprKind::ValueSubquery(query) => {
            scan_composite(scan, query);
        }
        ExprKind::ExistsPattern(pattern) => scan_graph_pattern(scan, pattern),
        _ => {}
    }
    for_each_immediate_child_expr(expr, |child| scan_expr(scan, child));
}

/// True when the stored record drifts from the local artifact's authored contract.
fn prepared_drift(artifact: &PreparedOperationArtifact, record: &PreparedOperationRecord) -> bool {
    if record.query != artifact.source {
        return true;
    }
    let Some(metadata) = &record.metadata else {
        // The CLI always registers with metadata; a metadata-less record was created outside it.
        return true;
    };
    if metadata.kind != artifact.kind {
        return true;
    }
    if artifact.sidecar.description.is_some()
        && metadata.description != artifact.sidecar.description
    {
        return true;
    }
    if metadata.allowed_sorts != artifact.sidecar.allowed_sorts {
        return true;
    }
    if metadata.supports_consistency != artifact.sidecar.supports_consistency
        || metadata.supports_idempotency != artifact.sidecar.supports_idempotency
    {
        return true;
    }
    false
}

fn validate_name(name: &str) -> Result<(), PreparedError> {
    let mut chars = name.chars();
    let valid = matches!(chars.next(), Some(first) if first.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if valid {
        Ok(())
    } else {
        Err(PreparedError::Name(name.to_owned()))
    }
}

fn read_source_checked(path: &Path) -> Result<Vec<u8>, PreparedError> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.len() as usize > MAX_PREPARED_SOURCE_BYTES {
        return Err(PreparedError::Gql(format!(
            "prepared source exceeds {MAX_PREPARED_SOURCE_BYTES} bytes"
        )));
    }
    fs::read(path).map_err(PreparedError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    fn temp_root() -> PathBuf {
        let nonce = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "gleaph-prepared-test-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temporary root");
        path
    }

    fn write_source(root: &Path, name: &str, source: &str) {
        fs::write(root.join(format!("{name}{GQL_EXTENSION}")), source).expect("write source");
    }

    fn write_sidecar(root: &Path, name: &str, toml: &str) {
        fs::write(root.join(format!("{name}{TOML_EXTENSION}")), toml).expect("write sidecar");
    }

    fn record(name: &str, source: &str, sidecar: &PreparedSidecar) -> PreparedOperationRecord {
        PreparedOperationRecord {
            query: source.to_owned(),
            metadata: Some(PreparedOperation {
                name: name.to_owned(),
                description: sidecar.description.clone(),
                kind: OperationKind::Query,
                parameters: vec![],
                result: ResultSchema { columns: vec![] },
                supports_consistency: sidecar.supports_consistency,
                supports_idempotency: sidecar.supports_idempotency,
                allowed_sorts: sidecar.allowed_sorts.clone(),
                text_fusion: None,
            }),
        }
    }

    struct FakePreparedTransport {
        records: HashMap<String, PreparedOperationRecord>,
        manifest: Result<PreparedManifest, RouterError>,
        prepare_results: VecDeque<Result<(), RouterError>>,
        run_results: VecDeque<Result<GqlQueryResult, RouterError>>,
        authorization_results: VecDeque<Result<(), RouterError>>,
        calls: Vec<String>,
        sent: Vec<Vec<PreparedRegistration>>,
        queries: Vec<(String, Vec<u8>, ReadMode)>,
        statements: Vec<String>,
    }

    impl FakePreparedTransport {
        fn new(records: HashMap<String, PreparedOperationRecord>) -> Self {
            Self {
                records,
                manifest: Err(RouterError::NotFound("no metadata".into())),
                prepare_results: VecDeque::new(),
                run_results: VecDeque::new(),
                authorization_results: VecDeque::new(),
                calls: Vec::new(),
                sent: Vec::new(),
                queries: Vec::new(),
                statements: Vec::new(),
            }
        }

        fn with_manifest(mut self, operations: Vec<String>) -> Self {
            self.manifest = Ok(PreparedManifest {
                manifest_version: 1,
                graph: gleaph_prepared_api::GraphIdentity {
                    id: "default".into(),
                    name: None,
                },
                operations: operations
                    .into_iter()
                    .map(|name| PreparedOperation {
                        name,
                        description: None,
                        kind: OperationKind::Query,
                        parameters: vec![],
                        result: ResultSchema { columns: vec![] },
                        supports_consistency: false,
                        supports_idempotency: false,
                        allowed_sorts: vec![],
                        text_fusion: None,
                    })
                    .collect(),
            });
            self
        }

        fn with_prepare_results(mut self, results: Vec<Result<(), RouterError>>) -> Self {
            self.prepare_results = results.into();
            self
        }

        fn with_run_results(mut self, results: Vec<Result<GqlQueryResult, RouterError>>) -> Self {
            self.run_results = results.into();
            self
        }
    }

    impl PreparedTransport for FakePreparedTransport {
        fn get_prepared(
            &mut self,
            name: &str,
        ) -> Result<Result<PreparedOperationRecord, RouterError>, String> {
            self.calls.push(format!("get_prepared:{name}"));
            Ok(match self.records.get(name) {
                Some(record) => Ok(record.clone()),
                None => Err(RouterError::NotFound(name.to_owned())),
            })
        }

        fn list_prepared(&mut self) -> Result<Result<PreparedManifest, RouterError>, String> {
            self.calls.push("list_prepared".into());
            Ok(self.manifest.clone())
        }

        fn prepare(
            &mut self,
            operations: &[PreparedRegistration],
        ) -> Result<Result<(), RouterError>, String> {
            self.sent.push(operations.to_vec());
            self.calls.push(format!("prepare:{}", operations.len()));
            Ok(self.prepare_results.pop_front().unwrap_or(Ok(())))
        }

        fn drop_prepared(&mut self, name: &str) -> Result<Result<(), RouterError>, String> {
            self.calls.push(format!("drop_prepared:{name}"));
            Ok(Ok(()))
        }

        fn run_query(
            &mut self,
            name: &str,
            params: Vec<u8>,
            read_mode: &ReadMode,
        ) -> Result<Result<GqlQueryResult, RouterError>, String> {
            self.calls.push(format!("prepared_query:{name}"));
            self.queries
                .push((name.to_owned(), params, read_mode.clone()));
            Ok(self.run_results.pop_front().unwrap_or_else(|| {
                panic!("unexpected prepared_query:{name}; queue a result first")
            }))
        }

        fn authorization_statement(
            &mut self,
            statement: &str,
        ) -> Result<Result<(), RouterError>, String> {
            self.statements.push(statement.to_owned());
            Ok(self.authorization_results.pop_front().unwrap_or(Ok(())))
        }
    }

    #[test]
    fn discover_rejects_symlinks_extra_files_and_invalid_names() {
        let root = temp_root();
        write_source(&root, "good-name", "MATCH (n) RETURN n");
        // Symlink rejection.
        std::os::unix::fs::symlink(root.join("good-name.gql"), root.join("link.gql"))
            .expect("symlink");
        let error = discover(&root).expect_err("symlink must be rejected");
        assert!(error.to_string().contains("symlinks"));
        fs::remove_file(root.join("link.gql")).expect("remove symlink");
        // Extra file rejection.
        write_sidecar(&root, "orphan", "description = \"x\"\n");
        let error = discover(&root).expect_err("orphan sidecar must be rejected");
        assert!(error.to_string().contains("no matching source"));
        fs::remove_file(root.join("orphan.toml")).expect("remove orphan");
        // Invalid name rejection.
        write_source(&root, "BadName", "MATCH (n) RETURN n");
        let error = discover(&root).expect_err("uppercase name must be rejected");
        assert!(matches!(error, PreparedError::Name(_)));
        fs::remove_file(root.join("BadName.gql")).expect("remove bad name");
        // Unexpected file rejection.
        fs::write(root.join("notes.txt"), "x\n").expect("write notes");
        let error = discover(&root).expect_err("notes.txt must be rejected");
        assert!(error.to_string().contains("unexpected"));
    }

    #[test]
    fn discover_loads_sidecar_and_classifies_kind() {
        let root = temp_root();
        write_source(&root, "read-query", "MATCH (n) RETURN n");
        write_source(&root, "write-op", "MATCH (n) RETURN n NEXT INSERT (m)");
        write_sidecar(
            &root,
            "read-query",
            "description = \"Reads things\"\n[[allowed_sorts]]\nkey = \"name\"\nlabel = \"Name\"\n",
        );
        let artifacts = discover(&root).expect("discover");
        assert_eq!(artifacts.len(), 2);
        let read = artifacts
            .iter()
            .find(|artifact| artifact.name == "read-query")
            .expect("read-query");
        assert_eq!(read.kind, OperationKind::Query);
        assert_eq!(read.sidecar.description.as_deref(), Some("Reads things"));
        assert_eq!(read.sidecar.allowed_sorts.len(), 1);
        assert_eq!(read.sidecar.allowed_sorts[0].key, "name");
        let write = artifacts
            .iter()
            .find(|artifact| artifact.name == "write-op")
            .expect("write-op");
        assert_eq!(write.kind, OperationKind::Update);
    }

    #[test]
    fn discover_rejects_invalid_sidecar_toml() {
        let root = temp_root();
        write_source(&root, "op", "MATCH (n) RETURN n");
        write_sidecar(&root, "op", "unknown_field = 1\n");
        let error = discover(&root).expect_err("deny_unknown_fields sidecar must fail");
        assert!(matches!(error, PreparedError::Sidecar(_)));
    }

    #[test]
    fn new_writes_template_atomically_and_rejects_existing() {
        let root = temp_root();
        let artifact = new(&root, "my-op", "My operation").expect("new");
        assert_eq!(artifact.name, "my-op");
        assert_eq!(
            fs::read_to_string(root.join("my-op.gql")).expect("read template"),
            "/// My operation\nMATCH (n) RETURN n\n"
        );
        let error = new(&root, "my-op", "again").expect_err("existing must fail");
        assert!(error.to_string().contains("already exists"));
    }

    #[test]
    fn new_rejects_invalid_names() {
        let root = temp_root();
        for name in ["BadName", "9starts", "with space", ""] {
            assert!(matches!(
                new(&root, name, "").expect_err("invalid name"),
                PreparedError::Name(_)
            ));
        }
    }

    #[test]
    fn status_reports_missing_drift_up_to_date_and_remote_only() {
        let root = temp_root();
        let source = "MATCH (n) RETURN n";
        write_source(&root, "same", source);
        write_source(&root, "changed", source);
        write_source(&root, "absent-here", source);
        let sidecar = PreparedSidecar {
            description: Some("Same op".into()),
            ..PreparedSidecar::default()
        };
        let mut records = HashMap::new();
        records.insert("same".into(), record("same", source, &sidecar));
        records.insert(
            "changed".into(),
            record(
                "changed",
                "MATCH (n) RETURN n AS name",
                &PreparedSidecar::default(),
            ),
        );
        // "same" sidecar description must match storage; give it the same sidecar.
        write_sidecar(&root, "same", "description = \"Same op\"\n");
        let mut transport = FakePreparedTransport::new(records).with_manifest(vec![
            "same".into(),
            "changed".into(),
            "remote-only-op".into(),
        ]);
        let status = status(&root, &mut transport).expect("status");
        assert_eq!(status.up_to_date, vec!["same"]);
        assert_eq!(status.missing, vec!["absent-here"]);
        assert_eq!(status.drift, vec!["changed"]);
        assert_eq!(status.remote_only, vec!["remote-only-op"]);
        // The wrong implementation that never consults get_prepared would leave calls empty.
        for name in ["same", "changed", "absent-here"] {
            assert!(
                transport
                    .calls
                    .iter()
                    .any(|call| call == &format!("get_prepared:{name}")),
                "status must consult get_prepared for {name}"
            );
        }
    }

    #[test]
    fn status_flags_sidecar_only_drift() {
        let root = temp_root();
        let source = "MATCH (n) RETURN n";
        write_source(&root, "op", source);
        // Storage has a sort; the local sidecar differs -> drift even with identical bytes.
        let stored = PreparedSidecar {
            allowed_sorts: vec![SortKey {
                key: "name".into(),
                label: Some("Name".into()),
            }],
            ..PreparedSidecar::default()
        };
        let mut records = HashMap::new();
        records.insert("op".into(), record("op", source, &stored));
        let mut transport = FakePreparedTransport::new(records);
        let status = status(&root, &mut transport).expect("status");
        assert_eq!(status.drift, vec!["op"]);
        assert!(status.up_to_date.is_empty());
    }

    #[test]
    fn status_treats_metadata_less_record_as_drift() {
        let root = temp_root();
        let source = "MATCH (n) RETURN n";
        write_source(&root, "op", source);
        let mut records = HashMap::new();
        records.insert(
            "op".into(),
            PreparedOperationRecord {
                query: source.into(),
                metadata: None,
            },
        );
        let mut transport = FakePreparedTransport::new(records);
        let status = status(&root, &mut transport).expect("status");
        assert_eq!(status.drift, vec!["op"]);
    }

    #[test]
    fn apply_chunks_envelopes_and_converges() {
        let root = temp_root();
        for index in 0..40 {
            write_source(&root, &format!("op-{index:02}"), "MATCH (n) RETURN n");
        }
        let mut transport = FakePreparedTransport::new(HashMap::new());
        let outcome = apply(&root, &mut transport).expect("apply");
        assert_eq!(outcome.registered.len(), 40);
        assert_eq!(
            transport
                .calls
                .iter()
                .filter(|call| call.starts_with("prepare:"))
                .count(),
            2,
            "40 operations must chunk into two prepare calls"
        );
        assert!(transport.calls.contains(&"prepare:32".to_string()));
        assert!(transport.calls.contains(&"prepare:8".to_string()));
        // Every sent envelope carries Some metadata: the CLI never registers with None because
        // list_prepared (the codegen input) surfaces metadata-bearing records only.
        let sent: Vec<&PreparedRegistration> = transport.sent.iter().flatten().collect();
        assert_eq!(sent.len(), 40, "all 40 envelopes must be sent");
        assert!(
            sent.iter()
                .all(|registration| registration.metadata.is_some()),
            "every envelope must carry Some metadata"
        );
    }

    #[test]
    fn apply_on_missing_dir_is_a_no_op() {
        let missing = std::env::temp_dir().join(format!(
            "gleaph-prepared-missing-{}-{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        let mut transport = FakePreparedTransport::new(HashMap::new());
        let outcome = apply(&missing, &mut transport).expect("missing dir is a no-op");
        assert!(outcome.registered.is_empty());
        assert!(transport.calls.is_empty());
    }

    #[test]
    fn apply_propagates_batch_error_and_empty_dir_is_no_op() {
        let root = temp_root();
        write_source(&root, "op", "MATCH (n) RETURN n");
        let mut transport =
            FakePreparedTransport::new(HashMap::new()).with_prepare_results(vec![Err(
                RouterError::InvalidArgument("prepared op 'op': boom".into()),
            )]);
        let error = apply(&root, &mut transport).expect_err("batch error must propagate");
        assert!(error.to_string().contains("prepared op 'op'"));

        let empty = temp_root();
        let mut transport = FakePreparedTransport::new(HashMap::new());
        let outcome = apply(&empty, &mut transport).expect("empty dir is a no-op");
        assert!(outcome.registered.is_empty());
        assert!(transport.calls.is_empty());
    }

    #[test]
    fn drop_issues_exactly_one_call() {
        let mut transport = FakePreparedTransport::new(HashMap::new());
        drop("my-op", &mut transport).expect("drop");
        assert_eq!(transport.calls, vec!["drop_prepared:my-op".to_string()]);
    }

    // ──── prepared publish / unpublish ────

    #[test]
    fn publication_statements_match_the_router_grant_grammar() {
        assert_eq!(
            publication_statement("citation-reach", true).expect("grant"),
            "GRANT EXECUTE ON PREPARED QUERY \"citation-reach\" TO PUBLIC"
        );
        assert_eq!(
            publication_statement("citation-reach", false).expect("revoke"),
            "REVOKE EXECUTE ON PREPARED QUERY \"citation-reach\" FROM PUBLIC"
        );
    }

    #[test]
    fn publication_rejects_invalid_names_before_any_transport_use() {
        let mut transport = FakePreparedTransport::new(HashMap::new());
        assert!(matches!(
            publish("Bad_Name", &mut transport),
            Err(PreparedError::Name(_))
        ));
        assert!(
            transport.statements.is_empty(),
            "no statement may be built or sent for an invalid name"
        );
    }

    #[test]
    fn publish_sends_the_exact_grant_statement_to_the_authorization_entrypoint() {
        let mut transport = FakePreparedTransport::new(HashMap::new());
        publish("shortest-path", &mut transport).expect("publish");
        assert_eq!(
            transport.statements.as_slice(),
            ["GRANT EXECUTE ON PREPARED QUERY \"shortest-path\" TO PUBLIC"]
        );
    }

    #[test]
    fn unpublish_sends_the_exact_revoke_statement() {
        let mut transport = FakePreparedTransport::new(HashMap::new());
        unpublish("shortest-path", &mut transport).expect("unpublish");
        assert_eq!(
            transport.statements.as_slice(),
            ["REVOKE EXECUTE ON PREPARED QUERY \"shortest-path\" FROM PUBLIC"]
        );
    }

    #[test]
    fn publication_statements_parse_with_the_production_gql_parser() {
        // Pins the quoted-identifier form against the production lexer/parser: the bare
        // hyphenated name splits at `-` and is rejected live (GAP-2026-08-24-005), while
        // the quoted form rides `expect_ident`'s QuotedIdent arm.
        for statement in [
            publication_statement("citation-reach", true).expect("grant"),
            publication_statement("citation-reach", false).expect("revoke"),
            publication_statement("team-readable-documents", true).expect("grant"),
        ] {
            assert!(
                leaph_gql::parser::parse(&statement).is_ok(),
                "publication statement must parse: {statement}"
            );
        }
    }

    #[test]
    fn publication_surfaces_router_not_found_with_its_reason() {
        let mut transport = FakePreparedTransport::new(HashMap::new());
        transport
            .authorization_results
            .push_back(Err(RouterError::NotFound(
                "prepared query \"ghost\"".into(),
            )));
        let error = publish("ghost", &mut transport).expect_err("missing op must fail");
        match error {
            PreparedError::Message(text) => {
                assert!(text.contains("not found"), "{text}");
                assert!(text.contains(r#"prepared query "ghost""#), "{text}");
            }
            other => panic!("expected Message, got {other:?}"),
        }
    }

    #[test]
    fn publication_surfaces_not_authorized_distinctly_from_not_found() {
        let mut transport = FakePreparedTransport::new(HashMap::new());
        transport
            .authorization_results
            .push_back(Err(RouterError::NotAuthorized));
        let error = unpublish("secret-op", &mut transport).expect_err("non-owner must fail");
        let text = error.to_string();
        assert!(text.contains("NotAuthorized"), "{text}");
        assert!(!text.contains("not found"), "{text}");
    }

    #[test]
    fn build_registration_always_sends_some_metadata() {
        let artifact = PreparedOperationArtifact {
            name: "op".into(),
            source: "MATCH (n) RETURN n".into(),
            sidecar: PreparedSidecar::default(),
            kind: OperationKind::Query,
            text_fusion: None,
        };
        let registration = build_registration(&artifact);
        let metadata = registration.metadata.expect("metadata must be Some");
        assert_eq!(metadata.name, "op");
        assert_eq!(metadata.kind, OperationKind::Query);
    }

    // ──── prepared run ────

    use gleaph_gql_ic_wire::GqlWireRow;

    /// A result whose materialized rows carry one text column and one numeric column.
    fn sample_rows_result() -> GqlQueryResult {
        let rows = GqlWireRows {
            rows: vec![
                GqlWireRow {
                    columns: vec![
                        (
                            "name".to_owned(),
                            GqlWireValue::Text("Graph databases".into()),
                        ),
                        ("depth".to_owned(), GqlWireValue::Uint64(3)),
                    ],
                },
                GqlWireRow {
                    columns: vec![
                        ("name".to_owned(), GqlWireValue::Text("GQL".into())),
                        ("depth".to_owned(), GqlWireValue::Uint64(1)),
                    ],
                },
            ],
        }
        .encode_blob()
        .expect("encode rows blob");
        GqlQueryResult {
            row_count: 2,
            rows_blob: Some(rows),
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: None,
            next_page: None,
            decimal_scales: None,
        }
    }

    #[test]
    fn run_returns_result_and_table_renders_aligned_columns() {
        let mut transport = FakePreparedTransport::new(HashMap::new())
            .with_run_results(vec![Ok(sample_rows_result())]);
        let params = encode_run_params(parse_run_params(&[]).expect("no params")).expect("encode");
        let result = run(
            "variable-length-reach",
            params,
            ReadMode::Eventual,
            &mut transport,
        )
        .expect("run");
        assert_eq!(result.row_count, 2);
        assert_eq!(
            transport.calls,
            vec!["prepared_query:variable-length-reach"]
        );

        let table = render_rows_table(&result).expect("table");
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 3, "header plus two rows");
        assert!(lines[0].starts_with("name"));
        // Column alignment: both name cells start at the same offset.
        let name_offset = lines[0].find("name").expect("header name");
        assert_eq!(
            lines[1].find("Graph databases").expect("row cell"),
            name_offset
        );
        assert_eq!(lines[2].find("GQL").expect("second row cell"), name_offset);
    }

    #[test]
    fn run_surfaces_unknown_operation_not_found_verbatim() {
        let missing = "prepared query \"nope\"";
        let mut transport = FakePreparedTransport::new(HashMap::new())
            .with_run_results(vec![Err(RouterError::NotFound(missing.into()))]);
        let error = run("nope", Vec::new(), ReadMode::Eventual, &mut transport)
            .expect_err("unknown operation must fail");
        let rendered = error.to_string();
        assert!(
            rendered.contains(missing),
            "the Router NotFound message must surface verbatim: {rendered}"
        );
    }

    #[test]
    fn run_params_round_trip_through_the_router_codec() {
        let pairs = [
            r#"name="Graph databases""#.to_owned(),
            "depth=3".to_owned(),
            "tags=[\"a\",\"b\"]".to_owned(),
            "ratio=0.5".to_owned(),
            "flag=true".to_owned(),
        ];
        let parsed = parse_run_params(&pairs).expect("parse");
        let blob = encode_run_params(parsed).expect("encode");

        // Decode with the exact Router-side decoder to prove byte-level agreement.
        let decoded = gleaph_gql_ic::decode_gql_params_blob(&blob).expect("router decode");
        assert_eq!(
            decoded.get("name").expect("name param"),
            &GqlValue::Text("Graph databases".into())
        );
        assert_eq!(
            decoded.get("depth").expect("depth param"),
            &GqlValue::Int64(3)
        );
        assert_eq!(
            decoded.get("tags").expect("tags param"),
            &GqlValue::List(vec![GqlValue::Text("a".into()), GqlValue::Text("b".into())])
        );
        assert_eq!(
            decoded.get("ratio").expect("ratio param"),
            &GqlValue::Float64(0.5)
        );
        assert_eq!(
            decoded.get("flag").expect("flag param"),
            &GqlValue::Bool(true)
        );
    }

    #[test]
    fn run_plumbs_at_least_token_into_the_outgoing_call() {
        let token = MutationToken {
            mutation_id: gleaph_graph_kernel::plan_exec::MutationId::new(7),
            shards: vec![gleaph_graph_kernel::plan_exec::MutationTokenShard {
                shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
                label_stats_seq: None,
            }],
        };
        let mut transport = FakePreparedTransport::new(HashMap::new())
            .with_run_results(vec![Err(RouterError::NotAuthorized)]);
        let params = encode_run_params(parse_run_params(&["id=42".to_owned()]).expect("params"))
            .expect("encode");
        let error = run(
            "some-op",
            params.clone(),
            ReadMode::AtLeast(token.clone()),
            &mut transport,
        )
        .expect_err("queued verdict must propagate");
        assert!(error.to_string().contains("not authorized"));

        // The wrong implementation that drops the caller-selected read mode would capture
        // Eventual here instead of the token.
        let (sent_name, sent_params, sent_mode) = transport.queries[0].clone();
        assert_eq!(sent_name, "some-op");
        assert_eq!(sent_params, params);
        assert_eq!(sent_mode, ReadMode::AtLeast(token));
    }

    #[test]
    fn parse_run_params_rejects_invalid_input_before_any_call() {
        // Missing '=' separator.
        assert!(parse_run_params(&["just-a-name".to_owned()]).is_err());
        // Empty parameter name.
        assert!(parse_run_params(&["=1".to_owned()]).is_err());
        // Unparsable value.
        let error = parse_run_params(&["x={not json}".to_owned()]).expect_err("unparsable");
        assert!(error.to_string().contains("not a JSON scalar or array"));
        // Duplicate names.
        let error = parse_run_params(&["x=1".to_owned(), "x=2".to_owned()])
            .expect_err("duplicate must fail");
        assert!(error.to_string().contains("duplicate --param name"));
        // Object values are out of scope.
        let error = parse_run_params(&["x={\"a\":1}".to_owned()]).expect_err("object value");
        assert!(error.to_string().contains("objects are not accepted"));
    }

    #[test]
    fn binary_run_params_decode_standard_base64() {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode([0u8, 1, 2, 255]);
        let parsed = parse_run_param_bytes(&[format!("vector={encoded}")]).expect("bytes");
        assert_eq!(
            parsed,
            vec![("vector".to_owned(), GqlValue::Bytes(vec![0, 1, 2, 255]))]
        );
        assert!(parse_run_param_bytes(&["vector=not base64!".to_owned()]).is_err());
        assert!(parse_run_param_bytes(&["=AAAA".to_owned()]).is_err());
        assert!(parse_run_param_bytes(&["x=AAAA".to_owned(), "x=AAAA".to_owned()]).is_err());
    }

    #[test]
    fn parse_read_mode_selects_eventual_at_least_and_rejects_unknown() {
        assert_eq!(
            parse_read_mode(&["eventual".to_owned()]).expect("eventual"),
            ReadMode::Eventual
        );
        let token_json = r#"{"mutation_id":9,"shards":[{"shard_id":2,"label_stats_seq":null}]}"#;
        let mode = parse_read_mode(&["at-least".to_owned(), token_json.to_owned()])
            .expect("at-least with token");
        let ReadMode::AtLeast(token) = &mode else {
            panic!("expected AtLeast, got {mode:?}");
        };
        assert_eq!(token.mutation_id, 9);

        assert!(
            parse_read_mode(&["at-least".to_owned()]).is_err(),
            "missing token"
        );
        assert!(
            parse_read_mode(&["strong".to_owned()]).is_err(),
            "unknown mode must be rejected"
        );
        assert!(
            parse_read_mode(&[]).is_err(),
            "an absent --read-mode value must not resolve"
        );
    }

    #[test]
    fn tables_and_json_rows_write_decimals_with_their_columns_digits() {
        let value: leaph_gql::types::Decimal = "2.5".parse().expect("decimal");
        let wire = GqlWireRows {
            rows: vec![GqlWireRow {
                columns: vec![(
                    "price".to_owned(),
                    GqlWireValue::Decimal(value.to_bytes().as_slice().to_vec()),
                )],
            }],
        };
        let scales = [DecimalScale {
            column: "price".to_owned(),
            scale: 2,
        }];
        assert_eq!(
            render_wire_rows_table(&wire, &scales).expect("table"),
            "price\n2.50 "
        );
        assert_eq!(
            wire_rows_json(&wire, &scales).expect("json"),
            [serde_json::json!({"price": "2.50"})]
        );
        assert_eq!(
            wire_rows_json(&wire, &[]).expect("json"),
            [serde_json::json!({"price": "2.5"})]
        );
    }

    #[test]
    fn render_json_prints_the_raw_payload_and_empty_results_render_no_table() {
        let json = render_json(&sample_rows_result()).expect("json");
        assert!(json.contains("\"row_count\": 2"), "{json}");
        assert!(json.contains("\"rows_blob\""), "{json}");

        // A count-only result renders no table rather than an empty grid.
        let count_only = GqlQueryResult {
            row_count: 5,
            rows_blob: None,
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: None,
            next_page: None,
            decimal_scales: None,
        };
        assert_eq!(
            render_rows_table(&count_only).expect("count-only table"),
            String::new()
        );
        let empty_rows = GqlQueryResult {
            row_count: 0,
            rows_blob: Some(GqlWireRows::default().encode_blob().expect("encode")),
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: None,
            next_page: None,
            decimal_scales: None,
        };
        assert_eq!(
            render_rows_table(&empty_rows).expect("empty table"),
            String::new()
        );
    }

    // ──── edge element-id projection guidance ────

    #[test]
    fn edge_element_id_projection_warns_with_op_and_variable_names() {
        // The citation-reach demo shape: a MATCH-bound edge variable projected alongside a
        // vertex projection; only the edge variable is reported.
        let source = "MATCH (src:Document)-[e:CITES]->{1,3}(dst:Document)\n\
                      RETURN ELEMENT_ID(dst) AS document_id, ELEMENT_ID(e) AS cite_edge_id";
        let vars = projected_edge_element_ids(source);
        assert_eq!(vars, BTreeSet::from(["e".to_owned()]));
        let text = edge_element_id_warning("citation-reach", &vars);
        // The op name and the offending variable are reported as quoted identifiers.
        assert!(text.contains("'citation-reach'"), "{text}");
        assert!(text.contains("'e'"), "{text}");
        // The vertex variable stays unreported even though ELEMENT_ID(dst) is present.
        assert!(!text.contains("'dst'"), "{text}");
    }

    #[test]
    fn edge_variable_bound_but_only_vertex_projected_warns_nothing() {
        // The variable-length-reach demo shape: an edge variable is bound by the pattern,
        // but the projections name vertices only — no warning may fire for `e`.
        let source = "MATCH (a:Concept)<-[e:RELATED_TO]-{1,3}(b:Concept)\n\
                      RETURN DISTINCT b.name AS concept, ELEMENT_ID(b) AS concept_id";
        assert!(projected_edge_element_ids(source).is_empty());
    }

    #[test]
    fn source_without_element_id_warns_nothing() {
        let source = "MATCH (t:Team {name: 'Platform'})<-[:BELONGS_TO]-(p:Person)\n\
                      WHERE t.name IS NOT NULL\n\
                      RETURN p.name AS member ORDER BY member LIMIT 10";
        assert!(projected_edge_element_ids(source).is_empty());
    }
}

#[cfg(test)]
mod expansion_tests {
    use super::*;

    fn artifact(source: &str) -> PreparedOperationArtifact {
        PreparedOperationArtifact {
            name: "citation-reach".into(),
            source: source.into(),
            sidecar: PreparedSidecar::default(),
            kind: OperationKind::Query,
            text_fusion: None,
        }
    }

    #[test]
    fn text_fusion_directive_parses_properties_and_is_stripped_from_description() {
        let source =
            "/// Fused search.\n/// @text-fusion body,title\nMATCH (d:Document) RETURN d\n";
        let directive = text_fusion_directive(source)
            .expect("parse")
            .expect("directive");
        assert_eq!(
            directive.properties,
            vec!["body".to_owned(), "title".to_owned()]
        );
        let artifact = classify_artifact(RawArtifact {
            name: "doc-search".into(),
            source: source.into(),
            sidecar: PreparedSidecar::default(),
        })
        .expect("artifact");
        assert_eq!(artifact.text_fusion, Some(directive));
        let registration = build_registration(&artifact);
        let metadata = registration.metadata.expect("metadata");
        assert_eq!(
            metadata.text_fusion,
            Some(vec!["body".to_owned(), "title".to_owned()])
        );
        assert_eq!(
            leading_doc_comment(&strip_expansion_directives(source)).as_deref(),
            Some("Fused search."),
            "@text-fusion must not leak into the description"
        );
    }

    #[test]
    fn text_fusion_directive_rejects_invalid_lists() {
        for source in [
            "/// @text-fusion body\nMATCH (d:Document) RETURN d\n",
            "/// @text-fusion body,body\nMATCH (d:Document) RETURN d\n",
            "/// @text-fusion body,bad name\nMATCH (d:Document) RETURN d\n",
            "/// @text-fusion body,title\n/// @text-fusion body,title\nMATCH (d:Document) RETURN d\n",
        ] {
            assert!(text_fusion_directive(source).is_err(), "{source:?}");
        }
        assert_eq!(
            text_fusion_directive("MATCH (d:Document) RETURN d\n").expect("parse"),
            None
        );
    }

    #[test]
    fn leading_doc_comment_joins_lines() {
        let source = "/// First line.\n/// Second line.\nMATCH (n) RETURN n\n";
        assert_eq!(
            leading_doc_comment(source).as_deref(),
            Some("First line. Second line.")
        );
        assert_eq!(leading_doc_comment("MATCH (n) RETURN n"), None);
    }

    #[test]
    fn expansion_directive_parses_inclusive_bounds() {
        let directives = expansion_directives(
            "/// Reach.\n/// @expand depth 1..3\nMATCH (a)-[e:CITES]->{1,$depth}(b) RETURN b",
        )
        .expect("directives");
        assert_eq!(
            directives,
            vec![ExpansionDirective {
                param: "depth".into(),
                min: 1,
                max: 3,
            }]
        );
    }

    #[test]
    fn expand_artifact_substitutes_literal_variants() {
        let variants = expand_artifact(artifact(
            "/// Citation reach.\n/// @expand depth 1..3\nMATCH (a)-[e:CITES]->{1,$depth}(b) RETURN b",
        ))
        .expect("expand");
        let names: Vec<&str> = variants
            .iter()
            .map(|variant| variant.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "citation-reach-depth-1",
                "citation-reach-depth-2",
                "citation-reach-depth-3"
            ]
        );
        assert!(variants[1].source.contains("{1,2}"));
        assert!(!variants[1].source.contains("$depth"));
        assert!(!variants[1].source.contains("@expand"));
        assert_eq!(
            variants[1].sidecar.description.as_deref(),
            Some("Citation reach. (depth = 2)")
        );
    }

    #[test]
    fn expand_artifact_without_directive_is_unchanged() {
        let variants = expand_artifact(artifact("MATCH (n) RETURN n")).expect("expand");
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].name, "citation-reach");
        assert_eq!(variants[0].source, "MATCH (n) RETURN n");
    }

    #[test]
    fn expand_artifact_rejects_invalid_directives() {
        let missing = expand_artifact(artifact(
            "/// @expand depth 1..3\nMATCH (a)-[e:CITES]->{1,2}(b) RETURN b",
        ))
        .expect_err("parameter must appear");
        assert!(missing.to_string().contains("does not appear"));

        let bad_range = expand_artifact(artifact("/// @expand depth 3..1\nMATCH (n) RETURN n"))
            .expect_err("range");
        assert!(bad_range.to_string().contains("empty"));

        let multiple = expand_artifact(artifact(
            "/// @expand depth 1..2\n/// @expand hops 2..3\nMATCH (n) RETURN n",
        ))
        .expect_err("one directive");
        assert!(multiple.to_string().contains("one parameter"));
    }
}
