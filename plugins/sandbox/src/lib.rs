//! Isolated `tx-ide` sandbox instances: one directory per sandbox, short `/tmp` tmux socket,
//! automatic worktree binary overlay over the installed plugins, isolated engine config homes,
//! throwaway/cloned git repositories, and safe-by-default remotes (all seeded `enabled: false`).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tx_core::config::{MAX_SOCKET_PATH_BYTES, SOCKET_FILE};
use tx_core::host::bundle::Stamp;
use tx_core::host::setup::{APPNAME_ENV, NO_REMOTES_ENV, ORIGIN_APPNAME_ENV, SESSION_ENV_ENV};
use tx_core::host::user_config;
use tx_core::plugin::{MANIFEST_FILE, Manifest, PLUGIN_API};
use tx_core::sdk::TX_BIN_ENV;

pub const SANDBOX_ROOT_ENV: &str = "TX_SANDBOX_ROOT";
pub const SANDBOX_NAME_ENV: &str = "TX_SANDBOX";

const METADATA_FILE: &str = "sandbox.json";
const MAX_NAME_LEN: usize = 48;

const FAKE_ENGINE_MANIFEST: &str = "\
api: 1
id: engine-fake
description: Stand-in engine for sandbox testing (zero auth, zero API calls).
engine:
  kind: fake
  bin: engine-fake
  methods: [archive]
  interrupt: { key: Escape, state: idle }
";

const FAKE_ENGINE_SCRIPT: &str = include_str!("../../../tx-core/tests/fixtures/engine-fake/bin/engine-fake");

/// Inherited variables scrubbed before launching any sandboxed process.
const SCRUBBED_ENV_VARS: &[&str] = &[
    "TMUX",
    "TMUX_PANE",
    "TX_SESSION_ID",
    "TX_TMUX_SOCKET",
    "TX_PLUGIN_PATH",
    "TX_PROFILE_PATH",
    "TX_SKILL_PATH",
    "TX_CONFIG_FILE",
    "TX_SESSION_ENV",
    "TX_PLUGIN_GIVEN",
    "TX_PLUGIN_TRACE",
    "TX_NO_REMOTES",
    "TX_PLUGIN_API",
    "TX_PLUGIN_ID",
    "TX_PLUGIN_DIR",
    "TX_PLUGIN_DATA_DIR",
    "TX_PLUGIN_SETTINGS",
];

pub const USAGE: &str = "\
usage: tx sandbox <subcommand> ...
       tx sandbox <name> -- <tx-args...>            shorthand for `tx sandbox run <name> -- <tx-args...>`

subcommands:
  create <name> [options]                           create an isolated sandbox instance
    --from-repo DIR                                 overlay plugins/binaries from this tx-ide checkout
    --target-dir DIR                                Cargo target directory (default: $CARGO_TARGET_DIR or <repo>/target)
    --profile debug|release                         build profile to overlay (default: newest of debug/release)
    --installed                                     use the installed tx and plugins (ignore current worktree)
    --copy-config                                   copy live config.yaml (all remotes forced disabled)
    --remote HOST                                   enable one seeded remote host on creation (repeatable)
    --no-remotes                                    hard-block all remotes (sets TX_NO_REMOTES=1)
    --fake-engine                                   install zero-auth stand-in `fake` engine as default
    --engine-homes isolated|host                    isolate engine config dirs (default: isolated)
    --clone REPO                                    locally clone REPO into sandbox repos/ with origin removed (repeatable)
  run <name> [--] <tx-args...>                      run a tx command inside <name> (auto-creates if absent)
  attach <name>                                     attach terminal to <name>'s IDE (auto-creates if absent)
  shell <name>                                      start an interactive shell bound to <name> (auto-creates if absent)
  env <name>                                        print shell unset/export statements for <name>
  clone <name> <repo>                               locally clone <repo> into <name>/repos/ with origin removed
  refresh <name>                                    re-sync overlaid binaries/plugins and re-run tx update
  ls [--json]                                       list sandboxes and their live status
  stop <name>                                       stop all sandbox agents, watchers, and tmux server (keep files)
  rm <name>                                         stop and delete <name> and its /tmp socket directory
";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineHomes {
    #[default]
    Isolated,
    Host,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxMetadata {
    pub version: u32,
    pub name: String,
    pub created_at: u64,
    pub tx_bin: PathBuf,
    pub fallback_tx_bin: PathBuf,
    pub source_repo: Option<PathBuf>,
    pub source_target: Option<PathBuf>,
    pub source_profile: Option<String>,
    pub source_shipped: Option<PathBuf>,
    pub no_remotes: bool,
    pub engine_homes: EngineHomes,
    pub fake_engine: bool,
    pub engine_env: BTreeMap<String, PathBuf>,
    pub overlaid_bins: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CreateOptions {
    pub from_repo: Option<PathBuf>,
    pub target_dir: Option<PathBuf>,
    pub profile: Option<String>,
    pub installed: bool,
    pub copy_config: bool,
    pub enable_remotes: Vec<String>,
    pub no_remotes: bool,
    pub fake_engine: bool,
    pub engine_homes: EngineHomes,
    pub clones: Vec<PathBuf>,
}

pub fn run(arguments: &[String]) -> u8 {
    match dispatch(arguments) {
        Ok(code) => code,
        Err(Error::Usage(message)) => {
            eprintln!("tx sandbox: {message}\n{USAGE}");
            2
        }
        Err(Error::Failed(message)) => {
            eprintln!("tx sandbox: {message}");
            1
        }
    }
}

#[derive(Debug)]
enum Error {
    Usage(String),
    Failed(String),
}

impl Error {
    fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

fn dispatch(arguments: &[String]) -> Result<u8, Error> {
    let Some((first, rest)) = arguments.split_first() else {
        print!("{USAGE}");
        return Ok(0);
    };
    match first.as_str() {
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(0)
        }
        "create" => command_create(rest),
        "run" => command_run(rest),
        "attach" => command_attach(rest),
        "shell" => command_shell(rest),
        "env" => command_env(rest),
        "clone" => command_clone(rest),
        "refresh" => command_refresh(rest),
        "ls" => command_ls(rest),
        "stop" => command_stop(rest),
        "rm" => command_rm(rest),
        name if rest.first().map(String::as_str) == Some("--") => {
            let mut forwarded = Vec::with_capacity(arguments.len());
            forwarded.push(name.to_owned());
            forwarded.extend(rest.iter().cloned());
            command_run(&forwarded)
        }
        other => Err(Error::usage(format!("unknown subcommand {other:?}"))),
    }
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Err(format!(
            "sandbox name {name:?} must be 1 to {MAX_NAME_LEN} characters"
        ));
    }
    let bytes = name.as_bytes();
    let valid_start = bytes[0].is_ascii_alphanumeric();
    let valid_rest = bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if !valid_start || !valid_rest || name == "." || name == ".." {
        return Err(format!(
            "sandbox name {name:?} must start with a letter or digit and use only [A-Za-z0-9_.-]"
        ));
    }
    Ok(())
}

