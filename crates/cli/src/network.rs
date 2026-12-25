//! `gleaph network` — start a local IC network and deploy the platform canisters.
//!
//! When an `icp.yaml` is present, the network is started by delegating to `icp-cli` (so the same
//! network is used). Without one, Gleaph downloads and runs the `icp-cli-network-launcher`
//! (a PocketIC-based local subnet) as a child process. The platform canisters (Account,
//! Provision) are then deployed by calling the management canister directly via `ic-agent`.
//!
//! With `--platform-wasm-dir`, bring-up additionally seeds the Provision artifact catalog
//! through the shared ingestion library ([`gleaph_ingress_client`] + [`gleaph_artifact_api`];
//! pure-CLI bring-up seeds the local catalog): the five platform
//! kinds are ingested idempotently from their conventional file names, then release
//! `"default"` is published and activated so lazy Router issuance can install the
//! Router from the catalog. The operator tool remains the mainnet/operations entry point for
//! the same surfaces.

use crate::config::{self, LoadedConfig};
use crate::progress::{ProgressLine, bar};
use crate::remote::RemoteTransport;
#[cfg(test)]
use candid::Decode;
use candid::Encode;
use ic_agent::Identity;
use ic_management_canister_types::{
    CanisterIdRecord, CanisterInstallMode, ChunkHash, CreateCanisterArgs, InstallChunkedCodeArgs,
    ProvisionalCreateCanisterWithCyclesArgs, UploadChunkArgs,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Child;

use gleaph_artifact_api::types::MAX_CHUNK_BYTES;

/// Result of starting a network.
pub struct StartResult {
    /// The platform mapping written.
    pub mapping: BTreeMap<String, String>,
    /// The gateway port, for a Gleaph-owned network.
    pub gateway_port: Option<u16>,
    /// The resolved gateway endpoint for an icp-cli-managed network (dynamic port, read from
    /// `icp network status`). `None` for a Gleaph-owned network (whose endpoint is the
    /// launcher's fixed port) or when icp could not report one.
    pub gateway_url: Option<String>,
    /// The launcher child process, for a Gleaph-owned network (caller must keep it alive).
    pub launcher_child: Option<Child>,
}

/// Start the local network and deploy the platform canisters, writing the mapping.
///
/// `network` is the network name (default "local"). `project_root` is where `icp.yaml` is looked
/// up. `account_wasm` / `provision_wasm` are the local wasm paths (online distribution is a later
/// slice).
///
/// # Errors
///
/// Returns a message when the network cannot be started or reached (including a launcher
/// download or spawn failure), no identity is active, a platform canister cannot be created or
/// installed, or the mapping cannot be written.
pub fn start(
    network: &str,
    project_root: &Path,
    loaded: &LoadedConfig,
    account_wasm: &Path,
    provision_wasm: &Path,
    background: bool,
    identity_pem: Option<&Path>,
) -> Result<StartResult, String> {
    let mut launcher_child = None;
    let mut gateway_port = None;
    let mut gateway_url: Option<String> = None;
    if crate::identity::has_icp_yaml(project_root) {
        // icp-cli-managed network: reuse a running instance when one exists — `icp network
        // start` fails on an already-running network, so probe the status endpoint first and
        // only start when it is down.
        let already_running = crate::remote::icp_gateway_url(network);
        if already_running.is_none() {
            // Delegate network start to icp-cli.
            let mut cmd = std::process::Command::new("icp");
            cmd.args(["network", "start", network]);
            if background {
                cmd.arg("-d");
            }
            let status = cmd
                .status()
                .map_err(|e| format!("run `icp network start`: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "`icp network start {network}` failed with status {status}"
                ));
            }
        }
        // icp-cli networks bind the gateway on a dynamic port: resolve the real endpoint once
        // here and hand it to the deploy transport as the network selector (a URL —
        // `resolve_network` routes it unchanged). Data-plane commands re-resolve `"local"`
        // through the same `icp network status` path in `resolve_network`.
        match crate::remote::icp_gateway_url(network) {
            Some(url) => {
                println!(
                    "using icp network '{network}' at {url}{}",
                    if already_running.is_some() {
                        " (already running)"
                    } else {
                        ""
                    }
                );
                gateway_url = Some(url);
            }
            None => eprintln!(
                "warning: `icp network status {network}` reported no Api Url; \
                 falling back to {}",
                crate::remote::DEFAULT_LOCAL_URL
            ),
        }
    } else {
        // Gleaph-owned local network: download and run the launcher.
        let launcher = download_launcher()?;
        let (child, port) = spawn_launcher(&launcher, network, background)?;
        launcher_child = Some(child);
        gateway_port = Some(port);
    }
    // The icp delegation branch passes the resolved gateway URL as the network selector;
    // `resolve_network` routes URLs through unchanged (root key still fetched).
    let network_endpoint = gateway_url.as_deref().unwrap_or(network);

    // Connect to the management canister (aaaaa-aa) on the local network. The session identity
    // signs the deploy calls; its principal is Provision's governance authority at init.
    let transport = RemoteTransport::connect(
        "aaaaa-aa",
        network_endpoint,
        identity_pem,
        true,
        Some(project_root),
    )?;

    let account_id = deploy_canister(&transport, account_wasm)?;
    let governance_principal = identity_pem
        .map(identity_principal)
        .transpose()?
        .ok_or("no active identity; run `gleaph login` or `gleaph identity new` first")?;
    let init_arg = provision_init_args(governance_principal)?;
    let provision_id = install_canister(&transport, provision_wasm, init_arg)?;

    // Seed the Account canister as an authorized deployment-grant issuer. The user's first
    // Router issuance flows through the Account canister (`authorize_router_issuance` →
    // provision `accept_envelope`), so without this grant that first issuance is rejected
    // with NotAuthorized. Seeding is mandatory for the production bootstrap flow, so a
    // failure aborts `network start`.
    seed_deployment_grant(
        &transport,
        &provision_id,
        &account_id,
        DeploymentGrantScope::Relay,
    )?;

    let mut mapping = BTreeMap::new();
    mapping.insert("account".to_owned(), account_id.to_text());
    mapping.insert("provision".to_owned(), provision_id.to_text());
    config::write_mapping(loaded, network, &mapping).map_err(|e| format!("write mapping: {e}"))?;
    Ok(StartResult {
        mapping,
        gateway_port,
        gateway_url,
        launcher_child,
    })
}

