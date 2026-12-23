//! Remote host cache reconciliation and event application.
//!
//! Keeps all remote sync policy (watcher-connected skipping, timeline cadence, `.sync.lock`,
//! parallel per-host execution, and host-cache mutations) inside `plugins/remote` so `tx-client`
//! stays a thin read-only cache reader and verb dispatcher.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, SystemTime};

use tx_client::remote::{
    CachedRemoteAgent, HostCache, RemoteArtifactsMirrorState, artifacts_sync_lock_path,
    cache_directory, copy_mirrored_revision_to_current, ensure_artifact_watcher,
    host_timeline_cache_path, is_artifact_watcher_running, read_artifacts_mirror_state,
    read_host_cache, remove_host_cache, remove_mirrored_artifact, scan_mirrored_artifacts_manifest,
    stop_artifact_watcher, upsert_host_cache_agent, watch_connected_path,
    write_artifacts_mirror_state, write_host_cache, write_host_timeline_cache,
    write_mirrored_current, write_mirrored_record, write_mirrored_revision,
};
use tx_client::tmux::Ui;
use tx_core::{LlmEngineState, RemoteHost, TxCore};

use crate::{proxy, ssh};

const SYNC_LOCK_FILE: &str = ".sync.lock";
const RECONCILE_INTERVAL: Duration = Duration::from_secs(15);
const ARTIFACTS_RECONCILE_INTERVAL_SECONDS: f64 = 300.0;

pub fn acquire_flock(path: &Path, blocking: bool) -> io::Result<Option<File>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let operation = if blocking {
        libc::LOCK_EX
    } else {
        libc::LOCK_EX | libc::LOCK_NB
    };
    // SAFETY: `flock` on an owned open file descriptor.
    let result = unsafe { libc::flock(file.as_raw_fd(), operation) };
    if result == 0 {
        return Ok(Some(file));
    }
    let error = io::Error::last_os_error();
    if !blocking && error.kind() == io::ErrorKind::WouldBlock {
        return Ok(None);
    }
    Err(error)
}

pub fn is_watcher_connected(core: &TxCore, host: &str) -> bool {
    is_artifact_watcher_running(core, host) && watch_connected_path(core, host).is_file()
}

pub fn remove_cached_agent(core: &TxCore, host_name: &str, agent_id: &str) -> io::Result<bool> {
    let Some(mut cache) = read_host_cache(core, host_name) else {
        return Ok(false);
    };
    let before = cache.agents.len();
    cache
        .agents
        .retain(|candidate| candidate.agent.id.as_str() != agent_id);
    if cache.agents.len() == before {
        return Ok(false);
    }
    cache.fetched_at = tx_core::events::now();
    write_host_cache(&cache_directory(core), &cache)?;
    Ok(true)
}

pub fn prune_cached_agents(
    core: &TxCore,
    host_name: &str,
    live_ids: &BTreeSet<String>,
) -> io::Result<bool> {
    let Some(mut cache) = read_host_cache(core, host_name) else {
        return Ok(false);
    };
    let before = cache.agents.len();
    cache
        .agents
        .retain(|candidate| live_ids.contains(candidate.agent.id.as_str()));
    if cache.agents.len() == before {
        return Ok(false);
    }
    cache.fetched_at = tx_core::events::now();
    write_host_cache(&cache_directory(core), &cache)?;
    Ok(true)
}

pub fn refresh_host_agents(
    core: &TxCore,
    directory: &Path,
    host_name: &str,
    host: &RemoteHost,
) -> Result<(), String> {
    let previous = read_host_cache(core, host_name);
    let records = ssh::list_full_agents(host_name, host).map_err(|error| error.to_string())?;
    let remote_tag = host.effective_tag(host_name);
    let agents: Vec<CachedRemoteAgent> = records
        .into_iter()
        .map(|agent| CachedRemoteAgent {
            host: host_name.to_owned(),
            target: format!("{host_name}:{}", agent.name),
            remote_tag: remote_tag.clone(),
            agent,
        })
        .collect();
    let changed = previous
        .as_ref()
        .is_none_or(|existing| existing.agents != agents);
    let cache = HostCache {
        host: host_name.to_owned(),
        ssh: host.ssh.clone(),
        fetched_at: tx_core::events::now(),
        agents,
    };
    write_host_cache(directory, &cache).map_err(|error| format!("{host_name}: {error}"))?;
    if changed {
        Ui::from_core(core).refresh_labels();
    }
    Ok(())
}