pub fn sandboxes_root() -> PathBuf {
    if let Some(root) = non_empty_env(SANDBOX_ROOT_ENV) {
        return absolute_path(PathBuf::from(root));
    }
    if let Some(state_home) = non_empty_env("XDG_STATE_HOME") {
        return absolute_path(PathBuf::from(state_home)).join("tx-sandboxes");
    }
    let home = non_empty_env("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    absolute_path(home).join(".local/state/tx-sandboxes")
}

pub fn sandbox_dir(name: &str) -> PathBuf {
    sandboxes_root().join(name)
}

pub fn run_dir_for(name: &str) -> PathBuf {
    // SAFETY: `geteuid` is always safe to call and returns the process's effective user id.
    let uid = unsafe { libc::geteuid() };
    if let Some(custom_root) = non_empty_env(SANDBOX_ROOT_ENV) {
        let tag = short_hash(&absolute_path(PathBuf::from(custom_root)));
        return PathBuf::from(format!("/tmp/tx-sb-{uid}-{tag}")).join(name);
    }
    PathBuf::from(format!("/tmp/tx-sb-{uid}")).join(name)
}

/// 8 hex chars of FNV-1a over `path`: keeps custom-root socket dirs short and collision-free.
fn short_hash(path: &Path) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in path.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", (hash >> 32) ^ (hash & 0xffff_ffff))
}

fn socket_path_for(name: &str) -> Result<PathBuf, Error> {
    let socket = run_dir_for(name).join(SOCKET_FILE);
    if socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        return Err(Error::failed(format!(
            "tmux socket path {} exceeds {MAX_SOCKET_PATH_BYTES} bytes; choose a shorter sandbox name",
            socket.display()
        )));
    }
    Ok(socket)
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn absolute_path(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(&path))
        .unwrap_or(path)
}

fn appname_for(name: &str) -> String {
    format!("tx-sandbox-{name}")
}

fn metadata_path(directory: &Path) -> PathBuf {
    directory.join(METADATA_FILE)
}

fn load_metadata(name: &str) -> Result<SandboxMetadata, Error> {
    validate_name(name).map_err(Error::usage)?;
    let path = metadata_path(&sandbox_dir(name));
    let text = std::fs::read_to_string(&path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Error::failed(format!(
                "sandbox {name:?} does not exist (create it with `tx sandbox create {name}`)"
            ))
        } else {
            Error::failed(format!("{}: {error}", path.display()))
        }
    })?;
    serde_json::from_str(&text)
        .map_err(|error| Error::failed(format!("{}: {error}", path.display())))
}

fn save_metadata(directory: &Path, metadata: &SandboxMetadata) -> Result<(), Error> {
    let path = metadata_path(directory);
    let mut text = serde_json::to_string_pretty(metadata)
        .map_err(|error| Error::failed(format!("serialize {}: {error}", path.display())))?;
    text.push('\n');
    std::fs::write(&path, text)
        .map_err(|error| Error::failed(format!("{}: {error}", path.display())))
}

/// Walks up from `start` looking for a `tx-ide` checkout (`tx-core/Cargo.toml` + `plugins/`).
pub fn detect_repo_root(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(directory) = current {
        if directory.join("tx-core/Cargo.toml").is_file() && directory.join("plugins").is_dir() {
            return Some(directory.to_path_buf());
        }
        current = directory.parent();
    }
    None
}

fn fallback_tx_bin() -> Result<PathBuf, Error> {
    if let Some(bin) = non_empty_env(TX_BIN_ENV) {
        return Ok(absolute_path(PathBuf::from(bin)));
    }
    let output = Command::new("which").arg("tx").output();
    if let Ok(output) = output
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !text.is_empty() {
            return Ok(PathBuf::from(text));
        }
    }
    Err(Error::failed(
        "cannot find `tx` binary: set TX_BIN or put `tx` on PATH",
    ))
}

/// Finds the live installation's config directory (avoiding chaining if invoked inside another sandbox).
fn source_config_dir() -> PathBuf {
    if non_empty_env(SANDBOX_NAME_ENV).is_none()
        && let Some(dir) = non_empty_env("TX_CONFIG_DIR")
    {
        return absolute_path(PathBuf::from(dir));
    }
    if let Some(xdg) = non_empty_env("XDG_CONFIG_HOME") {
        return absolute_path(PathBuf::from(xdg)).join("tx-ide");
    }
    let home = non_empty_env("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    absolute_path(home).join(".config/tx-ide")
}

/// Finds an existing installed shipped-plugins directory to use as fallback for unbuilt binaries.
fn source_shipped_dir() -> Option<PathBuf> {
    let has_bundles = |directory: &Path| {
        std::fs::read_dir(directory).ok().is_some_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().join(MANIFEST_FILE).is_file())
        })
    };
    if non_empty_env(SANDBOX_NAME_ENV).is_none() {
        if let Some(data_dir) = non_empty_env("TX_DATA_DIR") {
            let shipped = absolute_path(PathBuf::from(data_dir)).join("shipped");
            if has_bundles(&shipped) {
                return Some(shipped);
            }
        }
        if let Some(plugin_path) = non_empty_env("TX_PLUGIN_PATH") {
            for candidate in std::env::split_paths(&plugin_path) {
                if !candidate.as_os_str().is_empty() && has_bundles(&candidate) {
                    return Some(absolute_path(candidate));
                }
            }
        }
    }
    let default_data = if let Some(xdg) = non_empty_env("XDG_DATA_HOME") {
        absolute_path(PathBuf::from(xdg)).join("tx-ide")
    } else {
        let home = non_empty_env("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        absolute_path(home).join(".local/share/tx-ide")
    };
    let shipped = default_data.join("shipped");
    has_bundles(&shipped).then_some(shipped)
}

fn resolve_target_dir(repo: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(directory) = explicit {
        return absolute_path(directory.to_path_buf());
    }
    if let Some(cargo_target) = non_empty_env("CARGO_TARGET_DIR") {
        return absolute_path(PathBuf::from(cargo_target));
    }
    repo.join("target")
}

