//! Shared read-only remote-agent cache and verb-dispatch helpers for UI plugins.
//!
//! Keeps plugins decoupled from `plugins/remote` (plugin rule D3): zero SSH code and zero Cargo
//! dependency on `tx-remote`. The `remote` plugin writes `<cache>/remotes/<host>.json` via
//! `tx _remote-sync`; UI plugins (`picker`, `home`, `graph`, `attention`, `kill`) read those
//! cached snapshots locally in sub-millisecond time and dispatch actions back through `tx remote`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tx_core::{Agent, AgentId, TxCore, validate_remote_name};

use crate::background;
use crate::tmux::Ui;
use crate::views::{self, REMOTE_AGENT_ID_OPTION, REMOTE_AGENT_OPTION, REMOTE_HOST_OPTION};

pub const REMOTE_VERB: &str = "remote";
pub const REMOTE_PROXY_VERB: &str = "_remote-proxy";
pub const REMOTE_SYNC_VERB: &str = "_remote-sync";
pub const REMOTE_ARTIFACT_FETCH_VERB: &str = "_remote-artifact-fetch";
pub const REMOTE_ARTIFACT_OPEN_VERB: &str = "_remote-artifact-open";
pub const REMOTE_ARTIFACT_WATCH_VERB: &str = "_remote-artifact-watch";
pub const REMOTE_ARTIFACT_BOUND_PREFIX: &str = "remote-artifact:";
const REMOTES_CACHE_DIR: &str = "remotes";
const REFRESH_STAMP_FILE: &str = ".refresh";
const ARTIFACTS_STATE_FILE: &str = "artifacts-state.json";
const ARTIFACTS_REFRESH_STAMP_FILE: &str = ".artifacts-refresh";
const ARTIFACTS_SYNC_LOCK_FILE: &str = ".artifacts-sync.lock";
const WATCH_LOCK_FILE: &str = ".watch.lock";
const WATCH_PID_FILE: &str = ".watch.pid";
const WATCH_CONNECTED_FILE: &str = ".watch.connected";
const UNAVAILABLE_FILE: &str = ".unavailable";
const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(5);
const ARTIFACTS_REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(2);
/// How long the background leaves a host alone where tx can't run. Short enough for a host to be back
/// within a minute after tx was installed there.
const UNAVAILABLE_RETRY_INTERVAL: Duration = Duration::from_secs(45);
const ARTIFACTS_MENU_CACHE_TTL: Duration = Duration::from_secs(10);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One cached remote agent mirrored from a remote host's `tx` store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CachedRemoteAgent {
    pub host: String,
    /// User-facing qualified address `<host>:<agent>`.
    pub target: String,
    /// Distinct tag marking the agent as remote (e.g. `remote:studio`).
    pub remote_tag: String,
    pub agent: Agent,
}

impl CachedRemoteAgent {
    /// Converts this cached entry into a display [`Agent`] suitable for local UI surfaces:
    /// - `name` becomes `<host>:<agent>` (internal routing target)
    /// - `tags` remain the agent's own remote tags (host is kept separate from tags)
    /// - `id` and `parent_id` are host-scoped so they never collide with local UUIDs while
    ///   preserving remote lineage edges.
    pub fn to_display_agent(&self) -> Agent {
        let mut agent = self.agent.clone();
        agent.id = scoped_agent_id(&self.host, &self.agent.id);
        agent.parent_id = self
            .agent
            .parent_id
            .as_ref()
            .map(|parent| scoped_agent_id(&self.host, parent));
        agent.name = self.target.clone();
        agent
    }

    /// The local tmux proxy session name (`<agent>@<host>`).
    pub fn proxy_session(&self) -> String {
        proxy_session_name(&self.host, &self.agent.name)
    }
}

/// On-disk snapshot for one configured remote host (`<cache>/remotes/<host>.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostCache {
    pub host: String,
    pub ssh: String,
    pub fetched_at: f64,
    pub agents: Vec<CachedRemoteAgent>,
}

/// Summary of one artifact living on a remote host, returned by
/// `tx remote artifacts <host>:<agent> --json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteArtifactSummary {
    pub id: String,
    pub kind: String,
    pub title: Option<String>,
    pub filename: String,
    pub updated_at: f64,
    pub archived: bool,
    pub authors: Vec<String>,
}

impl RemoteArtifactSummary {
    /// The title, or the filename when there is none.
    pub fn display_name(&self) -> &str {
        self.title
            .as_deref()
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.filename)
    }
}

/// Payload returned by `tx remote artifacts <host>:<agent> --json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteAgentArtifacts {
    pub host: String,
    pub remote_tag: String,
    pub agent: Agent,
    pub artifacts: Vec<RemoteArtifactSummary>,
    pub live_agents: Vec<Agent>,
}

/// Result returned by `tx _remote-artifact-fetch <host> <artifact_id> [--if-changed]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedRemoteArtifact {
    pub host: String,
    pub id: String,
    pub kind: String,
    pub title: Option<String>,
    pub filename: String,
    pub local_path: PathBuf,
    pub changed: bool,
}

impl FetchedRemoteArtifact {
    /// The title, or the filename when there is none.
    pub fn display_name(&self) -> &str {
        self.title
            .as_deref()
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.filename)
    }
}

/// Persistent sync state for one remote host's read-only artifact mirror
/// (`<cache>/remotes/<host>/artifacts-state.json`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RemoteArtifactsMirrorState {
    pub synced_at: f64,
    /// Known remote agent ID -> name mapping (live + ended) for author chips.
    #[serde(default)]
    pub agent_names: BTreeMap<String, String>,
    /// True once all live agents on this host have been synced into the mirror.
    #[serde(default)]
    pub full_synced: bool,
    /// Individual agent names whose artifacts have been synced into the mirror.
    #[serde(default)]
    pub synced_agents: BTreeSet<String>,
}

/// Summary of what the local mirror currently holds for one artifact, streamed to remote sync
/// scripts so only changed records, missing revisions, and changed working copies transfer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MirroredArtifactManifestEntry {
    pub id: String,
    pub record_stamp: String,
    pub current_stamp: String,
    pub held_revisions: Vec<u64>,
}

/// Whether `artifact_id` is a safe remote artifact id fragment (`[A-Za-z0-9_-]{1,128}`).
pub fn is_valid_artifact_id(artifact_id: &str) -> bool {
    !artifact_id.is_empty()
        && artifact_id.len() <= 128
        && artifact_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Whether `filename` is a safe single path component inside a mirrored artifact directory.
pub fn is_safe_mirror_filename(filename: &str) -> bool {
    !filename.is_empty()
        && filename != "."
        && filename != ".."
        && !filename.starts_with('.')
        && !filename.contains('/')
        && !filename.contains('\\')
        && !filename.contains('\0')
}

/// The file extension of `filename` (`plan.md` -> `.md`, `README` -> ``).
pub fn extension_of(filename: &str) -> &str {
    let base = filename
        .rsplit('/')
        .find(|part| !part.is_empty() && *part != ".")
        .unwrap_or("");
    match base.rfind('.') {
        Some(index) if !base[..index].trim_start_matches('.').is_empty() => &base[index..],
        _ => "",
    }
}

/// `@tx-view-bound` value for a local view showing `<artifact_id>` from `<host>`.
pub fn remote_artifact_bound(host: &str, artifact_id: &str) -> String {
    format!("{REMOTE_ARTIFACT_BOUND_PREFIX}{host}:{artifact_id}")
}

/// Parses `@tx-view-bound` of a remote artifact view into `(host, artifact_id)`.
pub fn parse_remote_artifact_bound(bound: &str) -> Option<(&str, &str)> {
    let rest = bound.strip_prefix(REMOTE_ARTIFACT_BOUND_PREFIX)?;
    let (host, artifact_id) = rest.split_once(':')?;
    validate_remote_name(host).ok()?;
    is_valid_artifact_id(artifact_id).then_some((host, artifact_id))
}

/// Parses a `<host>:<agent>` remote target token.
pub fn parse_target(token: &str) -> Result<(&str, &str), String> {
    let Some((host, agent)) = token.split_once(':') else {
        return Err(format!(
            "remote target {token:?} must have the form <host>:<agent> (e.g. studio:tx-assistant)"
        ));
    };
    validate_remote_name(host)?;
    if agent.is_empty()
        || agent.contains(':')
        || agent
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!("invalid remote agent name in {token:?}"));
    }
    Ok((host, agent))
}