pub fn sync_host_artifacts(
    core: &TxCore,
    host_name: &str,
    host: &RemoteHost,
    agent_filter: Option<&str>,
) -> Result<(), String> {
    let lock_path = artifacts_sync_lock_path(core, host_name);
    let _lock = acquire_flock(&lock_path, true)
        .map_err(|error| format!("artifacts sync lock: {error}"))?;
    let manifest = scan_mirrored_artifacts_manifest(core, host_name);
    let events = ssh::sync_artifacts(host_name, host, agent_filter, &manifest)
        .map_err(|error| error.to_string())?;
    let mut state = read_artifacts_mirror_state(core, host_name).unwrap_or_default();
    for event in events {
        apply_sync_event(core, host_name, host, &mut state, event);
    }
    state.synced_at = tx_core::events::now();
    match agent_filter {
        Some(agent) => {
            state.synced_agents.insert(agent.to_owned());
        }
        None => {
            state.full_synced = true;
        }
    }
    write_artifacts_mirror_state(core, host_name, &state)
        .map_err(|error| format!("write artifacts state: {error}"))
}

fn remember_agent_names(state: &mut RemoteArtifactsMirrorState, agents: Vec<ssh::RemoteAgent>) {
    for entry in agents {
        state.agent_names.insert(entry.id, entry.name);
    }
}

/// Applies one streamed sync/watch event to the local host cache or artifact mirror.
/// Returns `true` when an agent record was added, updated, or removed.
pub fn apply_sync_event(
    core: &TxCore,
    host_name: &str,
    host: &RemoteHost,
    state: &mut RemoteArtifactsMirrorState,
    event: ssh::ArtifactSyncEvent,
) -> bool {
    match event {
        ssh::ArtifactSyncEvent::LiveAgents(agents) => {
            remember_agent_names(state, agents);
            false
        }
        ssh::ArtifactSyncEvent::EndedAgents(agents) => {
            let ended_ids = agents.iter().map(|entry| entry.id.as_str()).collect();
            proxy::close_when_unattached(&Ui::from_core(core), &ended_ids);
            remember_agent_names(state, agents);
            false
        }
        ssh::ArtifactSyncEvent::AgentRecord(agent) => {
            let name_changed = state
                .agent_names
                .insert(agent.id.to_string(), agent.name.clone())
                .as_deref()
                != Some(agent.name.as_str());
            if agent.state == LlmEngineState::Ended {
                let _ = remove_cached_agent(core, host_name, agent.id.as_str());
                proxy::close_when_unattached(
                    &Ui::from_core(core),
                    &BTreeSet::from([agent.id.as_str()]),
                );
            } else {
                let remote_tag = host.effective_tag(host_name);
                let _ = upsert_host_cache_agent(core, host_name, &host.ssh, &remote_tag, *agent);
            }
            if name_changed {
                state.synced_at = tx_core::events::now();
                let _ = write_artifacts_mirror_state(core, host_name, state);
            }
            true
        }
        ssh::ArtifactSyncEvent::Revision {
            id,
            revision,
            filename,
            bytes,
        } => {
            let _ = write_mirrored_revision(core, host_name, &id, revision, &filename, &bytes);
            false
        }
        ssh::ArtifactSyncEvent::Current {
            id,
            filename,
            stamp,
            bytes,
        } => {
            let _ = write_mirrored_current(core, host_name, &id, &filename, &stamp, &bytes);
            false
        }
        ssh::ArtifactSyncEvent::CurrentFromRevision {
            id,
            revision,
            filename,
            stamp,
        } => {
            let _ = copy_mirrored_revision_to_current(
                core, host_name, &id, revision, &filename, &stamp,
            );
            false
        }
        ssh::ArtifactSyncEvent::Record {
            id,
            stamp,
            raw_json,
        } => {
            let _ = write_mirrored_record(core, host_name, &id, &stamp, &raw_json);
            false
        }
        ssh::ArtifactSyncEvent::Removed { id } => {
            remove_mirrored_artifact(core, host_name, &id);
            false
        }
        ssh::ArtifactSyncEvent::Synced | ssh::ArtifactSyncEvent::End => false,
    }
}

