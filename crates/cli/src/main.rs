//! The top-level Gleaph command-line interface.

#![expect(
    clippy::fn_params_excessive_bools,
    clippy::needless_pass_by_value,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use clap::{CommandFactory, Parser, Subcommand};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use thiserror::Error;

use gleaph_cli::{
    ask, ask_config, auth,
    config::{self, ConfigEnv, DirKey, LoadedConfig},
    embed, gql, grants, identity,
    load::{self, LoadArgs, LoadError},
    migration::{self, MigrationDirArgs, MigrationError},
    network,
    prepared::{self, PreparedDirArgs, RouterPreparedTransport},
    remote, search_tune, text_index, vector,
};
use gleaph_graph_kernel::plan_exec::ReadMode;

#[derive(Debug, Error)]
enum CliError {
    #[error(transparent)]
    Codegen(#[from] gleaph_codegen::CodegenError),
    #[error(transparent)]
    Migration(#[from] MigrationError),
    #[error(transparent)]
    Prepared(#[from] prepared::PreparedError),
    #[error(transparent)]
    Ask(#[from] ask::AskError),
    #[error(transparent)]
    AskConfig(#[from] ask_config::ConfigError),
    #[error(transparent)]
    Grants(#[from] grants::GrantsError),
    #[error(transparent)]
    Vector(#[from] vector::VectorError),
    #[error(transparent)]
    Load(#[from] LoadError),
    #[error(transparent)]
    Embed(#[from] embed::EmbedError),
    #[error(transparent)]
    Config(#[from] config::ConfigError),
    /// Argument parsing or dispatch failures.
    #[error("{0}")]
    Message(String),
}

impl CliError {
    fn exit_code(&self) -> u8 {
        match self {
            CliError::Load(error) => error.exit_code(),
            CliError::Embed(error) => error.exit_code(),
            _ => 1,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "gleaph", about = "Gleaph command-line tools")]
struct Cli {
    #[command(subcommand)]
    command: TopLevelCommand,
}

#[derive(Debug, Subcommand)]
enum TopLevelCommand {
    /// Generate typed prepared-query clients and adapters.
    Codegen(gleaph_codegen::CodegenArgs),
    /// Validate, plan, and apply immutable schema migrations.
    #[command(subcommand)]
    Migration(MigrationCommand),
    /// Load initial vertices and edges into an existing logical graph (`--mode update`
    /// applies vertex property SET/REMOVE rows instead of inserting).
    Load(LoadArgs),
    /// Push deterministic vertex embeddings into a registered vector index.
    #[command(subcommand)]
    Embed(EmbedCommand),
    /// Register prepared queries from local .gql files.
    #[command(subcommand)]
    Prepared(PreparedCommand),
    /// Apply the declarative data-plane grant policy.
    #[command(subcommand)]
    Grants(grants::GrantsCommand),
    /// Vector dispatch fleet controls.
    #[command(subcommand)]
    Vector(vector::VectorCommand),
    /// Resolve the caller's principal and store the active session.
    Login(LoginArgs),
    /// Register an Account for the caller's principal.
    Signup(SignupArgs),
    /// Manage Gleaph identities.
    #[command(subcommand)]
    Identity(IdentityCommand),
    /// Start a local IC network and deploy the platform canisters.
    #[command(subcommand)]
    Network(NetworkCommand),
    /// Read one TEXT index definition and its canister counters.
    TextIndex(text_index::TextIndexArgs),
    /// Run one read-only GQL query through Router.
    Gql(gql::GqlArgs),
    /// Tune a vector index's search weights to labelled questions.
    #[command(subcommand)]
    Search(SearchCommand),
    /// Answer a natural-language question by executing a read-only prepared query.
    Ask(ask::AskArgs),
    /// Interpret a natural-language question without executing anything.
    Interpret(ask::AskArgs),
    /// Read or configure ask behavior for a graph.
    #[command(subcommand)]
    Config(ask_config::ConfigCommand),
}

#[derive(Debug, Subcommand)]
enum NetworkCommand {
    /// Start the local network and deploy Account/Provision, writing the mapping.
    Start(NetworkStartArgs),
    /// Stop a background network.
    Stop(NetworkStopArgs),
    /// Report the status of a background network.
    Status(NetworkStopArgs),
}

#[derive(Debug, clap::Args)]
struct NetworkStopArgs {
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(short = 'n', long, value_name = "NETWORK", default_value = "local")]
    network: String,
}

#[derive(Debug, clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each field is an independent command-line switch"
)]
struct NetworkStartArgs {
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(short = 'n', long, value_name = "NETWORK", default_value = "local")]
    network: String,
    /// Path to the Account canister wasm. Defaults to `gleaph_account.wasm` inside the
    /// auto-discovered platform wasm directory (see --platform-wasm-dir).
    #[arg(long, value_name = "PATH")]
    account_wasm: Option<PathBuf>,
    /// Path to the Provision canister wasm. Defaults to `gleaph_provision.wasm` inside the
    /// auto-discovered platform wasm directory.
    #[arg(long, value_name = "PATH")]
    provision_wasm: Option<PathBuf>,
    /// Directory holding the platform wasm artifacts under their conventional names
    /// (`gleaph_account.wasm`, `gleaph_provision.wasm`, `gleaph_router.wasm`, `gleaph_graph.wasm`,
    /// `gleaph_graph_index.wasm`, `gleaph_vector_canister.wasm`, `text_canister.wasm`). When omitted,
    /// `network start` auto-discovers it by walking up from the project root looking for
    /// `target/platform-wasm/wasm32-unknown-unknown/release` (a repo-checkout build). When
    /// found, `network start` seeds the Provision artifact catalog and activates release
    /// "default", so lazy Router issuance installs the Router from the catalog. When neither a directory nor a discovery hit is available, the catalog seed
    /// is skipped and Router issuance fails until a release is activated.
    #[arg(long, value_name = "DIR")]
    platform_wasm_dir: Option<PathBuf>,
    /// Run the launcher attached to this terminal: the command blocks until the launcher
    /// exits (Ctrl-C stops the network). This is the opt-in; the default detaches the
    /// launcher (setsid + PID file) so the command returns once the network is running
    /// and `gleaph network stop` tears it down later.
    #[arg(long)]
    foreground: bool,
    /// Do not auto-register the caller's Personal account after deploying the platform.
    #[arg(long)]
    no_auto_register: bool,
}

#[derive(Debug, Subcommand)]
enum IdentityCommand {
    /// Import a PEM file (or an icp-cli identity) into the Gleaph identity store.
    Import(IdentityImportArgs),
    /// Generate a fresh Secp256k1 identity into the store and make it the active session.
    New(IdentityNewArgs),
    /// List identities in the Gleaph store.
    List,
}

#[derive(Debug, clap::Args)]
struct IdentityNewArgs {
    /// Name for the generated identity.
    #[arg(value_name = "NAME")]
    name: String,
}

#[derive(Debug, clap::Args)]
struct IdentityImportArgs {
    /// Name for the imported identity.
    #[arg(value_name = "NAME")]
    name: String,
    /// PEM file to import.
    #[arg(long, value_name = "PATH", conflicts_with = "from_icp")]
    pem: Option<PathBuf>,
    /// Import an icp-cli identity by name (via `icp identity export`).
    #[arg(long, value_name = "NAME", conflicts_with = "pem")]
    from_icp: Option<String>,
}

#[derive(Debug, clap::Args)]
struct LoginArgs {
    /// PEM file containing a Secp256k1 identity.
    #[arg(long, value_name = "PATH")]
    identity: Option<PathBuf>,
    /// Sign in via a browser / Internet Identity (icp identity link web) instead of a PEM.
    #[arg(long)]
    web: bool,
    /// Internet Identity app domain (bare domain, e.g. gleaph.com) for the web flow.
    #[arg(long, default_value = "gleaph.com")]
    app: String,
    /// Name for the linked identity in the web flow.
    #[arg(long, value_name = "NAME", default_value = "gleaph")]
    name: String,
}

#[derive(Debug, clap::Args)]
struct SignupArgs {
    /// Account display name.
    #[arg(long, value_name = "NAME")]
    name: String,
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(short = 'n', long, value_name = "NETWORK")]
    network: Option<String>,
    /// PEM file containing a Secp256k1 identity.
    #[arg(long, value_name = "PATH")]
    identity: Option<PathBuf>,
    /// Fetch the network root key before querying a custom endpoint.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    fetch_root_key: Option<bool>,
}

#[derive(Debug, Subcommand)]
enum MigrationCommand {
    /// Create and atomically publish the next migration package.
    New(NewMigrationArgs),
    /// Validate and print the local migration chain without remote calls.
    Plan(MigrationDirArgs),
    /// Compare the local chain with Router's durable migration ledger.
    Status(RemoteMigrationArgs),
    /// Apply pending migrations through Router in parent order.
    Apply(RemoteMigrationArgs),
}

#[derive(Debug, Subcommand)]
enum SearchCommand {
    /// Fit the hybrid TEXT share, RERANK's weight and passages, or EXPAND's weights of the
    /// statement's vector index to labelled questions; `--apply` writes the adopted values.
    Tune(search_tune::SearchTuneArgs),
}

#[derive(Debug, Subcommand)]
enum EmbedCommand {
    /// Ingest NDJSON embeddings into a registered vector index for a completed bulk load.
    Ingest(embed::EmbedIngestArgs),
    /// Embed vertex text with the deployment's model (downloaded from Provision) into NDJSON
    /// embeddings for `embed ingest`.
    Text(embed::text::EmbedTextArgs),
}

#[derive(Debug, Subcommand)]
enum PreparedCommand {
    /// Scaffold a new prepared-query source file.
    New(NewPreparedArgs),
    /// Validate and print the local prepared directory without remote calls.
    Plan(PreparedDirArgs),
    /// Compare the local prepared directory with Router storage.
    Status(RemotePreparedArgs),
    /// Register local prepared operations through Router in bounded batches.
    Apply(RemotePreparedArgs),
    /// Remove one named prepared operation from Router storage.
    Drop(DropPreparedArgs),
    /// Grant PUBLIC execute on one registered prepared operation.
    Publish(PublicationPreparedArgs),
    /// Remove the PUBLIC execute grant, restoring default-deny.
    Unpublish(PublicationPreparedArgs),
    /// Execute a registered read-only prepared operation with shell parameters.
    Run(RunPreparedArgs),
}

#[derive(Debug, clap::Args)]
struct RemoteMigrationArgs {
    #[command(flatten)]
    dir: MigrationDirArgs,
    /// Router canister principal (required unless supplied by `GLEAPH_CANISTER` or `gleaph.toml`).
    #[arg(long, value_name = "PRINCIPAL")]
    canister: Option<String>,
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(short = 'n', long, value_name = "NETWORK")]
    network: Option<String>,
    /// PEM file containing a Secp256k1 identity.
    #[arg(long, value_name = "PATH")]
    identity: Option<PathBuf>,
    /// Fetch the network root key before querying a custom endpoint.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    fetch_root_key: Option<bool>,
}

#[derive(Debug, clap::Args)]
struct RemotePreparedArgs {
    #[command(flatten)]
    dir: PreparedDirArgs,
    /// Router canister principal (required unless supplied by `GLEAPH_CANISTER` or `gleaph.toml`).
    #[arg(long, value_name = "PRINCIPAL")]
    canister: Option<String>,
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(short = 'n', long, value_name = "NETWORK")]
    network: Option<String>,
    /// PEM file containing a Secp256k1 identity.
    #[arg(long, value_name = "PATH")]
    identity: Option<PathBuf>,
    /// Fetch the network root key before querying a custom endpoint.
    #[arg(long, action = clap::ArgAction::SetTrue)]
    fetch_root_key: Option<bool>,
}

#[derive(Debug, clap::Args)]
struct DropPreparedArgs {
    #[command(flatten)]
    remote: RemotePreparedArgs,
    /// Prepared operation name to remove.
    #[arg(value_name = "NAME")]
    name: String,
}

#[derive(Debug, clap::Args)]
struct PublicationPreparedArgs {
    #[command(flatten)]
    remote: RemotePreparedArgs,
    /// Registered prepared operation name to publish (or unpublish) for PUBLIC.
    #[arg(value_name = "NAME")]
    name: String,
}

#[derive(Debug, clap::Args)]
struct RunPreparedArgs {
    #[command(flatten)]
    remote: RemotePreparedArgs,
    /// Registered read-only prepared operation name.
    #[arg(value_name = "NAME")]
    name: String,
    /// Parameter binding `NAME=VALUE` where VALUE is a JSON scalar or array; repeatable.
    #[arg(long, value_name = "NAME=VALUE")]
    param: Vec<String>,
    /// Binary parameter binding `NAME=BASE64` (for `Value::Bytes`); repeatable.
    #[arg(long, value_name = "NAME=BASE64")]
    param_bytes: Vec<String>,
    /// Read-consistency contract: `eventual` (default), or
    /// `at-least <TOKEN>` where TOKEN is the mutation token issued by an idempotent
    /// write, as JSON (`{"mutation_id":...,"shards":[...]}`).
    #[arg(long, value_name = "MODE", num_args = 1..=2, default_value = "eventual")]
    read_mode: Vec<String>,
    /// Print the raw result payload as JSON instead of a table.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, clap::Args)]
struct NewPreparedArgs {
    #[command(flatten)]
    dir: PreparedDirArgs,
    /// Lowercase kebab-case operation name.
    #[arg(value_name = "NAME")]
    name: String,
    /// Human-readable description emitted as the source doc comment.
    #[arg(long, default_value = "")]
    description: String,
}

#[derive(Debug, clap::Args)]
struct NewMigrationArgs {
    #[command(flatten)]
    dir: MigrationDirArgs,
    /// Lowercase migration slug; the six-digit prefix is derived from the local chain.
    #[arg(value_name = "SLUG")]
    slug: String,
    /// Human-readable migration description.
    #[arg(long, default_value = "")]
    description: String,
    /// Read the migration payload from this path: a single GQL file or a directory of `*.gql`
    /// fragments scaffolded as `up/`. Without it, a minimal graph-type template is created.
    #[arg(long, value_name = "PATH")]
    up: Option<PathBuf>,
}

/// Run the top-level CLI with argument strings excluding the executable name, without any
/// `GLEAPH_*` environment overrides. Keeping this small adapter allows unit tests to exercise
/// dispatch without spawning a process or depending on the host environment.
///
/// # Errors
///
/// Returns the rendered error message when argument parsing, config resolution or the
/// subcommand fails.
pub fn run(args: Vec<String>) -> Result<(), String> {
    run_with_env(args, ConfigEnv::default()).map_err(|error| error.to_string())
}

/// Like [`run`], with an explicit environment snapshot so tests stay hermetic.
fn run_with_env(args: Vec<String>, env: ConfigEnv) -> Result<(), CliError> {
    parse_and_dispatch(args, env)
}

fn parse_and_dispatch(args: Vec<String>, env: ConfigEnv) -> Result<(), CliError> {
    let Some(first) = args.first() else {
        return Err(CliError::Message("a command is required".into()));
    };
    if !is_dispatchable_top_level(first) {
        return Err(CliError::Message(format!("unknown command {first:?}")));
    }
    if matches!(first.as_str(), "-h" | "--help") {
        let mut command = Cli::command();
        print!("{}", command.render_help());
        return Ok(());
    }
    let argv = std::iter::once("gleaph".to_owned()).chain(args);
    let cli = Cli::try_parse_from(argv).map_err(|error| CliError::Message(error.to_string()))?;
    let cwd = std::env::current_dir()
        .map_err(|error| CliError::Message(format!("resolve current directory: {error}")))?;
    let loaded = config::Config::load(&cwd, &env)?;
    dispatch(cli.command, &env, loaded.as_ref())
}

/// The tokens `parse_and_dispatch` accepts before delegating to clap (`-h`/`--help` print
/// usage directly). This duplicates `TopLevelCommand`'s first-token names, and the
/// duplication already stranded real subcommands once (identity / login / signup / network
/// were unreachable from the binary between 2026-08-04 and this fix), so
/// `dispatch_allowlist_matches_clap_subcommands` pins both directions against clap's
/// declared subcommands.
fn is_dispatchable_top_level(token: &str) -> bool {
    matches!(
        token,
        "codegen"
            | "migration"
            | "load"
            | "embed"
            | "prepared"
            | "grants"
            | "vector"
            | "identity"
            | "login"
            | "signup"
            | "network"
            | "gql"
            | "text-index"
            | "search"
            | "ask"
            | "interpret"
            | "config"
            | "-h"
            | "--help"
    )
}

fn dispatch(
    command: TopLevelCommand,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<(), CliError> {
    match command {
        TopLevelCommand::Codegen(args) => {
            Ok(gleaph_codegen::run(resolve_codegen(args, env, loaded)?)?)
        }
        TopLevelCommand::TextIndex(args) => {
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                Some(args.fetch_root_key),
                env,
                loaded,
            )?;
            let transport = remote::RemoteTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )
            .map_err(CliError::Message)?;
            let report = text_index::status(&transport, &args.graph, &args.name)
                .map_err(CliError::Message)?;
            if args.json {
                println!(
                    "{{\"definition\":{{\"text_index_id\":{},\"label_id\":{},\"property_id\":{},\"analyzer_id\":{},\"status\":\"{:?}\"}},\"stats\":{}}}",
                    report.info.text_index_id,
                    report.info.label_id,
                    report.info.property_id,
                    report.info.analyzer_id,
                    report.info.status,
                    match report.stats {
                        Some(stats) => format!(
                            "{{\"ndocs\":{},\"total_units\":{},\"pending_ops\":{},\"tombstoned_docs\":{},\"segments\":{}}}",
                            stats.ndocs,
                            stats.total_units,
                            stats.pending_ops,
                            stats.tombstoned_docs,
                            stats.segments
                        ),
                        None => "null".to_owned(),
                    }
                );
            } else {
                println!(
                    "definition: id={} label={} property={} analyzer={} status={:?} canister={}",
                    report.info.text_index_id,
                    report.info.label_id,
                    report.info.property_id,
                    report.info.analyzer_id,
                    report.info.status,
                    report
                        .info
                        .canister
                        .map_or_else(|| "none".to_owned(), |principal| principal.to_text())
                );
                match report.stats {
                    Some(stats) => println!(
                        "stats: ndocs={} total_units={} pending_ops={} tombstoned={} segments={}",
                        stats.ndocs,
                        stats.total_units,
                        stats.pending_ops,
                        stats.tombstoned_docs,
                        stats.segments
                    ),
                    None => println!("stats: none (no canister attached)"),
                }
                println!("dispatch catalog entries: {}", report.catalog.len());
            }
            Ok(())
        }
        TopLevelCommand::Gql(args) => {
            let (query, params_blob) = gql::prepare(&args).map_err(CliError::Message)?;
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                Some(args.fetch_root_key),
                env,
                loaded,
            )?;
            let transport = remote::RemoteTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )
            .map_err(CliError::Message)?;
            let result = if args.update {
                let request = gql::update_request(&transport, args.retry.as_deref())
                    .map_err(CliError::Message)?;
                eprintln!(
                    "mutation request {}:{} (retry with --retry {}:{})",
                    request.session, request.seq, request.session, request.seq
                );
                gql::execute_update(&transport, &query, params_blob, request)
                    .map_err(CliError::Message)?
            } else {
                gql::execute(&transport, &query, params_blob).map_err(CliError::Message)?
            };
            if args.json {
                println!("{}", prepared::render_json(&result)?);
            } else {
                let table = prepared::render_rows_table(&result)?;
                if !table.is_empty() {
                    println!("{table}");
                }
                println!("{} rows", result.row_count);
            }
            Ok(())
        }
        TopLevelCommand::Search(SearchCommand::Tune(args)) => {
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                Some(args.fetch_root_key),
                env,
                loaded,
            )?;
            let connect = || {
                remote::RemoteTransport::connect(
                    &remote.canister,
                    &remote.network,
                    remote.identity.as_deref(),
                    remote.fetch_root_key,
                    remote.project_root.as_deref(),
                )
            };
            let outcome = search_tune::execute(&args, &connect).map_err(CliError::Message)?;
            if args.json {
                let json = serde_json::to_string_pretty(&outcome)
                    .map_err(|error| CliError::Message(format!("encode report: {error}")))?;
                println!("{json}");
            } else {
                println!("{}", search_tune::render(&outcome));
            }
            Ok(())
        }
        TopLevelCommand::Config(command) => {
            ask_config::execute(ask_config::ConfigArgs { command })?;
            Ok(())
        }
        TopLevelCommand::Interpret(args) => {
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Prepared);
            ask::execute(&args, &dir, ask::AskMode::Interpret)?;
            Ok(())
        }
        TopLevelCommand::Ask(args) => {
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Prepared);
            let request = ask::execute(&args, &dir, ask::AskMode::Answer)?;
            let Some(request) = request else {
                return Ok(());
            };
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                Some(args.fetch_root_key),
                env,
                loaded,
            )?;
            let mut transport = RouterPreparedTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )?;
            let params_blob = prepared::encode_run_params(request.params)?;
            let result = prepared::run(
                &request.name,
                params_blob,
                ReadMode::Eventual,
                &mut transport,
            )?;
            let table = prepared::render_rows_table(&result)?;
            if !table.is_empty() {
                println!("{table}");
            }
            println!("{} rows", result.row_count);
            Ok(())
        }
        TopLevelCommand::Migration(command) => execute_migration(command, env, loaded),
        TopLevelCommand::Load(args) => {
            let args = resolve_load(args, env, loaded)?;
            let project_root = loaded.and_then(|l| l.path.parent()).map(Path::to_path_buf);
            let outcome = load::execute(&args, project_root.as_deref())?;
            match outcome {
                load::LoadOutcome::Loaded { job } => {
                    println!("bulk load completed (job: {})", load::format_job(job));
                }
                load::LoadOutcome::Skipped { job } => {
                    println!(
                        "bulk load already completed; skipped (job: {})",
                        load::format_job(job)
                    );
                }
            }
            Ok(())
        }
        TopLevelCommand::Embed(command) => execute_embed(command, env, loaded),
        TopLevelCommand::Prepared(command) => execute_prepared(command, env, loaded),
        TopLevelCommand::Vector(command) => {
            let (args, enabled) = match command {
                vector::VectorCommand::Activate(args) => (args, true),
                vector::VectorCommand::Deactivate(args) => (args, false),
            };
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                args.fetch_root_key,
                env,
                loaded,
            )?;
            vector::set_dispatch_enabled(
                enabled,
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
                loaded,
            )
            .map_err(CliError::Vector)?;
            println!(
                "vector dispatch {}",
                if enabled {
                    "activated"
                } else {
                    "deactivated (fail-closed)"
                }
            );
            Ok(())
        }
        TopLevelCommand::Grants(grants::GrantsCommand::Apply(args)) => {
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                args.fetch_root_key,
                env,
                loaded,
            )?;
            grants::apply(
                &args,
                loaded,
                remote.project_root.as_deref(),
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
            )
            .map_err(CliError::Grants)?;
            Ok(())
        }
        TopLevelCommand::Login(args) => execute_login(args, loaded),
        TopLevelCommand::Signup(args) => execute_signup(args, env, loaded),
        TopLevelCommand::Identity(command) => execute_identity(command),
        TopLevelCommand::Network(command) => execute_network(command, env, loaded),
    }
}