/// Returns `Some((host, agent))` when `token` is a valid `<host>:<agent>` remote target.
pub fn split_target(token: &str) -> Option<(&str, &str)> {
    parse_target(token).ok()
}

/// tmux-safe local proxy session name for `<host>:<agent>` (`<agent>@<host>`, since tmux forbids `:` in session names).
pub fn proxy_session_name(host: &str, agent: &str) -> String {
    format!("{agent}@{host}")
}

/// Host-scoped [`AgentId`] guaranteed `<= 64` ASCII `[A-Za-z0-9_-]` bytes.
pub fn scoped_agent_id(host: &str, original: &AgentId) -> AgentId {
    let direct = format!("{host}__{original}");
    if let Ok(id) = direct.parse::<AgentId>() {
        return id;
    }
    let hash = fnv1a_64(host.as_bytes());
    let fallback = format!("r{hash:08x}_{original}");
    fallback
        .parse::<AgentId>()
        .unwrap_or_else(|_| original.clone())
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Directory holding per-host remote agent caches (`<cache>/remotes`).
pub fn cache_directory(core: &TxCore) -> PathBuf {
    core.config().directories.cache.join(REMOTES_CACHE_DIR)
}

pub fn host_cache_path(directory: &Path, host: &str) -> PathBuf {
    directory.join(format!("{host}.json"))
}

pub fn host_timeline_cache_path(directory: &Path, host: &str) -> PathBuf {
    directory.join(format!("{host}-timeline.json"))
}

/// Per-host cache directory (`<cache>/remotes/<host>`).
pub fn host_directory(core: &TxCore, host: &str) -> PathBuf {
    cache_directory(core).join(host)
}

/// Directory holding mirrored artifact records and files fetched from `host`
/// (`<cache>/remotes/<host>/artifacts`).
pub fn remote_artifacts_cache_directory(core: &TxCore, host: &str) -> PathBuf {
    host_directory(core, host).join("artifacts")
}

/// Path to the per-host artifact mirror state file (`<cache>/remotes/<host>/artifacts-state.json`).
pub fn remote_artifacts_state_path(core: &TxCore, host: &str) -> PathBuf {
    host_directory(core, host).join(ARTIFACTS_STATE_FILE)
}

/// Path to one mirrored artifact record (`<cache>/remotes/<host>/artifacts/<id>.json`).
pub fn remote_artifact_record_path(core: &TxCore, host: &str, artifact_id: &str) -> PathBuf {
    remote_artifacts_cache_directory(core, host).join(format!("{artifact_id}.json"))
}

/// Directory holding one mirrored artifact's files (`<cache>/remotes/<host>/artifacts/<id>`).
pub fn remote_artifact_directory(core: &TxCore, host: &str, artifact_id: &str) -> PathBuf {
    remote_artifacts_cache_directory(core, host).join(artifact_id)
}

/// Directory holding immutable mirrored revisions (`<cache>/remotes/<host>/artifacts/<id>/revs`).
pub fn remote_artifact_revs_directory(core: &TxCore, host: &str, artifact_id: &str) -> PathBuf {
    remote_artifact_directory(core, host, artifact_id).join("revs")
}

/// Advisory lock file for the per-host artifact watcher (`<cache>/remotes/<host>/.watch.lock`).
pub fn watch_lock_path(core: &TxCore, host: &str) -> PathBuf {
    host_directory(core, host).join(WATCH_LOCK_FILE)
}

/// PID file for the per-host artifact watcher (`<cache>/remotes/<host>/.watch.pid`).
pub fn watch_pid_path(core: &TxCore, host: &str) -> PathBuf {
    host_directory(core, host).join(WATCH_PID_FILE)
}

/// Marker file present while the per-host artifact watcher has completed initial catch-up.
pub fn watch_connected_path(core: &TxCore, host: &str) -> PathBuf {
    host_directory(core, host).join(WATCH_CONNECTED_FILE)
}

/// Present while tx can't run on `host`, as far as the last command there could tell; holds the
/// reason in one line (`<cache>/remotes/<host>/.unavailable`). The `remote` plugin writes it. No
/// watcher runs meanwhile, so [`watch_connected_path`] is absent.
pub fn unavailable_path(core: &TxCore, host: &str) -> PathBuf {
    host_directory(core, host).join(UNAVAILABLE_FILE)
}

/// Whether tx couldn't run on `host` so recently that the background should not try again yet.
pub fn was_just_unavailable(core: &TxCore, host: &str) -> bool {
    is_younger_than(&unavailable_path(core, host), UNAVAILABLE_RETRY_INTERVAL)
}

/// Advisory lock file coalescing concurrent one-shot artifact syncs per host.
pub fn artifacts_sync_lock_path(core: &TxCore, host: &str) -> PathBuf {
    host_directory(core, host).join(ARTIFACTS_SYNC_LOCK_FILE)
}

/// Short-lived cache file for `tx remote artifacts <host>:<agent> --json` so opening the popup
/// and rendering `_artifact-pick` share one SSH round trip.
pub fn remote_agent_artifacts_cache_path(
    core: &TxCore,
    host: &str,
    agent: &str,
) -> PathBuf {
    let safe_agent = views::sanitize(agent);
    cache_directory(core)
        .join(host)
        .join(format!("artifacts-menu-{safe_agent}.json"))
}

/// Atomically writes the short-lived remote agent artifacts listing cache.
pub fn write_remote_agent_artifacts_cache(
    core: &TxCore,
    host: &str,
    agent: &str,
    payload: &RemoteAgentArtifacts,
) -> io::Result<()> {
    let destination = remote_agent_artifacts_cache_path(core, host, agent);
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = destination.with_extension(format!("{}.tmp", std::process::id()));
    let encoded = serde_json::to_vec(payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    std::fs::write(&temporary, encoded)?;
    std::fs::rename(&temporary, &destination)
}

/// Reads the cached remote agent artifacts listing when it was written within
/// [`ARTIFACTS_MENU_CACHE_TTL`].
pub fn read_fresh_remote_agent_artifacts_cache(
    core: &TxCore,
    host: &str,
    agent: &str,
) -> Option<RemoteAgentArtifacts> {
    let path = remote_agent_artifacts_cache_path(core, host, agent);
    let modified = std::fs::metadata(&path).ok()?.modified().ok()?;
    let elapsed = SystemTime::now().duration_since(modified).ok()?;
    if elapsed > ARTIFACTS_MENU_CACHE_TTL {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomically writes `<directory>/<host>.json`.
pub fn write_host_cache(directory: &Path, cache: &HostCache) -> io::Result<()> {
    let encoded = serde_json::to_vec_pretty(cache)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write_bytes(&host_cache_path(directory, &cache.host), &encoded)
}

/// Atomically writes `<directory>/<host>-timeline.json`.
pub fn write_host_timeline_cache(
    directory: &Path,
    host: &str,
    payload: &serde_json::Value,
) -> io::Result<()> {
    let encoded = serde_json::to_vec(payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write_bytes(&host_timeline_cache_path(directory, host), &encoded)
}

/// Removes `<directory>/<host>.json`, `<directory>/<host>-timeline.json`, and the per-host
/// artifact mirror directory `<directory>/<host>/` when a host is disabled or removed.
pub fn remove_host_cache(directory: &Path, host: &str) {
    let _ = std::fs::remove_file(host_cache_path(directory, host));
    let _ = std::fs::remove_file(host_timeline_cache_path(directory, host));
    let _ = std::fs::remove_dir_all(directory.join(host));
}

/// Writes `destination` in one step, with the directories it needs: a reader sees the old content or
/// the new, never a part.
pub fn atomic_write_bytes(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = destination.with_file_name(format!(
        ".{file_name}.{}.{sequence}.tmp",
        std::process::id()
    ));
    std::fs::write(&temporary, bytes)?;
    if let Err(error) = std::fs::rename(&temporary, destination) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

/// Reads `<cache>/remotes/<host>.json` if present and valid.
pub fn read_host_cache(core: &TxCore, host: &str) -> Option<HostCache> {
    read_host_cache_in(&cache_directory(core), host)
}

fn read_host_cache_in(directory: &Path, host: &str) -> Option<HostCache> {
    let path = host_cache_path(directory, host);
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Upserts one live remote agent into `<cache>/remotes/<host>.json` atomically.
pub fn upsert_host_cache_agent(
    core: &TxCore,
    host_name: &str,
    ssh: &str,
    remote_tag: &str,
    agent: Agent,
) -> io::Result<()> {
    let directory = cache_directory(core);
    let mut cache = read_host_cache(core, host_name).unwrap_or_else(|| HostCache {
        host: host_name.to_owned(),
        ssh: ssh.to_owned(),
        fetched_at: tx_core::events::now(),
        agents: Vec::new(),
    });
    cache.fetched_at = tx_core::events::now();
    let entry = CachedRemoteAgent {
        host: host_name.to_owned(),
        target: format!("{host_name}:{}", agent.name),
        remote_tag: remote_tag.to_owned(),
        agent,
    };
    if let Some(existing) = cache
        .agents
        .iter_mut()
        .find(|candidate| candidate.agent.id == entry.agent.id)
    {
        *existing = entry;
    } else {
        cache.agents.push(entry);
    }
    write_host_cache(&directory, &cache)
}

/// Marks a cached remote agent as ended in `<cache>/remotes/<host>.json` when present so picker
/// reloads and timeline refreshes reflect an explicit stop without waiting for the next sync.
pub fn mark_cached_agent_ended(
    core: &TxCore,
    host_name: &str,
    agent_id: &AgentId,
    ended_at: f64,
) -> io::Result<()> {
    let Some(mut cache) = read_host_cache(core, host_name) else {
        return Ok(());
    };
    let Some(entry) = cache
        .agents
        .iter_mut()
        .find(|candidate| candidate.agent.id == *agent_id)
    else {
        return Ok(());
    };
    entry.agent.state = tx_core::LlmEngineState::Ended;
    entry.agent.ended_at = Some(ended_at);
    entry.agent.last_modified_at = ended_at;
    entry.agent.waiting_on = None;
    cache.fetched_at = tx_core::events::now();
    write_host_cache(&cache_directory(core), &cache)
}

/// Reads `<cache>/remotes/<host>/artifacts-state.json` if present and valid.
pub fn read_artifacts_mirror_state(core: &TxCore, host: &str) -> Option<RemoteArtifactsMirrorState> {
    let path = remote_artifacts_state_path(core, host);
    let bytes = std::fs::read(&path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Atomically writes `<cache>/remotes/<host>/artifacts-state.json`.
pub fn write_artifacts_mirror_state(
    core: &TxCore,
    host: &str,
    state: &RemoteArtifactsMirrorState,
) -> io::Result<()> {
    let encoded = serde_json::to_vec_pretty(state)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    atomic_write_bytes(&remote_artifacts_state_path(core, host), &encoded)
}

/// Extracts a [`RemoteArtifactSummary`] from a raw artifact record JSON value.
pub fn parse_artifact_summary(
    value: &serde_json::Value,
    names: &BTreeMap<String, String>,
) -> Option<RemoteArtifactSummary> {
    let id = value.get("id")?.as_str()?.to_owned();
    let filename = value.get("filename")?.as_str()?.to_owned();
    let title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let kind = value
        .get("kind")
        .and_then(|kind| kind.get("kind"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("document")
        .to_owned();
    let archived = value
        .get("archived")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let history = value.get("history")?.as_array()?;
    let updated_at = history
        .last()
        .and_then(|touch| touch.get("at"))
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    let mut authors = Vec::new();
    for touch in history {
        let Some(session_id) = touch.get("session_id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let label = if session_id == "user" {
            "user".to_owned()
        } else {
            names
                .get(session_id)
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| session_id.chars().take(8).collect())
        };
        if !authors.contains(&label) {
            authors.push(label);
        }
    }
    Some(RemoteArtifactSummary {
        id,
        kind,
        title,
        filename,
        updated_at,
        archived,
        authors,
    })
}

fn revision_number_from_filename(filename: &str) -> Option<u64> {
    if filename.starts_with('.') {
        return None;
    }
    let digits_end = filename
        .bytes()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    if digits_end == 0 {
        return None;
    }
    filename[..digits_end].parse().ok()
}

/// Scans `<cache>/remotes/<host>/artifacts/` and returns the local mirror manifest of every
/// mirrored artifact (record stamp, current stamp, and held revision numbers).
pub fn scan_mirrored_artifacts_manifest(
    core: &TxCore,
    host: &str,
) -> Vec<MirroredArtifactManifestEntry> {
    let root = remote_artifacts_cache_directory(core, host);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut ids = BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if let Some(stem) = name.strip_suffix(".json") {
            if is_valid_artifact_id(stem) {
                ids.insert(stem.to_owned());
            }
        } else if entry.path().is_dir() && is_valid_artifact_id(&name) {
            ids.insert(name.into_owned());
        }
    }
    let mut manifest = Vec::with_capacity(ids.len());
    for id in ids {
        let directory = root.join(&id);
        let record_path = root.join(format!("{id}.json"));
        let record_stamp = if record_path.is_file() {
            std::fs::read_to_string(directory.join(".record-stamp"))
                .ok()
                .map(|text| text.trim().to_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let has_current = std::fs::read_dir(&directory)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|item| {
                item.file_name()
                    .to_string_lossy()
                    .starts_with("current")
                    && item.path().is_file()
            });
        let current_stamp = if has_current {
            std::fs::read_to_string(directory.join(".stamp"))
                .ok()
                .map(|text| text.trim().to_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let mut held_revisions = Vec::new();
        if let Ok(revs) = std::fs::read_dir(directory.join("revs")) {
            for rev_entry in revs.flatten() {
                if !rev_entry.path().is_file() {
                    continue;
                }
                let file_name = rev_entry.file_name();
                if let Some(rev) = revision_number_from_filename(&file_name.to_string_lossy()) {
                    held_revisions.push(rev);
                }
            }
        }
        held_revisions.sort_unstable();
        held_revisions.dedup();
        manifest.push(MirroredArtifactManifestEntry {
            id,
            record_stamp,
            current_stamp,
            held_revisions,
        });
    }
    manifest
}

/// Writes one immutable revision into `<cache>/remotes/<host>/artifacts/<id>/revs/<filename>`
/// unless a revision file with that number already exists.
pub fn write_mirrored_revision(
    core: &TxCore,
    host: &str,
    artifact_id: &str,
    revision: u64,
    filename: &str,
    bytes: &[u8],
) -> io::Result<()> {
    if !is_valid_artifact_id(artifact_id) || !is_safe_mirror_filename(filename) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid mirrored artifact revision path",
        ));
    }
    let revs_directory = remote_artifact_revs_directory(core, host, artifact_id);
    if let Ok(entries) = std::fs::read_dir(&revs_directory) {
        for entry in entries.flatten() {
            if entry.path().is_file()
                && revision_number_from_filename(&entry.file_name().to_string_lossy())
                    == Some(revision)
            {
                return Ok(());
            }
        }
    }
    atomic_write_bytes(&revs_directory.join(filename), bytes)
}

/// Atomically writes `<cache>/remotes/<host>/artifacts/<id>/<filename>` (working copy) and its
/// `.stamp` file.
pub fn write_mirrored_current(
    core: &TxCore,
    host: &str,
    artifact_id: &str,
    filename: &str,
    stamp: &str,
    bytes: &[u8],
) -> io::Result<PathBuf> {
    if !is_valid_artifact_id(artifact_id)
        || !is_safe_mirror_filename(filename)
        || !filename.starts_with("current")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid mirrored artifact current path",
        ));
    }
    let directory = remote_artifact_directory(core, host, artifact_id);
    let destination = directory.join(filename);
    atomic_write_bytes(&destination, bytes)?;
    atomic_write_bytes(&directory.join(".stamp"), stamp.as_bytes())?;
    Ok(destination)
}

/// Copies an already-mirrored uncompressed revision `revs/<revision><ext>` into `current<ext>`
/// atomically and updates `.stamp`.
pub fn copy_mirrored_revision_to_current(
    core: &TxCore,
    host: &str,
    artifact_id: &str,
    revision: u64,
    current_filename: &str,
    stamp: &str,
) -> io::Result<PathBuf> {
    if !is_valid_artifact_id(artifact_id)
        || !is_safe_mirror_filename(current_filename)
        || !current_filename.starts_with("current")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid mirrored artifact current path",
        ));
    }
    let revs_directory = remote_artifact_revs_directory(core, host, artifact_id);
    let source = std::fs::read_dir(&revs_directory)?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| {
            path.is_file()
                && path.file_name().is_some_and(|name| {
                    let text = name.to_string_lossy();
                    !text.ends_with(".gz") && revision_number_from_filename(&text) == Some(revision)
                })
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("mirrored revision {revision} not found for {artifact_id}"),
            )
        })?;
    let bytes = std::fs::read(&source)?;
    write_mirrored_current(core, host, artifact_id, current_filename, stamp, &bytes)
}

/// Atomically writes `.meta.json`, `.record-stamp`, and `<id>.json` (last!) for one mirrored
/// artifact. Returns the refreshed [`FetchedRemoteArtifact`] when `current<ext>` exists on disk.
pub fn write_mirrored_record(
    core: &TxCore,
    host: &str,
    artifact_id: &str,
    record_stamp: &str,
    raw_json: &[u8],
) -> io::Result<Option<FetchedRemoteArtifact>> {
    if !is_valid_artifact_id(artifact_id) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid remote artifact id {artifact_id:?}"),
        ));
    }
    let parsed: serde_json::Value = serde_json::from_slice(raw_json)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let directory = remote_artifact_directory(core, host, artifact_id);
    let fetched = fetched_from_record_value(host, artifact_id, &directory, &parsed);
    if let Some(meta) = &fetched {
        let encoded_meta = serde_json::to_vec(meta)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        atomic_write_bytes(&directory.join(".meta.json"), &encoded_meta)?;
    }
    atomic_write_bytes(&directory.join(".record-stamp"), record_stamp.as_bytes())?;
    atomic_write_bytes(&remote_artifact_record_path(core, host, artifact_id), raw_json)?;
    Ok(fetched)
}

