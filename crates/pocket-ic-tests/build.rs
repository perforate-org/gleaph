//! Build graph / router / index WASM for PocketIC tests and fetch the PocketIC server binary.

#![expect(
    clippy::expect_used,
    clippy::items_after_statements,
    clippy::needless_pass_by_value,
    clippy::too_many_lines,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use flate2::read::GzDecoder;
use std::fs::{self, File};
use std::io::copy;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    println!("cargo:rerun-if-changed=Cargo.toml");
    // Declared so flipping the skip toggle re-runs this script; otherwise
    // skip-mode output cached by one invocation is reused by normal-mode runs.
    println!("cargo:rerun-if-env-changed=POCKET_IC_SKIP_FEDERATION_WASM");

    allow_duplicate_canister_entry_points();

    let pocket_ic_version = pocket_ic_version_from_manifest(&manifest_dir);
    let pocket_ic_bin = ensure_pocket_ic_binary(&manifest_dir, &pocket_ic_version);
    let pocket_ic_launcher = ensure_pocket_ic_launcher(&manifest_dir, &pocket_ic_bin);
    println!(
        "cargo:rustc-env=POCKET_IC_BIN={}",
        pocket_ic_launcher.display()
    );
    println!("cargo:rustc-env=POCKET_IC_VERSION={pocket_ic_version}");

    // Opt-in escape hatch for targets that install only standalone custom canisters
    // (currently `text_index_lifecycle`): skip the federation wasm build entirely. The
    // default path is unchanged; federation-based targets never set this and still get
    // every artifact from `build_wasm`.
    if std::env::var("POCKET_IC_SKIP_FEDERATION_WASM").as_deref() == Ok("1") {
        println!("cargo:rerun-if-changed=build.rs");
        return;
    }

    build_wasm(&manifest_dir);
}

/// The test binaries link several canister crates (Router, Provision, Account, the text
/// canister) as libraries for their wire types. `ic-cdk` gives every canister's entry points the
/// same unmangled symbols on a host too (`canister_init`, `canister_post_upgrade`,
/// `get_candid_pointer`), so an ELF linker rejects the second definition it pulls in; Apple's
/// linker never loaded both and did not notice. Nothing on the host calls these symbols: the
/// tests drive the wasm builds inside PocketIC. Only `#[no_mangle]`/`export_name` items can
/// clash in Rust, so allowing duplicates here hides nothing else, and it applies to this
/// package's test binaries only.
fn allow_duplicate_canister_entry_points() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux") {
        println!("cargo:rustc-link-arg-tests=-Wl,--allow-multiple-definition");
    }
}

fn ensure_pocket_ic_binary(manifest_dir: &Path, version: &str) -> PathBuf {
    let bin_dir = manifest_dir.join(".pocket-ic");
    let bin_path = bin_dir.join("pocket-ic");

    if bin_path.is_file() && validate_pocket_ic_binary(&bin_path, version).is_ok() {
        println!("cargo:rerun-if-changed={}", bin_path.display());
        return bin_path;
    }

    fs::create_dir_all(&bin_dir).expect("create .pocket-ic directory");
    let (arch, os) = pocket_ic_platform();
    let url = format!(
        "https://github.com/dfinity/pocketic/releases/download/{version}/pocket-ic-{arch}-{os}.gz"
    );
    eprintln!("downloading PocketIC {version} ({arch}-{os}) from {url}");

    let mut response = ureq::get(&url)
        .call()
        .unwrap_or_else(|e| panic!("download PocketIC from {url}: {e}"));
    // PocketIC server binaries exceed ureq's default 10 MiB body limit.
    const POCKET_IC_DOWNLOAD_LIMIT: u64 = 128 * 1024 * 1024;
    let gz_bytes = response
        .body_mut()
        .with_config()
        .limit(POCKET_IC_DOWNLOAD_LIMIT)
        .read_to_vec()
        .unwrap_or_else(|e| panic!("read PocketIC download from {url}: {e}"));

    let tmp_path = bin_dir.join("pocket-ic.download");
    {
        let mut decoder = GzDecoder::new(&gz_bytes[..]);
        let mut out = File::create(&tmp_path)
            .unwrap_or_else(|e| panic!("create {}: {e}", tmp_path.display()));
        copy(&mut decoder, &mut out).unwrap_or_else(|e| panic!("gunzip PocketIC binary: {e}"));
    }
    fs::rename(&tmp_path, &bin_path).unwrap_or_else(|e| panic!("install pocket-ic binary: {e}"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("chmod pocket-ic binary: {e}"));
    }

    validate_pocket_ic_binary(&bin_path, version)
        .unwrap_or_else(|e| panic!("validate pocket-ic binary at {}: {e}", bin_path.display()));

    println!("cargo:rerun-if-changed={}", bin_path.display());
    bin_path
}