/// `gleaph network`: start the local network and deploy the platform canisters.
fn execute_network(
    command: NetworkCommand,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<(), CliError> {
    match command {
        NetworkCommand::Start(args) => {
            let loaded = loaded.ok_or_else(|| {
                CliError::Message(
                    "no gleaph.toml; `gleaph network start` needs a project config".into(),
                )
            })?;
            let project_root = loaded.path.parent().unwrap_or_else(|| Path::new("."));
            // Resolve the session's signing source (like auto-register): it signs the deploy
            // calls and its principal becomes Provision's governance authority.
            let identity = {
                let session = auth::load_session();
                let has_icp_yaml = identity::has_icp_yaml(project_root);
                session
                    .as_ref()
                    .map(|s| identity::session_pem(s, has_icp_yaml))
                    .transpose()
                    .map_err(CliError::Message)?
            };
            // Detached by default: the launcher runs via setsid + PID file and the command
            // returns once the network is up. --foreground opts back into the attached
            // session (blocks until the launcher exits, e.g. Ctrl-C stops the network).
            let background = !args.foreground;
            let platform_dir = {
                // Developer mode: when the source workspace is present, build (incrementally)
                // before deploying so the artifacts can never be older than the checkout. An
                // explicit --platform-wasm-dir is the escape hatch (prebuilt artifacts must
                // not be silently rebuilt); without a workspace there is nothing to build.
                if args.platform_wasm_dir.is_none()
                    && let Some(workspace_root) = network::find_platform_workspace(project_root)
                {
                    network::build_platform_wasms(&workspace_root).map_err(CliError::Message)?;
                }
                network::resolve_platform_wasm_dir(args.platform_wasm_dir.as_deref(), project_root)
                    .map_err(CliError::Message)?
            };
            println!("platform wasms: {}", platform_dir.display());
            let account_wasm = args
                .account_wasm
                .clone()
                .unwrap_or_else(|| platform_dir.join("gleaph_account.wasm"));
            let provision_wasm = args
                .provision_wasm
                .clone()
                .unwrap_or_else(|| platform_dir.join("gleaph_provision.wasm"));
            let result = network::start(
                &args.network,
                project_root,
                loaded,
                &account_wasm,
                &provision_wasm,
                background,
                identity.as_deref(),
            )
            .map_err(CliError::Message)?;
            if let Some(port) = result.gateway_port {
                println!("Network started on port {port}");
            }
            println!("platform mapping: {:?}", result.mapping);

            // A fresh start created brand-new canisters: any cached Router id points into a
            // dead network incarnation, so invalidate it before the next data-plane command
            // re-resolves the Router from the fresh Account canister.
            let environment = config::effective_environment(env, &args.network);
            let cache_path = config::router_cache_path(loaded, &environment);
            if cache_path.exists() {
                std::fs::remove_file(&cache_path).map_err(|e| {
                    CliError::Message(format!(
                        "remove stale router cache {}: {e}",
                        cache_path.display()
                    ))
                })?;
                println!("invalidated cached Router id ({})", cache_path.display());
            }

            // Auto-register the caller's Personal account unless --no-auto-register. A fresh
            // developer can then run data-plane/DDL commands without a separate `signup`.
            if !args.no_auto_register
                && let Some(account) = result.mapping.get("account")
            {
                match auto_register_account(loaded, &args.network, account) {
                    Ok(Some(principal)) => {
                        println!("registered account for {principal}");
                    }
                    Ok(None) => println!("account already registered"),
                    Err(e) => {
                        return Err(CliError::Message(format!("auto-register account: {e}")));
                    }
                }
            }

            // Seed the Provision artifact catalog (pure-CLI bring-up): ingest the
            // five platform kinds idempotently through the shared ingestion library, then
            // publish + activate release "default" so lazy Router issuance can
            // install the Router from the catalog. The operator tool remains the operations
            // entry point for the same surfaces. The wasm directory is auto-discovered (a
            // repo-checkout build) or passed via --platform-wasm-dir.
            {
                // On an icp-cli-managed network the gateway binds a dynamic port; seed through
                // the endpoint `network::start` resolved (a URL), not the raw "local" selector.
                let endpoint = result.gateway_url.as_deref().unwrap_or(&args.network);
                network::seed_catalog(
                    endpoint,
                    &result.mapping,
                    identity.as_deref(),
                    &platform_dir,
                )
                .map_err(CliError::Message)?;
                println!("next: gleaph migration apply");
                println!(
                    "next: gleaph load seeds/vertices.jsonl seeds/edges.jsonl --graph knowledge"
                );
                println!(
                    "next: gleaph embed ingest --vertices seeds/vertices.jsonl \
                     --embeddings seeds/embeddings.jsonl --graph knowledge"
                );
            }

            // For a Gleaph-owned network: detached (default) returns immediately after
            // recording the PID; --foreground keeps the launcher child attached so the
            // command blocks until the launcher exits (e.g. Ctrl-C).
            if let Some(mut child) = result.launcher_child {
                if background {
                    println!("network running in the background; `gleaph network stop` to stop");
                } else {
                    println!("network running; press Ctrl-C to stop");
                    let status = child
                        .wait()
                        .map_err(|e| CliError::Message(format!("wait for launcher: {e}")))?;
                    if !status.success() {
                        return Err(CliError::Message(format!(
                            "launcher exited with status {status}"
                        )));
                    }
                }
            }
            Ok(())
        }
        NetworkCommand::Stop(args) => {
            network::stop(&args.network).map_err(CliError::Message)?;
            println!("network stopped");
            Ok(())
        }
        NetworkCommand::Status(args) => {
            match network::status(&args.network).map_err(CliError::Message)? {
                network::NetworkStatus::Running { pid, port } => {
                    println!("network running (pid {pid})");
                    if let Some(port) = port {
                        println!("gateway port: {port}");
                    }
                }
                network::NetworkStatus::NotRunning => {
                    println!("network not running");
                }
            }
            Ok(())
        }
    }
}

/// Auto-register the caller's Personal account under the freshly deployed Account canister.
///
/// Resolves the session's signing source (like `signup`), connects to the Account canister, and
/// calls `create_account`. Returns `Ok(Some(principal))` on a fresh registration and
/// `Ok(None)` when the account already exists (an idempotent no-op).
fn auto_register_account(
    loaded: &LoadedConfig,
    network: &str,
    account: &str,
) -> Result<Option<String>, CliError> {
    let identity = {
        let session = auth::load_session();
        let has_icp_yaml = loaded.path.parent().is_some_and(identity::has_icp_yaml);
        session
            .as_ref()
            .map(|s| identity::session_pem(s, has_icp_yaml))
            .transpose()
            .map_err(CliError::Message)?
    };
    let Some(pem) = identity else {
        return Err(CliError::Message(
            "no identity; run `gleaph login` or pass --identity <PEM> to auto-register an account"
                .into(),
        ));
    };
    let project_root = loaded.path.parent();
    let transport =
        remote::RemoteTransport::connect(account, network, Some(&pem), true, project_root)
            .map_err(CliError::Message)?;
    let account_principal = candid::Principal::from_text(account)
        .map_err(|e| CliError::Message(format!("invalid account canister id: {e}")))?;
    // `create_account` returns Result<Account, AccountError>; a Personal account for an
    // existing principal fails with AlreadyExists, which we treat as an idempotent no-op.
    let result: Result<gleaph_account::types::Account, gleaph_account::types::AccountError> =
        transport
            .update_on(
                &account_principal,
                "create_account",
                &("default".to_owned()),
            )
            .map_err(|e| CliError::Message(format!("create_account: {e}")))?;
    match result {
        Ok(_) => {
            let p = auth::resolve_principal(Some(&pem), loaded.path.parent())
                .map_err(CliError::Message)?;
            Ok(Some(p))
        }
        Err(gleaph_account::types::AccountError::AlreadyExists) => Ok(None),
        Err(e) => Err(CliError::Message(format!("create_account: {e:?}"))),
    }
}

/// `gleaph identity`: manage Gleaph identities.
fn execute_identity(command: IdentityCommand) -> Result<(), CliError> {
    match command {
        IdentityCommand::New(args) => {
            let created = identity::create(&args.name).map_err(CliError::Message)?;
            // Same session semantics as `login --identity <stored PEM>`: the secret stays in
            // the store; only the reference is persisted.
            auth::save_session(&identity::Session::Pem(created.pem_path.clone()))
                .map_err(CliError::Message)?;
            println!("created {} -> {}", args.name, created.pem_path.display());
            println!("principal {}", created.principal);
            println!("active session: {}", created.pem_path.display());
            Ok(())
        }
        IdentityCommand::Import(args) => {
            let dest = if let Some(pem) = args.pem {
                identity::import(&args.name, &pem).map_err(CliError::Message)?
            } else if let Some(icp_name) = args.from_icp {
                identity::import_from_icp(&icp_name).map_err(CliError::Message)?
            } else {
                return Err(CliError::Message(
                    "identity import requires --pem <PATH> or --from-icp <NAME>".into(),
                ));
            };
            println!("imported {} -> {}", args.name, dest.display());
            Ok(())
        }
        IdentityCommand::List => {
            let root = identity::store_root().map_err(CliError::Message)?;
            let keys = root.join("keys");
            let mut names: Vec<String> = std::fs::read_dir(&keys)
                .map_err(|e| CliError::Message(format!("read identity store: {e}")))?
                .filter_map(|entry| {
                    let name = entry.ok()?.file_name().to_string_lossy().into_owned();
                    name.strip_suffix(".pem").map(str::to_owned)
                })
                .collect();
            names.sort();
            for name in names {
                println!("{name}");
            }
            Ok(())
        }
    }
}

/// `gleaph login`: resolve and store the caller's principal.
fn execute_login(args: LoginArgs, loaded: Option<&LoadedConfig>) -> Result<(), CliError> {
    let project_root = loaded.map(|l| l.path.parent().unwrap_or_else(|| Path::new(".")));
    let (principal, session) = if args.web {
        let principal = auth::login_with_web(&args.name, &args.app).map_err(CliError::Message)?;
        (principal, identity::Session::IcpIdentity(args.name.clone()))
    } else if let Some(path) = args.identity.as_deref() {
        let principal = identity::principal_from_pem(path).map_err(CliError::Message)?;
        (principal, identity::Session::Pem(path.to_owned()))
    } else {
        let principal = auth::resolve_principal(None, project_root).map_err(CliError::Message)?;
        let session = auth::load_session().ok_or_else(|| {
            CliError::Message("no identity; pass --identity <PEM> or --web".into())
        })?;
        (principal, session)
    };
    auth::save_session(&session).map_err(CliError::Message)?;
    println!("logged in as {principal}");
    Ok(())
}

/// `gleaph signup`: resolve the principal, then create a Personal account for it.
fn execute_signup(
    args: SignupArgs,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<(), CliError> {
    let network =
        config::effective_network(args.network.as_deref(), env, loaded.map(|l| &l.config));
    let project_root = loaded.map(|l| l.path.parent().unwrap_or_else(|| Path::new(".")));
    let principal = auth::resolve_principal(args.identity.as_deref(), project_root)
        .map_err(CliError::Message)?;
    let loaded = loaded.ok_or_else(|| {
        CliError::Message("no gleaph.toml; `gleaph signup` needs a project config".into())
    })?;
    let environment = config::effective_environment(env, &network);
    let mapping = config::read_mapping(loaded, &environment).map_err(CliError::Config)?;
    let account_canister = mapping.get("account").ok_or_else(|| {
        CliError::Message(
            "no account canister in .gleaph/data/mappings; the platform must be deployed first"
                .into(),
        )
    })?;
    // Use the explicit identity, else resolve the session's signing source (PEM path or
    // icp-cli identity, depending on icp.yaml presence).
    let identity = if let Some(path) = args.identity.as_deref() {
        Some(path.to_owned())
    } else {
        let session = auth::load_session();
        let has_icp_yaml = loaded.path.parent().is_some_and(identity::has_icp_yaml);
        session
            .as_ref()
            .map(|s| identity::session_pem(s, has_icp_yaml))
            .transpose()
            .map_err(CliError::Message)?
    };
    let transport = remote::RemoteTransport::connect(
        account_canister,
        &network,
        identity.as_deref(),
        args.fetch_root_key.unwrap_or(false),
        loaded.path.parent(),
    )
    .map_err(CliError::Message)?;
    let account_principal = candid::Principal::from_text(account_canister)
        .map_err(|e| CliError::Message(format!("invalid account canister id: {e}")))?;
    // `create_account` returns Result<Account, AccountError>; a Personal account for an
    // existing principal fails with AlreadyExists, which is an idempotent no-op here
    // (matching `network start` auto-registration).
    let result: Result<gleaph_account::types::Account, gleaph_account::types::AccountError> =
        transport
            .update_on(&account_principal, "create_account", &(args.name))
            .map_err(|e| CliError::Message(format!("create_account: {e}")))?;
    match result {
        Ok(_) => println!("registered account for {principal}"),
        Err(gleaph_account::types::AccountError::AlreadyExists) => {
            println!("account already registered for {principal}");
        }
        Err(e) => return Err(CliError::Message(format!("create_account: {e:?}"))),
    }
    Ok(())
}

/// One connection set with the canister required (for `migration`, `prepared`, and `load`).
struct ResolvedRemote {
    canister: String,
    network: String,
    identity: Option<PathBuf>,
    fetch_root_key: bool,
    /// The `gleaph.toml` directory, for icp-cli-aware network resolution (dynamic gateway
    /// port). `None` without a project config.
    project_root: Option<PathBuf>,
}

fn required_remote(
    canister_flag: Option<&str>,
    network_flag: Option<&str>,
    identity_flag: Option<&Path>,
    fetch_root_key_flag: Option<bool>,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<ResolvedRemote, CliError> {
    let options = config::merge_remote(
        canister_flag,
        network_flag,
        identity_flag,
        fetch_root_key_flag,
        env,
        loaded,
    );
    let canister = match options.canister {
        Some(c) => c,
        // No explicit canister (`--canister` / GLEAPH_CANISTER / config): resolve the
        // Router id from the Account canister.
        None => resolve_router_from_account(&options, env, loaded)?,
    };
    Ok(ResolvedRemote {
        canister,
        network: options.network,
        identity: options.identity,
        fetch_root_key: options.fetch_root_key,
        project_root: loaded.and_then(|l| l.path.parent()).map(Path::to_path_buf),
    })
}

/// Resolve the Router canister id from the Account canister when no explicit canister is given.
/// Reads the platform-fixed Account id from `.gleaph/data/mappings/<env>.ids.json`, then calls
/// `Account.resolve_router` with the router name (`GLEAPH_ROUTER`, default "default"). The
/// resolved id is cached with that name in `.gleaph/cache/account/<env>.router.json` and reused on
/// subsequent runs for the same name; a different name misses the cache and re-resolves.
fn resolve_router_from_account(
    options: &config::RemoteOptions,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<String, CliError> {
    let loaded = loaded.ok_or_else(|| {
        CliError::Message(
            "no gleaph.toml; cannot resolve the Router from the Account canister".into(),
        )
    })?;
    let router_name = env.router.as_deref().unwrap_or("default");
    let environment = config::effective_environment(env, &options.network);
    if let Some(cached) = config::read_router_cache(loaded, &environment, router_name) {
        return Ok(cached);
    }
    let mapping = config::read_mapping(loaded, &environment)?;
    let account_canister = mapping.get("account").ok_or_else(|| {
        CliError::Message(
            "no account canister in .gleaph/data/mappings; run `gleaph network start` first".into(),
        )
    })?;
    let account_principal = candid::Principal::from_text(account_canister)
        .map_err(|e| CliError::Message(format!("invalid account canister id: {e}")))?;
    let transport = remote::RemoteTransport::connect(
        account_canister,
        &options.network,
        options.identity.as_deref(),
        options.fetch_root_key,
        loaded.path.parent(),
    )
    .map_err(CliError::Message)?;

    // Lazy Router issuance: if the Router is not yet issued, auto-issue it on demand.
    let router = if let Some(router) =
        remote::resolve_router_id(&transport, &account_principal, router_name)
            .map_err(CliError::Message)?
    {
        router
    } else {
        let provision_canister = mapping.get("provision").ok_or_else(|| {
            CliError::Message(
                "no provision canister in .gleaph/data/mappings; run `gleaph network start` first"
                    .into(),
            )
        })?;
        issue_router_lazy(
            &transport,
            &account_principal,
            router_name,
            provision_canister,
        )?
    };
    let router_text = router.to_text();
    config::write_router_cache(loaded, &environment, router_name, &router_text);
    Ok(router_text)
}

/// Auto-issue the first Router on demand (lazy issuance): drive the Account bootstrap
/// handover (`authorize_router_issuance`) through the Provision canister, then register the
/// returned Router canister under the caller's account and return its id.
fn issue_router_lazy(
    transport: &remote::RemoteTransport,
    account_principal: &candid::Principal,
    router_name: &str,
    provision_canister: &str,
) -> Result<candid::Principal, CliError> {
    // `authorize_router_issuance` takes (account_id: principal, router_id: text,
    // provision_canister: principal) as separate Candid arguments.
    // The account RECORD id (the caller's Personal account), not the Account canister id:
    // `authorize_router_issuance` looks the account up by id. Resolve it from the caller's
    // registered accounts (`resolve_my_accounts` returns `vec principal`).
    let accounts: Vec<candid::Principal> = transport
        .query_plain(account_principal, "resolve_my_accounts", &())
        .map_err(|e| CliError::Message(format!("resolve_my_accounts: {e}")))?;
    let account_id = match accounts.as_slice() {
        [single] => *single,
        [] => {
            return Err(CliError::Message(
                "no account registered for this identity; run `gleaph signup` first".into(),
            ));
        }
        _ => {
            return Err(CliError::Message(
                "multiple accounts registered; account disambiguation is a later slice".into(),
            ));
        }
    };
    let result: Result<
        gleaph_graph_kernel::provisioning::wire::ProvisionAcceptResponse,
        gleaph_account::types::AccountError,
    > = transport
        .update_args_on(
            account_principal,
            "authorize_router_issuance",
            (
                &account_id,
                &router_name.to_owned(),
                &candid::Principal::from_text(provision_canister)
                    .map_err(|e| CliError::Message(format!("invalid provision canister: {e}")))?,
                &gleaph_graph_kernel::provisioning::ControllerMode::SelfCustody,
            ),
        )
        .map_err(|e| CliError::Message(format!("authorize_router_issuance: {e}")))?;
    let response =
        result.map_err(|e| CliError::Message(format!("authorize_router_issuance: {e:?}")))?;
    // The first-Router issuance returns the created Router canister in `created_resources`.
    let router_canister = match response {
        gleaph_graph_kernel::provisioning::wire::ProvisionAcceptResponse::Accepted {
            created_resources,
            ..
        }
        | gleaph_graph_kernel::provisioning::wire::ProvisionAcceptResponse::Replay {
            created_resources,
            ..
        } => created_resources
            .into_iter()
            .find(|r| {
                matches!(
                    r.logical_resource,
                    gleaph_graph_kernel::provisioning::LogicalResource::Router
                )
            })
            .map(|r| r.canister_id)
            .ok_or_else(|| {
                CliError::Message("router issuance did not return a Router canister".into())
            })?,
    };

    // Register the issued Router under the caller's account so `resolve_router` succeeds later.
    let entry = gleaph_account::types::RouterEntry {
        router_id: router_name.to_owned(),
        router_canister,
    };
    let reg: Result<(), gleaph_account::types::AccountError> = transport
        .update_args_on(account_principal, "register_router", (&account_id, &entry))
        .map_err(|e| CliError::Message(format!("register_router: {e}")))?;
    reg.map_err(|e| CliError::Message(format!("register_router: {e:?}")))?;
    println!("auto-issued Router {router_canister} ({router_name})");
    Ok(router_canister)
}

/// Merge `gleaph.toml` and `GLEAPH_*` defaults into the parsed codegen args. The manifest source
/// is never created by config: `--manifest` suppresses the deployment canister.
fn resolve_codegen(
    mut args: gleaph_codegen::CodegenArgs,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<gleaph_codegen::CodegenArgs, CliError> {
    let config = loaded.map(|loaded| &loaded.config);
    // Network, identity, and fetch_root_key follow the shared precedence chain; the canister
    // merge is gated on the caller-selected source below.
    let remote = config::merge_remote(
        None,
        args.network.as_deref(),
        args.identity.as_deref(),
        args.fetch_root_key,
        env,
        loaded,
    );
    if args.manifest.is_none() && args.canister.is_none() {
        args.canister = match remote.canister {
            Some(c) => Some(c),
            None => Some(resolve_router_from_account(&remote, env, loaded)?),
        };
    }
    // The graph selects the Router-side manifest source, so `--manifest` suppresses it
    // exactly like it suppresses the deployment canister.
    if args.manifest.is_none() && args.graph.is_none() {
        args.graph = config
            .and_then(|config| config.codegen())
            .and_then(|codegen| codegen.graph.clone());
    }
    if args.target.is_none() {
        args.target = config
            .and_then(|config| config.codegen())
            .and_then(|codegen| codegen.target.clone());
    }
    if args.output.is_none() {
        let config_output = config
            .and_then(|config| config.codegen())
            .and_then(|codegen| codegen.output.as_ref());
        if let Some((loaded, output)) = loaded.zip(config_output) {
            args.output = Some(config::resolve_config_path(&loaded.path, output));
        }
    }
    args.identity = remote.identity;
    // Codegen's own resolver maps the network NAME "local" to the Gleaph-launcher default
    // (port 8000) and has no project context, so an icp.yaml project's icp-cli-managed
    // dynamic gateway would be missed. Resolve to the concrete endpoint here, where the
    // project root is known, and hand codegen a URL (fetch flag included). Mainnet keeps
    // its name: codegen's URL arm would otherwise demand --fetch-root-key for it.
    let project_root = loaded
        .and_then(|loaded| loaded.path.parent())
        .map(Path::to_path_buf);
    let (url, fetch_root_key) = remote::resolve_network(
        &remote.network,
        remote.fetch_root_key,
        project_root.as_deref(),
    )
    .map_err(CliError::Message)?;
    if remote.network == "ic" {
        args.network = Some("ic".to_owned());
    } else {
        args.network = Some(url);
    }
    args.fetch_root_key = Some(fetch_root_key);
    Ok(args)
}

/// Merge `gleaph.toml` and `GLEAPH_*` defaults into the parsed load args.
fn resolve_load(
    mut args: LoadArgs,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<LoadArgs, CliError> {
    let remote = required_remote(
        args.canister.as_deref(),
        args.network.as_deref(),
        args.identity.as_deref(),
        args.fetch_root_key,
        env,
        loaded,
    )?;
    args.canister = Some(remote.canister);
    args.network = Some(remote.network);
    args.identity = remote.identity;
    args.fetch_root_key = Some(remote.fetch_root_key);
    let config = loaded.map(|loaded| &loaded.config);
    if args.graph.is_none() {
        args.graph = config
            .and_then(|config| config.load_config())
            .and_then(|load| load.graph.clone());
    }
    if args.state_file.is_none() {
        let config_state = config
            .and_then(|config| config.load_config())
            .and_then(|load| load.state_file.as_ref());
        if let Some((loaded, state)) = loaded.zip(config_state) {
            args.state_file = Some(config::resolve_config_path(&loaded.path, state));
        }
    }
    Ok(args)
}

/// Merge `gleaph.toml` and `GLEAPH_*` defaults into the parsed embed args. The graph, job key,
/// and state file follow the same `[load]` table as `gleaph load` (one canonical load identity).
fn resolve_embed(
    mut args: embed::EmbedIngestArgs,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<embed::EmbedIngestArgs, CliError> {
    let remote = required_remote(
        args.canister.as_deref(),
        args.network.as_deref(),
        args.identity.as_deref(),
        args.fetch_root_key,
        env,
        loaded,
    )?;
    args.canister = Some(remote.canister);
    args.network = Some(remote.network);
    args.identity = remote.identity;
    args.fetch_root_key = Some(remote.fetch_root_key);
    let config = loaded.map(|loaded| &loaded.config);
    if args.graph.is_none() {
        args.graph = config
            .and_then(|config| config.load_config())
            .and_then(|load| load.graph.clone());
    }
    if args.state_file.is_none() {
        let config_state = config
            .and_then(|config| config.load_config())
            .and_then(|load| load.state_file.as_ref());
        if let Some((loaded, state)) = loaded.zip(config_state) {
            args.state_file = Some(config::resolve_config_path(&loaded.path, state));
        }
    }
    Ok(args)
}

fn execute_embed(
    command: EmbedCommand,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<(), CliError> {
    match command {
        EmbedCommand::Ingest(args) => run_embed_ingest(args, env, loaded),
        EmbedCommand::Text(mut args) => {
            if args.query.is_some() || args.ingest.is_some() {
                let remote = required_remote(
                    args.canister.as_deref(),
                    args.network.as_deref(),
                    args.identity.as_deref(),
                    args.fetch_root_key,
                    env,
                    loaded,
                )?;
                args.canister = Some(remote.canister);
                args.network = Some(remote.network);
                args.identity = remote.identity;
                args.fetch_root_key = Some(remote.fetch_root_key);
            }
            let network = args
                .network
                .clone()
                .or_else(|| env.network.clone())
                .unwrap_or_else(|| config::DEFAULT_NETWORK.to_owned());
            if args.provision.is_none()
                && let Some(loaded) = loaded
            {
                let environment = config::effective_environment(env, &network);
                args.provision = config::read_mapping(loaded, &environment)?
                    .get("provision")
                    .cloned();
            }
            args.network = Some(network);
            let project_root = loaded.and_then(|l| l.path.parent()).map(Path::to_path_buf);
            let (with, summary) = embed::text::execute(&args, project_root.as_deref())?;
            let image = gleaph_sdk::embedding::glev::hex(&with.image);
            println!(
                "embed text: {} vertices embedded with {} (image {image}) as {} passages, {} \
                 without text",
                with.model, summary.embedded, summary.passages, summary.skipped
            );
            let Some(embedding_name) = args.ingest else {
                println!(
                    "next: gleaph embed ingest --embeddings {} --embedding-name <index> ...",
                    args.out.display()
                );
                return Ok(());
            };
            run_embed_ingest(
                embed::EmbedIngestArgs {
                    vertices: args.vertices,
                    embeddings: args.out,
                    canister: args.canister,
                    graph: args.graph,
                    embedding_name,
                    model: None,
                    model_image: None,
                    job: args.job,
                    network: args.network,
                    identity: args.identity,
                    fetch_root_key: args.fetch_root_key,
                    state_file: args.state_file,
                },
                env,
                loaded,
            )
        }
    }
}

/// `gleaph embed ingest`, and the second step of `gleaph embed text --ingest`.
fn run_embed_ingest(
    args: embed::EmbedIngestArgs,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<(), CliError> {
    let args = resolve_embed(args, env, loaded)?;
    let project_root = loaded.and_then(|l| l.path.parent()).map(Path::to_path_buf);
    let summary = embed::execute(&args, project_root.as_deref())?;
    println!(
        "embed ingest: {} applied, {} pending, {} failed",
        summary.applied,
        summary.pending,
        summary.failures.len()
    );
    for (vertex, reason) in &summary.failures {
        println!("failed {vertex}: {reason}");
    }
    if summary.failures.is_empty() {
        Ok(())
    } else {
        Err(CliError::Message(format!(
            "{} embedding item(s) failed",
            summary.failures.len()
        )))
    }
}

fn execute_prepared(
    command: PreparedCommand,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<(), CliError> {
    use prepared::RouterPreparedTransport;
    match command {
        PreparedCommand::New(args) => {
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Prepared);
            let artifact = prepared::new(&dir, &args.name, &args.description)?;
            println!(
                "created {} ({})",
                artifact.name,
                dir.join(format!("{}.gql", artifact.name)).display()
            );
            Ok(())
        }
        PreparedCommand::Plan(args) => {
            let dir = config::resolved_dir(args.dir.as_deref(), loaded, DirKey::Prepared);
            let artifacts = prepared::plan(&dir)?;
            if artifacts.is_empty() {
                println!("no prepared operations");
            } else {
                for artifact in artifacts {
                    println!("{} {:?}", artifact.name, artifact.kind);
                }
            }
            Ok(())
        }
        PreparedCommand::Status(args) => {
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                args.fetch_root_key,
                env,
                loaded,
            )?;
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Prepared);
            let mut transport = RouterPreparedTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )?;
            let status = prepared::status(&dir, &mut transport)?;
            for name in &status.missing {
                println!("{name} missing");
            }
            for name in &status.drift {
                println!("{name} drift");
            }
            for name in &status.remote_only {
                println!("{name} remote-only");
            }
            println!(
                "up-to-date {}/{}",
                status.up_to_date.len(),
                status.up_to_date.len() + status.missing.len() + status.drift.len()
            );
            if !status.missing.is_empty() || !status.drift.is_empty() {
                return Err(CliError::Prepared(prepared::PreparedError::Message(
                    "prepared operations are missing or drifted".into(),
                )));
            }
            Ok(())
        }
        PreparedCommand::Apply(args) => {
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                args.fetch_root_key,
                env,
                loaded,
            )?;
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Prepared);
            let mut transport = RouterPreparedTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )?;
            let outcome = prepared::apply(&dir, &mut transport)?;
            if outcome.registered.is_empty() {
                println!("no prepared operations");
            } else {
                for name in &outcome.registered {
                    println!("{name} registered");
                }
            }
            Ok(())
        }
        PreparedCommand::Drop(args) => {
            let remote = required_remote(
                args.remote.canister.as_deref(),
                args.remote.network.as_deref(),
                args.remote.identity.as_deref(),
                args.remote.fetch_root_key,
                env,
                loaded,
            )?;
            let mut transport = RouterPreparedTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )?;
            prepared::drop(&args.name, &mut transport)?;
            println!("dropped {}", args.name);
            Ok(())
        }
        PreparedCommand::Publish(args) => {
            execute_prepared_publication(&args.name, &args.remote, env, loaded, true)
        }
        PreparedCommand::Unpublish(args) => {
            execute_prepared_publication(&args.name, &args.remote, env, loaded, false)
        }
        PreparedCommand::Run(args) => {
            // Validate the name and every parameter before any network call so shell quoting
            // mistakes fail fast without a round trip.
            let mut params = prepared::parse_run_params(&args.param)?;
            params.extend(prepared::parse_run_param_bytes(&args.param_bytes)?);
            let names: std::collections::BTreeSet<&str> =
                params.iter().map(|(name, _)| name.as_str()).collect();
            if names.len() != params.len() {
                return Err(CliError::Message(
                    "duplicate --param/--param-bytes name".to_owned(),
                ));
            }
            let read_mode = prepared::parse_read_mode(&args.read_mode)?;
            let params_blob = prepared::encode_run_params(params)?;
            // Authoring-time guidance from the locally prepared source, when this machine
            // holds one (`prepared status` owns local-vs-stored drift). Best-effort: a
            // missing or unreadable file simply prints nothing.
            let dir =
                config::resolved_dir(args.remote.dir.dir.as_deref(), loaded, DirKey::Prepared);
            if let Ok(source) = std::fs::read_to_string(dir.join(format!("{}.gql", args.name))) {
                prepared::warn_if_projects_edge_element_ids(&args.name, &source);
            }
            let remote = required_remote(
                args.remote.canister.as_deref(),
                args.remote.network.as_deref(),
                args.remote.identity.as_deref(),
                args.remote.fetch_root_key,
                env,
                loaded,
            )?;
            let mut transport = RouterPreparedTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )?;
            let result = prepared::run(&args.name, params_blob, read_mode, &mut transport)?;
            if args.json {
                println!("{}", prepared::render_json(&result)?);
            } else {
                let table = prepared::render_rows_table(&result)?;
                if !table.is_empty() {
                    println!("{table}");
                }
                println!("{} rows", result.row_count);
            }
            Ok(())
        }
    }
}

/// Shared body of `prepared publish` / `unpublish`: connect with the caller's identity and
/// send the PUBLIC publication statement for one registered operation.
fn execute_prepared_publication(
    name: &str,
    remote_args: &RemotePreparedArgs,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
    publish: bool,
) -> Result<(), CliError> {
    use prepared::RouterPreparedTransport;
    let remote = required_remote(
        remote_args.canister.as_deref(),
        remote_args.network.as_deref(),
        remote_args.identity.as_deref(),
        remote_args.fetch_root_key,
        env,
        loaded,
    )?;
    let mut transport = RouterPreparedTransport::connect(
        &remote.canister,
        &remote.network,
        remote.identity.as_deref(),
        remote.fetch_root_key,
        remote.project_root.as_deref(),
    )?;
    if publish {
        prepared::publish(name, &mut transport)?;
        println!("{name} published to PUBLIC");
    } else {
        prepared::unpublish(name, &mut transport)?;
        println!("{name} unpublished (default-deny restored)");
    }
    Ok(())
}

fn execute_migration(
    command: MigrationCommand,
    env: &ConfigEnv,
    loaded: Option<&LoadedConfig>,
) -> Result<(), CliError> {
    match command {
        MigrationCommand::New(args) => {
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Migrations);
            let artifact =
                migration::create_new(&dir, &args.slug, &args.description, args.up.as_deref())?;
            println!("created {} ({})", artifact.id(), artifact.path.display());
            Ok(())
        }
        MigrationCommand::Plan(args) => {
            let dir = config::resolved_dir(args.dir.as_deref(), loaded, DirKey::Migrations);
            let plan = migration::plan(&dir)?;
            if plan.migrations.is_empty() {
                println!("no migrations");
            } else {
                for artifact in plan.migrations {
                    println!("{} {}", artifact.id(), artifact.checksum_hex());
                }
            }
            Ok(())
        }
        MigrationCommand::Status(args) => {
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                args.fetch_root_key,
                env,
                loaded,
            )?;
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Migrations);
            let mut transport = migration::RouterMigrationTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )?;
            let status = migration::status(&dir, &mut transport)?;
            println!("applied {}/{}", status.applied_count, status.total_count);
            Ok(())
        }
        MigrationCommand::Apply(args) => {
            let remote = required_remote(
                args.canister.as_deref(),
                args.network.as_deref(),
                args.identity.as_deref(),
                args.fetch_root_key,
                env,
                loaded,
            )?;
            let dir = config::resolved_dir(args.dir.dir.as_deref(), loaded, DirKey::Migrations);
            let mut transport = migration::RouterMigrationTransport::connect(
                &remote.canister,
                &remote.network,
                remote.identity.as_deref(),
                remote.fetch_root_key,
                remote.project_root.as_deref(),
            )?;
            let mut renderer =
                migration::MigrationProgressRenderer::new(std::io::stdout().is_terminal());
            let outcomes =
                migration::apply(&dir, &mut transport, &mut |view| renderer.render(view))?;
            renderer.close();
            let summary = migration::ApplySummary::from_outcomes(&outcomes);
            match (summary.applied, summary.replay) {
                (0, 0) => println!("no migrations to apply"),
                (applied, 0) => println!("applied {applied} migrations"),
                (applied, replay) => println!("applied {applied} new, {replay} replay"),
            }
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    let result = ConfigEnv::from_process()
        .map_err(CliError::Config)
        .and_then(|env| parse_and_dispatch(std::env::args().skip(1).collect(), env));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("gleaph: {message}");
            ExitCode::from(message.exit_code())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::config::{ConfigEnv, LoadedConfig};
    use super::{Cli, is_dispatchable_top_level, resolve_codegen, resolve_load, run, run_with_env};
    use crate::load::LoadArgs;
    use crate::load::LoadMode;
    use clap::CommandFactory as _;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMPORARY_OUTPUT_ID: AtomicU64 = AtomicU64::new(0);

    fn temporary_output_path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock must be after the Unix epoch")
            .as_nanos();
        let id = NEXT_TEMPORARY_OUTPUT_ID.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("gleaph-cli-{}-{nonce}-{id}.ts", std::process::id()))
    }

    fn temporary_root(tag: &str) -> PathBuf {
        let nonce = NEXT_TEMPORARY_OUTPUT_ID.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("gleaph-cli-{}-{nonce}-{tag}", std::process::id()));
        fs::create_dir_all(&root).expect("temporary root");
        root
    }

    fn env_with_config(path: &Path) -> ConfigEnv {
        ConfigEnv {
            config: Some(path.to_string_lossy().into_owned()),
            ..ConfigEnv::default()
        }
    }

    fn loaded_config(path: &Path) -> LoadedConfig {
        crate::config::Config::load(Path::new("."), &env_with_config(path))
            .expect("config must load")
            .expect("config must exist")
    }

    #[test]
    fn codegen_subcommand_uses_the_shared_codegen_cli() {
        let fixture_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../codegen/fixtures/typescript-basic");
        let output = temporary_output_path();

        run(vec![
            "codegen".into(),
            "--manifest".into(),
            fixture_dir
                .join("manifest.json")
                .to_string_lossy()
                .into_owned(),
            "--target".into(),
            "ts".into(),
            "--output".into(),
            output.to_string_lossy().into_owned(),
        ])
        .expect("codegen subcommand should generate the fixture");

        let generated = fs::read_to_string(&output).expect("CLI should write the output file");
        let expected = fs::read_to_string(fixture_dir.join("generated.ts"))
            .expect("TypeScript fixture should exist");
        assert_eq!(generated, expected);
        fs::remove_file(output).expect("temporary output should be removable");
    }

    #[test]
    fn rejects_unknown_top_level_command() {
        let error = run(vec!["deploy".into()]).expect_err("unknown commands must fail");
        assert_eq!(error, "unknown command \"deploy\"");
    }

    #[test]
    fn dispatch_allowlist_matches_clap_subcommands_in_both_directions() {
        let declared: Vec<String> = Cli::command()
            .get_subcommands()
            .map(|subcommand| subcommand.get_name().to_owned())
            .filter(|name| name != "help")
            .collect();
        assert!(
            !declared.is_empty(),
            "clap must report TopLevelCommand's subcommands for this contract to hold"
        );
        // Every declared variant's token passes the pre-parse gate: adding a
        // TopLevelCommand variant without extending the allowlist fails here.
        for name in &declared {
            assert!(
                is_dispatchable_top_level(name),
                "subcommand {name:?} exists on TopLevelCommand but the parse_and_dispatch \
                 allowlist rejects it; add it to is_dispatchable_top_level"
            );
        }
        // Every gate token names a real subcommand (help tokens excepted): removing or
        // renaming a variant without pruning the allowlist fails here.
        for token in [
            "codegen",
            "migration",
            "load",
            "embed",
            "prepared",
            "identity",
            "login",
            "signup",
            "network",
        ] {
            assert!(
                declared.iter().any(|name| name == token),
                "allowlist token {token:?} has no matching clap subcommand; prune \
                 is_dispatchable_top_level"
            );
        }
    }

    #[test]
    fn migration_plan_propagates_invalid_migration_errors() {
        let id = NEXT_TEMPORARY_OUTPUT_ID.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gleaph-cli-migration-plan-{}-{id}",
            std::process::id()
        ));
        let package = root.join("000001_invalid");
        fs::create_dir_all(&package).expect("temporary migration root");
        fs::write(
            package.join("migration.toml"),
            "format_version = 1\nid = \"000001_invalid\"\ndescription = \"\"\n",
        )
        .expect("manifest");
        fs::write(package.join("up.gql"), "INSERT (n)\n").expect("invalid statement");

        let output = run(vec![
            "migration".into(),
            "plan".into(),
            "--dir".into(),
            root.to_string_lossy().into_owned(),
        ]);
        let error = output.expect_err("invalid migration must propagate through top-level CLI");
        assert!(error.contains("invalid migration GQL"));
        fs::remove_dir_all(root).expect("temporary migration root cleanup");
    }

    #[test]
    fn codegen_target_and_output_merge_from_config_while_manifest_suppresses_remote_source() {
        let fixture_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../codegen/fixtures/typescript-basic");
        let root = temporary_root("codegen-config");
        let config_path = root.join("gleaph.toml");
        fs::write(
            &config_path,
            "[deployment.ic]\ncanister = \"aaaaa-aa\"\n[codegen]\ntarget = \"typescript\"\ngraph = \"some-graph\"\n",
        )
        .expect("config write");
        let output = temporary_output_path();

        run_with_env(
            vec![
                "codegen".into(),
                "--manifest".into(),
                fixture_dir
                    .join("manifest.json")
                    .to_string_lossy()
                    .into_owned(),
                "--output".into(),
                output.to_string_lossy().into_owned(),
            ],
            env_with_config(&config_path),
        )
        .expect(
            "config target must supply --target; --manifest must suppress config canister and graph",
        );

        let generated = fs::read_to_string(&output).expect("CLI should write the output file");
        let expected = fs::read_to_string(fixture_dir.join("generated.ts"))
            .expect("TypeScript fixture should exist");
        assert_eq!(generated, expected);
        fs::remove_file(output).expect("temporary output cleanup");
        fs::remove_dir_all(root).expect("temporary root cleanup");
    }

    #[test]
    fn remote_commands_report_missing_canister_with_their_sources() {
        for command in ["migration status", "prepared status", "load"] {
            let error = run_with_env(
                command.split_whitespace().map(str::to_owned).collect(),
                ConfigEnv::default(),
            )
            .expect_err("a remote command without any canister source must fail")
            .to_string();
            assert!(
                error.contains("cannot resolve the Router from the Account canister"),
                "{command} must report the unresolved Router: {error}"
            );
        }
    }

    #[test]
    fn config_canister_reaches_transport_validation() {
        let root = temporary_root("config-canister");
        let config_path = root.join("gleaph.toml");
        fs::write(
            &config_path,
            "[deployment.ic]\ncanister = \"not-a-principal\"\n",
        )
        .expect("config write");

        let error = run_with_env(
            vec!["migration".into(), "status".into()],
            env_with_config(&config_path),
        )
        .expect_err("the config canister must be validated by the transport")
        .to_string();
        assert!(
            error.contains("invalid canister principal"),
            "migration status must consume the config canister: {error}"
        );
        fs::remove_dir_all(root).expect("temporary root cleanup");
    }

    #[test]
    fn env_canister_supplies_the_required_connection() {
        let error = run_with_env(
            vec!["prepared".into(), "drop".into(), "some-op".into()],
            ConfigEnv {
                canister: Some("not-a-principal".into()),
                ..ConfigEnv::default()
            },
        )
        .expect_err("GLEAPH_CANISTER must be consumed by the transport")
        .to_string();
        assert!(
            error.contains("invalid canister principal"),
            "prepared drop must consume GLEAPH_CANISTER: {error}"
        );
    }

    fn codegen_args() -> gleaph_codegen::CodegenArgs {
        gleaph_codegen::CodegenArgs {
            manifest: None,
            canister: None,
            graph: None,
            network: None,
            identity: None,
            fetch_root_key: None,
            target: None,
            output: None,
            format: Vec::new(),
        }
    }

    #[test]
    fn resolve_load_merges_load_table_with_config_relative_paths() {
        let root = temporary_root("resolve-load");
        let config_path = root.join("gleaph.toml");
        fs::write(
            &config_path,
            "[deployment.local]\ncanister = \"aaaaa-aa\"\n[load]\ngraph = \"my_graph\"\nstate_file = \".load-state.json\"\n",
        )
        .expect("config write");
        let args = resolve_load(
            LoadArgs {
                artifacts: vec![PathBuf::from("seed.json")],
                canister: None,
                graph: None,
                job: None,
                network: None,
                identity: None,
                fetch_root_key: None,
                format: None,
                vertices: None,
                edges: None,
                updates: None,
                mode: LoadMode::Insert,
                fresh: false,
                state_file: None,
            },
            &ConfigEnv {
                network: Some("local".into()),
                ..ConfigEnv::default()
            },
            Some(&loaded_config(&config_path)),
        )
        .expect("merge");
        assert_eq!(args.canister.as_deref(), Some("aaaaa-aa"));
        assert_eq!(args.network.as_deref(), Some("local"));
        assert_eq!(args.graph.as_deref(), Some("my_graph"));
        assert_eq!(
            args.state_file.as_deref(),
            Some(root.join(".load-state.json").as_path()),
            "state_file must resolve against the config directory"
        );
        fs::remove_dir_all(root).expect("temporary root cleanup");
    }

    #[test]
    fn resolve_codegen_merges_url_deployment_and_codegen_table() {
        let root = temporary_root("resolve-codegen");
        let config_path = root.join("gleaph.toml");
        fs::write(
            &config_path,
            "[deployment.\"https://example.com\"]\ncanister = \"aaaaa-aa\"\nidentity = \"staging.pem\"\nfetch_root_key = true\n[codegen]\ntarget = \"typescript\"\noutput = \"out.ts\"\ngraph = \"g\"\n",
        )
        .expect("config write");
        let mut args = codegen_args();
        args.target = Some("javascript".into());
        let args = resolve_codegen(
            args,
            &ConfigEnv {
                network: Some("https://example.com".into()),
                ..ConfigEnv::default()
            },
            Some(&loaded_config(&config_path)),
        )
        .expect("merge");
        assert_eq!(args.canister.as_deref(), Some("aaaaa-aa"));
        assert_eq!(args.network.as_deref(), Some("https://example.com"));
        assert_eq!(
            args.identity.as_deref(),
            Some(root.join("staging.pem").as_path()),
            "identity must resolve against the config directory"
        );
        assert_eq!(
            args.fetch_root_key,
            Some(true),
            "the URL entry must supply fetch_root_key"
        );
        assert_eq!(
            args.target.as_deref(),
            Some("javascript"),
            "the explicit flag must win over [codegen] target"
        );
        assert_eq!(
            args.output.as_deref(),
            Some(root.join("out.ts").as_path()),
            "output must resolve against the config directory"
        );
        assert_eq!(args.graph.as_deref(), Some("g"));
        fs::remove_dir_all(root).expect("temporary root cleanup");
    }

    #[test]
    fn resolve_codegen_resolves_the_local_network_to_a_concrete_endpoint() {
        // A bare network NAME must not reach codegen: its own resolver maps "local" to the
        // launcher default (port 8000) with no project context, so an icp-cli-managed
        // dynamic gateway (icp.yaml projects) would be missed. The CLI resolves the
        // concrete endpoint (project root known) and hands codegen a URL + fetch flag.
        let root = temporary_root("codegen-local");
        let config_path = root.join("gleaph.toml");
        fs::write(&config_path, "").expect("config write");
        let loaded = loaded_config(&config_path);
        let mut args = codegen_args();
        args.canister = Some("aaaaa-aa".into());
        let args = resolve_codegen(
            args,
            &ConfigEnv {
                network: Some("local".into()),
                ..ConfigEnv::default()
            },
            Some(&loaded),
        )
        .expect("merge");
        assert_eq!(
            args.network.as_deref(),
            Some(crate::remote::DEFAULT_LOCAL_URL),
            "no icp.yaml: launcher default applies, as a concrete URL"
        );
        assert_eq!(
            args.fetch_root_key,
            Some(true),
            "local always fetches the root key"
        );

        // Mainnet keeps its name: codegen's URL arm would demand --fetch-root-key for it.
        let mut args = codegen_args();
        args.canister = Some("aaaaa-aa".into());
        let args = resolve_codegen(
            args,
            &ConfigEnv {
                network: Some("ic".into()),
                ..ConfigEnv::default()
            },
            Some(&loaded),
        )
        .expect("merge");
        assert_eq!(args.network.as_deref(), Some("ic"));
        assert_eq!(args.fetch_root_key, Some(false));
        fs::remove_dir_all(root).expect("temporary root cleanup");
    }

    #[test]
    fn resolve_codegen_never_creates_a_manifest_source() {
        let root = temporary_root("codegen-source");
        let config_path = root.join("gleaph.toml");
        fs::write(&config_path, "[deployment.ic]\ncanister = \"aaaaa-aa\"\n")
            .expect("config write");
        let loaded = loaded_config(&config_path);

        // --manifest suppresses the deployment canister entirely.
        let mut args = codegen_args();
        args.manifest = Some(PathBuf::from("m.json"));
        let args = resolve_codegen(args, &ConfigEnv::default(), Some(&loaded)).expect("merge");
        assert_eq!(
            args.canister, None,
            "--manifest must suppress the deployment canister"
        );

        // Config canister without a config graph still fails IncompleteRemoteSource in run().
        let args =
            resolve_codegen(codegen_args(), &ConfigEnv::default(), Some(&loaded)).expect("merge");
        assert_eq!(args.canister.as_deref(), Some("aaaaa-aa"));
        assert_eq!(args.graph, None);
        let error = gleaph_codegen::run(args).expect_err("canister without graph must fail closed");
        assert_eq!(
            error.to_string(),
            "the Router manifest source needs --canister and --graph; missing graph (set --graph or [codegen] graph)"
        );
        fs::remove_dir_all(root).expect("temporary root cleanup");
    }

    #[test]
    fn resolve_codegen_url_entry_omitting_fetch_root_key_fails_closed() {
        let root = temporary_root("codegen-url-nofetch");
        let config_path = root.join("gleaph.toml");
        fs::write(
            &config_path,
            "[deployment.\"https://example.com\"]\ncanister = \"aaaaa-aa\"\n",
        )
        .expect("config write");
        let mut args = codegen_args();
        args.graph = Some("g".into());
        args.target = Some("typescript".into());
        // The root-key requirement now fires at merge time (the CLI resolves the concrete
        // endpoint and refuses a fetch-less custom URL itself), not inside codegen's runner.
        let error = resolve_codegen(
            args,
            &ConfigEnv {
                network: Some("https://example.com".into()),
                ..ConfigEnv::default()
            },
            Some(&loaded_config(&config_path)),
        )
        .expect_err("omitted fetch_root_key must fail closed at merge");
        assert!(
            error.to_string().contains("requires --fetch-root-key"),
            "the existing root-key-required error must fire: {error}"
        );
        fs::remove_dir_all(root).expect("temporary root cleanup");
    }
}