/// Removes a purged artifact from the local mirror (`<id>.json` and `<id>/`).
pub fn remove_mirrored_artifact(core: &TxCore, host: &str, artifact_id: &str) {
    if !is_valid_artifact_id(artifact_id) {
        return;
    }
    let _ = std::fs::remove_file(remote_artifact_record_path(core, host, artifact_id));
    let _ = std::fs::remove_dir_all(remote_artifact_directory(core, host, artifact_id));
}

fn fetched_from_record_value(
    host: &str,
    artifact_id: &str,
    directory: &Path,
    record: &serde_json::Value,
) -> Option<FetchedRemoteArtifact> {
    let id = record
        .get("id")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(artifact_id)
        .to_owned();
    let filename = record
        .get("filename")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("artifact")
        .to_owned();
    let title = record
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let kind = record
        .get("kind")
        .and_then(|kind| kind.get("kind"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("document")
        .to_owned();
    let extension = extension_of(&filename);
    let expected = directory.join(format!("current{extension}"));
    let local_path = if expected.is_file() {
        expected
    } else {
        std::fs::read_dir(directory)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .is_some_and(|name| name.to_string_lossy().starts_with("current"))
            })?
    };
    Some(FetchedRemoteArtifact {
        host: host.to_owned(),
        id,
        kind,
        title,
        filename,
        local_path,
        changed: false,
    })
}

