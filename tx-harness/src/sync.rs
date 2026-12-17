//! Importing and syncing definitions from upstream harness roots into one singular harness tree,
//! tracked by `harness.yaml` and `.tx-harness-lock.json`, plus server-key merging for `mcp.json`.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    AGENT_SUFFIX, AGENTS_DIR, HarnessError, LOCAL_SUFFIX, MCP_FILE, McpServer, ROLE_DROPIN_SUFFIX,
    ROLE_SUFFIX, ROLES_DIR, SKILL_FILE, SKILLS_DIR, parse_mcp_str,
};

pub const HARNESS_MANIFEST: &str = "harness.yaml";
pub const LOCK_FILE: &str = ".tx-harness-lock.json";
const LOCK_VERSION: u32 = 1;

/// `harness.yaml`: upstream harness roots pulled into this harness by `tx-harness sync`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessManifest {
    #[serde(default)]
    pub imports: Vec<ImportSpec>,
}

/// One upstream source in `harness.yaml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportSpec {
    pub from: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only: Option<ImportFilter>,
}

/// Optional item filter for an import: when present, only the listed names are imported.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportFilter {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp: Vec<String>,
}

impl ImportFilter {
    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
            && self.roles.is_empty()
            && self.skills.is_empty()
            && self.mcp.is_empty()
    }
}

/// `.tx-harness-lock.json`: hash provenance of every file and MCP server key managed by sync.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessLock {
    pub version: u32,
    #[serde(default)]
    pub files: BTreeMap<String, LockedFile>,
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, LockedMcpServer>,
}

impl Default for HarnessLock {
    fn default() -> Self {
        Self {
            version: LOCK_VERSION,
            files: BTreeMap::new(),
            mcp_servers: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedFile {
    pub source: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedMcpServer {
    pub source: String,
    pub sha256: String,
}

/// Options controlling `sync` and `import`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncOptions {
    pub dry_run: bool,
    pub force: bool,
}

/// A file or MCP server key that could not be updated or removed without `--force`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncConflict {
    pub target: String,
    pub reason: String,
}

/// What a sync or import did (or would do on `--dry-run`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged: Vec<String>,
    pub conflicts: Vec<SyncConflict>,
}

impl SyncReport {
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct McpFileOutput<'a> {
    mcp_servers: &'a BTreeMap<String, McpServer>,
}

/// Merges multiple `mcp.json` byte slices server-key by server-key (later wins) and formats the
/// result as pretty JSON with a trailing newline.
pub fn merge_mcp_json<'a>(
    sources: impl IntoIterator<Item = (&'a Path, &'a [u8])>,
) -> Result<Vec<u8>, HarnessError> {
    let mut merged: BTreeMap<String, McpServer> = BTreeMap::new();
    for (path, bytes) in sources {
        let text = std::str::from_utf8(bytes)
            .map_err(|error| HarnessError::new(path, None, error.to_string()))?;
        let definitions = parse_mcp_str(path, text)?;
        for (name, server) in definitions.servers {
            merged.insert(name, server);
        }
    }
    format_mcp_json(&merged)
}

fn format_mcp_json(servers: &BTreeMap<String, McpServer>) -> Result<Vec<u8>, HarnessError> {
    let output = McpFileOutput {
        mcp_servers: servers,
    };
    let mut text = serde_json::to_string_pretty(&output)
        .map_err(|error| HarnessError::new(Path::new(MCP_FILE), None, error.to_string()))?;
    text.push('\n');
    Ok(text.into_bytes())
}

/// Reads `<root>/harness.yaml`.
pub fn read_manifest(root: &Path) -> Result<HarnessManifest, HarnessError> {
    let path = root.join(HARNESS_MANIFEST);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| HarnessError::new(&path, None, error.to_string()))?;
    if text
        .lines()
        .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
    {
        return Ok(HarnessManifest::default());
    }
    serde_norway::from_str(&text).map_err(|error| {
        let line = error.location().map(|location| location.line());
        HarnessError::new(&path, line, crate::strip_location(&error.to_string()))
    })
}

/// Writes `<root>/harness.yaml`.
pub fn write_manifest(root: &Path, manifest: &HarnessManifest) -> Result<(), HarnessError> {
    let path = root.join(HARNESS_MANIFEST);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| HarnessError::new(parent, None, error.to_string()))?;
    }
    let text = serde_norway::to_string(manifest)
        .map_err(|error| HarnessError::new(&path, None, error.to_string()))?;
    std::fs::write(&path, text)
        .map_err(|error| HarnessError::new(&path, None, error.to_string()))?;
    Ok(())
}

