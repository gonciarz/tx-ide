//! Isolated `tx-ide` sandbox instances backed by standard `TX_APPNAME` XDG directories.
//!
//! `tx sandbox create <name>` bootstraps the standard XDG directories for `TX_APPNAME=<name>`
//! (overlaying any worktree-built binaries over the installed plugins, writing a clean
//! `config.yaml` with zero remotes and isolated engine homes, and running `tx update` to generate
//! a sandbox-local `tmux.conf`). Once created, both humans and agents interact with it using plain
//! `TX_APPNAME=<name> tx ...` (or plain `tx ...` inside any session of `<name>`), without needing
//! to know it is a sandbox.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tx_core::config::{Directories, MAX_SOCKET_PATH_BYTES, SOCKET_FILE};
use tx_core::host::args::Global;
use tx_core::host::bundle::Stamp;
use tx_core::host::setup::{APPNAME_ENV, DEFAULT_APPNAME, directories as resolve_xdg_directories};
use tx_core::host::user_config;
use tx_core::plugin::{MANIFEST_FILE, Manifest, PLUGIN_API};
use tx_core::sdk::TX_BIN_ENV;

const METADATA_FILE: &str = "sandbox.json";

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

const FAKE_ENGINE_SCRIPT: &str =
    include_str!("../../../tx-core/tests/fixtures/engine-fake/bin/engine-fake");

pub const USAGE: &str = "\
usage: tx sandbox <subcommand> ...

Once created, use the sandbox like any normal tx instance with `TX_APPNAME=<name> tx ...`
(and plain `tx ...` inside any session of `<name>`).

subcommands:
  create <name> [options]          bootstrap an isolated TX_APPNAME=<name> instance
    --from-repo DIR                overlay plugins/binaries from this tx-ide checkout
    --target-dir DIR               Cargo target directory (default: $CARGO_TARGET_DIR or <repo>/target)
    --profile debug|release        build profile to overlay (default: newest of debug/release)
    --installed                    use the installed tx and plugins (ignore current worktree)
    --copy-config                  copy live config.yaml (with remotes: stripped)
    --fake-engine                  install zero-auth stand-in `fake` engine as default
    --engine-homes isolated|host   isolate engine config dirs via config.yaml env (default: isolated)
    --clone REPO                   locally clone REPO into <data>/repos/ with origin removed (repeatable)
  attach <name>                    attach terminal to <name>'s IDE (`TX_APPNAME=<name> tx ui attach`)
  exec <name> [--] <tx-args...>    run sandbox's tx binary with inherited TX_*/TMUX scrubbed
  clone <name> <repo>              locally clone <repo> into <name>'s repos/ with origin removed
  refresh <name>                   re-sync overlaid binaries/plugins and re-run tx update
  ls [--json]                      list sandboxes and their live status
  stop <name>                      stop all agents, watchers, and tmux server (keep files)
  rm <name>                        stop and delete all five XDG directories for <name>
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
    pub engine_homes: EngineHomes,
    pub fake_engine: bool,
    pub overlaid_bins: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct CreateOptions {
    pub from_repo: Option<PathBuf>,
    pub target_dir: Option<PathBuf>,
    pub profile: Option<String>,
    pub installed: bool,
    pub copy_config: bool,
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
        "attach" => command_attach(rest),
        "exec" => command_exec(rest),
        "clone" => command_clone(rest),
        "refresh" => command_refresh(rest),
        "ls" => command_ls(rest),
        "stop" => command_stop(rest),
        "rm" => command_rm(rest),
        other => Err(Error::usage(format!("unknown subcommand {other:?}"))),
    }
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || !name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.-".contains(character))
    {
        return Err(format!(
            "sandbox name {name:?} must match [A-Za-z0-9_.-]+ (valid TX_APPNAME)"
        ));
    }
    if name == DEFAULT_APPNAME {
        return Err(format!(
            "cannot use {DEFAULT_APPNAME:?} as a sandbox name (that is the live instance)"
        ));
    }
    Ok(())
}

/// Resolves the standard five XDG directories for `TX_APPNAME=<name>`, ignoring any inherited
/// `TX_*` variables from the calling shell.
fn directories_for(name: &str) -> Result<Directories, Error> {
    validate_name(name).map_err(Error::usage)?;
    let clean_env = |key: &str| -> Option<OsString> {
        if key.starts_with("TX_") {
            None
        } else {
            std::env::var_os(key).filter(|value| !value.is_empty())
        }
    };
    let directories = resolve_xdg_directories(&Global::default(), name, &clean_env)
        .map_err(|error| Error::failed(error.to_string()))?;
    let socket = directories.run.join(SOCKET_FILE);
    if socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        let excess = socket.as_os_str().len() - MAX_SOCKET_PATH_BYTES;
        return Err(Error::failed(format!(
            "tmux socket path {} is {} bytes (max {MAX_SOCKET_PATH_BYTES}); shorten the sandbox name by at least {excess} characters",
            socket.display(),
            socket.as_os_str().len()
        )));
    }
    Ok(directories)
}