/// Reads one mirrored remote artifact purely from local disk (zero SSH).
pub fn read_mirrored_artifact(
    core: &TxCore,
    host: &str,
    artifact_id: &str,
) -> Option<FetchedRemoteArtifact> {
    validate_remote_name(host).ok()?;
    if !is_valid_artifact_id(artifact_id) {
        return None;
    }
    let directory = remote_artifact_directory(core, host, artifact_id);
    let meta_path = directory.join(".meta.json");
    if let Ok(bytes) = std::fs::read(&meta_path)
        && let Ok(mut meta) = serde_json::from_slice::<FetchedRemoteArtifact>(&bytes)
        && meta.local_path.is_file()
    {
        meta.changed = false;
        return Some(meta);
    }
    let record_path = remote_artifact_record_path(core, host, artifact_id);
    let record_bytes = std::fs::read(&record_path).ok()?;
    let record: serde_json::Value = serde_json::from_slice(&record_bytes).ok()?;
    fetched_from_record_value(host, artifact_id, &directory, &record)
}

/// Reads a remote agent's artifacts listing and host peers purely from the local mirror (zero SSH).
/// Returns `None` only when the mirror is cold for `(host, agent)`.
pub fn read_mirrored_agent_artifacts(
    core: &TxCore,
    host: &str,
    agent_token: &str,
) -> Option<RemoteAgentArtifacts> {
    let remote_host = core.config().remotes.get(host)?;
    if !remote_host.enabled {
        return None;
    }
    let remote_tag = remote_host.effective_tag(host);
    if let Some(host_cache) = read_host_cache(core, host)
        && let Some(state) = read_artifacts_mirror_state(core, host)
    {
        let live_agents: Vec<Agent> = host_cache
            .agents
            .iter()
            .map(|entry| entry.agent.clone())
            .collect();
        if let Some(target_agent) = live_agents
            .iter()
            .find(|candidate| {
                candidate.name == agent_token || candidate.id.as_str() == agent_token
            })
            .cloned()
            && (state.full_synced || state.synced_agents.contains(&target_agent.name))
        {
            let mut names = state.agent_names;
            for live in &live_agents {
                names.insert(live.id.to_string(), live.name.clone());
            }
            let mut artifacts = Vec::new();
            let root = remote_artifacts_cache_directory(core, host);
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let Some(name) = path.file_name().map(|name| name.to_string_lossy()) else {
                        continue;
                    };
                    if name.starts_with('.') || !name.ends_with(".json") {
                        continue;
                    }
                    let Ok(bytes) = std::fs::read(&path) else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
                        continue;
                    };
                    let touched = value
                        .get("history")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|history| {
                            history.iter().any(|touch| {
                                touch
                                    .get("session_id")
                                    .and_then(serde_json::Value::as_str)
                                    == Some(target_agent.id.as_str())
                            })
                        });
                    if !touched {
                        continue;
                    }
                    if let Some(summary) = parse_artifact_summary(&value, &names)
                        && !summary.archived
                    {
                        artifacts.push(summary);
                    }
                }
            }
            artifacts.sort_by(|left, right| right.updated_at.total_cmp(&left.updated_at));
            return Some(RemoteAgentArtifacts {
                host: host.to_owned(),
                remote_tag,
                agent: target_agent,
                artifacts,
                live_agents,
            });
        }
    }
    let fallback_path = remote_agent_artifacts_cache_path(core, host, agent_token);
    let bytes = std::fs::read(&fallback_path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Whether the `remote` plugin is active and at least one remote host is enabled in `config.yaml`.
pub fn available(core: &TxCore) -> bool {
    core.verb(REMOTE_VERB).is_some() && core.config().remotes.values().any(|host| host.enabled)
}

/// Reads cached remote agents for all currently enabled hosts. Pure local disk reads — never
/// spawns SSH or blocks on the network.
pub fn cached_agents(core: &TxCore) -> Vec<CachedRemoteAgent> {
    if !available(core) {
        return Vec::new();
    }
    let directory = cache_directory(core);
    let mut entries = Vec::new();
    for (host_name, host) in &core.config().remotes {
        if !host.enabled {
            continue;
        }
        let path = host_cache_path(&directory, host_name);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(cache) = serde_json::from_slice::<HostCache>(&bytes) else {
            continue;
        };
        let effective_tag = host.effective_tag(host_name);
        for mut item in cache.agents {
            item.remote_tag = effective_tag.clone();
            entries.push(item);
        }
    }
    entries
}

/// Reads cached timeline JSON payloads for all currently enabled hosts as
/// `(host_name, remote_tag, payload)`. Pure local disk reads — never blocks on SSH.
pub fn cached_timelines(core: &TxCore) -> Vec<(String, String, serde_json::Value)> {
    if !available(core) {
        return Vec::new();
    }
    let directory = cache_directory(core);
    let mut timelines = Vec::new();
    for (host_name, host) in &core.config().remotes {
        if !host.enabled {
            continue;
        }
        let path = host_timeline_cache_path(&directory, host_name);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        timelines.push((host_name.clone(), host.effective_tag(host_name), payload));
    }
    timelines
}

/// Cheap local `stat`-only fingerprint across enabled hosts' cached agent and timeline files.
pub fn cache_fingerprint(core: &TxCore) -> u64 {
    if !available(core) {
        return 0;
    }
    let directory = cache_directory(core);
    let mut hash: u64 = 0xcbf29ce484222325;
    for (host_name, host) in &core.config().remotes {
        if !host.enabled {
            continue;
        }
        for path in [
            host_cache_path(&directory, host_name),
            host_timeline_cache_path(&directory, host_name),
        ] {
            let (nanos, size) = std::fs::metadata(&path)
                .map(|metadata| {
                    let nanos = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
                        .map_or(0u64, |duration| duration.as_nanos() as u64);
                    (nanos, metadata.len())
                })
                .unwrap_or((0, 0));
            for value in [nanos, size] {
                for byte in value.to_le_bytes() {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(0x100000001b3);
                }
            }
        }
    }
    hash
}

/// Triggers an asynchronous background refresh (`tx _remote-sync`) at most once every
/// [`REFRESH_MIN_INTERVAL`], and never while the last one runs. Never blocks the caller, and is a
/// no-op when `remote` is disabled or no hosts are enabled. The sync starts the artifact watchers
/// that are missing, so a host that can't be reached gets a new one once per sync at most.
pub fn trigger_refresh(core: &TxCore) {
    if !available(core) || core.verb(REMOTE_SYNC_VERB).is_none() {
        return;
    }
    start_refresh(
        core,
        &cache_directory(core).join(REFRESH_STAMP_FILE),
        REFRESH_MIN_INTERVAL,
        &[REMOTE_SYNC_VERB],
    );
}

/// Starts `tx <arguments>` unless the last refresh with this `stamp` began less than
/// `minimum_interval` ago or still runs, in this process or another.
///
/// The refresh holds a lock on the stamp for as long as it lives, because the locked file is its
/// standard input. Nothing it leaves running may inherit that input, such as a watcher or an ssh
/// `ControlPersist` master: the lock would stay with it and silently hold back later refreshes.
fn start_refresh(core: &TxCore, stamp: &Path, minimum_interval: Duration, arguments: &[&str]) {
    if is_younger_than(stamp, minimum_interval) {
        return;
    }
    if let Ok(locked) = lock_stamp(stamp) {
        start_detached(core, arguments, Stdio::from(locked));
    }
}

/// Whether the file `path` exists and was modified less than `age` ago.
fn is_younger_than(path: &Path, age: Duration) -> bool {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| {
            SystemTime::now()
                .duration_since(modified)
                .is_ok_and(|elapsed| elapsed < age)
        })
}