/// Download the `icp-cli-network-launcher` binary from GitHub Releases, caching it under the
/// user config dir. Returns the path to the launcher binary.
fn download_launcher() -> Result<PathBuf, String> {
    let cache_dir = std::env::var_os("GLEAPH_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("gleaph"))
        })
        .ok_or("cannot determine user config directory")?
        .join("launcher");
    let launcher_path = cache_dir.join("icp-cli-network-launcher");
    if launcher_path.is_file() {
        return Ok(launcher_path);
    }

    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        other => return Err(format!("unsupported arch {other}")),
    };
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        other => return Err(format!("unsupported os {other}")),
    };

    // Resolve the latest version from the GitHub API.
    let client = reqwest::blocking::Client::new();
    let latest: serde_json::Value = client
        .get("https://api.github.com/repos/dfinity/icp-cli-network-launcher/releases/latest")
        .header("User-Agent", "gleaph")
        .send()
        .map_err(|e| format!("fetch latest launcher version: {e}"))?
        .error_for_status()
        .map_err(|e| format!("fetch latest launcher version: {e}"))?
        .json()
        .map_err(|e| format!("parse latest launcher version: {e}"))?;
    let version = latest["tag_name"]
        .as_str()
        .ok_or("no tag_name in latest launcher release")?;

    let url = format!(
        "https://github.com/dfinity/icp-cli-network-launcher/releases/download/{version}/icp-cli-network-launcher-{arch}-{os}-{version}.tar.gz"
    );
    let bytes = client
        .get(&url)
        .header("User-Agent", "gleaph")
        .send()
        .map_err(|e| format!("download launcher: {e}"))?
        .error_for_status()
        .map_err(|e| format!("download launcher: {e}"))?
        .bytes()
        .map_err(|e| format!("read launcher download: {e}"))?;

    // Extract the tar.gz into the cache dir.
    std::fs::create_dir_all(&cache_dir).map_err(|e| format!("create launcher cache dir: {e}"))?;
    let gz = flate2::read::GzDecoder::new(&bytes[..]);
    let mut archive = tar::Archive::new(gz);
    archive
        .unpack(&cache_dir)
        .map_err(|e| format!("extract launcher: {e}"))?;

    // Release v15+ archives nest the binaries under a versioned directory
    // (`<name>-<arch>-<os>-<version>/icp-cli-network-launcher`, plus the bundled
    // `pocket-ic`), while the cache contract (and `spawn_launcher`) expects a bare
    // `icp-cli-network-launcher` path. Stage whatever layout the archive produced into the
    // flat cache shape.
    normalize_extracted_launcher(&cache_dir, &launcher_path)?;

    Ok(launcher_path)
}

/// Locate the extracted `icp-cli-network-launcher` binary anywhere under `cache_dir` and copy
/// it (with its sibling `pocket-ic`, which the launcher resolves next to itself) to the bare
/// `launcher_path` cache layout. Idempotent: an already-flat archive is a no-op.
fn normalize_extracted_launcher(cache_dir: &Path, launcher_path: &Path) -> Result<(), String> {
    if launcher_path.is_file() {
        return Ok(());
    }
    let mut found_launcher = None;
    let mut stack = vec![cache_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).map_err(|e| format!("read launcher cache: {e}"))?;
        for entry in entries {
            let path = entry
                .map_err(|e| format!("read launcher cache: {e}"))?
                .path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|name| name.to_str())
                == Some("icp-cli-network-launcher")
                && path != launcher_path
            {
                found_launcher = Some(path);
            }
        }
    }
    let Some(found) = found_launcher else {
        return Err("launcher archive contained no icp-cli-network-launcher binary".into());
    };
    std::fs::copy(&found, launcher_path).map_err(|e| format!("stage launcher binary: {e}"))?;
    if let Some(parent) = found.parent() {
        let pocket_ic = parent.join("pocket-ic");
        if pocket_ic.is_file() {
            std::fs::copy(&pocket_ic, cache_dir.join("pocket-ic"))
                .map_err(|e| format!("stage pocket-ic: {e}"))?;
        }
    }
    Ok(())
}