fn newest_mtime(directory: &Path) -> Option<SystemTime> {
    let entries = std::fs::read_dir(directory).ok()?;
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            text == "tx" || text == "txi" || text.starts_with("tx-")
        })
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max()
}

fn resolve_profile(target_dir: &Path, explicit: Option<&str>) -> String {
    if let Some(profile) = explicit {
        return profile.to_owned();
    }
    let debug_dir = target_dir.join("debug");
    let release_dir = target_dir.join("release");
    match (newest_mtime(&debug_dir), newest_mtime(&release_dir)) {
        (Some(debug_time), Some(release_time)) if release_time > debug_time => {
            "release".to_owned()
        }
        (None, Some(_)) => "release".to_owned(),
        _ => "debug".to_owned(),
    }
}

/// Ensures `link_path` is a symlink pointing to `target`. Returns `true` if updated.
fn ensure_symlink(target: &Path, link_path: &Path) -> Result<bool, Error> {
    if std::fs::read_link(link_path).is_ok_and(|current| current == target) {
        return Ok(false);
    }
    if let Some(parent) = link_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| Error::failed(format!("{}: {error}", parent.display())))?;
    }
    let temporary = link_path.with_file_name(format!(
        ".{}.{}.tmp",
        link_path
            .file_name()
            .unwrap_or_else(|| OsStr::new("link"))
            .to_string_lossy(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&temporary);
    std::os::unix::fs::symlink(target, &temporary)
        .map_err(|error| Error::failed(format!("symlink {}: {error}", temporary.display())))?;
    std::fs::rename(&temporary, link_path)
        .map_err(|error| Error::failed(format!("rename {}: {error}", link_path.display())))?;
    Ok(true)
}

struct SyncReport {
    tx_bin: PathBuf,
    overlaid_bins: Vec<String>,
    changed: bool,
    installed_plugins: usize,
    skipped_plugins: Vec<String>,
}

/// Lays out `<sandbox>/data/shipped` by overlaying worktree plugins/binaries over the installed
/// fallback (or linking directly from the installed shipped root when outside a checkout).
fn sync_shipped(directory: &Path, metadata: &SandboxMetadata) -> Result<SyncReport, Error> {
    let shipped_dir = directory.join("data/shipped");
    std::fs::create_dir_all(&shipped_dir)
        .map_err(|error| Error::failed(format!("{}: {error}", shipped_dir.display())))?;

    let mut changed = false;
    let mut overlaid_bins = Vec::new();
    let mut skipped_plugins = Vec::new();
    let mut active_ids = BTreeSet::new();

    let (tx_bin, binaries_dir, bundles_dir) = if let Some(repo) = &metadata.source_repo {
        let target_dir = metadata
            .source_target
            .clone()
            .unwrap_or_else(|| repo.join("target"));
        let profile = metadata
            .source_profile
            .clone()
            .unwrap_or_else(|| resolve_profile(&target_dir, None));
        let bin_dir = target_dir.join(&profile);
        let built_tx = bin_dir.join("tx");
        let built_txi = bin_dir.join("txi");
        let chosen_tx = if built_tx.is_file() && built_txi.is_file() {
            overlaid_bins.push("tx".to_owned());
            built_tx
        } else {
            metadata.fallback_tx_bin.clone()
        };
        (chosen_tx, Some(bin_dir), repo.join("plugins"))
    } else {
        let bundles = metadata
            .source_shipped
            .clone()
            .unwrap_or_else(|| shipped_dir.clone());
        (metadata.fallback_tx_bin.clone(), None, bundles)
    };

    if tx_bin != metadata.tx_bin {
        changed = true;
    }

    if let Some(repo) = &metadata.source_repo {
        let repo_plugins = repo.join("plugins");
        let entries = std::fs::read_dir(&repo_plugins)
            .map_err(|error| Error::failed(format!("{}: {error}", repo_plugins.display())))?;
        let mut bundle_paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.join(MANIFEST_FILE).is_file())
            .collect();
        bundle_paths.sort();

        for source_bundle in bundle_paths {
            let manifest_file = source_bundle.join(MANIFEST_FILE);
            let Ok(manifest) = Manifest::read(&manifest_file) else {
                continue;
            };
            let id = manifest.id.clone();

            // Resolve every declared binary: bundle script -> built target binary -> installed binary.
            let mut resolved_bins: Vec<(String, PathBuf, bool)> = Vec::new();
            let mut missing_bin = false;
            for bin_name in manifest.bins() {
                let script = source_bundle.join("bin").join(bin_name);
                let built = binaries_dir.as_ref().map(|dir| dir.join(bin_name));
                let installed = metadata
                    .source_shipped
                    .as_ref()
                    .map(|root| root.join(&id).join("bin").join(bin_name));

                if script.is_file() {
                    resolved_bins.push((bin_name.to_owned(), script, false));
                } else if let Some(built_path) = built.filter(|path| path.is_file()) {
                    resolved_bins.push((bin_name.to_owned(), built_path, true));
                } else if let Some(installed_path) = installed.filter(|path| path.is_file()) {
                    resolved_bins.push((bin_name.to_owned(), installed_path, false));
                } else {
                    missing_bin = true;
                    break;
                }
            }
            if missing_bin {
                skipped_plugins.push(id);
                continue;
            }

            let target_bundle = shipped_dir.join(&id);
            changed |= ensure_symlink(&manifest_file, &target_bundle.join(MANIFEST_FILE))?;
            for resource in &manifest.resources {
                let source_resource = source_bundle.join(resource);
                if source_resource.exists() {
                    changed |= ensure_symlink(&source_resource, &target_bundle.join(resource))?;
                }
            }
            for (bin_name, bin_source, is_overlaid) in resolved_bins {
                changed |= ensure_symlink(&bin_source, &target_bundle.join("bin").join(&bin_name))?;
                if is_overlaid && !overlaid_bins.contains(&bin_name) {
                    overlaid_bins.push(bin_name);
                }
            }
            active_ids.insert(id);
        }
    } else if let Some(source_shipped) = &metadata.source_shipped {
        let entries = std::fs::read_dir(source_shipped)
            .map_err(|error| Error::failed(format!("{}: {error}", source_shipped.display())))?;
        let mut bundle_paths: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.join(MANIFEST_FILE).is_file())
            .collect();
        bundle_paths.sort();

        for source_bundle in bundle_paths {
            let manifest_file = source_bundle.join(MANIFEST_FILE);
            let Ok(manifest) = Manifest::read(&manifest_file) else {
                continue;
            };
            let id = manifest.id.clone();
            let target_bundle = shipped_dir.join(&id);
            changed |= ensure_symlink(&manifest_file, &target_bundle.join(MANIFEST_FILE))?;
            for resource in &manifest.resources {
                let source_resource = source_bundle.join(resource);
                if source_resource.exists() {
                    changed |= ensure_symlink(&source_resource, &target_bundle.join(resource))?;
                }
            }
            for bin_name in manifest.bins() {
                let bin_source = source_bundle.join("bin").join(bin_name);
                if bin_source.is_file() {
                    changed |= ensure_symlink(&bin_source, &target_bundle.join("bin").join(bin_name))?;
                }
            }
            active_ids.insert(id);
        }
    }

    // Prune any removed bundle directories.
    if let Ok(entries) = std::fs::read_dir(&shipped_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            if !active_ids.contains(name.as_ref()) {
                let path = entry.path();
                if path.is_dir() {
                    let _ = std::fs::remove_dir_all(&path);
                } else {
                    let _ = std::fs::remove_file(&path);
                }
                changed = true;
            }
        }
    }

    // Write `.stamp` so `tx` does not warn about missing shipped plugins.
    let stamp = Stamp {
        tx_version: tx_core::VERSION.to_owned(),
        api: PLUGIN_API,
        bundles: bundles_dir,
        binaries: binaries_dir.unwrap_or_else(|| {
            tx_bin
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        }),
        linked: true,
    };
    stamp
        .write(&shipped_dir)
        .map_err(|error| Error::failed(format!("write shipped stamp: {error}")))?;

    overlaid_bins.sort();
    Ok(SyncReport {
        tx_bin,
        overlaid_bins,
        changed,
        installed_plugins: active_ids.len(),
        skipped_plugins,
    })
}