fn state_base_dir() -> PathBuf {
    if let Some(state_home) = non_empty_env("XDG_STATE_HOME") {
        return absolute_path(PathBuf::from(state_home));
    }
    let home = non_empty_env("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    absolute_path(home).join(".local/state")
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

fn metadata_path(directories: &Directories) -> PathBuf {
    directories.state.join(METADATA_FILE)
}

fn load_sandbox(name: &str) -> Result<(Directories, SandboxMetadata), Error> {
    let directories = directories_for(name)?;
    let path = metadata_path(&directories);
    let text = std::fs::read_to_string(&path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Error::failed(format!(
                "sandbox {name:?} does not exist (create it with `tx sandbox create {name}`)"
            ))
        } else {
            Error::failed(format!("{}: {error}", path.display()))
        }
    })?;
    let metadata: SandboxMetadata = serde_json::from_str(&text)
        .map_err(|error| Error::failed(format!("{}: {error}", path.display())))?;
    Ok((directories, metadata))
}

fn save_metadata(directories: &Directories, metadata: &SandboxMetadata) -> Result<(), Error> {
    std::fs::create_dir_all(&directories.state)
        .map_err(|error| Error::failed(format!("{}: {error}", directories.state.display())))?;
    let path = metadata_path(directories);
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

fn caller_is_root_instance() -> bool {
    non_empty_env(APPNAME_ENV).is_none_or(|app| app == DEFAULT_APPNAME)
}

fn source_config_dir() -> PathBuf {
    if caller_is_root_instance()
        && let Some(dir) = non_empty_env("TX_CONFIG_DIR")
    {
        return absolute_path(PathBuf::from(dir));
    }
    if let Some(xdg) = non_empty_env("XDG_CONFIG_HOME") {
        return absolute_path(PathBuf::from(xdg)).join(DEFAULT_APPNAME);
    }
    let home = non_empty_env("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    absolute_path(home).join(".config").join(DEFAULT_APPNAME)
}

fn source_shipped_dir() -> Option<PathBuf> {
    let has_bundles = |directory: &Path| {
        std::fs::read_dir(directory).ok().is_some_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().join(MANIFEST_FILE).is_file())
        })
    };
    if caller_is_root_instance() {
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
        absolute_path(PathBuf::from(xdg)).join(DEFAULT_APPNAME)
    } else {
        let home = non_empty_env("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        absolute_path(home)
            .join(".local/share")
            .join(DEFAULT_APPNAME)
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
    installed_plugins: usize,
    skipped_plugins: Vec<String>,
}

fn sync_shipped(directories: &Directories, metadata: &SandboxMetadata) -> Result<SyncReport, Error> {
    let shipped_dir = directories.data.join("shipped");
    std::fs::create_dir_all(&shipped_dir)
        .map_err(|error| Error::failed(format!("{}: {error}", shipped_dir.display())))?;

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
            ensure_symlink(&manifest_file, &target_bundle.join(MANIFEST_FILE))?;
            for resource in &manifest.resources {
                let source_resource = source_bundle.join(resource);
                if source_resource.exists() {
                    ensure_symlink(&source_resource, &target_bundle.join(resource))?;
                }
            }
            for (bin_name, bin_source, is_overlaid) in resolved_bins {
                ensure_symlink(&bin_source, &target_bundle.join("bin").join(&bin_name))?;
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
            ensure_symlink(&manifest_file, &target_bundle.join(MANIFEST_FILE))?;
            for resource in &manifest.resources {
                let source_resource = source_bundle.join(resource);
                if source_resource.exists() {
                    ensure_symlink(&source_resource, &target_bundle.join(resource))?;
                }
            }
            for bin_name in manifest.bins() {
                let bin_source = source_bundle.join("bin").join(bin_name);
                if bin_source.is_file() {
                    ensure_symlink(&bin_source, &target_bundle.join("bin").join(bin_name))?;
                }
            }
            active_ids.insert(id);
        }
    }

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
            }
        }
    }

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
        installed_plugins: active_ids.len(),
        skipped_plugins,
    })
}