/// Reads `<root>/.tx-harness-lock.json`; absent lockfile returns an empty default.
pub fn read_lock(root: &Path) -> Result<HarnessLock, HarnessError> {
    let path = root.join(LOCK_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HarnessLock::default()),
        Err(error) => return Err(HarnessError::new(&path, None, error.to_string())),
    };
    serde_json::from_str(&text).map_err(|error| {
        HarnessError::new(
            &path,
            Some(error.line()),
            crate::strip_location(&error.to_string()),
        )
    })
}

fn write_lock(root: &Path, lock: &HarnessLock) -> Result<(), HarnessError> {
    let path = root.join(LOCK_FILE);
    let mut text = serde_json::to_string_pretty(lock)
        .map_err(|error| HarnessError::new(&path, None, error.to_string()))?;
    text.push('\n');
    std::fs::write(&path, text)
        .map_err(|error| HarnessError::new(&path, None, error.to_string()))?;
    Ok(())
}

/// Reads `<target>/harness.yaml` and syncs every declared import into `target`.
pub fn sync(target: &Path, options: SyncOptions) -> Result<SyncReport, HarnessError> {
    let manifest = read_manifest(target)?;
    sync_imports(target, &manifest.imports, true, options)
}

/// Imports `sources` into `target`. Unless `once` is true, records them in `<target>/harness.yaml`
/// (replacing an existing entry with the same `from` path) and performs a full sync; when `once`
/// is true, imports only `sources` additively without modifying `harness.yaml` or retiring
/// previously synced files from other sources.
pub fn import(
    target: &Path,
    sources: &[ImportSpec],
    once: bool,
    options: SyncOptions,
) -> Result<SyncReport, HarnessError> {
    if once {
        return sync_imports(target, sources, false, options);
    }
    let manifest_path = target.join(HARNESS_MANIFEST);
    let mut manifest = if manifest_path.is_file() {
        read_manifest(target)?
    } else {
        HarnessManifest::default()
    };
    for spec in sources {
        if let Some(existing) = manifest
            .imports
            .iter_mut()
            .find(|entry| entry.from == spec.from)
        {
            existing.only = spec.only.clone();
        } else {
            manifest.imports.push(spec.clone());
        }
    }
    let report = sync_imports(target, &manifest.imports, true, options)?;
    if report.is_clean() && !options.dry_run {
        write_manifest(target, &manifest)?;
    }
    Ok(report)
}

struct DesiredFile {
    bytes: Vec<u8>,
    executable: bool,
    source: String,
    sha256: String,
}

struct DesiredServer {
    server: McpServer,
    source: String,
    sha256: String,
}

