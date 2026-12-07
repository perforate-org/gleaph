//! Clap command definitions for `gleaph-operator`.
//!
//! Pure parsing only: every struct here maps 1:1 onto a [`crate::commands`] entry point and
//! is unit-tested for that mapping. Connection flags are global so they can be placed before
//! or after the subcommand (`gleaph-operator -n local artifact ingest …`).

use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

/// Top-level operator command line.
#[derive(Debug, Parser)]
#[command(
    name = "gleaph-operator",
    about = "Gleaph platform-operator tool: Provision artifact, release, and treasury operations"
)]
pub struct Cli {
    /// Provision canister principal.
    #[arg(long, value_name = "PRINCIPAL", global = true)]
    pub provision: Option<String>,
    /// Network name (ic/local) or an HTTP(S) endpoint URL.
    #[arg(
        short = 'n',
        long,
        value_name = "NETWORK",
        default_value = "local",
        global = true
    )]
    pub network: String,
    /// PEM file containing the governance Secp256k1 identity (anonymous when omitted).
    #[arg(long, value_name = "PATH", global = true)]
    pub identity: Option<PathBuf>,
    /// Operation to perform.
    #[command(subcommand)]
    pub command: Command,
}

/// All operations surface through five groups.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Artifact catalog: publish metadata, upload chunks idempotently, poll status.
    #[command(subcommand)]
    Artifact(ArtifactCommand),
    /// Release manifests: publish, activate atomically, or read the active release.
    #[command(subcommand)]
    Release(ReleaseCommand),
    /// Canister lifecycle against active-release artifacts.
    #[command(subcommand)]
    Canister(CanisterCommand),
    /// Deployment grant commands (authorize an issuer to request issuance).
    #[command(subcommand)]
    Grant(GrantCommand),
    /// Read the durable artifact/release audit history.
    #[command(subcommand)]
    Audit(AuditCommand),
    /// Bootstrap tier: Account/Provision self-deploy/upgrade through the IC management
    /// canister (delivered before first mainnet operation).
    #[command(subcommand)]
    Bootstrap(BootstrapCommand),
    /// Service ledger and operator withdrawal of withheld cycles.
    #[command(subcommand)]
    Treasury(TreasuryCommand),
    /// Fiat-backed deployment credit grants and reversals.
    #[command(subcommand)]
    Billing(BillingCommand),
    /// Deployment inspection.
    #[command(subcommand)]
    Deployment(DeploymentCommand),
}

/// Billing grant commands.
#[derive(Debug, Subcommand)]
pub enum BillingCommand {
    /// Grant credit to a deployment from the configured billing authority.
    Grant(BillingGrantArgs),
    /// Reverse a full unused grant by its original authority and key.
    Reverse(BillingReverseArgs),
    /// List grants recorded for one deployment.
    Grants(BillingGrantsArgs),
    /// Print one grant by authority and idempotency key.
    GrantStatus(BillingGrantStatusArgs),
}

/// Deployment query commands.
#[derive(Debug, Subcommand)]
pub enum DeploymentCommand {
    /// Print the owner/operator/credit record for one deployment.
    Show(DeploymentShowArgs),
    /// List canonical jobs for one deployment.
    Jobs(DeploymentJobsArgs),
    /// Print one job with its resources.
    Job(DeploymentJobArgs),
    /// Governance repair of a Managed deployment's owner.
    SetOwner(DeploymentSetOwnerArgs),
    /// Managed -> `SelfCustody` handover by the deployment owner.
    TakeOwnership(DeploymentTakeOwnershipArgs),
    /// Governance transfer of a `SelfCustody` deployment's owner.
    TransferSelfCustody(DeploymentTransferSelfCustodyArgs),
    /// Read-only check of every recorded canister against `canister_status`.
    Reconcile(DeploymentReconcileArgs),
    /// Delete canisters recorded only by failed jobs (requires --yes).
    Repair(DeploymentRepairArgs),
    /// Suspend a deployment (stops canisters, data retained).
    Suspend(DeploymentSuspendArgs),
    /// Cancel a suspension and start the canisters again.
    Resume(DeploymentResumeArgs),
    /// Print the suspension record.
    Termination(DeploymentTerminationArgs),
    /// Delete every canister of a suspended deployment (irreversible).
    Delete(DeploymentDeleteArgs),
    /// Mark suspensions whose grace deadline passed (never deletes).
    Expire(DeploymentExpireArgs),
    /// Resume cleanup of failed jobs still holding created canisters.
    Cleanup(DeploymentCleanupArgs),
}

