//! Shared read-only remote-agent cache and verb-dispatch helpers for UI plugins.
//!
//! Keeps plugins decoupled from `plugins/remote` (plugin rule D3): zero SSH code and zero Cargo
//! dependency on `tx-remote`. The `remote` plugin writes `<cache>/remotes/<host>.json` via
//! `tx _remote-sync`; UI plugins (`picker`, `home`, `graph`, `attention`, `kill`) read those
//! cached snapshots locally in sub-millisecond time and dispatch actions back through `tx remote`.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tx_core::{Agent, AgentId, TxCore, validate_remote_name};

use crate::tmux::Ui;
use crate::views;

pub const REMOTE_VERB: &str = "remote";
pub const REMOTE_SYNC_VERB: &str = "_remote-sync";
const REMOTES_CACHE_DIR: &str = "remotes";
const REFRESH_STAMP_FILE: &str = ".refresh";
const REFRESH_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// Tracks the last background `tx _remote-sync` child spawned by this process so long-lived
/// resident views (`tx-home`, `tx-graph`, `tx-timeline`) always reap finished children instead of
/// accumulating zombies across refresh ticks.
static ACTIVE_REFRESH: Mutex<Option<Child>> = Mutex::new(None);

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
    /// - `name` becomes `<host>:<agent>`
    /// - `remote_tag` is prepended to `tags` (deduplicated)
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
        let mut tags = Vec::with_capacity(1 + self.agent.tags.len());
        tags.push(self.remote_tag.clone());
        for tag in &self.agent.tags {
            if tag != &self.remote_tag {
                tags.push(tag.clone());
            }
        }
        agent.tags = tags;
        agent
    }

    /// The local tmux proxy session name (`remote--<host>--<agent>`).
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

/// tmux-safe local proxy session name for `<host>:<agent>` (tmux forbids `:` in session names).
pub fn proxy_session_name(host: &str, agent: &str) -> String {
    format!("remote--{host}--{agent}")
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

/// Atomically writes `<directory>/<host>.json`.
pub fn write_host_cache(directory: &Path, cache: &HostCache) -> io::Result<()> {
    std::fs::create_dir_all(directory)?;
    let destination = host_cache_path(directory, &cache.host);
    let temporary = directory.join(format!(".{}.{}.tmp", cache.host, std::process::id()));
    let encoded = serde_json::to_vec_pretty(cache)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    std::fs::write(&temporary, encoded)?;
    std::fs::rename(&temporary, &destination)
}

/// Atomically writes `<directory>/<host>-timeline.json`.
pub fn write_host_timeline_cache(
    directory: &Path,
    host: &str,
    payload: &serde_json::Value,
) -> io::Result<()> {
    std::fs::create_dir_all(directory)?;
    let destination = host_timeline_cache_path(directory, host);
    let temporary = directory.join(format!(".{host}-timeline.{}.tmp", std::process::id()));
    let encoded = serde_json::to_vec(payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    std::fs::write(&temporary, encoded)?;
    std::fs::rename(&temporary, &destination)
}

/// Removes `<directory>/<host>.json` and `<directory>/<host>-timeline.json` when a host is
/// disabled or removed.
pub fn remove_host_cache(directory: &Path, host: &str) {
    let _ = std::fs::remove_file(host_cache_path(directory, host));
    let _ = std::fs::remove_file(host_timeline_cache_path(directory, host));
}

/// Whether the `remote` plugin is active and at least one remote host is enabled in `config.yaml`.
pub fn available(core: &TxCore) -> bool {
    core.verb(REMOTE_VERB).is_some()
        && core.config().remotes.values().any(|host| host.enabled)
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
        timelines.push((
            host_name.clone(),
            host.effective_tag(host_name),
            payload,
        ));
    }
    timelines
}

/// Triggers an asynchronous background refresh (`tx _remote-sync`) at most once every
/// [`REFRESH_MIN_INTERVAL`]. Never blocks the caller, reaps any previously finished refresh child,
/// skips spawning while a prior refresh is still running, and is a no-op when `remote` is disabled
/// or no hosts are enabled.
pub fn trigger_refresh(core: &TxCore) {
    let mut active_refresh = ACTIVE_REFRESH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(child) = active_refresh.as_mut() {
        match child.try_wait() {
            Ok(None) => return,
            Ok(Some(_)) | Err(_) => *active_refresh = None,
        }
    }
    if !available(core) || core.verb(REMOTE_SYNC_VERB).is_none() {
        return;
    }
    let directory = cache_directory(core);
    let stamp = directory.join(REFRESH_STAMP_FILE);
    if let Ok(metadata) = std::fs::metadata(&stamp)
        && let Ok(modified) = metadata.modified()
        && SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|elapsed| elapsed < REFRESH_MIN_INTERVAL)
    {
        return;
    }
    let _ = std::fs::create_dir_all(&directory);
    let _ = std::fs::write(&stamp, b"");
    if let Ok(child) = Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .arg(REMOTE_SYNC_VERB)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        *active_refresh = Some(child);
    }
}

/// Ensures the local tmux proxy session for `<host>:<agent>` exists, returning its local tmux
/// session name (`remote--<host>--<agent>`). Zero subprocesses when the proxy is already open.
pub fn ensure_proxy(core: &TxCore, ui: &Ui, target: &str) -> Result<String, String> {
    let (host, agent) = parse_target(target)?;
    let session = proxy_session_name(host, agent);
    if ui.has_session(&session) {
        return Ok(session);
    }
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["open", target, "--detach"])?;
    Ok(session)
}

/// Ensures the local proxy exists using only a `tx` command prefix (for callers like `graph`'s
/// `perform_after` that hold `Ui` and `tx` path rather than `TxCore`).
pub fn ensure_proxy_via(
    ui: &Ui,
    tx_program: &Path,
    tx_arguments: &[String],
    target: &str,
) -> Result<String, String> {
    let (host, agent) = parse_target(target)?;
    let session = proxy_session_name(host, agent);
    if ui.has_session(&session) {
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
    Ok(session)
}

/// Delivers an operator message to `<host>:<agent>` through `tx remote send`.
pub fn send_message(core: &TxCore, target: &str, text: &str) -> Result<(), String> {
    let _ = parse_target(target)?;
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["send", target, "--", text]).map(drop)
}

/// Stops `<host>:<agent>` on its remote host through `tx remote stop` and closes any open local
/// proxy session for it.
pub fn stop_agent(core: &TxCore, ui: &Ui, target: &str) -> Result<(), String> {
    let (host, agent) = parse_target(target)?;
    if core.verb(REMOTE_VERB).is_none() {
        return Err("remote plugin is not active".to_owned());
    }
    run_remote_verb(core, &["stop", target])?;
    let session = proxy_session_name(host, agent);
    if ui.has_session(&session) {
        let _ = views::close(ui, &session);
    }
    Ok(())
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
            agent: sample_agent("3f6d79d9-c63a-496f-a722-74bf42b48120", "tx-assistant", &["tx-system"]),
        };
        let display = entry.to_display_agent();
        assert_eq!(display.name, "studio:tx-assistant");
        assert_eq!(display.tags, vec!["remote:studio", "tx-system"]);
        assert_ne!(display.id, entry.agent.id);
        assert_eq!(entry.proxy_session(), "remote--studio--tx-assistant");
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
}