/// Reconciles enabled remote hosts concurrently, coalescing overlapping periodic runs via
/// `.sync.lock`. When a host's real-time watcher is connected, periodic runs skip all SSH work
/// until [`RECONCILE_INTERVAL`] has elapsed (and skip artifact mirror reconciliation for 5 min).
pub fn sync_enabled_hosts(
    core: &TxCore,
    filter_host: Option<&str>,
    filter_agent: Option<&str>,
    artifacts_only: bool,
) -> Vec<String> {
    let directory = cache_directory(core);
    let _sync_lock = if !artifacts_only && filter_host.is_none() {
        match acquire_flock(&directory.join(SYNC_LOCK_FILE), false) {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => return Vec::new(),
            Err(_) => None,
        }
    } else {
        None
    };

    let mut enabled_hosts: Vec<(&str, &RemoteHost)> = Vec::new();
    for (host_name, host) in &core.config().remotes {
        if filter_host.is_some_and(|only| only != host_name) {
            continue;
        }
        if !host.enabled {
            stop_artifact_watcher(core, host_name);
            remove_host_cache(&directory, host_name);
            continue;
        }
        enabled_hosts.push((host_name.as_str(), host));
    }

    std::thread::scope(|scope| {
        let handles: Vec<_> = enabled_hosts
            .into_iter()
            .map(|(host_name, host)| {
                let directory = &directory;
                scope.spawn(move || {
                    sync_one_host(
                        core,
                        directory,
                        host_name,
                        host,
                        filter_host.is_some(),
                        filter_agent,
                        artifacts_only,
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    })
}

fn timeline_cache_age(directory: &Path, host_name: &str) -> Option<Duration> {
    let modified = std::fs::metadata(host_timeline_cache_path(directory, host_name))
        .ok()?
        .modified()
        .ok()?;
    SystemTime::now().duration_since(modified).ok()
}

fn sync_one_host(
    core: &TxCore,
    directory: &Path,
    host_name: &str,
    host: &RemoteHost,
    explicit_host: bool,
    filter_agent: Option<&str>,
    artifacts_only: bool,
) -> Vec<String> {
    let mut errors = Vec::new();
    if artifacts_only {
        if read_host_cache(core, host_name).is_none()
            && let Err(error) = refresh_host_agents(core, directory, host_name, host)
        {
            errors.push(format!("tx _remote-sync: {error}"));
            return errors;
        }
        if let Err(error) = sync_host_artifacts(core, host_name, host, filter_agent) {
            errors.push(format!("tx _remote-sync: {host_name}: {error}"));
        }
        ensure_artifact_watcher(core, host_name);
        return errors;
    }

    ensure_artifact_watcher(core, host_name);
    let watcher_connected = is_watcher_connected(core, host_name);
    let timeline_due = explicit_host
        || timeline_cache_age(directory, host_name).is_none_or(|age| age >= RECONCILE_INTERVAL);
    if watcher_connected && !timeline_due && read_host_cache(core, host_name).is_some() {
        return errors;
    }

    match refresh_host_agents(core, directory, host_name, host) {
        Ok(()) => {
            let artifacts_due = read_artifacts_mirror_state(core, host_name).is_none_or(|state| {
                !state.full_synced
                    || tx_core::events::now() - state.synced_at
                        >= ARTIFACTS_RECONCILE_INTERVAL_SECONDS
            });
            if !watcher_connected || artifacts_due {
                let _ = sync_host_artifacts(core, host_name, host, filter_agent);
            }
            if timeline_due
                && let Ok(timeline) = ssh::fetch_timeline_json(host_name, host, 14)
            {
                let _ = write_host_timeline_cache(directory, host_name, &timeline);
            }
        }
        Err(error) => errors.push(format!("tx _remote-sync: {error}")),
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use tx_client::views::REMOTE_AGENT_ID_OPTION;
    use tx_core::Agent;

    fn test_core(temporary: &tempfile::TempDir, host: &str) -> TxCore {
        let directories = tx_core::Directories::under(temporary.path());
        let mut config = tx_core::CoreConfig::new(directories);
        config
            .remotes
            .insert(host.to_owned(), RemoteHost::new("example.host"));
        TxCore::open(config).unwrap()
    }

    fn sample_agent(id: &str, name: &str) -> Agent {
        Agent::from_json(
            &serde_json::json!({
                "version": 2,
                "id": id,
                "name": name,
                "engine": "claude",
                "working_directory": "/remote/repo",
                "roles": [],
                "state": "idle",
                "created_at": 100.0,
                "last_modified_at": 100.0,
                "tags": []
            })
            .to_string(),
        )
        .unwrap()
    }

    #[test]
    fn remove_and_prune_cached_agents_update_host_cache() {
        let temporary = tempfile::tempdir().unwrap();
        let core = test_core(&temporary, "vps");
        upsert_host_cache_agent(&core, "vps", "example.host", "remote:vps", sample_agent("a1", "w1"))
            .unwrap();
        upsert_host_cache_agent(&core, "vps", "example.host", "remote:vps", sample_agent("a2", "w2"))
            .unwrap();

        assert!(remove_cached_agent(&core, "vps", "a1").unwrap());
        assert!(!remove_cached_agent(&core, "vps", "a1").unwrap());
        let remaining = read_host_cache(&core, "vps").unwrap();
        assert_eq!(remaining.agents.len(), 1);
        assert_eq!(remaining.agents[0].agent.id.as_str(), "a2");

        let live = BTreeSet::from(["other".to_owned()]);
        assert!(prune_cached_agents(&core, "vps", &live).unwrap());
        assert!(read_host_cache(&core, "vps").unwrap().agents.is_empty());
    }

    /// A scratch tmux server holding sessions that stand in for open proxies.
    struct ProxyServer {
        core: TxCore,
        ui: Ui,
        _directory: tempfile::TempDir,
    }

    impl ProxyServer {
        /// `None` where tmux is not installed.
        fn start() -> Option<Self> {
            // Directly under /tmp: the socket path has to fit in `sun_path`.
            let directory = tempfile::Builder::new()
                .prefix("txrp")
                .tempdir_in("/tmp")
                .unwrap();
            let core = test_core(&directory, "vps");
            let directories = &core.config().directories;
            std::fs::create_dir_all(&directories.run).unwrap();
            let configuration = core.config().tmux_conf_path();
            std::fs::create_dir_all(configuration.parent().unwrap()).unwrap();
            std::fs::write(&configuration, "").unwrap();
            let ui = Ui::from_core(&core);
            if ui
                .run(&["new-session", "-d", "-s", "home", "sleep", "60"])
                .is_err()
            {
                eprintln!("tmux not available; skipping");
                return None;
            }
            Some(Self {
                core,
                ui,
                _directory: directory,
            })
        }

        fn open_proxy(&self, session: &str, agent_id: &str) {
            self.ui
                .run(&["new-session", "-d", "-s", session, "sleep", "60"])
                .unwrap();
            self.ui
                .set_session_option(session, REMOTE_AGENT_ID_OPTION, agent_id)
                .unwrap();
        }

        fn attach(&self, session: &str) -> std::process::Child {
            let client = self
                .ui
                .command(&["-C", "attach-session", "-t", session])
                .env_remove("TMUX")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let target = format!("={session}:");
            assert!(eventually(|| {
                self.ui
                    .display_message("#{session_attached}", Some(&target))
                    .as_deref()
                    == Some("1")
            }));
            client
        }

        fn apply(&self, event: ssh::ArtifactSyncEvent) {
            apply_sync_event(
                &self.core,
                "vps",
                &RemoteHost::new("example.host"),
                &mut RemoteArtifactsMirrorState::default(),
                event,
            );
        }

        fn closes(&self, session: &str) -> bool {
            eventually(|| !self.ui.has_session(session))
        }
    }

    impl Drop for ProxyServer {
        fn drop(&mut self) {
            self.ui.quiet(&["kill-server"]);
        }
    }

    fn eventually(condition: impl Fn() -> bool) -> bool {
        (0..50).any(|_| {
            let met = condition();
            if !met {
                std::thread::sleep(Duration::from_millis(100));
            }
            met
        })
    }

    fn ended_record(id: &str, name: &str) -> ssh::ArtifactSyncEvent {
        let mut agent = sample_agent(id, name);
        agent.state = LlmEngineState::Ended;
        ssh::ArtifactSyncEvent::AgentRecord(Box::new(agent))
    }

    fn listed_agent(id: &str, name: &str, state: &str) -> ssh::RemoteAgent {
        ssh::RemoteAgent {
            id: id.to_owned(),
            name: name.to_owned(),
            state: state.to_owned(),
            waiting_on: None,
            working_directory: "/remote/repo".to_owned(),
            tags: Vec::new(),
        }
    }

    #[test]
    fn ended_agent_closes_only_its_own_proxy_even_after_a_rename() {
        let Some(server) = ProxyServer::start() else {
            return;
        };
        server.open_proxy("old-name@vps", "a1");
        server.open_proxy("new-name@vps", "a2");

        server.apply(ended_record("a1", "new-name"));

        assert!(server.closes("old-name@vps"));
        assert!(server.ui.has_session("new-name@vps"));
    }

    #[test]
    fn ended_snapshot_closes_proxies_of_agents_that_ended_while_disconnected() {
        let Some(server) = ProxyServer::start() else {
            return;
        };
        server.open_proxy("finished@vps", "a1");
        server.open_proxy("respawned@vps", "a2");

        server.apply(ssh::ArtifactSyncEvent::LiveAgents(vec![listed_agent(
            "a2",
            "respawned",
            "idle",
        )]));
        server.apply(ssh::ArtifactSyncEvent::EndedAgents(vec![
            listed_agent("a1", "finished", "ended"),
            listed_agent("a3", "respawned", "ended"),
        ]));

        assert!(server.closes("finished@vps"));
        assert!(server.ui.has_session("respawned@vps"));
    }

    #[test]
    fn empty_live_snapshot_keeps_proxies_open() {
        let Some(server) = ProxyServer::start() else {
            return;
        };
        server.open_proxy("worker@vps", "a1");

        server.apply(ssh::ArtifactSyncEvent::LiveAgents(Vec::new()));
        server.apply(ssh::ArtifactSyncEvent::EndedAgents(Vec::new()));

        assert!(server.ui.has_session("worker@vps"));
    }

    #[test]
    fn attached_proxy_of_an_ended_agent_closes_once_its_viewer_leaves() {
        let Some(server) = ProxyServer::start() else {
            return;
        };
        server.open_proxy("worker@vps", "a1");
        let mut viewer = server.attach("worker@vps");

        server.apply(ended_record("a1", "worker"));
        std::thread::sleep(Duration::from_millis(500));
        assert!(server.ui.has_session("worker@vps"));

        drop(viewer.stdin.take());
        viewer.wait().unwrap();
        assert!(server.closes("worker@vps"));
    }
}