#[derive(Default)]
struct DesiredState {
    files: BTreeMap<String, DesiredFile>,
    mcp_servers: BTreeMap<String, DesiredServer>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn server_hash(server: &McpServer) -> Result<String, HarnessError> {
    let bytes = serde_json::to_vec(server)
        .map_err(|error| HarnessError::new(Path::new(MCP_FILE), None, error.to_string()))?;
    Ok(sha256_hex(&bytes))
}

fn resolve_source(target: &Path, from: &Path) -> PathBuf {
    if from.is_absolute() {
        from.to_owned()
    } else {
        target.join(from)
    }
}

fn collect_desired(target: &Path, imports: &[ImportSpec]) -> Result<DesiredState, HarnessError> {
    let mut state = DesiredState::default();
    for spec in imports {
        let source_root = resolve_source(target, &spec.from);
        if !source_root.is_dir() {
            return Err(HarnessError::new(
                &source_root,
                None,
                "import source does not exist or is not a directory",
            ));
        }
        let source_label = spec.from.display().to_string();
        collect_one_source(&source_root, &source_label, spec.only.as_ref(), &mut state)?;
    }
    Ok(state)
}

fn collect_one_source(
    source_root: &Path,
    source_label: &str,
    only: Option<&ImportFilter>,
    state: &mut DesiredState,
) -> Result<(), HarnessError> {
    let want_agent = |name: &str| match only {
        None => true,
        Some(filter) => filter.agents.iter().any(|wanted| wanted == name),
    };
    let want_role = |name: &str| match only {
        None => true,
        Some(filter) => filter.roles.iter().any(|wanted| wanted == name),
    };
    let want_skill = |name: &str| match only {
        None => true,
        Some(filter) => filter.skills.iter().any(|wanted| wanted == name),
    };
    let want_mcp = |name: &str| match only {
        None => true,
        Some(filter) => filter.mcp.iter().any(|wanted| wanted == name),
    };

    let mut found_agents = Vec::new();
    let mut found_roles = Vec::new();
    let mut found_skills = Vec::new();
    let mut found_mcp = Vec::new();

    // Agents: agents/<name>.md
    for path in crate::entries(&source_root.join(AGENTS_DIR))? {
        if !path.is_file() {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(stem) = file_name.strip_suffix(AGENT_SUFFIX) else {
            continue;
        };
        if !want_agent(stem) {
            continue;
        }
        found_agents.push(stem.to_owned());
        insert_file(
            &format!("{AGENTS_DIR}/{file_name}"),
            &path,
            source_label,
            state,
        )?;
    }

    // Roles: roles/<name>.md (excluding *.local.md) and roles/<name>.d/*.md
    for path in crate::entries(&source_root.join(ROLES_DIR))? {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if path.is_file() {
            if file_name.ends_with(LOCAL_SUFFIX) {
                continue;
            }
            let Some(stem) = file_name.strip_suffix(ROLE_SUFFIX) else {
                continue;
            };
            if !want_role(stem) {
                continue;
            }
            found_roles.push(stem.to_owned());
            insert_file(
                &format!("{ROLES_DIR}/{file_name}"),
                &path,
                source_label,
                state,
            )?;
        } else if path.is_dir()
            && let Some(stem) = file_name.strip_suffix(ROLE_DROPIN_SUFFIX)
        {
            if !want_role(stem) {
                continue;
            }
            let mut any_fragment = false;
            for fragment in crate::entries(&path)? {
                if !fragment.is_file() {
                    continue;
                }
                let Some(fragment_name) = fragment.file_name().and_then(|name| name.to_str())
                else {
                    continue;
                };
                if !fragment_name.ends_with(ROLE_SUFFIX) {
                    continue;
                }
                any_fragment = true;
                insert_file(
                    &format!("{ROLES_DIR}/{file_name}/{fragment_name}"),
                    &fragment,
                    source_label,
                    state,
                )?;
            }
            if any_fragment {
                found_roles.push(stem.to_owned());
            }
        }
    }

    // Skills: skills/<name>/** (directories containing SKILL.md)
    for directory in crate::entries(&source_root.join(SKILLS_DIR))? {
        if !directory.join(SKILL_FILE).is_file() {
            continue;
        }
        let Some(skill_name) = directory.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !want_skill(skill_name) {
            continue;
        }
        found_skills.push(skill_name.to_owned());
        collect_skill_tree(
            &directory,
            &format!("{SKILLS_DIR}/{skill_name}"),
            source_label,
            state,
        )?;
    }

    // MCP servers: mcp.json
    let mcp_path = source_root.join(MCP_FILE);
    if mcp_path.is_file() {
        let definitions = crate::read_mcp(&mcp_path)?;
        for (name, server) in definitions.servers {
            if !want_mcp(&name) {
                continue;
            }
            found_mcp.push(name.clone());
            let sha256 = server_hash(&server)?;
            state.mcp_servers.insert(
                name,
                DesiredServer {
                    server,
                    source: source_label.to_owned(),
                    sha256,
                },
            );
        }
    }

    // Validate explicit `only` selections so typos fail loudly.
    if let Some(filter) = only {
        if let Some(missing) = filter
            .agents
            .iter()
            .find(|name| !found_agents.contains(name))
        {
            return Err(HarnessError::new(
                &source_root.join(AGENTS_DIR),
                None,
                format!("import filter names unknown agent {missing:?}"),
            ));
        }
        if let Some(missing) = filter.roles.iter().find(|name| !found_roles.contains(name)) {
            return Err(HarnessError::new(
                &source_root.join(ROLES_DIR),
                None,
                format!("import filter names unknown role {missing:?}"),
            ));
        }
        if let Some(missing) = filter
            .skills
            .iter()
            .find(|name| !found_skills.contains(name))
        {
            return Err(HarnessError::new(
                &source_root.join(SKILLS_DIR),
                None,
                format!("import filter names unknown skill {missing:?}"),
            ));
        }
        if let Some(missing) = filter.mcp.iter().find(|name| !found_mcp.contains(name)) {
            return Err(HarnessError::new(
                &mcp_path,
                None,
                format!("import filter names unknown MCP server {missing:?}"),
            ));
        }
    }

    Ok(())
}

fn collect_skill_tree(
    directory: &Path,
    prefix: &str,
    source_label: &str,
    state: &mut DesiredState,
) -> Result<(), HarnessError> {
    for path in crate::entries(directory)? {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let relative = format!("{prefix}/{name}");
        if path.is_dir() {
            collect_skill_tree(&path, &relative, source_label, state)?;
        } else if path.is_file() {
            insert_file(&relative, &path, source_label, state)?;
        }
    }
    Ok(())
}

fn insert_file(
    relative: &str,
    source_path: &Path,
    source_label: &str,
    state: &mut DesiredState,
) -> Result<(), HarnessError> {
    let bytes = std::fs::read(source_path)
        .map_err(|error| HarnessError::new(source_path, None, error.to_string()))?;
    let metadata = std::fs::metadata(source_path)
        .map_err(|error| HarnessError::new(source_path, None, error.to_string()))?;
    let executable = metadata.permissions().mode() & 0o111 != 0;
    let sha256 = sha256_hex(&bytes);
    state.files.insert(
        relative.to_owned(),
        DesiredFile {
            bytes,
            executable,
            source: source_label.to_owned(),
            sha256,
        },
    );
    Ok(())
}

fn sync_imports(
    target: &Path,
    imports: &[ImportSpec],
    retire_unlisted: bool,
    options: SyncOptions,
) -> Result<SyncReport, HarnessError> {
    let desired = collect_desired(target, imports)?;
    let old_lock = read_lock(target)?;
    let mut new_lock = if retire_unlisted {
        HarnessLock::default()
    } else {
        old_lock.clone()
    };

    let mut report = SyncReport::default();
    let mut file_writes: Vec<(String, Vec<u8>, bool)> = Vec::new();
    let mut file_removals: Vec<String> = Vec::new();

    // 1. Plan file additions and updates.
    for (relative, wanted) in &desired.files {
        let destination = target.join(relative);
        match std::fs::read(&destination) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                report.added.push(relative.clone());
                file_writes.push((relative.clone(), wanted.bytes.clone(), wanted.executable));
                new_lock.files.insert(
                    relative.clone(),
                    LockedFile {
                        source: wanted.source.clone(),
                        sha256: wanted.sha256.clone(),
                    },
                );
            }
            Err(error) => {
                return Err(HarnessError::new(&destination, None, error.to_string()));
            }
            Ok(existing_bytes) => {
                let disk_hash = sha256_hex(&existing_bytes);
                if disk_hash == wanted.sha256 {
                    report.unchanged.push(relative.clone());
                    new_lock.files.insert(
                        relative.clone(),
                        LockedFile {
                            source: wanted.source.clone(),
                            sha256: wanted.sha256.clone(),
                        },
                    );
                } else {
                    let unmodified_import = old_lock
                        .files
                        .get(relative)
                        .is_some_and(|locked| locked.sha256 == disk_hash);
                    if unmodified_import || options.force {
                        report.updated.push(relative.clone());
                        file_writes.push((
                            relative.clone(),
                            wanted.bytes.clone(),
                            wanted.executable,
                        ));
                        new_lock.files.insert(
                            relative.clone(),
                            LockedFile {
                                source: wanted.source.clone(),
                                sha256: wanted.sha256.clone(),
                            },
                        );
                    } else {
                        let reason = if old_lock.files.contains_key(relative) {
                            "locally modified imported file (pass --force to overwrite)".to_owned()
                        } else {
                            "local file collides with import (pass --force to overwrite)".to_owned()
                        };
                        report.conflicts.push(SyncConflict {
                            target: relative.clone(),
                            reason,
                        });
                    }
                }
            }
        }
    }