/// Arguments of `deployment jobs`.
#[derive(Debug, clap::Args)]
pub struct DeploymentJobsArgs {
    /// Deployment principal whose jobs are listed.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Only print the job with this 64-character hex request id.
    #[arg(long, value_name = "HEX")]
    pub request_id: Option<String>,
}

/// Arguments of `deployment job`.
#[derive(Debug, clap::Args)]
pub struct DeploymentJobArgs {
    /// Deployment principal whose job is printed.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// 64-character hex request id.
    #[arg(long, value_name = "HEX")]
    pub request_id: String,
}

/// Arguments of `deployment set-owner`.
#[derive(Debug, clap::Args)]
pub struct DeploymentSetOwnerArgs {
    /// Managed deployment whose owner is replaced.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// New owner principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub owner: String,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `deployment take-ownership`.
#[derive(Debug, clap::Args)]
pub struct DeploymentTakeOwnershipArgs {
    /// Managed deployment whose owner becomes the controller.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `deployment transfer-self-custody`.
#[derive(Debug, clap::Args)]
pub struct DeploymentTransferSelfCustodyArgs {
    /// `SelfCustody` deployment whose owner is replaced.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// New owner principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub owner: String,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `deployment suspend`.
#[derive(Debug, clap::Args)]
pub struct DeploymentSuspendArgs {
    /// Deployment principal to suspend.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Recorded reason (for example `non-payment`).
    #[arg(long, value_name = "TEXT", default_value = "operator request")]
    pub reason: String,
    /// Execute; without this flag only the current record is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `deployment resume`.
#[derive(Debug, clap::Args)]
pub struct DeploymentResumeArgs {
    /// Deployment principal to resume.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Execute; without this flag only the current record is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `deployment termination`.
#[derive(Debug, clap::Args)]
pub struct DeploymentTerminationArgs {
    /// Deployment principal whose suspension record is printed.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
}

/// Arguments of `deployment delete`.
#[derive(Debug, clap::Args)]
pub struct DeploymentDeleteArgs {
    /// Deployment principal to delete.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Repeat the deployment principal to confirm the irreversible delete.
    #[arg(long, value_name = "PRINCIPAL")]
    pub confirm: String,
    /// Governance-only bypass of the grace period.
    #[arg(long)]
    pub force: bool,
    /// Execute; without this flag only the current record is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `deployment expire`.
#[derive(Debug, clap::Args)]
pub struct DeploymentExpireArgs {
    /// Maximum records to mark in one sweep (1-100).
    #[arg(long, default_value_t = 100)]
    pub limit: u32,
}

/// Arguments of `deployment cleanup`.
#[derive(Debug, clap::Args)]
pub struct DeploymentCleanupArgs {
    /// Maximum `CleanupPending` jobs to attempt in one sweep (1-100).
    #[arg(long, default_value_t = 100)]
    pub limit: u32,
}

/// Arguments of `deployment reconcile`.
#[derive(Debug, clap::Args)]
pub struct DeploymentReconcileArgs {
    /// Deployment principal whose recorded canisters are checked.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Also inspect canisters recorded only by a Failed job.
    #[arg(long)]
    pub include_failed: bool,
}

/// Arguments of `deployment repair`.
#[derive(Debug, clap::Args)]
pub struct DeploymentRepairArgs {
    /// Deployment principal whose failed-job canisters are deleted.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Execute; without this flag only the failed-job canisters are listed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `billing grant`.
#[derive(Debug, clap::Args)]
pub struct BillingGrantArgs {
    /// Target deployment principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
    /// Cycles to grant.
    #[arg(long, value_name = "CYCLES")]
    pub amount: u128,
    /// External payment id as a 64-character hex idempotency key.
    #[arg(long, value_name = "HEX")]
    pub idempotency_key: String,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `billing grants`.
#[derive(Debug, clap::Args)]
pub struct BillingGrantsArgs {
    /// Deployment principal whose grants are listed.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
}

/// Arguments of `billing grant-status`.
#[derive(Debug, clap::Args)]
pub struct BillingGrantStatusArgs {
    /// Grant authority principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub grant_authority: String,
    /// Original 64-character hex idempotency key.
    #[arg(long, value_name = "HEX")]
    pub idempotency_key: String,
}

/// Arguments of `billing reverse`.
#[derive(Debug, clap::Args)]
pub struct BillingReverseArgs {
    /// Original grant authority principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub grant_authority: String,
    /// Original grant's 64-character hex idempotency key.
    #[arg(long, value_name = "HEX")]
    pub idempotency_key: String,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `deployment show`.
#[derive(Debug, clap::Args)]
pub struct DeploymentShowArgs {
    /// Deployment principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub deployment: String,
}

/// Service ledger and withdrawal commands.
#[derive(Debug, Subcommand)]
pub enum TreasuryCommand {
    /// Print the withheld platform-fee and compensation-reserve pools.
    Ledger,
    /// Move withheld cycles to a destination canister.
    Withdraw(TreasuryWithdrawArgs),
    /// Print one withdrawal record by idempotency key.
    Status(TreasuryStatusArgs),
}

/// Withdrawal pool selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum TreasuryKind {
    /// Platform fee pool.
    PlatformFees,
    /// Compensation reserve pool.
    CompensationReserve,
}

impl TreasuryKind {
    /// Lowercase command-line name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::PlatformFees => "platform-fees",
            Self::CompensationReserve => "compensation-reserve",
        }
    }
}

/// Arguments of `treasury withdraw`.
#[derive(Debug, clap::Args)]
pub struct TreasuryWithdrawArgs {
    /// Pool to debit.
    #[arg(long, value_name = "KIND")]
    pub kind: TreasuryKind,
    /// Destination canister principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub destination: String,
    /// Cycles to withdraw.
    #[arg(long, value_name = "CYCLES")]
    pub amount: u128,
    /// Caller-chosen 64-character hex idempotency key.
    #[arg(long, value_name = "HEX")]
    pub idempotency_key: String,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `treasury status`.
#[derive(Debug, clap::Args)]
pub struct TreasuryStatusArgs {
    /// 64-character hex idempotency key.
    #[arg(long, value_name = "HEX")]
    pub idempotency_key: String,
}

/// Which bootstrap-tier canister a command operates on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum BootstrapKind {
    /// The Account canister (init takes no arguments).
    Account,
    /// The Provision canister (init takes `ProvisionInitArgs`).
    Provision,
}

impl BootstrapKind {
    /// Lowercase name used on the command line and in output.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Provision => "provision",
        }
    }
}

/// Bootstrap-tier operations (management-canister destination `aaaaa-aa`).
#[derive(Debug, Subcommand)]
pub enum BootstrapCommand {
    /// Create a fresh canister as the caller's principal, upload wasm chunks into its own
    /// chunk store, then install them (`install_chunked_code` mode=install).
    Deploy(BootstrapDeployArgs),
    /// Stop an existing canister, upload wasm chunks, upgrade in place, restart.
    Upgrade(BootstrapUpgradeArgs),
    /// Print `canister_status`: state, cycles, module hash.
    Status(BootstrapStatusArgs),
}

/// Init-argument flags shared by `bootstrap deploy` / `bootstrap upgrade`.
///
/// Exactly one form may be given: `--init-args <JSON>` builds the candid bytes from a
/// typed mirror (Provision only), `--init-args-hex <HEX>` is the universal escape hatch
/// carrying pre-encoded candid bytes verbatim.
#[derive(Debug, clap::Args)]
pub struct BootstrapInitArgs {
    /// Candid-encoded init argument as hex (escape hatch; forwarded verbatim).
    #[arg(long, value_name = "HEX", group = "init-args")]
    pub init_args_hex: Option<String>,
    /// Init argument as JSON, built through the typed mirror (`provision` only;
    /// schema: `crate::bootstrap::ProvisionInitArgsInput`).
    #[arg(long, value_name = "JSON", group = "init-args")]
    pub init_args: Option<String>,
}

/// Arguments of `bootstrap deploy`.
#[derive(Debug, clap::Args)]
pub struct BootstrapDeployArgs {
    /// Which platform canister to deploy.
    #[arg(value_name = "TARGET")]
    pub kind: BootstrapKind,
    /// Path to the wasm file to install.
    #[arg(long, value_name = "PATH")]
    pub wasm: PathBuf,
    /// Init-argument flags (`--init-args` / `--init-args-hex`, mutually exclusive).
    #[command(flatten)]
    pub init_args: BootstrapInitArgs,
    /// Cycles attached to `create_canister`. Defaults to the same amount Provision's
    /// issuance attaches to freshly created canisters (`INITIAL_CANISTER_CYCLES`,
    /// crates/provision/src/canister/mod.rs).
    #[arg(long, value_name = "CYCLES")]
    pub cycles: Option<u128>,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `bootstrap upgrade`.
#[derive(Debug, clap::Args)]
pub struct BootstrapUpgradeArgs {
    /// Which platform canister to upgrade.
    #[arg(value_name = "TARGET")]
    pub kind: BootstrapKind,
    /// Existing target canister principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub target: String,
    /// Path to the wasm file to install.
    #[arg(long, value_name = "PATH")]
    pub wasm: PathBuf,
    /// Init-argument flags (`--init-args` / `--init-args-hex`, mutually exclusive).
    #[command(flatten)]
    pub init_args: BootstrapInitArgs,
    /// Execute; without this flag only the plan is printed.
    #[arg(long)]
    pub yes: bool,
}

/// Arguments of `bootstrap status`.
#[derive(Debug, clap::Args)]
pub struct BootstrapStatusArgs {
    /// Target canister principal (must have the caller as controller).
    #[arg(long, value_name = "PRINCIPAL")]
    pub target: String,
}

/// Canister lifecycle commands.
#[derive(Debug, Subcommand)]
pub enum CanisterCommand {
    /// Install the active release's artifact into an explicit target canister.
    Install(CanisterInstallArgs),
    /// Drop an embedding image no vector index uses from a deployment's Inference canister.
    RetireEmbeddingImage(CanisterRetireEmbeddingImageArgs),
}

/// How `canister install` puts the code into the target.
#[derive(Debug, Clone, Copy, Default, clap::ValueEnum)]
pub enum InstallMode {
    /// Install into a canister with no code.
    #[default]
    Install,
    /// Upgrade a running canister and keep its stable memory.
    Upgrade,
}

/// Arguments of `canister retire-embedding-image`.
#[derive(Debug, clap::Args)]
pub struct CanisterRetireEmbeddingImageArgs {
    /// The deployment's Inference canister.
    #[arg(long, value_name = "PRINCIPAL")]
    pub inference: String,
    /// The deployment's Router, which must report no vector index using the image.
    #[arg(long, value_name = "PRINCIPAL")]
    pub router: String,
    /// SHA-256 (hex) of the image to drop.
    #[arg(long, value_name = "HEX")]
    pub sha256: String,
}

/// Deployment grant commands.
#[derive(Debug, Subcommand)]
pub enum GrantCommand {
    /// Authorize an issuer to request issuance for its own deployment (governance only).
    Upsert(GrantUpsertArgs),
}

/// Artifact catalog commands.
#[derive(Debug, Subcommand)]
pub enum ArtifactCommand {
    /// Plan a wasm file locally, then drive the idempotent ingestion pipeline.
    Ingest(ArtifactIngestArgs),
    /// Query upload status by the identifying triple (kind + version + sha256).
    Status(ArtifactStatusArgs),
}

/// Arguments of `artifact ingest`.
#[derive(Debug, clap::Args)]
pub struct ArtifactIngestArgs {
    /// Path to the wasm file to ingest.
    pub wasm: PathBuf,
    /// Target canister kind (Router | Graph | `PropertyIndex` | `VectorCanister` | `TextCanister` | Inference).
    #[arg(long, value_name = "KIND")]
    pub kind: String,
    /// Semantic version to publish under.
    #[arg(long, value_name = "SEMVER")]
    pub version: String,
}

/// Arguments of `artifact status`.
#[derive(Debug, clap::Args)]
pub struct ArtifactStatusArgs {
    /// Target canister kind.
    #[arg(long, value_name = "KIND")]
    pub kind: String,
    /// Semantic version.
    #[arg(long, value_name = "SEMVER")]
    pub version: String,
    /// Full SHA-256 of the artifact bytes (64 hex characters).
    #[arg(long = "sha256", value_name = "HEX")]
    pub sha256: String,
}

/// Release commands.
#[derive(Debug, Subcommand)]
pub enum ReleaseCommand {
    /// Publish a release manifest declaring exactly one verified artifact per kind.
    Publish(ReleasePublishCliArgs),
    /// Activate a published release (the atomic, release-scoped trust act).
    Activate(ReleaseActivateCliArgs),
    /// Print the currently active release, if any.
    GetActive,
    /// Upload an embedding model image and publish a release that is the active one with this
    /// model (ADR 0148, 0155); `release activate` and an Inference install relay it.
    EmbeddingModel(ReleaseEmbeddingModelArgs),
}

/// Arguments of `release embedding-model`.
#[derive(Debug, clap::Args)]
pub struct ReleaseEmbeddingModelArgs {
    /// `GLEVEMB1` model image (`export_embedding_pack --image` in glev).
    pub image: PathBuf,
    /// Model name as DDL names it, with an optional `@revision` (`bekko-embedding-v1-a8m@2`).
    #[arg(long, value_name = "NAME[@REV]")]
    pub model: String,
    /// Identifier of the release to publish.
    #[arg(long, value_name = "ID")]
    pub release_id: String,
}

/// Arguments of `release publish`.
#[derive(Debug, clap::Args)]
pub struct ReleasePublishCliArgs {
    /// JSON manifest path; see `crate::manifest` for the schema.
    #[arg(long, value_name = "PATH")]
    pub manifest: PathBuf,
}

/// Arguments of `release activate`.
#[derive(Debug, clap::Args)]
pub struct ReleaseActivateCliArgs {
    /// Release identifier previously published.
    #[arg(long, value_name = "ID")]
    pub release_id: String,
}

/// Arguments of `canister install`.
#[derive(Debug, clap::Args)]
pub struct CanisterInstallArgs {
    /// Explicit target canister principal.
    #[arg(long, value_name = "PRINCIPAL")]
    pub target: String,
    /// Which active-release artifact to install.
    #[arg(long, value_name = "KIND")]
    pub kind: String,
    /// Candid-encoded init argument as hex (empty when omitted).
    #[arg(long, value_name = "HEX", default_value = "")]
    pub install_args_hex: String,
    /// Registry version recorded on the install call.
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub registry_version: u64,
    /// `install` for an empty canister, `upgrade` to replace a running canister's code.
    #[arg(long, value_enum, default_value_t = InstallMode::Install)]
    pub mode: InstallMode,
}

/// Arguments of `grant upsert`.
#[derive(Debug, clap::Args)]
pub struct GrantUpsertArgs {
    /// The principal authorized to request issuance.
    #[arg(value_name = "ISSUER")]
    pub issuer: String,
    /// Authorize a relay (the Account canister) that may name a deployment other than itself.
    /// Without this flag the issuer may only name its own deployment.
    #[arg(long)]
    pub relay: bool,
}

/// Audit commands.
#[derive(Debug, Subcommand)]
pub enum AuditCommand {
    /// Print every audit row Provision returns for the caller.
    History,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("gleaph-operator").chain(args.iter().copied()))
            .expect("parse")
    }