fn ensure_pocket_ic_launcher(manifest_dir: &Path, bin_path: &Path) -> PathBuf {
    let launcher_path = manifest_dir.join(".pocket-ic").join("pocket-ic-launcher");
    let script = format!(
        r#"#!/usr/bin/env bash
# Zed's integrated terminal can leak unrelated app file descriptors into child
# processes. PocketIC's sandbox launcher inherits those descriptors further, so
# close everything except stdio before execing the real server binary.
# bash, not sh: POSIX only requires redirections on descriptors 0-9, and dash
# (Debian and Ubuntu's /bin/sh) rejects `exec 10>&-`, so the launcher died there.
i=3
max=$(ulimit -n 2>/dev/null || echo 256)
case "$max" in
  ''|*[!0-9]*) max=256 ;;
esac
if [ "$max" -gt 1024 ]; then
  max=1024
fi
while [ "$i" -lt "$max" ]; do
  eval "exec $i>&-"
  i=$((i + 1))
done
exec "{}" "$@"
"#,
        bin_path.display()
    );

    let needs_write =
        fs::read_to_string(&launcher_path).map_or(true, |existing| existing != script);
    if needs_write {
        fs::write(&launcher_path, script)
            .unwrap_or_else(|e| panic!("write pocket-ic launcher: {e}"));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&launcher_path, fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("chmod pocket-ic launcher: {e}"));
    }

    println!("cargo:rerun-if-changed={}", launcher_path.display());
    launcher_path
}

fn pocket_ic_version_from_manifest(manifest_dir: &Path) -> String {
    let cargo_toml = fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .expect("read crates/pocket-ic-tests/Cargo.toml");
    for line in cargo_toml.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("pocket-ic") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let version = rest.trim().trim_matches('"').trim_matches('\'').to_string();
                if !version.is_empty() {
                    return version;
                }
            }
        }
    }
    panic!("pocket-ic dependency version not found in crates/pocket-ic-tests/Cargo.toml");
}

fn pocket_ic_platform() -> (&'static str, &'static str) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return ("arm64", "darwin");
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return ("x86_64", "darwin");
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    return ("arm64", "linux");
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return ("x86_64", "linux");
    #[cfg(not(any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
        all(target_os = "linux", target_arch = "x86_64"),
    )))]
    compile_error!("pocket-ic-tests only supports macOS and Linux (x86_64 or aarch64)");
}

