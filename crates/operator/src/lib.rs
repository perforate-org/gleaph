//! Gleaph platform-operator tool (ADR 0087).
//!
//! `gleaph-operator` is the persona boundary for platform operations: artifact
//! publish-metadata / upload-chunk / get-status, release publish / activate / get-active,
//! release-install to an explicit target canister, deployment-binding install, and
//! audit-history readback, plus the bootstrap tier — Account/Provision self-deploy/upgrade
//! through the IC management canister, delivered before first production operation. All
//! protocol logic (chunk splitting, hashing, ordering, idempotent resume) lives in the shared
//! [`gleaph_artifact_api`] library, and the IC ingress transport plus the wire mirrors for
//! the operations outside the ingestion pipeline (`release_install`,
//! `upsert_deployment_grant`, `artifact_audit_history`) live in the shared
//! [`gleaph_ingress_client`] crate (re-exported through [`transport`] / [`wire`]); this crate
//! owns the command surface.
//!
//! Module map:
//! - [`cli`]: clap definitions (pure parsing, unit-tested offline).
//! - [`commands`]: command → logic mapping and output printing.
//! - [`transport`]: re-export of the shared IC ingress layer and typed Provision client
//!   ([`gleaph_ingress_client`]); the dev CLI's catalog seeding consumes the same layer.
//! - [`bootstrap`]: bootstrap-tier Account/Provision self-deploy/upgrade through the IC
//!   management canister, reusing [`transport`].
//! - [`net`]: network/endpoint resolution and PEM identity handling (dev-CLI conventions).
//! - [`wire`]: mirrored candid types for install/binding/audit operations.
//! - [`encoding`]: local textual forms — kind names, SHA-256 hex, identity labels.
//! - [`error`]: operator-facing error type with human-readable rendering for every server
//!   rejection variant.
//! - [`manifest`]: release-publish JSON manifest loading.

#![expect(
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::format_collect,
    clippy::format_push_string,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::needless_continue,
    clippy::needless_pass_by_value,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    unused_qualifications,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::unnecessary_trailing_comma,
        clippy::unused_async_trait_impl,
        clippy::wildcard_enum_match_arm,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![warn(missing_docs)]

pub mod bootstrap;
pub mod cli;
pub mod commands;
pub mod encoding;
pub mod error;
pub mod manifest;
pub mod net;
pub mod transport;
pub mod wire;

use crate::cli::{Cli, Command};
use crate::error::OperatorError;

/// Run one parsed command line to completion. The binary shell only adds the async runtime
/// and the process exit code around this entry point.
pub async fn run(cli: Cli) -> Result<(), OperatorError> {
    // Bootstrap-tier commands target the management canister directly; they neither need
    // nor accept --provision, so connection resolution is told to skip it.
    let requires_provision = !matches!(cli.command, Command::Bootstrap(_));
    let connection = commands::Connection::resolve(
        cli.provision.as_deref(),
        &cli.network,
        cli.identity.as_deref(),
        requires_provision,
    )?;
    commands::execute(cli.command, &connection).await
}