/// Scans manifests in `<sandbox>/data/shipped` and `<sandbox>/config/plugins` for engine
/// `config_dir_env` declarations. Returns `(isolated_env_map, unisolated_engine_kinds)`.
fn discover_engine_homes(
    directory: &Path,
    policy: EngineHomes,
) -> Result<(BTreeMap<String, PathBuf>, Vec<String>), Error> {
    let mut env_map = BTreeMap::new();
    let mut unisolated = Vec::new();
    if policy == EngineHomes::Host {
        return Ok((env_map, unisolated));
    }

    for root in [
        directory.join("data/shipped"),
        directory.join("config/plugins"),
    ] {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let manifest_file = entry.path().join(MANIFEST_FILE);
            if !manifest_file.is_file() {
                continue;
            }
            let Ok(manifest) = Manifest::read(&manifest_file) else {
                continue;
            };
            let Some(engine) = manifest.engine else {
                continue;
            };
            if let Some(variable) = engine.config_dir_env {
                let engine_dir = directory.join("engines").join(&engine.kind);
                std::fs::create_dir_all(&engine_dir)
                    .map_err(|error| Error::failed(format!("{}: {error}", engine_dir.display())))?;
                env_map.insert(variable, engine_dir);
            } else if engine.kind != "fake" {
                unisolated.push(engine.kind);
            }
        }
    }
    unisolated.sort();
    unisolated.dedup();
    Ok((env_map, unisolated))
}

fn install_fake_engine(directory: &Path) -> Result<(), Error> {
    let plugin_dir = directory.join("config/plugins/engine-fake");
    let bin_dir = plugin_dir.join("bin");
    std::fs::create_dir_all(&bin_dir)
        .map_err(|error| Error::failed(format!("{}: {error}", bin_dir.display())))?;
    std::fs::write(plugin_dir.join(MANIFEST_FILE), FAKE_ENGINE_MANIFEST)
        .map_err(|error| Error::failed(format!("write engine-fake manifest: {error}")))?;
    let script_path = bin_dir.join("engine-fake");
    std::fs::write(&script_path, FAKE_ENGINE_SCRIPT)
        .map_err(|error| Error::failed(format!("write engine-fake script: {error}")))?;
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
        .map_err(|error| Error::failed(format!("chmod {}: {error}", script_path.display())))?;
    Ok(())
}

/// Seeds `<sandbox>/config/config.yaml`: clean defaults (or copied live config when
/// `options.copy_config` is true), with all live `remotes:` entries rewritten to `enabled: false`
/// unless explicitly named in `options.enable_remotes`.
fn write_sandbox_config_yaml(
    directory: &Path,
    options: &CreateOptions,
    has_default_definition: bool,
) -> Result<Vec<String>, Error> {
    let live_config_path = source_config_dir().join(user_config::FILE_NAME);
    let live_parsed = user_config::load(&live_config_path).unwrap_or_default();

    for host in &options.enable_remotes {
        if !live_parsed.remotes.contains_key(host) {
            return Err(Error::failed(format!(
                "--remote {host:?} not found in {}",
                live_config_path.display()
            )));
        }
    }

    let mut seeded_remotes = Vec::new();
    let config_dir = directory.join("config");
    std::fs::create_dir_all(&config_dir)
        .map_err(|error| Error::failed(format!("{}: {error}", config_dir.display())))?;
    let target_path = config_dir.join(user_config::FILE_NAME);

    let mut document = if options.copy_config && live_config_path.is_file() {
        let text = std::fs::read_to_string(&live_config_path)
            .map_err(|error| Error::failed(format!("{}: {error}", live_config_path.display())))?;
        serde_norway::from_str::<serde_norway::Mapping>(&text).unwrap_or_default()
    } else {
        serde_norway::Mapping::new()
    };

    if options.fake_engine {
        let mut agent = document
            .get(serde_norway::Value::String("agent".to_owned()))
            .and_then(serde_norway::Value::as_mapping)
            .cloned()
            .unwrap_or_default();
        agent.insert(
            serde_norway::Value::String("engine".to_owned()),
            serde_norway::Value::String("fake".to_owned()),
        );
        agent.insert(
            serde_norway::Value::String("model".to_owned()),
            serde_norway::Value::Null,
        );
        agent.insert(
            serde_norway::Value::String("effort".to_owned()),
            serde_norway::Value::Null,
        );
        if !has_default_definition {
            agent.insert(
                serde_norway::Value::String("definition".to_owned()),
                serde_norway::Value::Null,
            );
        }
        document.insert(
            serde_norway::Value::String("agent".to_owned()),
            serde_norway::Value::Mapping(agent),
        );
    }

    if !live_parsed.remotes.is_empty() {
        let mut remotes_map = serde_norway::Mapping::new();
        for (host_name, host) in &live_parsed.remotes {
            let enabled = options.enable_remotes.iter().any(|wanted| wanted == host_name);
            let mut entry = serde_norway::Mapping::new();
            entry.insert(
                serde_norway::Value::String("ssh".to_owned()),
                serde_norway::Value::String(host.ssh.clone()),
            );
            entry.insert(
                serde_norway::Value::String("enabled".to_owned()),
                serde_norway::Value::Bool(enabled),
            );
            if host.tx != "tx" {
                entry.insert(
                    serde_norway::Value::String("tx".to_owned()),
                    serde_norway::Value::String(host.tx.clone()),
                );
            }
            if let Some(tag) = &host.tag {
                entry.insert(
                    serde_norway::Value::String("tag".to_owned()),
                    serde_norway::Value::String(tag.clone()),
                );
            }
            remotes_map.insert(
                serde_norway::Value::String(host_name.clone()),
                serde_norway::Value::Mapping(entry),
            );
            seeded_remotes.push(host_name.clone());
        }
        document.insert(
            serde_norway::Value::String("remotes".to_owned()),
            serde_norway::Value::Mapping(remotes_map),
        );
    } else {
        document.remove(serde_norway::Value::String("remotes".to_owned()));
    }

    let mut content = String::from(
        "# Managed by `tx sandbox`. Seeded remotes start disabled; enable one with `tx remote enable <host>`.\n",
    );
    if !document.is_empty() {
        let yaml = serde_norway::to_string(&document)
            .map_err(|error| Error::failed(format!("serialize config.yaml: {error}")))?;
        content.push_str(&yaml);
    }
    std::fs::write(&target_path, &content)
        .map_err(|error| Error::failed(format!("{}: {error}", target_path.display())))?;
    // Verify the generated config parses cleanly under tx-core's strict schema.
    user_config::load(&target_path)
        .map_err(|error| Error::failed(format!("generated config is invalid: {error}")))?;
    Ok(seeded_remotes)
}