fn validate_pocket_ic_binary(path: &Path, version: &str) -> Result<(), String> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .map_err(|e| format!("run --version: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "pocket-ic --version failed: status {}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let line = line.trim_end();
    let expected = format!("pocket-ic-server {version}");
    if line == expected {
        return Ok(());
    }
    if line.starts_with("pocket-ic-server ")
        && line
            .strip_prefix("pocket-ic-server ")
            .is_some_and(|v| v == version || v.starts_with(&format!("{version}.")))
    {
        return Ok(());
    }
    Err(format!("unexpected pocket-ic --version output: {line:?}"))
}

fn build_wasm(manifest_dir: &Path) {
    let meta = cargo_metadata::MetadataCommand::new()
        .no_deps()
        .exec()
        .expect("cargo metadata");
    let root = meta.workspace_root;
    // Keep PocketIC wasm builds in their own target directory so a manual
    // `cargo build -p gleaph-router --target wasm32-unknown-unknown` (without
    // the pocket-ic-e2e feature) cannot pollute the artifacts the E2E suite
    // loads. The outer cargo invocation also uses the workspace target/ dir;
    // isolation prevents feature-resolution and incremental-cache conflicts.
    let target_dir = root.join("target").join("pocket-ic-wasm");
    // Production target is wasm32 (matches canbench benchmark builds and icp.yaml deploys). The
    // IC supports both wasm32 and wasm64; SIMD is enabled via the workspace-root
    // `.cargo/config.toml` target rustflags (`[target.wasm32-unknown-unknown]`). Re-switching to
    // wasm64 later stays possible because stable memory survives width-change upgrades.
    let wasm_target = "wasm32-unknown-unknown";

    let build_args = vec![
        "build",
        "--release",
        "-p",
        "gleaph-account",
        "-p",
        "gleaph-router",
        "-p",
        "gleaph-graph-index",
        "-p",
        "gleaph-graph",
        "-p",
        "gleaph-vector-canister",
        "-p",
        "gleaph-provision",
        "--target",
        wasm_target,
        "--features",
        "gleaph-router/pocket-ic-e2e,gleaph-graph/pocket-ic-e2e,gleaph-vector-canister/pocket-ic-e2e",
    ];
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../gql-planner/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../gql-integration/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../graph-kernel/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../graph-catalog/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../router/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../graph/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir
            .join("../ic-stable-memory-backend/src")
            .display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../vector-canister/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir.join("../provision/src").display()
    );
    println!(
        "cargo:rerun-if-changed={}",
        manifest_dir
            .join("../../scripts/postprocess-canister-wasm.sh")
            .display()
    );
    let status = Command::new("cargo")
        .current_dir(&root)
        .env("CARGO_TARGET_DIR", &target_dir)
        .args(build_args)
        .status()
        .expect("spawn cargo build");
    assert!(status.success(), "wasm build for pocket-ic tests failed");

    let wasm_dir = target_dir.join(wasm_target).join("release");
    let artifacts = [
        "gleaph_router.wasm",
        "gleaph_graph_index.wasm",
        "gleaph_graph.wasm",
        "gleaph_vector_canister.wasm",
        "gleaph_provision.wasm",
        "gleaph_account.wasm",
    ];
    // Every canister artifact goes through the same post-processing as the
    // deployed builds (metadata insertion, candid extraction, ic-wasm shrink
    // with the name section kept), so the E2E suite exercises the artifact
    // composition that production installs, not raw cargo output.
    let postprocess = root.join("scripts").join("postprocess-canister-wasm.sh");
    let status = Command::new("bash")
        .arg(&postprocess)
        .args(artifacts.iter().map(|a| wasm_dir.join(a)))
        .status()
        .unwrap_or_else(|e| panic!("run {postprocess}: {e}"));
    assert!(
        status.success(),
        "canister wasm post-processing failed: {postprocess}"
    );

    set_wasm_env(
        "ROUTER_WASM",
        wasm_dir.join("gleaph_router.wasm").into_std_path_buf(),
    );
    set_wasm_env(
        "INDEX_WASM",
        wasm_dir.join("gleaph_graph_index.wasm").into_std_path_buf(),
    );
    set_wasm_env(
        "GRAPH_WASM",
        wasm_dir.join("gleaph_graph.wasm").into_std_path_buf(),
    );
    set_wasm_env(
        "VECTOR_INDEX_WASM",
        wasm_dir
            .join("gleaph_vector_canister.wasm")
            .into_std_path_buf(),
    );
    set_wasm_env(
        "PROVISION_WASM",
        wasm_dir.join("gleaph_provision.wasm").into_std_path_buf(),
    );
    set_wasm_env(
        "ACCOUNT_WASM",
        wasm_dir.join("gleaph_account.wasm").into_std_path_buf(),
    );
}

fn set_wasm_env(var: &str, path: PathBuf) {
    assert!(path.is_file(), "missing wasm artifact: {}", path.display());
    println!("cargo:rustc-env={var}={}", path.display());
    // Intentionally do NOT print cargo:rerun-if-changed for the wasm output.
    // Otherwise a wasm built without the pocket-ic-e2e feature (e.g. a manual
    // cargo build) is treated as up-to-date and the test suite loads a stale
    // artifact that lacks test-only update methods such as
    // test_declare_unique_constraint.
}