/// Dates `stamp` now and locks it; an error, without waiting, while another process has the lock.
fn lock_stamp(stamp: &Path) -> io::Result<File> {
    if let Some(parent) = stamp.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(stamp)?;
    file.try_lock()?;
    file.set_modified(SystemTime::now())?;
    Ok(file)
}

/// Starts `tx <arguments>` in a session of its own, so that it survives the popup it was started
/// from. A failed start is not reported: the next refresh tries again.
fn start_detached(core: &TxCore, arguments: &[&str], stdin: Stdio) {
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command
        .args(core.config().cli_arguments())
        .args(arguments)
        .env_remove("TX_SESSION_ID")
        .stdin(stdin)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and touches no memory of the parent.
    unsafe {
        command.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let _ = background::start(&mut command);
}

/// Resolves either `<host>:<agent>` or a host-scoped cached remote [`AgentId`] (such as
/// `<host>__<uuid>` from `home` or `graph`) into `(host, agent_name)`.
pub fn resolve_target(core: &TxCore, token: &str) -> Option<(String, String)> {
    if let Some((host, agent)) = split_target(token) {
        return Some((host.to_owned(), agent.to_owned()));
    }
    for entry in cached_agents(core) {
        if scoped_agent_id(&entry.host, &entry.agent.id).as_str() == token {
            return Some((entry.host, entry.agent.name));
        }
    }
    None
}

/// Whether the singleton per-host artifact watcher (`tx _remote-artifact-watch <host>`) currently
/// holds its advisory lock. Pure local check (< 0.1ms).
pub fn is_artifact_watcher_running(core: &TxCore, host: &str) -> bool {
    let lock_path = watch_lock_path(core, host);
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    try_lock_nonblocking(&file) == LockProbe::HeldByOther
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockProbe {
    Acquired,
    HeldByOther,
    Error,
}

fn try_lock_nonblocking(file: &File) -> LockProbe {
    // SAFETY: `flock` on a valid open file descriptor with LOCK_EX | LOCK_NB.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        // SAFETY: immediately release our probe lock on the same fd.
        unsafe {
            let _ = libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        LockProbe::Acquired
    } else {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::WouldBlock {
            LockProbe::HeldByOther
        } else {
            LockProbe::Error
        }
    }
}

/// Ensures the per-host real-time artifact watcher (`tx _remote-artifact-watch <host>`) is
/// running in the background. No-op (< 0.1ms) when already running, disabled, or unavailable, and
/// for a host where tx can't run: whoever finds out that it can again starts the watcher.
pub fn ensure_artifact_watcher(core: &TxCore, host: &str) {
    if !available(core) || core.verb(REMOTE_ARTIFACT_WATCH_VERB).is_none() {
        return;
    }
    let Some(remote_host) = core.config().remotes.get(host) else {
        return;
    };
    if !remote_host.enabled
        || unavailable_path(core, host).exists()
        || is_artifact_watcher_running(core, host)
    {
        return;
    }
    start_detached(core, &[REMOTE_ARTIFACT_WATCH_VERB, host], Stdio::null());
}

/// Stops the per-host artifact watcher if it is currently running.
pub fn stop_artifact_watcher(core: &TxCore, host: &str) {
    if !is_artifact_watcher_running(core, host) {
        let _ = std::fs::remove_file(watch_pid_path(core, host));
        let _ = std::fs::remove_file(watch_connected_path(core, host));
        return;
    }
    let pid_path = watch_pid_path(core, host);
    if let Ok(text) = std::fs::read_to_string(&pid_path)
        && let Ok(pid) = text.trim().parse::<libc::pid_t>()
        && pid > 0
    {
        // SAFETY: sends SIGTERM only while the watcher lock proves the watcher is alive.
        unsafe {
            let _ = libc::kill(pid, libc::SIGTERM);
        }
    }
}

/// Ensures the real-time watcher is running and triggers a throttled non-blocking background
/// incremental artifact sync (`tx _remote-sync --host <host> [--agent <agent>] --artifacts-only`)
/// to catch up any un-snapshotted edits or cold state without blocking the caller. One runs per
/// host at a time, so refreshes don't pile up behind a host that hangs.
pub fn trigger_artifacts_refresh(core: &TxCore, host: &str, agent: Option<&str>) {
    if !available(core) {
        return;
    }
    let Some(remote_host) = core.config().remotes.get(host) else {
        return;
    };
    if !remote_host.enabled {
        return;
    }
    ensure_artifact_watcher(core, host);
    if core.verb(REMOTE_SYNC_VERB).is_none() || was_just_unavailable(core, host) {
        return;
    }
    let mut arguments = vec![REMOTE_SYNC_VERB, "--host", host, "--artifacts-only"];
    if let Some(agent) = agent {
        arguments.extend(["--agent", agent]);
    }
    start_refresh(
        core,
        &host_directory(core, host).join(ARTIFACTS_REFRESH_STAMP_FILE),
        ARTIFACTS_REFRESH_MIN_INTERVAL,
        &arguments,
    );
}

/// Synchronously warms the mirror for `<host>:<agent>` via `tx _remote-sync --artifacts-only`
/// (cold-cache fallback), returning the mirrored [`RemoteAgentArtifacts`] or falling back to
/// [`list_agent_artifacts`].
pub fn sync_agent_artifacts(
    core: &TxCore,
    target: &str,
) -> Result<RemoteAgentArtifacts, String> {
    let (host, agent) = parse_target(target)?;
    if core.verb(REMOTE_SYNC_VERB).is_some() {
        let output = Command::new(tx_core::sdk::tx_bin())
            .args(core.config().cli_arguments())
            .args([
                REMOTE_SYNC_VERB,
                "--host",
                host,
                "--agent",
                agent,
                "--artifacts-only",
            ])
            .env_remove("TX_SESSION_ID")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("tx {REMOTE_SYNC_VERB}: {error}"))?;
        if output.status.success()
            && let Some(mirrored) = read_mirrored_agent_artifacts(core, host, agent)
        {
            return Ok(mirrored);
        }
    }
    list_agent_artifacts(core, target)
}

/// Fetches the remote agent's artifacts and live host peers via `tx remote artifacts <target> --json`.
pub fn list_agent_artifacts(
    core: &TxCore,
    target: &str,
) -> Result<RemoteAgentArtifacts, String> {
    let (host, agent) = parse_target(target)?;
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    let stdout = run_remote_verb(core, &["artifacts", target, "--json"])?;
    let payload: RemoteAgentArtifacts = serde_json::from_str(&stdout)
        .map_err(|error| format!("tx remote artifacts: invalid json: {error}"))?;
    let _ = write_remote_agent_artifacts_cache(core, host, agent, &payload);
    Ok(payload)
}

/// Fetches a remote artifact's working copy into the local cache via `tx _remote-artifact-fetch`.
pub fn fetch_artifact(
    core: &TxCore,
    host: &str,
    artifact_id: &str,
    if_changed: bool,
) -> Result<FetchedRemoteArtifact, String> {
    validate_remote_name(host)?;
    if !is_valid_artifact_id(artifact_id) {
        return Err(format!("invalid remote artifact id {artifact_id:?}"));
    }
    if core.verb(REMOTE_ARTIFACT_FETCH_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    let mut command = Command::new(tx_core::sdk::tx_bin());
    command
        .args(core.config().cli_arguments())
        .arg(REMOTE_ARTIFACT_FETCH_VERB)
        .arg(host)
        .arg(artifact_id);
    if if_changed {
        command.arg("--if-changed");
    }
    let output = command
        .env_remove("TX_SESSION_ID")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("tx {REMOTE_ARTIFACT_FETCH_VERB}: {error}"))?;
    if !output.status.success() {
        return Err(stderr_summary(
            &output.stderr,
            "tx _remote-artifact-fetch failed",
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("tx {REMOTE_ARTIFACT_FETCH_VERB}: invalid json: {error}"))
}

/// Opens a remote diff artifact on `host` via `tx _remote-artifact-open`, ensuring a live remote
/// Diffview tmux session is ready to proxy locally.
pub fn open_remote_artifact_view(
    core: &TxCore,
    host: &str,
    artifact_id: &str,
) -> Result<String, String> {
    validate_remote_name(host)?;
    if !is_valid_artifact_id(artifact_id) {
        return Err(format!("invalid remote artifact id {artifact_id:?}"));
    }
    if core.verb(REMOTE_ARTIFACT_OPEN_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    let output = Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .args([REMOTE_ARTIFACT_OPEN_VERB, host, artifact_id])
        .env_remove("TX_SESSION_ID")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("tx {REMOTE_ARTIFACT_OPEN_VERB}: {error}"))?;
    if !output.status.success() {
        return Err(stderr_summary(
            &output.stderr,
            "tx _remote-artifact-open failed",
        ));
    }
    let session = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if session.is_empty() {
        return Err("tx _remote-artifact-open returned no session name".to_owned());
    }
    Ok(session)
}

/// The local proxy session of `<host>:<agent>` when it can be shown as it is. `None` when none is
/// open, or when the last sync knows another agent under that name: `tx remote open` settles that.
/// `cache_directory` is [`cache_directory`]'s.
pub fn reusable_proxy(
    ui: &Ui,
    cache_directory: &Path,
    host: &str,
    agent: &str,
) -> Option<String> {
    let session = proxy_session_name(host, agent);
    if !ui.has_session(&session) {
        return None;
    }
    let Some(proxied_id) = ui.session_option(&session, REMOTE_AGENT_ID_OPTION) else {
        return Some(session);
    };
    let mut named = read_host_cache_in(cache_directory, host)
        .into_iter()
        .flat_map(|cache| cache.agents)
        .filter(|entry| entry.agent.name == agent)
        .peekable();
    (named.peek().is_none() || named.any(|entry| entry.agent.id.as_str() == proxied_id))
        .then_some(session)
}

/// Ensures the local tmux proxy session for `<host>:<agent>` exists, returning its local tmux
/// session name (`<agent>@<host>`). No `tx` process is run for a [`reusable_proxy`].
pub fn ensure_proxy(core: &TxCore, ui: &Ui, target: &str) -> Result<String, String> {
    let (host, agent) = parse_target(target)?;
    if let Some(session) = reusable_proxy(ui, &cache_directory(core), host, agent) {
        return Ok(session);
    }
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["open", target, "--detach"])?;
    Ok(proxy_session_name(host, agent))
}

/// Ensures the local proxy exists using only a `tx` command prefix (for callers like `graph`'s
/// `perform_after` that hold `Ui` and `tx` path rather than `TxCore`).
pub fn ensure_proxy_via(
    ui: &Ui,
    tx_program: &Path,
    tx_arguments: &[String],
    cache_directory: &Path,
    target: &str,
) -> Result<String, String> {
    let (host, agent) = parse_target(target)?;
    if let Some(session) = reusable_proxy(ui, cache_directory, host, agent) {
        return Ok(session);
    }
    let output = Command::new(tx_program)
        .args(tx_arguments)
        .args([REMOTE_VERB, "open", target, "--detach"])
        .env_remove("TX_SESSION_ID")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("tx remote open: {error}"))?;
    if !output.status.success() {
        return Err(stderr_summary(&output.stderr, "tx remote open failed"));
    }
    Ok(proxy_session_name(host, agent))
}

/// Delivers an operator message to `<host>:<agent>` through `tx remote send`. For a screen,
/// which must not freeze: `--no-wait`.
pub fn send_message(core: &TxCore, target: &str, text: &str) -> Result<(), String> {
    let _ = parse_target(target)?;
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["send", "--no-wait", target, "--", text]).map(drop)
}