/// Spawn the launcher as a child process, waiting for its status file. Returns the child and the
/// gateway port.
///
/// In background mode the child is detached (its stdio is redirected) and the PID is recorded so
/// `gleaph network stop` can terminate it; the returned `Child` is still owned by the caller but
/// the process outlives it.
fn spawn_launcher(
    launcher_path: &Path,
    network: &str,
    background: bool,
) -> Result<(Child, u16), String> {
    let state_dir = std::env::temp_dir().join(format!("gleaph-{network}-state"));
    let status_dir = std::env::temp_dir().join(format!("gleaph-{network}-status"));

    // Refuse to start a second network while a background launcher is already running; its
    // state dir is in use and a fresh start would clobber it.
    if let Some(pid) = read_alive_pid(network)? {
        return Err(format!(
            "network '{network}' is already running (launcher pid {pid}); run `gleaph network stop` first"
        ));
    }

    // Start from a fresh state dir. The launcher persists PocketIC state across restarts, and a
    // previous run killed mid-write leaves the subnet state incomplete, which makes the next
    // launch panic ("The state of subnet ... is incomplete"). The official icp-cli removes the
    // state dir before each start; do the same (GAP-2026-08-24-006).
    if state_dir.exists() {
        std::fs::remove_dir_all(&state_dir)
            .map_err(|e| format!("remove stale state dir {}: {e}", state_dir.display()))?;
    }
    std::fs::create_dir_all(&state_dir).map_err(|e| format!("create state dir: {e}"))?;
    std::fs::create_dir_all(&status_dir).map_err(|e| format!("create status dir: {e}"))?;

    let mut cmd = std::process::Command::new(launcher_path);
    cmd.args([
        "--interface-version",
        "1.1.0",
        "--state-dir",
        state_dir.to_str().unwrap(),
        "--bind",
        "127.0.0.1",
        "--gateway-port",
        "8000",
        "--status-dir",
        status_dir.to_str().unwrap(),
    ]);
    if background {
        // Detach: redirect stdio to log files and create a new session so the launcher (and its
        // PocketIC process chain) survives the CLI's exit and a terminal close. Without `setsid`
        // the launcher stays in the CLI's session and dies on SIGHUP when the controlling
        // terminal closes (GAP-2026-08-24-006(b)).
        //
        // stdout/stderr go to files (not `/dev/null`) so a launcher that dies during startup
        // leaves a diagnosable trace; the official icp-cli does the same.
        let stdout_log = state_dir.join("launcher.stdout.log");
        let stderr_log = state_dir.join("launcher.stderr.log");
        let stdout = std::fs::File::create(&stdout_log)
            .map_err(|e| format!("create launcher stdout log {}: {e}", stdout_log.display()))?;
        let stderr = std::fs::File::create(&stderr_log)
            .map_err(|e| format!("create launcher stderr log {}: {e}", stderr_log.display()))?;
        cmd.stdout(std::process::Stdio::from(stdout));
        cmd.stderr(std::process::Stdio::from(stderr));
        cmd.stdin(std::process::Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn launcher: {e}"))?;

    // Wait for the status file to appear, detecting a premature launcher exit so the caller gets
    // the launcher's stderr instead of a bare timeout. Any failure owns killing the child before
    // returning: a live launcher without a PID file would make the next start delete its state dir.
    let status_file = status_dir.join("status.json");
    let result = (|| -> Result<u16, String> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&status_file) {
                let status: LauncherStatus = serde_json::from_str(&text)
                    .map_err(|e| format!("parse launcher status: {e}"))?;
                if status.v == "1" {
                    wait_for_gateway(status.gateway_port)?;
                    return Ok(status.gateway_port);
                }
            }
            // If the launcher exited before writing a ready status file, surface its stderr.
            if let Some(status) = child
                .try_wait()
                .map_err(|e| format!("wait launcher: {e}"))?
            {
                let stderr_log = state_dir.join("launcher.stderr.log");
                let tail = std::fs::read_to_string(&stderr_log)
                    .unwrap_or_else(|_| "<stderr log unavailable>".to_string());
                return Err(format!(
                    "launcher exited prematurely with {status} before writing a ready status file; \
                     stderr tail:\n{tail}"
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        Err("launcher did not become ready within 30s".into())
    })();
    match result {
        Ok(port) => {
            if background {
                std::fs::write(pid_file(network), child.id().to_string())
                    .map_err(|e| format!("record launcher pid: {e}"))?;
            }
            Ok((child, port))
        }
        Err(error) => {
            terminate_launcher(&mut child, network, background);
            Err(error)
        }
    }
}

/// Kill a launcher child that failed its readiness handshake and remove any pid record. The
/// success path never calls this: the child is returned to the caller (and, in background mode,
/// the recorded pid lets `network stop` own it).
fn terminate_launcher(child: &mut Child, network: &str, background: bool) {
    let _ = child.kill();
    let _ = child.wait();
    if background {
        let _ = std::fs::remove_file(pid_file(network));
    }
}

/// Poll the gateway's HTTP status endpoint until it accepts connections. The launcher writes its
/// status file just before the PocketIC gateway binds, so a caller that connects immediately can
/// race it and fail the root-key fetch; probing the real endpoint removes the window.
fn wait_for_gateway(port: u16) -> Result<(), String> {
    let url = format!("http://127.0.0.1:{port}/api/v2/status");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut last_error = String::from("gateway not polled");
    while std::time::Instant::now() < deadline {
        match reqwest::blocking::Client::new()
            .get(&url)
            .timeout(std::time::Duration::from_secs(2))
            .send()
        {
            Ok(_) => return Ok(()),
            Err(e) => last_error = e.to_string(),
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    Err(format!(
        "launcher gateway did not accept connections within 30s ({url}): {last_error}"
    ))
}

/// The PID file for a background network, under the user config dir.
fn pid_file(network: &str) -> PathBuf {
    std::env::var_os("GLEAPH_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("gleaph"))
        })
        .unwrap_or_else(|| PathBuf::from("."))
        .join(format!("network-{network}.pid"))
}

/// Read the PID file and return the PID if the process is alive. If the file is absent, returns
/// `Ok(None)`. If the process is dead, removes the stale PID file and returns `Ok(None)`.
fn read_alive_pid(network: &str) -> Result<Option<u32>, String> {
    let path = pid_file(network);
    let pid_text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    let pid: u32 = pid_text
        .trim()
        .parse()
        .map_err(|e| format!("parse pid: {e}"))?;
    // Probe the process without sending a signal (signal 0).
    let alive = unsafe { libc::kill(pid as i32, 0) == 0 };
    if !alive {
        // Stale PID file: the process is gone. Clean it up.
        let _ = std::fs::remove_file(&path);
        return Ok(None);
    }
    Ok(Some(pid))
}

/// Stop a background network by reading its PID file and terminating the process. A missing or
/// stale PID file is not an error.
///
/// # Errors
///
/// Returns a message when the PID file does not hold a valid PID.
pub fn stop(network: &str) -> Result<(), String> {
    let path = pid_file(network);
    let Some(pid) = read_alive_pid(network)? else {
        // No live process (absent or stale PID file already cleaned up).
        return Ok(());
    };
    // Send SIGINT (like icp-cli) so the launcher cleans up.
    unsafe {
        libc::kill(pid as i32, libc::SIGINT);
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// Report the status of a background network: whether the launcher process is alive and, if so,
/// the gateway port.
///
/// # Errors
///
/// Returns a message when the PID file does not hold a valid PID.
pub fn status(network: &str) -> Result<NetworkStatus, String> {
    let Some(pid) = read_alive_pid(network)? else {
        return Ok(NetworkStatus::NotRunning);
    };
    // Read the gateway port from the launcher status file.
    let status_dir = std::env::temp_dir().join(format!("gleaph-{network}-status"));
    let status_file = status_dir.join("status.json");
    let port = std::fs::read_to_string(&status_file)
        .ok()
        .and_then(|text| serde_json::from_str::<LauncherStatus>(&text).ok())
        .map(|s| s.gateway_port);
    Ok(NetworkStatus::Running { pid, port })
}

/// The status of a background network.
pub enum NetworkStatus {
    /// The launcher process is alive.
    Running {
        /// Launcher process id from the PID file.
        pid: u32,
        /// Gateway port from the launcher status file; `None` when it is not readable yet.
        port: Option<u16>,
    },
    /// No PID file, or its process has exited (the stale file is removed).
    NotRunning,
}

/// The launcher's status file format (mirrors icp-cli).
#[derive(Deserialize)]
#[expect(
    dead_code,
    reason = "`root_key` is parsed but not yet consumed; `RemoteTransport::connect` fetches the root key"
)]
struct LauncherStatus {
    v: String,
    gateway_port: u16,
    root_key: String,
}

/// Create a canister and install the given wasm with an empty init argument, returning its id.
fn deploy_canister(
    transport: &RemoteTransport,
    wasm_path: &Path,
) -> Result<candid::Principal, String> {
    install_canister(transport, wasm_path, Vec::new())
}

/// Candid mirror of the Provision canister's `ProvisionInitArgs`
/// (`crates/provision/provision.did`). Field names must match the did exactly.
#[derive(candid::CandidType)]
struct ProvisionInitArgsMirror {
    governance_principal: candid::Principal,
}

/// Resolve the principal behind a PEM identity file.
fn identity_principal(pem: &Path) -> Result<candid::Principal, String> {
    let identity = ic_agent::identity::Secp256k1Identity::from_pem_file(pem)
        .map_err(|e| format!("read identity {}: {e}", pem.display()))?;
    Ok(identity.sender().unwrap_or(candid::Principal::anonymous()))
}

/// Encode the Provision init argument: the CLI user's principal becomes the single governance
/// authority. Deployment grants are seeded afterwards (`gleaph-operator grant upsert`).
fn provision_init_args(governance_principal: candid::Principal) -> Result<Vec<u8>, String> {
    if governance_principal == candid::Principal::anonymous() {
        return Err(
            "no active identity; run `gleaph login` or `gleaph identity new` before \
             network start (Provision requires a non-anonymous governance_principal)"
                .to_owned(),
        );
    }
    candid::Encode!(&ProvisionInitArgsMirror {
        governance_principal,
    })
    .map_err(|e| format!("encode provision init args: {e}"))
}

use gleaph_provision_api::{
    BootstrapAuthEntry, DeploymentGrantScope, UpsertDeploymentGrantArgs, UpsertDeploymentGrantError,
};

// === Provision catalog seeding ================================================

/// The release identifier pure-CLI bring-up publishes and activates. Provision jobs install
/// whichever release is active, so the name only labels the seeded release.
const SEED_RELEASE_ID: &str = "default";

/// All conventional platform wasm file names inside the platform wasm directory.
const PLATFORM_WASM_NAMES: [&str; 8] = [
    "gleaph_account.wasm",
    "gleaph_provision.wasm",
    "gleaph_router.wasm",
    "gleaph_graph.wasm",
    "gleaph_graph_index.wasm",
    "gleaph_vector_canister.wasm",
    "text_canister.wasm",
    "gleaph_routing_canister.wasm",
];

/// Cargo target directory of the developer-mode platform build, relative to the workspace
/// root. It is this CLI's own: the PocketIC suite builds the same crates with test-only
/// features (`pocket-ic-e2e`) into `target/pocket-ic-wasm`, and one directory holding both
/// builds lets each overwrite the other's artifacts with a differently-featured module.
const PLATFORM_WASM_TARGET_DIR: &str = "target/platform-wasm";
const PLATFORM_WASM_TARGET: &str = "wasm32-unknown-unknown";
/// The Router's own build command, an alias in the workspace's `.cargo/config.toml`: every build of
/// the Router goes through it.
const ROUTER_BUILD: &str = "build-router";
/// The crates of the platform set that a plain `cargo build` builds: all but the Router.
const PLATFORM_WASM_PACKAGES: &[&str] = &[
    "gleaph-account",
    "gleaph-provision",
    "gleaph-graph-index",
    "gleaph-graph",
    "gleaph-vector-canister",
    "text-canister",
    "gleaph-routing-canister",
];

/// Where the developer-mode build leaves its artifacts, relative to a workspace root.
fn platform_wasm_release_dir(workspace_root: &Path) -> PathBuf {
    workspace_root
        .join(PLATFORM_WASM_TARGET_DIR)
        .join(PLATFORM_WASM_TARGET)
        .join("release")
}

/// The arguments of the cargo runs that make up the developer-mode platform build, minus the
/// target directory's workspace root: the single definition behind both the build and the hint
/// shown when the artifacts are missing.
fn platform_wasm_builds(target_dir: &Path) -> [Vec<std::ffi::OsString>; 2] {
    let router = vec![
        ROUTER_BUILD.into(),
        "--target-dir".into(),
        target_dir.into(),
    ];
    let mut args: Vec<std::ffi::OsString> = vec!["build".into(), "--release".into()];
    for package in PLATFORM_WASM_PACKAGES {
        args.push("-p".into());
        args.push(package.into());
    }
    args.extend(["--target".into(), PLATFORM_WASM_TARGET.into()]);
    args.push("--target-dir".into());
    args.push(target_dir.into());
    [router, args]
}

fn build_platform_wasm_hint() -> String {
    let mut hint = String::from("build the platform wasms with:");
    for args in platform_wasm_builds(Path::new(PLATFORM_WASM_TARGET_DIR)) {
        hint.push_str("\n  cargo");
        for arg in args {
            hint.push(' ');
            hint.push_str(&arg.to_string_lossy());
        }
    }
    hint
}

/// Detect the gleaph platform workspace above `project_root`: the first ancestor whose
/// `Cargo.toml` sits beside the platform crates. Presence of the workspace is the
/// developer/consumer boundary — a consumer whose installed CLI has no source tree must not
/// be asked to run cargo (there is nothing to build; platform wasms reach them as released
/// artifacts, not as a local build).
#[must_use]
pub fn find_platform_workspace(project_root: &Path) -> Option<PathBuf> {
    let mut cursor = Some(project_root);
    while let Some(dir) = cursor {
        if dir.join("Cargo.toml").is_file() && dir.join("crates/router/Cargo.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    None
}

/// Build the platform wasm set from source (developer mode). Delegates staleness to cargo's
/// fingerprinting — running the build is a no-op check on a warm tree and rebuilds exactly
/// the crates that moved, so `network start` never deploys wasm older than the checked-out
/// sources. Output streams (cargo prints `Compiling`/`Finished` on stderr); a build failure
/// is fail-closed: the caller aborts bring-up instead of deploying stale artifacts.
///
/// # Errors
///
/// Returns a message when `cargo` cannot be spawned or the build fails.
pub fn build_platform_wasms(workspace_root: &Path) -> Result<(), String> {
    let target_dir = workspace_root.join(PLATFORM_WASM_TARGET_DIR);
    println!(
        "platform wasms: building from source (incremental) in {}",
        workspace_root.display()
    );
    for args in platform_wasm_builds(&target_dir) {
        let status = std::process::Command::new("cargo")
            .current_dir(workspace_root)
            .args(args)
            .status()
            .map_err(|error| format!("spawn cargo build: {error}"))?;
        if !status.success() {
            return Err(format!(
                "cargo build failed ({status}); fix the build error and retry — \
                 refusing to deploy possibly-stale platform wasms"
            ));
        }
    }
    Ok(())
}

/// Resolve the platform wasm directory. An explicit `--platform-wasm-dir` must contain every
/// conventional wasm; without one, the project-root ancestors are walked looking for a
/// repo-checkout build (`target/platform-wasm/wasm32-unknown-unknown/release`) containing
/// all of them — so `gleaph network start` works from inside the repo with no wasm flags.
///
/// # Errors
///
/// Returns a message naming the first missing wasm in `explicit`, or listing every directory
/// searched when no ancestor holds a complete build.
pub fn resolve_platform_wasm_dir(
    explicit: Option<&Path>,
    project_root: &Path,
) -> Result<PathBuf, String> {
    if let Some(dir) = explicit {
        for name in PLATFORM_WASM_NAMES {
            if !dir.join(name).is_file() {
                return Err(format!(
                    "--platform-wasm-dir {}: missing {name}; {}",
                    dir.display(),
                    build_platform_wasm_hint()
                ));
            }
        }
        return Ok(dir.to_path_buf());
    }
    let mut looked_in = Vec::new();
    let mut cursor = Some(project_root);
    while let Some(dir) = cursor {
        let candidate = platform_wasm_release_dir(dir);
        if PLATFORM_WASM_NAMES
            .iter()
            .all(|name| candidate.join(name).is_file())
        {
            return Ok(candidate);
        }
        looked_in.push(candidate.display().to_string());
        cursor = dir.parent();
    }
    Err(format!(
        "no platform wasm directory found (looked in: {}); pass --platform-wasm-dir <DIR> or {}",
        looked_in.join(", "),
        build_platform_wasm_hint()
    ))
}

/// Conventional platform wasm file names per catalog kind inside `--platform-wasm-dir`.
/// The graph-index crate produces the PropertyIndex-kind artifact (`gleaph_graph_index.wasm`).
const PLATFORM_WASM_FILES: &[(gleaph_artifact_api::types::CanisterKind, &str)] = &[
    (
        gleaph_artifact_api::types::CanisterKind::Router,
        "gleaph_router.wasm",
    ),
    (
        gleaph_artifact_api::types::CanisterKind::Graph,
        "gleaph_graph.wasm",
    ),
    (
        gleaph_artifact_api::types::CanisterKind::PropertyIndex,
        "gleaph_graph_index.wasm",
    ),
    (
        gleaph_artifact_api::types::CanisterKind::VectorCanister,
        "gleaph_vector_canister.wasm",
    ),
    (
        gleaph_artifact_api::types::CanisterKind::TextCanister,
        "text_canister.wasm",
    ),
    (
        gleaph_artifact_api::types::CanisterKind::Inference,
        "gleaph_routing_canister.wasm",
    ),
];

/// How many times a still-verifying artifact is polled before the seed gives up (the caller
/// can re-run `network start`; ingestion resumes). Server-side verification normally
/// completes inside the final chunk upload; the loop only covers the resumed edge.
const SEED_VERIFICATION_POLLS: u32 = 10;
/// Delay between verification polls.
const SEED_VERIFICATION_POLL_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// Outcome of [`seed_catalog`].
#[derive(Debug, PartialEq, Eq)]
pub enum SeedOutcome {
    /// The five kinds were ingested and release "default" published + activated.
    Seeded,
    /// An active release already existed; the seed was skipped (idempotent no-op).
    AlreadyActive,
}

/// Seed the Provision artifact catalog from a directory of platform wasms, then publish and
/// activate the [`SEED_RELEASE_ID`] release (pure-CLI bring-up seeds the local
/// catalog through the shared ingestion library).
///
/// Idempotent: an existing active release short-circuits the whole seed, artifact ingestion
/// resumes from server-reported state, and an already-published `"default"` manifest (publish
/// succeeded, activation did not run yet) proceeds straight to activation.
///
/// `identity_pem` is the session identity that deployed the platform; it is Provision's
/// governance authority, so it is the caller authorized to publish and activate releases.
///
/// # Errors
///
/// Returns a message when the mapping has no valid Provision id, the connection fails, a wasm
/// cannot be read or ingested, verification does not finish within the poll budget, or
/// publishing or activating the release fails.
pub fn seed_catalog(
    network: &str,
    mapping: &BTreeMap<String, String>,
    identity_pem: Option<&Path>,
    platform_wasm_dir: &Path,
) -> Result<SeedOutcome, String> {
    let provision_text = mapping.get("provision").ok_or_else(|| {
        "no provision canister in the platform mapping; the platform must be deployed first"
            .to_owned()
    })?;
    let provision = candid::Principal::from_text(provision_text)
        .map_err(|e| format!("invalid provision canister id {provision_text:?}: {e}"))?;

    let runtime =
        tokio::runtime::Runtime::new().map_err(|e| format!("create async runtime: {e}"))?;
    runtime.block_on(async {
        let ingress = gleaph_ingress_client::IcIngress::connect(network, identity_pem)
            .await
            .map_err(|e| format!("connect to {network}: {e}"))?;
        let mut client = gleaph_ingress_client::ProvisionClient::new(&ingress, provision);

        // Typed preflight + idempotence gate: an active release means the catalog seed of a
        // previous run (or an operator) already completed.
        if let Some(active) = client
            .release_get_active()
            .await
            .map_err(|e| format!("release_get_active: {e}"))?
        {
            println!(
                "active release {:?} already present; skipping catalog seed",
                active.release_id.0
            );
            return Ok(SeedOutcome::AlreadyActive);
        }

        // Ingest the five kinds through the shared idempotent driver (resume on re-run).
        // Per-chunk progress rides the same one-line renderer family as the migration bar:
        // rewritten in place on a terminal, percent-deduplicated when captured. One bar per
        // artifact; the "ingested" line terminates each unit.
        let progress = std::sync::Arc::new(std::sync::Mutex::new(ProgressLine::new(
            std::io::stdout().is_terminal(),
        )));
        let mut artifact_ids = Vec::with_capacity(PLATFORM_WASM_FILES.len());
        for (kind, file) in PLATFORM_WASM_FILES {
            let path = platform_wasm_dir.join(file);
            let bytes =
                std::fs::read(&path).map_err(|e| format!("read wasm {}: {e}", path.display()))?;
            let plan = gleaph_artifact_api::plan_artifact(&bytes, *kind, env!("CARGO_PKG_VERSION"))
                .map_err(|e| format!("plan {} artifact: {e:?}", kind_name(*kind)))?;
            if plan.chunk_count() > 1 {
                let total = plan.chunk_count();
                let label = kind_name(*kind);
                let progress = std::sync::Arc::clone(&progress);
                client.set_on_chunk_uploaded(std::sync::Arc::new(move |chunk_index| {
                    let uploaded = chunk_index.saturating_add(1);
                    let percent = ((uploaded * 100) / total).min(100) as u8;
                    let mut line = progress.lock().expect("progress lock");
                    line.render(
                        percent,
                        &format!(
                            "ingesting {label:<14} [{}] chunk {uploaded}/{total}",
                            bar(percent)
                        ),
                    );
                }));
            }
            match gleaph_artifact_api::ingest_artifact(&plan, &client)
                .await
                .map_err(|e| format!("ingest {} artifact: {e:?}", kind_name(*kind)))?
            {
                gleaph_artifact_api::IngestOutcome::Verified { .. } => {}
                gleaph_artifact_api::IngestOutcome::AwaitingVerification { artifact_id } => {
                    poll_seed_verification(&client, &artifact_id).await?;
                }
            }
            {
                let mut line = progress.lock().expect("progress lock");
                line.close();
                line.reset();
            }
            println!(
                "ingested {} {} sha256:{} ({} chunks)",
                kind_name(*kind),
                plan.artifact_id.semantic_version,
                to_hex(&plan.artifact_id.sha256),
                plan.chunk_count(),
            );
            artifact_ids.push(plan.artifact_id);
        }

        // Publish the "default" release manifest; an equal-identity conflict means a previous
        // run published it but did not activate — proceed to activation.
        let publish_args = gleaph_artifact_api::types::ReleasePublishArgs {
            release_id: gleaph_artifact_api::types::ReleaseId(SEED_RELEASE_ID.to_owned()),
            artifact_ids: artifact_ids.clone(),
        };
        match client.release_publish(publish_args).await {
            Ok(Ok(manifest)) => {
                println!(
                    "published release {:?} with {} artifacts",
                    manifest.release_id.0,
                    artifact_ids.len(),
                );
            }
            Ok(Err(gleaph_artifact_api::types::ReleaseError::ConflictingRelease {
                existing,
                requested,
            })) if existing == requested
                && requested
                    == gleaph_artifact_api::types::ReleaseId(SEED_RELEASE_ID.to_owned()) => {}
            Ok(Err(e)) => return Err(format!("release_publish: {e:?}")),
            Err(e) => return Err(format!("release_publish: {e}")),
        }

        let activated = client
            .release_activate(gleaph_artifact_api::types::ReleaseActivateArgs {
                release_id: gleaph_artifact_api::types::ReleaseId(SEED_RELEASE_ID.to_owned()),
            })
            .await
            .map_err(|e| format!("release_activate: {e}"))?
            .map_err(|e| format!("release_activate: {e:?}"))?;
        println!(
            "activated release {:?} (previous active: {})",
            activated.release_id.0,
            activated
                .previous_release_id
                .as_ref()
                .map_or("none".to_owned(), |id| format!("{:?}", id.0)),
        );
        Ok(SeedOutcome::Seeded)
    })
}

/// Poll a fully-chunked-but-unverified seed artifact until the server reports a terminal
/// state (same policy as the operator's `artifact ingest`).
async fn poll_seed_verification(
    client: &gleaph_ingress_client::ProvisionClient<'_>,
    artifact_id: &gleaph_artifact_api::types::ArtifactId,
) -> Result<(), String> {
    for _ in 0..SEED_VERIFICATION_POLLS {
        tokio::time::sleep(SEED_VERIFICATION_POLL_DELAY).await;
        let status = client
            .artifact_status(artifact_id.clone())
            .await
            .map_err(|e| format!("artifact_get_status: {e}"))?;
        match status {
            // Verified uploads reclaim their row: `None` means done.
            None => return Ok(()),
            Some(upload) => match upload.state {
                gleaph_artifact_api::types::ArtifactUploadState::Verified { .. } => return Ok(()),
                gleaph_artifact_api::types::ArtifactUploadState::Failed { reason } => {
                    return Err(format!("artifact verification failed: {reason}"));
                }
                gleaph_artifact_api::types::ArtifactUploadState::Receiving
                | gleaph_artifact_api::types::ArtifactUploadState::Verifying => continue,
            },
        }
    }
    Err(
        "artifact verification is still running server-side; re-run `gleaph network start` \
         to resume the idempotent seed"
            .to_owned(),
    )
}

/// Lowercase-hex of `bytes` (seed output only; the catalog identity is the canonical form).
fn to_hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// Human name of a catalog kind, matching the did variant names (operator `encoding.rs`).
fn kind_name(kind: gleaph_artifact_api::types::CanisterKind) -> &'static str {
    use gleaph_artifact_api::types::CanisterKind;
    match kind {
        CanisterKind::Router => "Router",
        CanisterKind::Graph => "Graph",
        CanisterKind::PropertyIndex => "PropertyIndex",
        CanisterKind::VectorCanister => "VectorCanister",
        CanisterKind::TextCanister => "TextCanister",
        CanisterKind::Inference => "Inference",
        CanisterKind::EmbeddingModel => "EmbeddingModel",
    }
}

/// Seed the given issuer as an authorized deployment-grant holder on the Provision canister.
/// Called as the CLI governance identity immediately after Provision deploy; the Account
/// canister must be an authorized issuer for the user's first Router issuance to succeed.
fn seed_deployment_grant(
    transport: &RemoteTransport,
    provision_id: &candid::Principal,
    issuer: &candid::Principal,
    scope: DeploymentGrantScope,
) -> Result<(), String> {
    let args = UpsertDeploymentGrantArgs {
        scope,
        issuer: *issuer,
    };
    let result: Result<BootstrapAuthEntry, UpsertDeploymentGrantError> = transport
        .update_on(provision_id, "upsert_deployment_grant", &args)
        .map_err(|e| format!("upsert_deployment_grant: {e}"))?;
    match result {
        Ok(_) => Ok(()),
        Err(e) => Err(format!(
            "seed deployment grant for issuer {}: {e:?}",
            issuer.to_text()
        )),
    }
}

/// Create a canister and install the given wasm with the given Candid-encoded init argument,
/// returning its id.
///
/// `deploy` uses this to install the Router / graph-index / graph-shard canisters with their
/// typed init args; the platform canisters (Account / Provision) install with an empty argument.
///
/// Installation always uses the management canister's chunked path (`upload_chunk` × N +
/// `install_chunked_code`). A single `install_code` request carries the whole module in one
/// ingress message, which is capped at 2 MiB on the IC; platform wasms have grown past that
/// (Provision ≈ 2.04 MiB after the canonical postprocess), so the single-message path fails with
/// `413 Payload Too Large` on a fresh checkout.
pub(crate) fn install_canister(
    transport: &RemoteTransport,
    wasm_path: &Path,
    init_arg: Vec<u8>,
) -> Result<candid::Principal, String> {
    let wasm =
        std::fs::read(wasm_path).map_err(|e| format!("read wasm {}: {e}", wasm_path.display()))?;

    let canister_id = if transport.is_mainnet() {
        let create_args = CreateCanisterArgs {
            settings: None,
            sender_canister_version: None,
        };
        let created: CanisterIdRecord =
            transport.management_call("create_canister", &create_args)?;
        created.canister_id
    } else {
        // Local/PocketIC endpoints cannot route an ingress-level `create_canister` (the real
        // IC derives the target subnet from the caller+nonce; there is no such derived-id path
        // here). The local equivalent is `provisional_create_canister_with_cycles`, whose
        // response certification requires the effective canister id to fall within the target
        // subnet's canister ranges, so we use the network's default effective canister id from
        // `/_/topology` (GAP-2026-08-24-006(a)).
        let effective = transport.default_effective_canister_id().ok_or_else(|| {
            "local network did not expose a default effective canister id (/_/topology); \
             cannot route the provisional create"
                .to_string()
        })?;
        let provisional_args = ProvisionalCreateCanisterWithCyclesArgs {
            amount: None,
            settings: None,
            specified_id: None,
            sender_canister_version: None,
        };
        let created: CanisterIdRecord = transport.management_call_with_effective_canister_id(
            "provisional_create_canister_with_cycles",
            &provisional_args,
            effective,
        )?;
        created.canister_id
    };

    install_chunked_wasm(
        &wasm,
        init_arg,
        |chunk| {
            let args = UploadChunkArgs {
                canister_id,
                chunk: chunk.to_vec(),
            };
            transport.management_call_with_effective_canister_id("upload_chunk", &args, canister_id)
        },
        |chunk_hashes, wasm_module_hash, arg| {
            let args = InstallChunkedCodeArgs {
                mode: CanisterInstallMode::Install,
                target_canister: canister_id,
                store_canister: None,
                chunk_hashes_list: chunk_hashes,
                wasm_module_hash,
                arg,
                sender_canister_version: None,
            };
            transport.management_call_with_effective_canister_id(
                "install_chunked_code",
                &args,
                canister_id,
            )
        },
    )?;

    Ok(canister_id)
}

/// Upload `wasm` in ≤[`MAX_CHUNK_BYTES`] pieces through `upload` and finish with one
/// `install_chunked_code` carrying the server-returned chunk hashes.
///
/// The callbacks are the only side-effecting surface, so the orchestration order is unit-tested
/// without a replica: every chunk uploads before the install, and an upload failure aborts before
/// any install call.
fn install_chunked_wasm(
    wasm: &[u8],
    init_arg: Vec<u8>,
    mut upload: impl FnMut(&[u8]) -> Result<ChunkHash, String>,
    mut install: impl FnMut(Vec<ChunkHash>, Vec<u8>, Vec<u8>) -> Result<(), String>,
) -> Result<(), String> {
    let mut chunk_hashes = Vec::with_capacity(wasm.chunks(MAX_CHUNK_BYTES).count());
    for chunk in wasm.chunks(MAX_CHUNK_BYTES) {
        chunk_hashes.push(upload(chunk)?);
    }
    let wasm_module_hash = Sha256::digest(wasm).to_vec();
    install(chunk_hashes, wasm_module_hash, init_arg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn find_platform_workspace_detects_the_gleaph_workspace_and_ignores_ordinary_cargo_projects() {
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("gleaph-ws-detect-{}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("crates/router")).expect("mkdir");
        fs::write(root.join("Cargo.toml"), "[workspace]\n").expect("write");
        fs::write(root.join("crates/router/Cargo.toml"), "").expect("write");

        // A nested project inside the workspace resolves up to the workspace root...
        let project = root.join("demo/knowledge");
        fs::create_dir_all(&project).expect("mkdir");
        assert_eq!(
            find_platform_workspace(&project).as_deref(),
            Some(root.as_path()),
            "the workspace above a nested project is the developer-mode root"
        );

        // ...an ordinary cargo project without the platform crates is NOT the workspace:
        // its owner is a consumer and must not be asked to build platform wasms.
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let plain =
            std::env::temp_dir().join(format!("gleaph-ws-plain-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&plain).expect("mkdir");
        fs::write(plain.join("Cargo.toml"), "[package]\n").expect("write");
        assert_eq!(find_platform_workspace(&plain), None);
        assert_eq!(find_platform_workspace(&plain.join("sub")), None);

        fs::remove_dir_all(root).expect("cleanup");
        fs::remove_dir_all(plain).expect("cleanup");
    }

    #[test]
    fn platform_build_and_discovery_share_one_directory_apart_from_the_pocket_ic_suite() {
        // The build writes where discovery reads (one derivation), and that directory is not
        // the PocketIC suite's: the suite builds the same crates with `pocket-ic-e2e`, so a
        // shared directory lets either build overwrite the other's router/graph modules.
        let root = Path::new("/ws");
        let release = platform_wasm_release_dir(root);
        let builds = platform_wasm_builds(&root.join(PLATFORM_WASM_TARGET_DIR));
        for args in &builds {
            let target_dir = args
                .iter()
                .position(|arg| arg == "--target-dir")
                .map(|at| PathBuf::from(&args[at + 1]))
                .expect("build names its target dir");
            assert_eq!(
                release,
                target_dir.join(PLATFORM_WASM_TARGET).join("release")
            );
        }
        let [router, args] = builds;
        assert_eq!(router.first(), Some(&ROUTER_BUILD.into()));
        assert!(!release.starts_with(root.join("target/pocket-ic-wasm")));
        assert!(build_platform_wasm_hint().contains("--target-dir target/platform-wasm"));
        for package in PLATFORM_WASM_PACKAGES {
            assert!(args.iter().any(|arg| arg == package), "{package} is built");
        }

        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("gleaph-ws-build-{}-{nonce}", std::process::id()));
        fs::create_dir_all(root.join("crates/router")).expect("mkdir");
        // A build failure must be fail-closed: an empty workspace cannot build the canister
        // crates, so the runner surfaces cargo's failure instead of deploying stale wasm.
        let error = build_platform_wasms(&root).expect_err("no canister crates in fake root");
        assert!(
            error.contains("cargo build failed"),
            "fail-closed wording must name the refused deployment: {error}"
        );
        fs::remove_dir_all(root).expect("cleanup");
    }

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_config_home() -> PathBuf {
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("gleaph-network-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp config home");
        dir
    }

    #[test]
    fn terminate_launcher_kills_the_child() {
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 60")
            .spawn()
            .expect("spawn sleep");
        terminate_launcher(&mut child, "cleanup-test", false);
        assert!(
            child.try_wait().expect("wait").is_some(),
            "failed handshake must leave no live child"
        );
    }

    #[test]
    fn read_alive_pid_cleans_up_stale_file() {
        let _guard = crate::identity::test_support::lock_config_home();
        let home = temp_config_home();
        // SAFETY: single-threaded test.
        unsafe { std::env::set_var("GLEAPH_CONFIG_HOME", &home) };

        // Absent file -> None.
        assert_eq!(read_alive_pid("local").expect("read"), None);

        // Spawn a short-lived child, wait for it to exit, then its PID is stale.
        let mut child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .spawn()
            .expect("spawn child");
        let pid = child.id();
        child.wait().expect("wait child");

        let path = pid_file("local");
        fs::write(&path, pid.to_string()).expect("write pid");
        assert_eq!(read_alive_pid("local").expect("read"), None);
        assert!(!path.exists(), "stale pid file must be removed");

        // SAFETY: single-threaded test; cleanup.
        unsafe { std::env::remove_var("GLEAPH_CONFIG_HOME") };
    }

    /// Stage a fake extracted archive layout: v15+ nests the binaries under a versioned
    /// directory.
    fn write_nested_archive(cache_dir: &Path) {
        let versioned = cache_dir.join("icp-cli-network-launcher-arm64-darwin-v15.0.0");
        fs::create_dir_all(&versioned).expect("versioned dir");
        fs::write(
            versioned.join("icp-cli-network-launcher"),
            b"launcher-bytes",
        )
        .expect("write launcher");
        fs::write(versioned.join("pocket-ic"), b"pocket-ic-bytes").expect("write pocket-ic");
    }

    #[test]
    fn normalize_stages_nested_launcher_and_companion() {
        let cache_dir = temp_config_home().join("launcher");
        fs::create_dir_all(&cache_dir).expect("cache dir");
        write_nested_archive(&cache_dir);
        let launcher_path = cache_dir.join("icp-cli-network-launcher");

        normalize_extracted_launcher(&cache_dir, &launcher_path).expect("normalize");

        assert_eq!(
            fs::read(&launcher_path).expect("launcher staged"),
            b"launcher-bytes"
        );
        assert_eq!(
            fs::read(cache_dir.join("pocket-ic")).expect("pocket-ic staged"),
            b"pocket-ic-bytes"
        );
    }

    #[test]
    fn normalize_is_idempotent_when_flat_binary_already_cached() {
        let cache_dir = temp_config_home().join("launcher");
        fs::create_dir_all(&cache_dir).expect("cache dir");
        let launcher_path = cache_dir.join("icp-cli-network-launcher");
        fs::write(&launcher_path, b"already-staged").expect("pre-staged");

        normalize_extracted_launcher(&cache_dir, &launcher_path).expect("no-op");

        // The pre-staged binary is left untouched; nothing else is created.
        assert_eq!(fs::read(&launcher_path).expect("reread"), b"already-staged");
        assert!(!cache_dir.join("pocket-ic").exists());
    }

    #[test]
    fn normalize_fails_closed_when_the_archive_has_no_launcher() {
        let cache_dir = temp_config_home().join("launcher");
        fs::create_dir_all(&cache_dir).expect("cache dir");

        let error =
            normalize_extracted_launcher(&cache_dir, &cache_dir.join("icp-cli-network-launcher"))
                .expect_err("absent binary must fail");

        assert!(error.contains("contained no icp-cli-network-launcher"));
    }

    #[test]
    fn upsert_grant_mirror_encodes_issuer_field() {
        // The mirror must round-trip through Candid with the exact field name `issuer` that
        // `crates/provision/provision.did` declares for `UpsertDeploymentGrantArgs`.
        let issuer = candid::Principal::from_text("aaaaa-aa").expect("principal");
        let args = UpsertDeploymentGrantArgs {
            scope: DeploymentGrantScope::Relay,
            issuer,
        };
        let encoded = candid::Encode!(&args).expect("encode");
        let decoded: UpsertDeploymentGrantArgs =
            Decode!(&encoded, UpsertDeploymentGrantArgs).expect("decode");
        assert_eq!(decoded.issuer, issuer);
        assert_eq!(decoded.scope, DeploymentGrantScope::Relay);
    }

    #[test]
    fn upsert_grant_mirror_fails_closed_on_field_drift() {
        // A field-name drift (e.g. `issuer` renamed) must fail closed rather than silently
        // decode a mismatched argument. Candid field names come from the Rust identifiers, so
        // a struct expecting a different field name must reject the `issuer`-encoded bytes.
        let issuer = candid::Principal::from_text("aaaaa-aa").expect("principal");
        let args = UpsertDeploymentGrantArgs {
            scope: DeploymentGrantScope::OwnDeployment,
            issuer,
        };
        let encoded = candid::Encode!(&args).expect("encode");
        #[derive(candid::CandidType, serde::Deserialize, Debug)]
        struct WrongFieldMirror {
            other: candid::Principal,
        }
        let _ = Decode!(&encoded, WrongFieldMirror).expect_err("field mismatch must fail");
    }

    #[test]
    fn platform_wasm_files_cover_every_release_kind_exactly_once() {
        // The seeded release manifest must cover every non-Provision kind exactly once (the
        // server rejects incomplete/duplicate manifests), and the file names must match the
        // cargo wasm output names so `--platform-wasm-dir target/.../release` works unmodified.
        use gleaph_artifact_api::types::CanisterKind;
        use std::collections::BTreeSet;
        let kinds: BTreeSet<CanisterKind> = PLATFORM_WASM_FILES.iter().map(|(k, _)| *k).collect();
        let expected: BTreeSet<CanisterKind> = [
            CanisterKind::Router,
            CanisterKind::Graph,
            CanisterKind::PropertyIndex,
            CanisterKind::VectorCanister,
            CanisterKind::TextCanister,
            CanisterKind::Inference,
        ]
        .into_iter()
        .collect();
        assert_eq!(kinds, expected, "seed kinds must cover every release kind");
        let files: BTreeSet<&str> = PLATFORM_WASM_FILES.iter().map(|(_, f)| *f).collect();
        assert_eq!(
            files,
            BTreeSet::from([
                "gleaph_router.wasm",
                "gleaph_graph.wasm",
                "gleaph_graph_index.wasm",
                "gleaph_vector_canister.wasm",
                "text_canister.wasm",
                "gleaph_routing_canister.wasm",
            ]),
            "seed file names must match the conventional wasm output names"
        );
    }

    #[test]
    fn to_hex_renders_lowercase_sha256() {
        assert_eq!(to_hex(&[0x00, 0xab, 0xff]), "00abff");
        assert_eq!(to_hex(&[]), "");
    }
}

#[cfg(test)]
mod chunk_install_tests {
    use super::*;

    #[test]
    fn install_chunked_wasm_uploads_every_chunk_before_install() {
        let wasm = vec![0x5au8; MAX_CHUNK_BYTES * 2 + 7];
        let mut uploaded = Vec::new();
        let mut install_saw = None;
        install_chunked_wasm(
            &wasm,
            b"init".to_vec(),
            |chunk| {
                uploaded.push(chunk.len());
                Ok(ChunkHash {
                    hash: vec![uploaded.len() as u8],
                })
            },
            |hashes, wasm_hash, arg| {
                install_saw = Some((hashes.len(), wasm_hash, arg));
                Ok(())
            },
        )
        .expect("chunked install");

        assert_eq!(uploaded, vec![MAX_CHUNK_BYTES, MAX_CHUNK_BYTES, 7]);
        let (hash_count, wasm_hash, arg) = install_saw.expect("install called");
        assert_eq!(hash_count, 3);
        assert_eq!(wasm_hash, Sha256::digest(&wasm).to_vec());
        assert_eq!(arg, b"init");
    }

    #[test]
    fn install_chunked_wasm_handles_a_single_chunk() {
        let wasm = vec![1u8; 100];
        let mut uploaded = 0;
        install_chunked_wasm(
            &wasm,
            Vec::new(),
            |_chunk| {
                uploaded += 1;
                Ok(ChunkHash { hash: vec![0] })
            },
            |hashes, _, _| {
                assert_eq!(hashes.len(), 1);
                Ok(())
            },
        )
        .expect("chunked install");
        assert_eq!(uploaded, 1);
    }

    #[test]
    fn install_chunked_wasm_fails_closed_when_an_upload_fails() {
        let wasm = vec![0u8; MAX_CHUNK_BYTES + 1];
        let mut installed = false;
        let error = install_chunked_wasm(
            &wasm,
            Vec::new(),
            |chunk| {
                if chunk.len() == 1 {
                    Err("upload failed".to_owned())
                } else {
                    Ok(ChunkHash { hash: vec![0] })
                }
            },
            |_, _, _| {
                installed = true;
                Ok(())
            },
        )
        .expect_err("upload failure must abort");
        assert_eq!(error, "upload failed");
        assert!(!installed, "install must not run after a failed upload");
    }
}