fn write_sandbox_tmux_conf(directory: &Path, name: &str) -> Result<(), Error> {
    let path = directory.join("config/tmux.conf");
    if path.exists() {
        return Ok(());
    }
    let text = format!(
        "# tx sandbox visual indicator (keeps this server distinct from live tx-ide)\n\
         set -g @tx-mark \"sandbox:{name}\"\n\
         set -g status-left \"#[bg=colour214,fg=colour0,bold] sandbox:{name} #[default]\"\n"
    );
    std::fs::write(&path, text)
        .map_err(|error| Error::failed(format!("{}: {error}", path.display())))
}

fn init_scratch_repo(directory: &Path) -> Result<PathBuf, Error> {
    let repo = directory.join("repos/scratch");
    if repo.join(".git").exists() {
        return Ok(repo);
    }
    std::fs::create_dir_all(&repo)
        .map_err(|error| Error::failed(format!("{}: {error}", repo.display())))?;
    std::fs::write(repo.join("README.md"), "# tx sandbox scratch repository\n")
        .map_err(|error| Error::failed(format!("{}: {error}", repo.display())))?;
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "README.md"],
        &["commit", "-q", "-m", "initial commit"],
    ] {
        let output = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "tx-sandbox")
            .env("GIT_AUTHOR_EMAIL", "sandbox@tx.local")
            .env("GIT_COMMITTER_NAME", "tx-sandbox")
            .env("GIT_COMMITTER_EMAIL", "sandbox@tx.local")
            .output()
            .map_err(|error| Error::failed(format!("git {args:?}: {error}")))?;
        if !output.status.success() {
            return Err(Error::failed(format!(
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
    }
    Ok(repo)
}

fn clone_repo_into_sandbox(directory: &Path, source: &Path) -> Result<PathBuf, Error> {
    let source = absolute_path(source.to_path_buf());
    let base_name = source
        .file_name()
        .ok_or_else(|| Error::failed(format!("cannot name clone for {}", source.display())))?
        .to_string_lossy()
        .into_owned();
    let repos_dir = directory.join("repos");
    std::fs::create_dir_all(&repos_dir)
        .map_err(|error| Error::failed(format!("{}: {error}", repos_dir.display())))?;
    let mut destination = repos_dir.join(&base_name);
    let mut suffix = 2u32;
    while destination.exists() {
        destination = repos_dir.join(format!("{base_name}-{suffix}"));
        suffix += 1;
    }
    let output = Command::new("git")
        .args(["clone", "--local", "--quiet"])
        .arg(&source)
        .arg(&destination)
        .output()
        .map_err(|error| Error::failed(format!("git clone {}: {error}", source.display())))?;
    if !output.status.success() {
        return Err(Error::failed(format!(
            "git clone {}: {}",
            source.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(&destination)
        .args(["remote", "remove", "origin"])
        .output();
    Ok(destination)
}

/// The complete environment vector for any process running inside `metadata`'s sandbox.
pub fn sandbox_environment(directory: &Path, metadata: &SandboxMetadata) -> Vec<(String, String)> {
    let appname = appname_for(&metadata.name);
    let run_dir = run_dir_for(&metadata.name);
    let mut env = vec![
        (APPNAME_ENV.to_owned(), appname.clone()),
        (ORIGIN_APPNAME_ENV.to_owned(), appname.clone()),
        (
            "TX_CONFIG_DIR".to_owned(),
            directory.join("config").to_string_lossy().into_owned(),
        ),
        (
            "TX_DATA_DIR".to_owned(),
            directory.join("data").to_string_lossy().into_owned(),
        ),
        (
            "TX_STATE_DIR".to_owned(),
            directory.join("state").to_string_lossy().into_owned(),
        ),
        (
            "TX_CACHE_DIR".to_owned(),
            directory.join("cache").to_string_lossy().into_owned(),
        ),
        (
            "TX_RUN_DIR".to_owned(),
            run_dir.to_string_lossy().into_owned(),
        ),
        (
            TX_BIN_ENV.to_owned(),
            metadata.tx_bin.to_string_lossy().into_owned(),
        ),
        (SANDBOX_NAME_ENV.to_owned(), metadata.name.clone()),
        ("COMPOSE_PROJECT_NAME".to_owned(), appname),
    ];
    if metadata.no_remotes {
        env.push((NO_REMOTES_ENV.to_owned(), "1".to_owned()));
    }
    if !metadata.engine_env.is_empty() {
        let mut session_map = serde_json::Map::new();
        for (key, path) in &metadata.engine_env {
            let value = path.to_string_lossy().into_owned();
            env.push((key.clone(), value.clone()));
            session_map.insert(key.clone(), serde_json::Value::String(value));
        }
        env.push((
            SESSION_ENV_ENV.to_owned(),
            serde_json::Value::Object(session_map).to_string(),
        ));
    }
    env
}

fn ensure_run_dir(name: &str) -> Result<PathBuf, Error> {
    let run_dir = run_dir_for(name);
    if let Some(parent) = run_dir.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| Error::failed(format!("{}: {error}", parent.display())))?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    std::fs::create_dir_all(&run_dir)
        .map_err(|error| Error::failed(format!("{}: {error}", run_dir.display())))?;
    let _ = std::fs::set_permissions(&run_dir, std::fs::Permissions::from_mode(0o700));
    Ok(run_dir)
}

fn build_sandbox_command(
    program: &Path,
    directory: &Path,
    metadata: &SandboxMetadata,
) -> Command {
    let mut command = Command::new(program);
    for key in SCRUBBED_ENV_VARS {
        command.env_remove(key);
    }
    for (key, value) in sandbox_environment(directory, metadata) {
        command.env(key, value);
    }
    if let Some(bin_dir) = metadata.tx_bin.parent() {
        let existing_path = std::env::var_os("PATH").unwrap_or_default();
        let mut new_path = bin_dir.as_os_str().to_owned();
        if !existing_path.is_empty() {
            new_path.push(":");
            new_path.push(existing_path);
        }
        command.env("PATH", new_path);
    }
    command
}

fn run_sandbox_update(directory: &Path, metadata: &SandboxMetadata) -> Result<(), Error> {
    ensure_run_dir(&metadata.name)?;
    let output = build_sandbox_command(&metadata.tx_bin, directory, metadata)
        .arg("update")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            Error::failed(format!(
                "cannot run {} update: {error}",
                metadata.tx_bin.display()
            ))
        })?;
    if !output.status.success() {
        return Err(Error::failed(format!(
            "sandbox `tx update` failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

/// Creates a brand new sandbox `name` with `options`.
fn create_sandbox(name: &str, options: &CreateOptions) -> Result<SandboxMetadata, Error> {
    validate_name(name).map_err(Error::usage)?;
    let _ = socket_path_for(name)?;
    let directory = sandbox_dir(name);
    if metadata_path(&directory).exists() {
        return Err(Error::failed(format!(
            "sandbox {name:?} already exists at {} (use `tx sandbox rm {name}` first or `tx sandbox refresh {name}`)",
            directory.display()
        )));
    }
    for sub in ["config", "data", "state", "cache", "repos"] {
        std::fs::create_dir_all(directory.join(sub))
            .map_err(|error| Error::failed(format!("{}: {error}", directory.join(sub).display())))?;
    }
    ensure_run_dir(name)?;

    let fallback_tx = fallback_tx_bin()?;
    let source_shipped = source_shipped_dir();
    let source_repo = if options.installed {
        None
    } else if let Some(explicit) = &options.from_repo {
        let resolved = absolute_path(explicit.clone());
        if !resolved.join("plugins").is_dir() {
            return Err(Error::failed(format!(
                "--from-repo {}: no plugins/ directory found",
                resolved.display()
            )));
        }
        Some(resolved)
    } else {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| detect_repo_root(&cwd))
    };
    let source_target = source_repo
        .as_ref()
        .map(|repo| resolve_target_dir(repo, options.target_dir.as_deref()));
    let source_profile = source_target
        .as_ref()
        .map(|target| resolve_profile(target, options.profile.as_deref()));

    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);

    let mut metadata = SandboxMetadata {
        version: 1,
        name: name.to_owned(),
        created_at,
        tx_bin: fallback_tx.clone(),
        fallback_tx_bin: fallback_tx,
        source_repo,
        source_target,
        source_profile,
        source_shipped,
        no_remotes: options.no_remotes,
        engine_homes: options.engine_homes,
        fake_engine: options.fake_engine,
        engine_env: BTreeMap::new(),
        overlaid_bins: Vec::new(),
    };

    if options.fake_engine {
        install_fake_engine(&directory)?;
    }

    let report = sync_shipped(&directory, &metadata)?;
    metadata.tx_bin = report.tx_bin;
    metadata.overlaid_bins = report.overlaid_bins;

    let (engine_env, unisolated_engines) = discover_engine_homes(&directory, options.engine_homes)?;
    metadata.engine_env = engine_env;

    write_sandbox_tmux_conf(&directory, name)?;
    // Write a minimal placeholder config before `tx update`, then finalize config.yaml once
    // shipped harness definitions are known.
    let seeded_remotes = write_sandbox_config_yaml(&directory, options, true)?;
    run_sandbox_update(&directory, &metadata)?;

    if options.fake_engine {
        let has_developer = directory
            .join("data/harness/agents/developer.md")
            .is_file();
        if !has_developer {
            write_sandbox_config_yaml(&directory, options, false)?;
        }
    }

    let scratch = init_scratch_repo(&directory)?;
    let mut cloned = Vec::new();
    for repo in &options.clones {
        cloned.push(clone_repo_into_sandbox(&directory, repo)?);
    }

    save_metadata(&directory, &metadata)?;

    let overlay_summary = if metadata.overlaid_bins.is_empty() {
        if metadata.source_repo.is_some() {
            "worktree manifests/resources (installed binaries)".to_owned()
        } else {
            "installed tx".to_owned()
        }
    } else {
        format!("overlaid [{}]", metadata.overlaid_bins.join(", "))
    };
    let remotes_summary = if metadata.no_remotes {
        "hard-blocked (TX_NO_REMOTES=1)".to_owned()
    } else if !options.enable_remotes.is_empty() {
        format!("enabled [{}]", options.enable_remotes.join(", "))
    } else if seeded_remotes.is_empty() {
        "none".to_owned()
    } else {
        format!(
            "all disabled ({}; enable with `tx remote enable <host>`)",
            seeded_remotes.join(", ")
        )
    };
    eprintln!(
        "sandbox {name}: ready ({overlay_summary}; {} plugins; remotes: {remotes_summary})",
        report.installed_plugins
    );
    eprintln!("  dir:     {}", directory.display());
    eprintln!("  scratch: {}", scratch.display());
    for repo in cloned {
        eprintln!("  cloned:  {}", repo.display());
    }
    if !unisolated_engines.is_empty() {
        eprintln!(
            "  note:    engines without config_dir_env still use $HOME: {}",
            unisolated_engines.join(", ")
        );
    }
    if !report.skipped_plugins.is_empty() {
        eprintln!(
            "  note:    unbuilt plugins skipped (run `cargo build` to include): {}",
            report.skipped_plugins.join(", ")
        );
    }

    Ok(metadata)
}

/// Loads `name`, creating it with defaults if it does not exist yet, and syncs any newly built
/// worktree binaries before running.
fn ensure_sandbox(name: &str) -> Result<(PathBuf, SandboxMetadata), Error> {
    validate_name(name).map_err(Error::usage)?;
    let directory = sandbox_dir(name);
    if !metadata_path(&directory).exists() {
        let metadata = create_sandbox(name, &CreateOptions::default())?;
        return Ok((directory, metadata));
    }
    let mut metadata = load_metadata(name)?;
    let report = sync_shipped(&directory, &metadata)?;
    if report.changed || !directory.join("data/update-version").is_file() {
        metadata.tx_bin = report.tx_bin;
        metadata.overlaid_bins = report.overlaid_bins;
        let (engine_env, _) = discover_engine_homes(&directory, metadata.engine_homes)?;
        metadata.engine_env = engine_env;
        run_sandbox_update(&directory, &metadata)?;
        save_metadata(&directory, &metadata)?;
    }
    Ok((directory, metadata))
}

fn command_create(arguments: &[String]) -> Result<u8, Error> {
    let mut name: Option<String> = None;
    let mut options = CreateOptions::default();
    let mut index = 0;
    while index < arguments.len() {
        let word = arguments[index].as_str();
        let next_value = |flag: &str, position: usize| -> Result<String, Error> {
            arguments
                .get(position + 1)
                .cloned()
                .ok_or_else(|| Error::usage(format!("{flag} needs a value")))
        };
        match word {
            "--from-repo" => {
                options.from_repo = Some(PathBuf::from(next_value(word, index)?));
                index += 2;
            }
            "--target-dir" => {
                options.target_dir = Some(PathBuf::from(next_value(word, index)?));
                index += 2;
            }
            "--profile" => {
                let value = next_value(word, index)?;
                if value != "debug" && value != "release" {
                    return Err(Error::usage(format!(
                        "--profile expects debug or release, got {value:?}"
                    )));
                }
                options.profile = Some(value);
                index += 2;
            }
            "--installed" => {
                options.installed = true;
                index += 1;
            }
            "--copy-config" => {
                options.copy_config = true;
                index += 1;
            }
            "--remote" | "--enable-remote" => {
                options.enable_remotes.push(next_value(word, index)?);
                index += 2;
            }
            "--no-remotes" => {
                options.no_remotes = true;
                index += 1;
            }
            "--fake-engine" => {
                options.fake_engine = true;
                index += 1;
            }
            "--engine-homes" => {
                let value = next_value(word, index)?;
                options.engine_homes = match value.as_str() {
                    "isolated" => EngineHomes::Isolated,
                    "host" => EngineHomes::Host,
                    _ => {
                        return Err(Error::usage(format!(
                            "--engine-homes expects isolated or host, got {value:?}"
                        )));
                    }
                };
                index += 2;
            }
            "--clone" => {
                options.clones.push(PathBuf::from(next_value(word, index)?));
                index += 2;
            }
            other if other.starts_with('-') => {
                return Err(Error::usage(format!("create: unknown flag {other:?}")));
            }
            other => {
                if name.is_some() {
                    return Err(Error::usage(format!(
                        "create: unexpected argument {other:?}"
                    )));
                }
                name = Some(other.to_owned());
                index += 1;
            }
        }
    }
    let name = name.ok_or_else(|| Error::usage("create needs a sandbox name"))?;
    if options.no_remotes && !options.enable_remotes.is_empty() {
        return Err(Error::usage(
            "--no-remotes and --remote cannot be combined",
        ));
    }
    create_sandbox(&name, &options)?;
    println!("{}", sandbox_dir(&name).display());
    Ok(0)
}

fn command_run(arguments: &[String]) -> Result<u8, Error> {
    let Some((name, rest)) = arguments.split_first() else {
        return Err(Error::usage("run needs a sandbox name and tx arguments"));
    };
    let rest = if rest.first().map(String::as_str) == Some("--") {
        &rest[1..]
    } else {
        rest
    };
    if rest.is_empty() {
        return Err(Error::usage("run needs a tx verb and arguments"));
    }
    let (directory, metadata) = ensure_sandbox(name)?;
    ensure_run_dir(&metadata.name)?;
    let error = build_sandbox_command(&metadata.tx_bin, &directory, &metadata)
        .args(rest)
        .exec();
    Err(Error::failed(format!(
        "cannot exec {}: {error}",
        metadata.tx_bin.display()
    )))
}

fn command_attach(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("attach takes exactly one sandbox name"));
    };
    let (directory, metadata) = ensure_sandbox(name)?;
    ensure_run_dir(&metadata.name)?;
    let error = build_sandbox_command(&metadata.tx_bin, &directory, &metadata)
        .args(["ui", "attach"])
        .exec();
    Err(Error::failed(format!(
        "cannot exec {} ui attach: {error}",
        metadata.tx_bin.display()
    )))
}

fn command_shell(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("shell takes exactly one sandbox name"));
    };
    let (directory, metadata) = ensure_sandbox(name)?;
    ensure_run_dir(&metadata.name)?;
    let shell = non_empty_env("SHELL").unwrap_or_else(|| "/bin/sh".to_owned());
    eprintln!(
        "entering sandbox {name} (tx={}; exit shell to leave)",
        metadata.tx_bin.display()
    );
    let error = build_sandbox_command(Path::new(&shell), &directory, &metadata).exec();
    Err(Error::failed(format!("cannot exec {shell}: {error}")))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn command_env(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("env takes exactly one sandbox name"));
    };
    let directory = sandbox_dir(name);
    let metadata = load_metadata(name)?;
    println!("unset {}", SCRUBBED_ENV_VARS.join(" "));
    for (key, value) in sandbox_environment(&directory, &metadata) {
        println!("export {key}={}", shell_quote(&value));
    }
    if let Some(bin_dir) = metadata.tx_bin.parent() {
        println!(
            "export PATH={}:\"$PATH\"",
            shell_quote(&bin_dir.to_string_lossy())
        );
    }
    Ok(0)
}

fn command_clone(arguments: &[String]) -> Result<u8, Error> {
    let [name, repo] = arguments else {
        return Err(Error::usage("clone takes <name> <repo>"));
    };
    let _ = load_metadata(name)?;
    let cloned = clone_repo_into_sandbox(&sandbox_dir(name), Path::new(repo))?;
    println!("{}", cloned.display());
    Ok(0)
}

fn command_refresh(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("refresh takes exactly one sandbox name"));
    };
    let directory = sandbox_dir(name);
    let mut metadata = load_metadata(name)?;
    let report = sync_shipped(&directory, &metadata)?;
    metadata.tx_bin = report.tx_bin;
    metadata.overlaid_bins = report.overlaid_bins;
    let (engine_env, _) = discover_engine_homes(&directory, metadata.engine_homes)?;
    metadata.engine_env = engine_env;
    run_sandbox_update(&directory, &metadata)?;
    save_metadata(&directory, &metadata)?;
    let overlaid = if metadata.overlaid_bins.is_empty() {
        "none".to_owned()
    } else {
        metadata.overlaid_bins.join(", ")
    };
    println!(
        "refreshed sandbox {name} ({} plugins; overlaid: {overlaid})",
        report.installed_plugins
    );
    Ok(0)
}