    // 2. Plan retired file removals (only during full sync).
    if retire_unlisted {
        for (relative, locked) in &old_lock.files {
            if desired.files.contains_key(relative) {
                continue;
            }
            let destination = target.join(relative);
            match std::fs::read(&destination) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(HarnessError::new(&destination, None, error.to_string()));
                }
                Ok(existing_bytes) => {
                    let disk_hash = sha256_hex(&existing_bytes);
                    if disk_hash == locked.sha256 || options.force {
                        report.removed.push(relative.clone());
                        file_removals.push(relative.clone());
                    } else {
                        report.conflicts.push(SyncConflict {
                            target: relative.clone(),
                            reason: "retired imported file was locally modified (pass --force to remove)".to_owned(),
                        });
                    }
                }
            }
        }
    }

    // 3. Plan mcp.json server-key merge.
    let mcp_path = target.join(MCP_FILE);
    let mcp_existed = mcp_path.is_file();
    let mut merged_servers = if mcp_existed {
        crate::read_mcp(&mcp_path)?.servers
    } else {
        BTreeMap::new()
    };
    let mut mcp_changed = false;

    for (name, wanted) in &desired.mcp_servers {
        let label = format!("{MCP_FILE}#{name}");
        match merged_servers.get(name) {
            None => {
                report.added.push(label);
                merged_servers.insert(name.clone(), wanted.server.clone());
                mcp_changed = true;
                new_lock.mcp_servers.insert(
                    name.clone(),
                    LockedMcpServer {
                        source: wanted.source.clone(),
                        sha256: wanted.sha256.clone(),
                    },
                );
            }
            Some(existing) => {
                let existing_hash = server_hash(existing)?;
                if existing_hash == wanted.sha256 {
                    report.unchanged.push(label);
                    new_lock.mcp_servers.insert(
                        name.clone(),
                        LockedMcpServer {
                            source: wanted.source.clone(),
                            sha256: wanted.sha256.clone(),
                        },
                    );
                } else {
                    let unmodified_import = old_lock
                        .mcp_servers
                        .get(name)
                        .is_some_and(|locked| locked.sha256 == existing_hash);
                    if unmodified_import || options.force {
                        report.updated.push(label);
                        merged_servers.insert(name.clone(), wanted.server.clone());
                        mcp_changed = true;
                        new_lock.mcp_servers.insert(
                            name.clone(),
                            LockedMcpServer {
                                source: wanted.source.clone(),
                                sha256: wanted.sha256.clone(),
                            },
                        );
                    } else {
                        let reason = if old_lock.mcp_servers.contains_key(name) {
                            "locally modified imported MCP server (pass --force to overwrite)"
                                .to_owned()
                        } else {
                            "local MCP server collides with import (pass --force to overwrite)"
                                .to_owned()
                        };
                        report.conflicts.push(SyncConflict {
                            target: label,
                            reason,
                        });
                    }
                }
            }
        }
    }

    if retire_unlisted {
        for (name, locked) in &old_lock.mcp_servers {
            if desired.mcp_servers.contains_key(name) {
                continue;
            }
            let label = format!("{MCP_FILE}#{name}");
            if let Some(existing) = merged_servers.get(name) {
                let existing_hash = server_hash(existing)?;
                if existing_hash == locked.sha256 || options.force {
                    report.removed.push(label);
                    merged_servers.remove(name);
                    mcp_changed = true;
                } else {
                    report.conflicts.push(SyncConflict {
                        target: label,
                        reason:
                            "retired imported MCP server was locally modified (pass --force to remove)"
                                .to_owned(),
                    });
                }
            }
        }
    }

    // 4. Stop without touching disk if there are conflicts or on dry-run.
    if !report.is_clean() || options.dry_run {
        return Ok(report);
    }

    // 5. Apply writes, removals, mcp.json, and lockfile.
    std::fs::create_dir_all(target)
        .map_err(|error| HarnessError::new(target, None, error.to_string()))?;
    for (relative, bytes, executable) in file_writes {
        let destination = target.join(&relative);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| HarnessError::new(parent, None, error.to_string()))?;
        }
        std::fs::write(&destination, &bytes)
            .map_err(|error| HarnessError::new(&destination, None, error.to_string()))?;
        let mode = if executable { 0o755 } else { 0o644 };
        std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(mode))
            .map_err(|error| HarnessError::new(&destination, None, error.to_string()))?;
    }
    for relative in file_removals {
        let destination = target.join(&relative);
        if destination.is_file() {
            std::fs::remove_file(&destination)
                .map_err(|error| HarnessError::new(&destination, None, error.to_string()))?;
            prune_empty_parents(destination.parent(), target);
        }
    }
    if mcp_changed {
        if merged_servers.is_empty() && mcp_existed {
            std::fs::remove_file(&mcp_path)
                .map_err(|error| HarnessError::new(&mcp_path, None, error.to_string()))?;
        } else if !merged_servers.is_empty() {
            let bytes = format_mcp_json(&merged_servers)?;
            std::fs::write(&mcp_path, bytes)
                .map_err(|error| HarnessError::new(&mcp_path, None, error.to_string()))?;
        }
    }
    write_lock(target, &new_lock)?;

    Ok(report)
}

fn prune_empty_parents(mut current: Option<&Path>, stop_at: &Path) {
    while let Some(directory) = current {
        if directory == stop_at {
            break;
        }
        match std::fs::read_dir(directory) {
            Ok(mut entries) => {
                if entries.next().is_some() || std::fs::remove_dir(directory).is_err() {
                    break;
                }
                current = directory.parent();
            }
            Err(_) => break,
        }
    }
}