/// The `<host>:<agent>` target of the agent behind the local proxy `session`; `None` when it is
/// not a proxy. By id where the proxy has one, since the agent may have been renamed.
pub fn proxy_target(ui: &Ui, session: &str) -> Option<String> {
    let host = ui.session_option(session, REMOTE_HOST_OPTION)?;
    let agent = ui
        .session_option(session, REMOTE_AGENT_ID_OPTION)
        .or_else(|| ui.session_option(session, REMOTE_AGENT_OPTION))?;
    Some(format!("{host}:{agent}"))
}

/// Stops `<host>:<agent>` on its remote host through `tx remote stop`, which also closes its
/// local proxy sessions.
pub fn stop_agent(core: &TxCore, target: &str) -> Result<(), String> {
    let _ = parse_target(target)?;
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["stop", target]).map(drop)
}

fn run_remote_verb(core: &TxCore, arguments: &[&str]) -> Result<String, String> {
    let output = Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .arg(REMOTE_VERB)
        .args(arguments)
        .env_remove("TX_SESSION_ID")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("tx remote: {error}"))?;
    if !output.status.success() {
        return Err(stderr_summary(&output.stderr, "tx remote failed"));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn stderr_summary(stderr: &[u8], fallback: &str) -> String {
    String::from_utf8_lossy(stderr)
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or(fallback)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_agent(id: &str, name: &str, tags: &[&str]) -> Agent {
        let payload = serde_json::json!({
            "version": 2,
            "id": id,
            "name": name,
            "engine": "claude",
            "working_directory": "/remote/repo",
            "roles": [],
            "state": "idle",
            "created_at": 100.0,
            "last_modified_at": 100.0,
            "tags": tags,
        });
        Agent::from_json(&payload.to_string()).unwrap()
    }

    #[test]
    fn parses_targets_and_builds_display_agents_with_distinct_remote_tag() {
        assert_eq!(
            split_target("studio:tx-assistant"),
            Some(("studio", "tx-assistant"))
        );
        assert_eq!(split_target("tx-assistant"), None);

        let entry = CachedRemoteAgent {
            host: "studio".to_owned(),
            target: "studio:tx-assistant".to_owned(),
            remote_tag: "remote:studio".to_owned(),
            agent: sample_agent(
                "3f6d79d9-c63a-496f-a722-74bf42b48120",
                "tx-assistant",
                &["tx-system"],
            ),
        };
        let display = entry.to_display_agent();
        assert_eq!(display.name, "studio:tx-assistant");
        assert_eq!(display.tags, vec!["tx-system"]);
        assert_ne!(display.id, entry.agent.id);
        assert_eq!(entry.proxy_session(), "tx-assistant@studio");
    }

    #[test]
    fn host_cache_round_trips_atomically() {
        let temporary = tempfile::tempdir().unwrap();
        let cache = HostCache {
            host: "studio".to_owned(),
            ssh: "studio.sokowirowka.dev".to_owned(),
            fetched_at: 1234.5,
            agents: vec![CachedRemoteAgent {
                host: "studio".to_owned(),
                target: "studio:fidget-neon".to_owned(),
                remote_tag: "remote:studio".to_owned(),
                agent: sample_agent("agent-1", "fidget-neon", &["fidget"]),
            }],
        };
        write_host_cache(temporary.path(), &cache).unwrap();
        let raw = std::fs::read(host_cache_path(temporary.path(), "studio")).unwrap();
        let restored: HostCache = serde_json::from_slice(&raw).unwrap();
        assert_eq!(restored, cache);
        remove_host_cache(temporary.path(), "studio");
        assert!(!host_cache_path(temporary.path(), "studio").exists());
    }

    #[test]
    fn remote_artifact_bound_round_trips_and_validates() {
        let bound = remote_artifact_bound("vps-wiktor", "b41aa300-e43c-4070-894b-ccb02af41f4c");
        assert_eq!(
            bound,
            "remote-artifact:vps-wiktor:b41aa300-e43c-4070-894b-ccb02af41f4c"
        );
        assert_eq!(
            parse_remote_artifact_bound(&bound),
            Some(("vps-wiktor", "b41aa300-e43c-4070-894b-ccb02af41f4c"))
        );
        assert_eq!(parse_remote_artifact_bound("vps-wiktor:agent"), None);
        assert_eq!(parse_remote_artifact_bound("remote-artifact:vps-wiktor:"), None);
        assert_eq!(
            parse_remote_artifact_bound("remote-artifact:vps-wiktor:../etc/passwd"),
            None
        );
    }

    fn test_core(temporary: &tempfile::TempDir, host: &str) -> TxCore {
        let directories = tx_core::Directories {
            config: temporary.path().join("config"),
            data: temporary.path().join("data"),
            state: temporary.path().join("state"),
            cache: temporary.path().join("cache"),
            run: temporary.path().join("run"),
        };
        let mut config = tx_core::CoreConfig::new(directories);
        config
            .remotes
            .insert(host.to_owned(), tx_core::RemoteHost::new("example.host"));
        TxCore::open(config).unwrap()
    }

    #[test]
    fn an_open_proxy_is_not_reused_once_its_name_is_another_agents() {
        // Directly under /tmp: the socket path has to fit in `sun_path`.
        let temporary = tempfile::Builder::new()
            .prefix("txep")
            .tempdir_in("/tmp")
            .unwrap();
        let core = test_core(&temporary, "vps");
        std::fs::create_dir_all(&core.config().directories.run).unwrap();
        let configuration = core.config().tmux_conf_path();
        std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
        std::fs::write(&configuration, "").unwrap();
        let ui = Ui::from_core(&core);
        if ui
            .run(&["new-session", "-d", "-s", "worker@vps", "sleep", "60"])
            .is_err()
        {
            eprintln!("tmux not available; skipping");
            return;
        }
        ui.set_session_option("worker@vps", REMOTE_AGENT_ID_OPTION, "a1")
            .unwrap();
        let synced = |id: &str, name: &str| {
            let agent = sample_agent(id, name, &[]);
            upsert_host_cache_agent(&core, "vps", "example.host", "remote:vps", agent).unwrap();
        };
        let reused = Ok("worker@vps".to_owned());

        // Nothing synced yet, then the proxy's own agent under the name.
        assert_eq!(ensure_proxy(&core, &ui, "vps:worker"), reused);
        synced("a1", "worker");
        assert_eq!(ensure_proxy(&core, &ui, "vps:worker"), reused);

        synced("a1", "renamed");
        synced("a2", "worker");
        // Left to `tx remote open`, which this core has no plugin for.
        assert_eq!(
            ensure_proxy(&core, &ui, "vps:worker"),
            Err("remote plugin is not active".to_owned())
        );
        ui.quiet(&["kill-server"]);
    }

    #[test]
    fn mirror_round_trip_handles_revisions_manifest_warm_empty_and_archiving() {
        let temporary = tempfile::tempdir().unwrap();
        let core = test_core(&temporary, "vps");
        let agent = sample_agent("agent-1", "worker", &["dev"]);
        let peer = sample_agent("agent-2", "boss", &[]);

        // Cold mirror returns None.
        assert!(read_mirrored_agent_artifacts(&core, "vps", "worker").is_none());

        // Populate host cache + warm mirror state with zero artifacts yet.
        let host_cache = HostCache {
            host: "vps".to_owned(),
            ssh: "example.host".to_owned(),
            fetched_at: 100.0,
            agents: vec![
                CachedRemoteAgent {
                    host: "vps".to_owned(),
                    target: "vps:worker".to_owned(),
                    remote_tag: "remote:vps".to_owned(),
                    agent: agent.clone(),
                },
                CachedRemoteAgent {
                    host: "vps".to_owned(),
                    target: "vps:boss".to_owned(),
                    remote_tag: "remote:vps".to_owned(),
                    agent: peer,
                },
            ],
        };
        write_host_cache(&cache_directory(&core), &host_cache).unwrap();
        let mut state = RemoteArtifactsMirrorState {
            synced_at: 100.0,
            agent_names: BTreeMap::from([("agent-old".to_owned(), "planner".to_owned())]),
            full_synced: true,
            synced_agents: BTreeSet::new(),
        };
        write_artifacts_mirror_state(&core, "vps", &state).unwrap();

        // Warm mirror with 0 artifacts returns Some with empty list (not cold miss!).
        let warm_empty = read_mirrored_agent_artifacts(&core, "vps", "worker").unwrap();
        assert!(warm_empty.artifacts.is_empty());
        assert_eq!(warm_empty.live_agents.len(), 2);

        // Mirror rev 0 (immutable), copy to current, write record last.
        write_mirrored_revision(&core, "vps", "art-1", 0, "0.md", b"# Rev 0\n").unwrap();
        // Attempting to overwrite immutable rev 0 is a no-op.
        write_mirrored_revision(&core, "vps", "art-1", 0, "0.md", b"# Corrupted\n").unwrap();
        assert_eq!(
            std::fs::read(remote_artifact_revs_directory(&core, "vps", "art-1").join("0.md"))
                .unwrap(),
            b"# Rev 0\n"
        );
        copy_mirrored_revision_to_current(&core, "vps", "art-1", 0, "current.md", "111:8").unwrap();
        let record_v0 = serde_json::json!({
            "artifact_schema_version": 2,
            "id": "art-1",
            "title": "Sync Plan",
            "filename": "plan.md",
            "created_at": 10.0,
            "group": null,
            "kind": { "kind": "document", "file": "plan.md" },
            "archived": false,
            "history": [
                { "session_id": "agent-old", "at": 10.0, "rev": 0, "changes": null },
                { "session_id": "agent-1", "at": 20.0, "rev": 1, "changes": "revise" }
            ]
        });
        write_mirrored_record(
            &core,
            "vps",
            "art-1",
            "222:300",
            &serde_json::to_vec(&record_v0).unwrap(),
        )
        .unwrap();

        // Add compressed rev 1 as well and check manifest scan.
        write_mirrored_revision(&core, "vps", "art-1", 1, "1.md.gz", b"gzbytes").unwrap();
        let manifest = scan_mirrored_artifacts_manifest(&core, "vps");
        assert_eq!(manifest.len(), 1);
        assert_eq!(manifest[0].id, "art-1");
        assert_eq!(manifest[0].record_stamp, "222:300");
        assert_eq!(manifest[0].current_stamp, "111:8");
        assert_eq!(manifest[0].held_revisions, vec![0, 1]);

        // Instant local mirror reads work with author name resolution.
        let fetched = read_mirrored_artifact(&core, "vps", "art-1").unwrap();
        assert_eq!(fetched.title.as_deref(), Some("Sync Plan"));
        assert_eq!(std::fs::read(&fetched.local_path).unwrap(), b"# Rev 0\n");

        let listing = read_mirrored_agent_artifacts(&core, "vps", "worker").unwrap();
        assert_eq!(listing.artifacts.len(), 1);
        assert_eq!(listing.artifacts[0].id, "art-1");
        assert_eq!(listing.artifacts[0].authors, vec!["planner", "worker"]);

        // Archiving updates record and hides artifact from listing.
        let mut archived = record_v0;
        archived["archived"] = serde_json::json!(true);
        write_mirrored_record(
            &core,
            "vps",
            "art-1",
            "333:301",
            &serde_json::to_vec(&archived).unwrap(),
        )
        .unwrap();
        let after_archive = read_mirrored_agent_artifacts(&core, "vps", "worker").unwrap();
        assert!(after_archive.artifacts.is_empty());

        // Removing host cache cleans up the entire per-host mirror directory.
        state.synced_agents.insert("worker".to_owned());
        write_artifacts_mirror_state(&core, "vps", &state).unwrap();
        remove_host_cache(&cache_directory(&core), "vps");
        assert!(!host_directory(&core, "vps").exists());
    }

    #[test]
    fn mark_cached_agent_ended_updates_state_and_ended_at() {
        let temporary = tempfile::tempdir().unwrap();
        let core = test_core(&temporary, "vps");
        let agent = sample_agent("agent-1", "worker", &["dev"]);
        upsert_host_cache_agent(&core, "vps", "example.host", "remote:vps", agent.clone()).unwrap();

        mark_cached_agent_ended(&core, "vps", &agent.id, 999.0).unwrap();
        let cache = read_host_cache(&core, "vps").unwrap();
        assert_eq!(cache.agents.len(), 1);
        assert_eq!(cache.agents[0].agent.state, tx_core::LlmEngineState::Ended);
        assert_eq!(cache.agents[0].agent.ended_at, Some(999.0));
        assert_eq!(cache.agents[0].agent.last_modified_at, 999.0);
        assert!(cache.agents[0].agent.waiting_on.is_none());
    }
}