fn server_running(name: &str) -> bool {
    let socket = run_dir_for(name).join(SOCKET_FILE);
    if !socket.exists() {
        return false;
    }
    Command::new("tmux")
        .arg("-S")
        .arg(&socket)
        .arg("list-sessions")
        .env_remove("TMUX")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn running_agent_ids(directory: &Path, metadata: &SandboxMetadata) -> Vec<String> {
    let output = build_sandbox_command(&metadata.tx_bin, directory, metadata)
        .args(["ls", "--json"])
        .stdin(Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(serde_json::Value::Array(rows)) = serde_json::from_slice(&output.stdout) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| row.get("id")?.as_str().map(str::to_owned))
        .collect()
}

fn command_ls(arguments: &[String]) -> Result<u8, Error> {
    let json = match arguments {
        [] => false,
        [flag] if flag == "--json" => true,
        _ => return Err(Error::usage("ls takes optional --json")),
    };
    let root = sandboxes_root();
    let mut sandboxes = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let directory = entry.path();
            let path = metadata_path(&directory);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(metadata) = serde_json::from_str::<SandboxMetadata>(&text) else {
                continue;
            };
            let running = server_running(&metadata.name);
            let agents = if running {
                running_agent_ids(&directory, &metadata).len()
            } else {
                0
            };
            sandboxes.push((directory, metadata, running, agents));
        }
    }
    sandboxes.sort_by(|left, right| left.1.name.cmp(&right.1.name));

    if json {
        let rows: Vec<serde_json::Value> = sandboxes
            .iter()
            .map(|(directory, metadata, running, agents)| {
                serde_json::json!({
                    "name": metadata.name,
                    "running": running,
                    "agents": agents,
                    "directory": directory,
                    "socket": run_dir_for(&metadata.name).join(SOCKET_FILE),
                    "tx_bin": metadata.tx_bin,
                    "source_repo": metadata.source_repo,
                    "overlaid_bins": metadata.overlaid_bins,
                    "no_remotes": metadata.no_remotes,
                    "engine_homes": metadata.engine_homes,
                    "fake_engine": metadata.fake_engine,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).expect("serialize sandbox list")
        );
        return Ok(0);
    }

    if sandboxes.is_empty() {
        println!("no sandboxes");
        return Ok(0);
    }
    for (directory, metadata, running, agents) in sandboxes {
        let status = if running {
            format!("running ({agents} agents)")
        } else {
            "stopped".to_owned()
        };
        let overlay = if metadata.overlaid_bins.is_empty() {
            "-".to_owned()
        } else {
            metadata.overlaid_bins.join(",")
        };
        println!(
            "{}\t{status}\toverlay:{overlay}\t{}",
            metadata.name,
            directory.display()
        );
    }
    Ok(0)
}

fn stop_remote_watchers(directory: &Path) {
    let remotes_cache = directory.join("cache/remotes");
    let Ok(entries) = std::fs::read_dir(&remotes_cache) else {
        return;
    };
    for entry in entries.flatten() {
        let pid_file = entry.path().join(".watch.pid");
        let Ok(text) = std::fs::read_to_string(&pid_file) else {
            continue;
        };
        if let Ok(pid) = text.trim().parse::<libc::pid_t>()
            && pid > 0
        {
            // SAFETY: sending SIGTERM to the sandbox's own recorded artifact watcher PID.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        let _ = std::fs::remove_file(&pid_file);
    }
}

fn stop_sandbox_instance(directory: &Path, metadata: &SandboxMetadata) -> Result<(), Error> {
    if server_running(&metadata.name) {
        for agent_id in running_agent_ids(directory, metadata) {
            let _ = build_sandbox_command(&metadata.tx_bin, directory, metadata)
                .args(["stop", &agent_id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    stop_remote_watchers(directory);
    let socket = run_dir_for(&metadata.name).join(SOCKET_FILE);
    if socket.exists() {
        let _ = Command::new("tmux")
            .arg("-S")
            .arg(&socket)
            .arg("kill-server")
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    Ok(())
}

fn command_stop(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("stop takes exactly one sandbox name"));
    };
    let directory = sandbox_dir(name);
    let metadata = load_metadata(name)?;
    stop_sandbox_instance(&directory, &metadata)?;
    println!("stopped sandbox {name}");
    Ok(0)
}

fn command_rm(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("rm takes exactly one sandbox name"));
    };
    let directory = sandbox_dir(name);
    let metadata = load_metadata(name)?;
    stop_sandbox_instance(&directory, &metadata)?;
    if directory.exists() {
        std::fs::remove_dir_all(&directory)
            .map_err(|error| Error::failed(format!("remove {}: {error}", directory.display())))?;
    }
    let run_dir = run_dir_for(name);
    if run_dir.exists() {
        let _ = std::fs::remove_dir_all(&run_dir);
    }
    println!("removed sandbox {name}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_validation_accepts_safe_names_and_rejects_escapes() {
        for good in ["test", "qa-42", "my.sandbox_1", "A"] {
            assert!(validate_name(good).is_ok(), "{good:?}");
        }
        for bad in ["", ".", "..", "../escape", "-leading", "a b", "a/b"] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
        let too_long = "a".repeat(MAX_NAME_LEN + 1);
        assert!(validate_name(&too_long).is_err());
    }

    #[test]
    fn socket_path_stays_well_below_macos_limit() {
        let max_name = "a".repeat(MAX_NAME_LEN);
        let socket = socket_path_for(&max_name).unwrap();
        assert!(
            socket.as_os_str().len() <= MAX_SOCKET_PATH_BYTES,
            "socket path too long: {} ({} bytes)",
            socket.display(),
            socket.as_os_str().len()
        );
    }
}