fn discover_engine_homes(
    directories: &Directories,
    policy: EngineHomes,
) -> Result<(BTreeMap<String, PathBuf>, Vec<String>), Error> {
    let mut env_map = BTreeMap::new();
    let mut unisolated = Vec::new();
    if policy == EngineHomes::Host {
        return Ok((env_map, unisolated));
    }

    for root in [
        directories.data.join("shipped"),
        directories.config.join("plugins"),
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
                let engine_dir = directories.state.join("engines").join(&engine.kind);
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

fn install_fake_engine(directories: &Directories) -> Result<(), Error> {
    let plugin_dir = directories.config.join("plugins/engine-fake");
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

/// Writes `<config>/config.yaml`: clean defaults (or copied live config with `remotes:` stripped
/// when `options.copy_config` is true), plus `env:` entries for isolated engine config dirs so
/// plain `TX_APPNAME=<name> tx ...` isolates engines automatically without any wrapper.
fn write_sandbox_config_yaml(
    directories: &Directories,
    options: &CreateOptions,
    engine_env: &BTreeMap<String, PathBuf>,
    has_default_definition: bool,
) -> Result<(), Error> {
    std::fs::create_dir_all(&directories.config)
        .map_err(|error| Error::failed(format!("{}: {error}", directories.config.display())))?;
    let target_path = directories.config.join(user_config::FILE_NAME);

    let live_config_path = source_config_dir().join(user_config::FILE_NAME);
    let mut document = if options.copy_config && live_config_path.is_file() {
        let text = std::fs::read_to_string(&live_config_path)
            .map_err(|error| Error::failed(format!("{}: {error}", live_config_path.display())))?;
        serde_norway::from_str::<serde_norway::Mapping>(&text).unwrap_or_default()
    } else {
        serde_norway::Mapping::new()
    };
    document.remove(serde_norway::Value::String("remotes".to_owned()));

    if !engine_env.is_empty() {
        let mut env_map = document
            .get(serde_norway::Value::String("env".to_owned()))
            .and_then(serde_norway::Value::as_mapping)
            .cloned()
            .unwrap_or_default();
        for (key, path) in engine_env {
            env_map.insert(
                serde_norway::Value::String(key.clone()),
                serde_norway::Value::String(path.to_string_lossy().into_owned()),
            );
        }
        document.insert(
            serde_norway::Value::String("env".to_owned()),
            serde_norway::Value::Mapping(env_map),
        );
    }

    if directories.data.join("shipped/assistant").is_dir() {
        let mut plugins = document
            .get(serde_norway::Value::String("plugins".to_owned()))
            .and_then(serde_norway::Value::as_mapping)
            .cloned()
            .unwrap_or_default();
        let mut assistant = plugins
            .get(serde_norway::Value::String("assistant".to_owned()))
            .and_then(serde_norway::Value::as_mapping)
            .cloned()
            .unwrap_or_default();
        assistant.insert(
            serde_norway::Value::String("enabled".to_owned()),
            serde_norway::Value::Bool(false),
        );
        plugins.insert(
            serde_norway::Value::String("assistant".to_owned()),
            serde_norway::Value::Mapping(assistant),
        );
        document.insert(
            serde_norway::Value::String("plugins".to_owned()),
            serde_norway::Value::Mapping(plugins),
        );
    }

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

    let mut content = String::from(
        "# Managed by `tx sandbox`. No remotes are copied by default; edit this file to add any.\n",
    );
    if !document.is_empty() {
        let yaml = serde_norway::to_string(&document)
            .map_err(|error| Error::failed(format!("serialize config.yaml: {error}")))?;
        content.push_str(&yaml);
    }
    std::fs::write(&target_path, &content)
        .map_err(|error| Error::failed(format!("{}: {error}", target_path.display())))?;
    user_config::load(&target_path)
        .map_err(|error| Error::failed(format!("generated config is invalid: {error}")))?;
    Ok(())
}

fn write_sandbox_tmux_conf(directories: &Directories, name: &str) -> Result<(), Error> {
    let path = directories.config.join("tmux.conf");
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

fn init_scratch_repo(directories: &Directories) -> Result<PathBuf, Error> {
    let repo = directories.data.join("repos/scratch");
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

fn clone_repo_into_sandbox(directories: &Directories, source: &Path) -> Result<PathBuf, Error> {
    let source = absolute_path(source.to_path_buf());
    let base_name = source
        .file_name()
        .ok_or_else(|| Error::failed(format!("cannot name clone for {}", source.display())))?
        .to_string_lossy()
        .into_owned();
    let repos_dir = directories.data.join("repos");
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

/// Starts `program` against the standard XDG directories of `TX_APPNAME=<name>`, dropping `TMUX`,
/// `TMUX_PANE`, and every inherited `TX_*` variable first.
fn build_sandbox_command(program: &Path, name: &str) -> Command {
    let mut command = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if key == "TMUX" || key == "TMUX_PANE" || key.to_string_lossy().starts_with("TX_") {
            command.env_remove(&key);
        }
    }
    command.env(APPNAME_ENV, name);
    command
}

fn run_sandbox_update(metadata: &SandboxMetadata) -> Result<(), Error> {
    let output = build_sandbox_command(&metadata.tx_bin, &metadata.name)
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

fn dir_is_non_empty(path: &Path) -> bool {
    std::fs::read_dir(path)
        .ok()
        .is_some_and(|mut entries| entries.next().is_some())
}

fn create_sandbox(name: &str, options: &CreateOptions) -> Result<(Directories, SandboxMetadata), Error> {
    let directories = directories_for(name)?;
    if metadata_path(&directories).exists() {
        return Err(Error::failed(format!(
            "sandbox {name:?} already exists (use `tx sandbox rm {name}` first or `tx sandbox refresh {name}`)"
        )));
    }
    if dir_is_non_empty(&directories.data) || dir_is_non_empty(&directories.config) {
        return Err(Error::failed(format!(
            "non-sandbox instance already exists for TX_APPNAME={name} ({} / {}); choose another name",
            directories.config.display(),
            directories.data.display()
        )));
    }
    for dir in [
        &directories.config,
        &directories.data,
        &directories.state,
        &directories.cache,
    ] {
        std::fs::create_dir_all(dir)
            .map_err(|error| Error::failed(format!("{}: {error}", dir.display())))?;
    }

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
        engine_homes: options.engine_homes,
        fake_engine: options.fake_engine,
        overlaid_bins: Vec::new(),
    };

    if options.fake_engine {
        install_fake_engine(&directories)?;
    }

    let report = sync_shipped(&directories, &metadata)?;
    metadata.tx_bin = report.tx_bin;
    metadata.overlaid_bins = report.overlaid_bins;

    let (engine_env, unisolated_engines) = discover_engine_homes(&directories, options.engine_homes)?;

    write_sandbox_tmux_conf(&directories, name)?;
    write_sandbox_config_yaml(&directories, options, &engine_env, true)?;
    run_sandbox_update(&metadata)?;

    if options.fake_engine {
        let has_developer = directories
            .data
            .join("harness/agents/developer.md")
            .is_file();
        if !has_developer {
            write_sandbox_config_yaml(&directories, options, &engine_env, false)?;
        }
    }

    let scratch = init_scratch_repo(&directories)?;
    let mut cloned = Vec::new();
    for repo in &options.clones {
        cloned.push(clone_repo_into_sandbox(&directories, repo)?);
    }

    save_metadata(&directories, &metadata)?;

    let overlay_summary = if metadata.overlaid_bins.is_empty() {
        if metadata.source_repo.is_some() {
            "worktree manifests/resources (installed binaries)".to_owned()
        } else {
            "installed tx".to_owned()
        }
    } else {
        format!("overlaid [{}]", metadata.overlaid_bins.join(", "))
    };
    let tx_cmd = if metadata.overlaid_bins.iter().any(|bin| bin == "tx") {
        metadata.tx_bin.display().to_string()
    } else {
        "tx".to_owned()
    };
    eprintln!(
        "sandbox {name}: ready ({overlay_summary}; {} plugins; remotes: none)",
        report.installed_plugins
    );
    eprintln!("  use:     TX_APPNAME={name} {tx_cmd} ...");
    eprintln!("  attach:  TX_APPNAME={name} {tx_cmd} ui attach");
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

    Ok((directories, metadata))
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
    let (directories, _) = create_sandbox(&name, &options)?;
    println!("{}", directories.data.display());
    Ok(0)
}

fn command_attach(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("attach takes exactly one sandbox name"));
    };
    let (_, metadata) = load_sandbox(name)?;
    let error = build_sandbox_command(&metadata.tx_bin, &metadata.name)
        .args(["ui", "attach"])
        .exec();
    Err(Error::failed(format!(
        "cannot exec {} ui attach: {error}",
        metadata.tx_bin.display()
    )))
}

fn command_exec(arguments: &[String]) -> Result<u8, Error> {
    let Some((name, rest)) = arguments.split_first() else {
        return Err(Error::usage("exec needs a sandbox name and tx arguments"));
    };
    let rest = if rest.first().map(String::as_str) == Some("--") {
        &rest[1..]
    } else {
        rest
    };
    if rest.is_empty() {
        return Err(Error::usage("exec needs a tx verb and arguments"));
    }
    let (_, metadata) = load_sandbox(name)?;
    let error = build_sandbox_command(&metadata.tx_bin, &metadata.name)
        .args(rest)
        .exec();
    Err(Error::failed(format!(
        "cannot exec {}: {error}",
        metadata.tx_bin.display()
    )))
}

fn command_clone(arguments: &[String]) -> Result<u8, Error> {
    let [name, repo] = arguments else {
        return Err(Error::usage("clone takes <name> <repo>"));
    };
    let (directories, _) = load_sandbox(name)?;
    let cloned = clone_repo_into_sandbox(&directories, Path::new(repo))?;
    println!("{}", cloned.display());
    Ok(0)
}

fn command_refresh(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("refresh takes exactly one sandbox name"));
    };
    let (directories, mut metadata) = load_sandbox(name)?;
    let report = sync_shipped(&directories, &metadata)?;
    metadata.tx_bin = report.tx_bin;
    metadata.overlaid_bins = report.overlaid_bins;
    run_sandbox_update(&metadata)?;
    save_metadata(&directories, &metadata)?;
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

fn server_running(directories: &Directories) -> bool {
    let socket = directories.run.join(SOCKET_FILE);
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

fn running_agent_ids(metadata: &SandboxMetadata) -> Vec<String> {
    let output = build_sandbox_command(&metadata.tx_bin, &metadata.name)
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
    let state_base = state_base_dir();
    let mut sandboxes = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&state_base) {
        for entry in entries.flatten() {
            let path = entry.path().join(METADATA_FILE);
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let Ok(metadata) = serde_json::from_str::<SandboxMetadata>(&text) else {
                continue;
            };
            let Ok(directories) = directories_for(&metadata.name) else {
                continue;
            };
            let running = server_running(&directories);
            let agents = if running {
                running_agent_ids(&metadata).len()
            } else {
                0
            };
            sandboxes.push((directories, metadata, running, agents));
        }
    }
    sandboxes.sort_by(|left, right| left.1.name.cmp(&right.1.name));

    if json {
        let rows: Vec<serde_json::Value> = sandboxes
            .iter()
            .map(|(directories, metadata, running, agents)| {
                serde_json::json!({
                    "name": metadata.name,
                    "appname": metadata.name,
                    "running": running,
                    "agents": agents,
                    "config_dir": directories.config,
                    "data_dir": directories.data,
                    "state_dir": directories.state,
                    "cache_dir": directories.cache,
                    "socket": directories.run.join(SOCKET_FILE),
                    "tx_bin": metadata.tx_bin,
                    "source_repo": metadata.source_repo,
                    "overlaid_bins": metadata.overlaid_bins,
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
    for (directories, metadata, running, agents) in sandboxes {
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
            directories.data.display()
        );
    }
    Ok(0)
}

fn stop_remote_watchers(directories: &Directories) {
    let remotes_cache = directories.cache.join("remotes");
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

fn stop_sandbox_instance(directories: &Directories, metadata: &SandboxMetadata) -> Result<(), Error> {
    if server_running(directories) {
        for agent_id in running_agent_ids(metadata) {
            let _ = build_sandbox_command(&metadata.tx_bin, &metadata.name)
                .args(["stop", &agent_id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    stop_remote_watchers(directories);
    let socket = directories.run.join(SOCKET_FILE);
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
    let (directories, metadata) = load_sandbox(name)?;
    stop_sandbox_instance(&directories, &metadata)?;
    println!("stopped sandbox {name}");
    Ok(0)
}

fn command_rm(arguments: &[String]) -> Result<u8, Error> {
    let [name] = arguments else {
        return Err(Error::usage("rm takes exactly one sandbox name"));
    };
    let (directories, metadata) = load_sandbox(name)?;
    stop_sandbox_instance(&directories, &metadata)?;
    for dir in [
        &directories.config,
        &directories.data,
        &directories.state,
        &directories.cache,
        &directories.run,
    ] {
        if dir.exists() {
            std::fs::remove_dir_all(dir)
                .map_err(|error| Error::failed(format!("remove {}: {error}", dir.display())))?;
        }
    }
    println!("removed sandbox {name}");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_validation_accepts_tx_appnames_and_rejects_live_or_escapes() {
        for good in ["test", "qa-42", "my.sandbox_1", "A"] {
            assert!(validate_name(good).is_ok(), "{good:?}");
        }
        for bad in ["", ".", "..", "../escape", "a b", "a/b", DEFAULT_APPNAME] {
            assert!(validate_name(bad).is_err(), "{bad:?}");
        }
    }
}