    fn parse_err(args: &[&str]) -> String {
        Cli::try_parse_from(std::iter::once("gleaph-operator").chain(args.iter().copied()))
            .expect_err("must fail")
            .to_string()
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn ingest_maps_positional_wasm_and_kind_version_flags() {
        let cli = parse(&[
            "artifact",
            "ingest",
            "router.wasm",
            "--kind",
            "Graph",
            "--version",
            "1.2.3",
        ]);
        assert_eq!(cli.network, "local", "--network defaults to local");
        assert!(cli.provision.is_none());
        assert!(cli.identity.is_none());
        match cli.command {
            Command::Artifact(ArtifactCommand::Ingest(args)) => {
                assert_eq!(args.wasm, PathBuf::from("router.wasm"));
                assert_eq!(args.kind, "Graph");
                assert_eq!(args.version, "1.2.3");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn treasury_commands_map_their_flags() {
        let key = "b".repeat(64);
        let cli = parse(&[
            "treasury",
            "withdraw",
            "--kind",
            "platform-fees",
            "--destination",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--amount",
            "1000",
            "--idempotency-key",
            &key,
        ]);
        match cli.command {
            Command::Treasury(TreasuryCommand::Withdraw(args)) => {
                assert_eq!(args.kind, TreasuryKind::PlatformFees);
                assert_eq!(args.destination, "r7inp-6aaaa-aaaaa-aaabq-cai");
                assert_eq!(args.amount, 1000);
                assert_eq!(args.idempotency_key, key);
                assert!(!args.yes, "withdraw is a preview without --yes");
            }
            other => panic!("wrong treasury mapping: {other:?}"),
        }
        let cli = parse(&["treasury", "status", "--idempotency-key", &key]);
        assert!(matches!(
            cli.command,
            Command::Treasury(TreasuryCommand::Status(args)) if args.idempotency_key == key
        ));
    }

    #[test]
    fn billing_and_deployment_commands_map_their_flags() {
        let key = "c".repeat(64);
        let cli = parse(&[
            "billing",
            "grant",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--amount",
            "5000",
            "--idempotency-key",
            &key,
        ]);
        match cli.command {
            Command::Billing(BillingCommand::Grant(args)) => {
                assert_eq!(args.deployment, "r7inp-6aaaa-aaaaa-aaabq-cai");
                assert_eq!(args.amount, 5000);
                assert_eq!(args.idempotency_key, key);
                assert!(!args.yes);
            }
            other => panic!("wrong billing mapping: {other:?}"),
        }
        let cli = parse(&[
            "deployment",
            "show",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
        ]);
        assert!(matches!(
            cli.command,
            Command::Deployment(DeploymentCommand::Show(args))
                if args.deployment == "r7inp-6aaaa-aaaaa-aaabq-cai"
        ));
    }

    #[test]
    fn global_connection_flags_work_before_and_after_the_subcommand() {
        let after = parse(&[
            "artifact",
            "status",
            "--kind",
            "Router",
            "--version",
            "0.1.0",
            "--sha256",
            &"a".repeat(64),
            "--provision",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "-n",
            "ic",
            "--identity",
            "/tmp/gov.pem",
        ]);
        assert_eq!(
            after.provision.as_deref(),
            Some("r7inp-6aaaa-aaaaa-aaabq-cai")
        );
        assert_eq!(after.network, "ic");
        assert_eq!(
            after.identity.as_deref(),
            Some(std::path::Path::new("/tmp/gov.pem"))
        );

        // Same flags placed first must land in the same fields.
        let before = parse(&[
            "--provision",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "artifact",
            "status",
            "--kind",
            "Router",
            "--version",
            "0.1.0",
            "--sha256",
            &"a".repeat(64),
        ]);
        assert_eq!(before.provision, after.provision);
        match before.command {
            Command::Artifact(ArtifactCommand::Status(args)) => {
                assert_eq!(args.kind, "Router");
                assert_eq!(args.version, "0.1.0");
                assert_eq!(args.sha256, "a".repeat(64));
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn release_commands_map_manifest_and_release_id() {
        let cli = parse(&["release", "publish", "--manifest", "rel.json"]);
        match cli.command {
            Command::Release(ReleaseCommand::Publish(args)) => {
                assert_eq!(args.manifest, PathBuf::from("rel.json"));
            }
            other => panic!("wrong command mapping: {other:?}"),
        }

        let cli = parse(&["release", "activate", "--release-id", "rel-9"]);
        match cli.command {
            Command::Release(ReleaseCommand::Activate(args)) => {
                assert_eq!(args.release_id, "rel-9");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }

        assert!(matches!(
            parse(&["release", "get-active"]).command,
            Command::Release(ReleaseCommand::GetActive)
        ));

        let cli = parse(&[
            "release",
            "embedding-model",
            "a8m.glevemb1",
            "--model",
            "bekko-embedding-v1-a8m@2",
            "--release-id",
            "rel-10",
        ]);
        match cli.command {
            Command::Release(ReleaseCommand::EmbeddingModel(args)) => {
                assert_eq!(args.image, PathBuf::from("a8m.glevemb1"));
                assert_eq!(args.model, "bekko-embedding-v1-a8m@2");
                assert_eq!(args.release_id, "rel-10");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn canister_install_requires_target_kind_and_defaults_optional_fields() {
        let cli = parse(&[
            "canister",
            "install",
            "--target",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--kind",
            "TextCanister",
        ]);
        match cli.command {
            Command::Canister(CanisterCommand::Install(args)) => {
                assert_eq!(args.target, "r7inp-6aaaa-aaaaa-aaabq-cai");
                assert_eq!(args.kind, "TextCanister");
                assert_eq!(args.install_args_hex, "");
                assert_eq!(args.registry_version, 0);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }

        let error = parse_err(&["canister", "install", "--kind", "Router"]);
        assert!(error.contains("--target"), "got: {error}");
    }
    #[test]
    fn grant_upsert_maps_issuer() {
        let cli = parse(&["grant", "upsert", "r7inp-6aaaa-aaaaa-aaabq-cai"]);
        match cli.command {
            Command::Grant(GrantCommand::Upsert(args)) => {
                assert_eq!(args.issuer, "r7inp-6aaaa-aaaaa-aaabq-cai");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn audit_history_parses() {
        assert!(matches!(
            parse(&["audit", "history"]).command,
            Command::Audit(AuditCommand::History)
        ));
    }

    #[test]
    fn bootstrap_deploy_maps_kind_wasm_and_defaults() {
        let cli = parse(&[
            "bootstrap",
            "deploy",
            "provision",
            "--wasm",
            "provision.wasm",
            "--init-args",
            r#"{"governance_principal":"renrz-6aaaa-aaaaa-aaabq-cai"}"#,
        ]);
        match cli.command {
            Command::Bootstrap(BootstrapCommand::Deploy(args)) => {
                assert_eq!(args.kind, BootstrapKind::Provision);
                assert_eq!(args.wasm, PathBuf::from("provision.wasm"));
                assert_eq!(
                    args.init_args.init_args.as_deref(),
                    Some(r#"{"governance_principal":"renrz-6aaaa-aaaaa-aaabq-cai"}"#)
                );
                assert!(args.init_args.init_args_hex.is_none());
                assert_eq!(args.cycles, None);
                assert!(!args.yes, "--yes must default to plan-only");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }

        // Hex form + explicit cycles + confirm.
        let cli = parse(&[
            "bootstrap",
            "deploy",
            "account",
            "--wasm",
            "account.wasm",
            "--init-args-hex",
            "00ff",
            "--cycles",
            "2000000000000",
            "--yes",
        ]);
        match cli.command {
            Command::Bootstrap(BootstrapCommand::Deploy(args)) => {
                assert_eq!(args.kind, BootstrapKind::Account);
                assert_eq!(args.init_args.init_args_hex.as_deref(), Some("00ff"));
                assert!(args.init_args.init_args.is_none());
                assert_eq!(args.cycles, Some(2_000_000_000_000));
                assert!(args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn bootstrap_init_arg_forms_are_mutually_exclusive() {
        let error = parse_err(&[
            "bootstrap",
            "deploy",
            "provision",
            "--wasm",
            "p.wasm",
            "--init-args",
            "{}",
            "--init-args-hex",
            "00",
        ]);
        assert!(
            error.contains("cannot be used with"),
            "expected clap conflict, got: {error}"
        );
    }

    #[test]
    fn bootstrap_upgrade_requires_target_and_maps_all_flags() {
        let error = parse_err(&["bootstrap", "upgrade", "account", "--wasm", "a.wasm"]);
        assert!(error.contains("--target"), "got: {error}");

        let cli = parse(&[
            "bootstrap",
            "upgrade",
            "provision",
            "--target",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--wasm",
            "provision.wasm",
            "--yes",
        ]);
        match cli.command {
            Command::Bootstrap(BootstrapCommand::Upgrade(args)) => {
                assert_eq!(args.kind, BootstrapKind::Provision);
                assert_eq!(args.target, "r7inp-6aaaa-aaaaa-aaabq-cai");
                assert_eq!(args.wasm, PathBuf::from("provision.wasm"));
                assert!(args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_jobs_maps_target_principal() {
        let cli = parse(&[
            "deployment",
            "jobs",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Jobs(args)) => {
                assert_eq!(args.deployment, "r7inp-6aaaa-aaaaa-aaabq-cai");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_set_owner_maps_owner() {
        let cli = parse(&[
            "deployment",
            "set-owner",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--owner",
            "aaaaa-aa",
            "--yes",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::SetOwner(args)) => {
                assert_eq!(args.owner, "aaaaa-aa");
                assert!(args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_take_ownership_defaults_to_preview() {
        let cli = parse(&[
            "deployment",
            "take-ownership",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::TakeOwnership(args)) => {
                assert!(!args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn billing_grants_maps_deployment() {
        let cli = parse(&[
            "billing",
            "grants",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
        ]);
        match cli.command {
            Command::Billing(BillingCommand::Grants(args)) => {
                assert_eq!(args.deployment, "r7inp-6aaaa-aaaaa-aaabq-cai");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn billing_grant_status_maps_key() {
        let cli = parse(&[
            "billing",
            "grant-status",
            "--grant-authority",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--idempotency-key",
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        ]);
        match cli.command {
            Command::Billing(BillingCommand::GrantStatus(args)) => {
                assert_eq!(args.grant_authority, "r7inp-6aaaa-aaaaa-aaabq-cai");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_suspend_and_resume_map_flags() {
        let cli = parse(&[
            "deployment",
            "suspend",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--reason",
            "non-payment",
            "--yes",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Suspend(args)) => {
                assert_eq!(args.reason, "non-payment");
                assert!(args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }

        let cli = parse(&[
            "deployment",
            "resume",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Resume(args)) => {
                assert!(!args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_delete_requires_confirmation_flags() {
        let cli = parse(&[
            "deployment",
            "delete",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--confirm",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--force",
            "--yes",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Delete(args)) => {
                assert_eq!(args.deployment, args.confirm);
                assert!(args.force);
                assert!(args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_expire_maps_limit() {
        let cli = parse(&["deployment", "expire", "--limit", "25"]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Expire(args)) => {
                assert_eq!(args.limit, 25);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_cleanup_maps_limit() {
        let cli = parse(&["deployment", "cleanup", "--limit", "7"]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Cleanup(args)) => {
                assert_eq!(args.limit, 7);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_job_maps_request_id() {
        let cli = parse(&[
            "deployment",
            "job",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--request-id",
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Job(args)) => {
                assert_eq!(
                    args.request_id,
                    "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
                );
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_jobs_accepts_request_id_filter() {
        let cli = parse(&[
            "deployment",
            "jobs",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--request-id",
            "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Jobs(args)) => {
                assert_eq!(
                    args.request_id.as_deref(),
                    Some("00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff")
                );
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_reconcile_maps_target_principal() {
        let cli = parse(&[
            "deployment",
            "reconcile",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Reconcile(args)) => {
                assert_eq!(args.deployment, "r7inp-6aaaa-aaaaa-aaabq-cai");
                assert!(!args.include_failed);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_reconcile_accepts_include_failed() {
        let cli = parse(&[
            "deployment",
            "reconcile",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--include-failed",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Reconcile(args)) => {
                assert!(args.include_failed);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn deployment_repair_maps_target_and_confirmation() {
        let cli = parse(&[
            "deployment",
            "repair",
            "--deployment",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
            "--yes",
        ]);
        match cli.command {
            Command::Deployment(DeploymentCommand::Repair(args)) => {
                assert_eq!(args.deployment, "r7inp-6aaaa-aaaaa-aaabq-cai");
                assert!(args.yes);
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }

    #[test]
    fn bootstrap_status_maps_target_principal() {
        let cli = parse(&[
            "bootstrap",
            "status",
            "--target",
            "r7inp-6aaaa-aaaaa-aaabq-cai",
        ]);
        match cli.command {
            Command::Bootstrap(BootstrapCommand::Status(args)) => {
                assert_eq!(args.target, "r7inp-6aaaa-aaaaa-aaabq-cai");
            }
            other => panic!("wrong command mapping: {other:?}"),
        }
    }
}
