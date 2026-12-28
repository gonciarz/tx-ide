//! `tx remote` and `tx _remote-proxy` CLI verbs.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use serde_json::json;
use tx_client::remote::{
    FetchedRemoteArtifact, REMOTE_ARTIFACT_FETCH_VERB, REMOTE_ARTIFACT_OPEN_VERB,
    REMOTE_ARTIFACT_WATCH_VERB, REMOTE_PROXY_VERB, atomic_write_bytes, cache_directory,
    ensure_artifact_watcher, extension_of, is_valid_artifact_id, parse_remote_artifact_bound,
    read_artifacts_mirror_state, remote_artifact_record_path, remote_artifacts_cache_directory,
    remove_host_cache, scan_mirrored_artifacts_manifest, stop_artifact_watcher, unavailable_path,
    watch_connected_path, watch_lock_path, watch_pid_path, write_artifacts_mirror_state,
    write_remote_agent_artifacts_cache,
};
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_client::views::{
    self, BOUND_OPTION, REMOTE_AGENT_ID_OPTION, REMOTE_AGENT_OPTION, REMOTE_HOST_OPTION,
    REMOTE_STATE_OPTION, REMOTE_TAG_OPTION, ViewKind, ViewRequest,
};
use tx_core::host::args::Global;
use tx_core::tmux::AGENT_PANE_OPTION;
use tx_core::{Agent, LlmEngineState, RemoteHost, TxCore, Verb, VerbError, VerbIo};

use crate::availability::{self, noted};
use crate::{config_edit, parse_target, proxy, proxy_session_name, ssh, sync, watch_stop};

const REMOTE_USAGE: &str = "\
usage: tx remote <subcommand> ...

subcommands:
  ls                                             list configured remote hosts and status
  enable <host> | disable <host> | toggle <host> switch a remote host on or off in config.yaml
  agents [<host>] [--ended] [--json]             list agents on enabled remote host(s)
  artifacts <host>:<agent> [--json]              list artifacts touched by a remote agent
  open <host>:<agent> [--show focus|open|attach-to|popup] [--detach]
                                                 open or focus local tmux proxy for a remote agent
  attach <host>:<agent>                          open and attach terminal to a remote agent
  create <host>:<name> [tx create flags...]      create an agent on <host> using its own harness
  send [--via <name> | --from-agent <name>] <host>:<agent> [--] <text...>
                                                 send a message to a remote agent
  interrupt <host>:<agent>                       interrupt a remote agent's turn
  stop <host>:<agent>                            stop a remote agent on its host and close its proxy
  disconnect <host>                              close the SSH control connection for <host>
";

pub struct RemoteVerb;

impl Verb for RemoteVerb {
    fn name(&self) -> &'static str {
        "remote"
    }

    fn usage(&self) -> &'static str {
        "remote [ls|enable|disable|toggle|agents|artifacts|open|attach|create|send|interrupt|stop|disconnect]   manage and open remote agents"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let Some((subcommand, rest)) = argv.split_first() else {
            return list_hosts(core, io);
        };
        match subcommand.as_str() {
            "ls" | "list" => list_hosts(core, io),
            "enable" => set_host_enabled(core, io, rest, Some(true)),
            "disable" => set_host_enabled(core, io, rest, Some(false)),
            "toggle" => set_host_enabled(core, io, rest, None),
            "agents" => list_remote_agents(core, io, rest),
            "artifacts" => list_remote_artifacts(core, io, rest),
            "open" => open_remote_agent(core, io, rest, false),
            "attach" => open_remote_agent(core, io, rest, true),
            "create" => create_remote_agent(core, io, rest),
            "send" => send_remote_message(core, io, rest),
            "interrupt" => interrupt_remote_agent(core, io, rest),
            "stop" => stop_remote_agent(core, io, rest),
            "disconnect" => disconnect_host(core, io, rest),
            "help" | "--help" | "-h" => {
                let _ = write!(io.stdout, "{REMOTE_USAGE}");
                Ok(0)
            }
            other => {
                let _ = writeln!(io.stderr, "tx remote: unknown subcommand {other:?}\n{REMOTE_USAGE}");
                Ok(2)
            }
        }
    }
}

pub struct RemoteProxyVerb;

impl Verb for RemoteProxyVerb {
    fn name(&self) -> &'static str {
        REMOTE_PROXY_VERB
    }

    fn usage(&self) -> &'static str {
        "_remote-proxy (<host> <agent> <agent_id> | <host> <session> --view <local_session>)   local tmux stdio proxy for a remote session (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (host_name, remote_target, local_session, agent_name) = match argv {
            [host_name, agent, agent_id] => (
                host_name.as_str(),
                agent_id.as_str(),
                proxy_session_name(host_name, agent),
                Some(agent.as_str()),
            ),
            [host_name, remote_session, flag, local_session] if flag == "--view" => (
                host_name.as_str(),
                remote_session.as_str(),
                local_session.clone(),
                None,
            ),
            _ => {
                let _ = writeln!(
                    io.stderr,
                    "usage: tx {REMOTE_PROXY_VERB} (<host> <agent> <agent_id> | <host> <session> --view <local_session>)"
                );
                return Ok(2);
            }
        };
        let host = resolve_enabled_host(core, host_name)?;
        proxy::run(
            core,
            host_name,
            &host,
            remote_target,
            &local_session,
            agent_name,
        )
        .map_err(VerbError::Failed)
    }
}

pub struct RemoteArtifactOpenVerb;

impl Verb for RemoteArtifactOpenVerb {
    fn name(&self) -> &'static str {
        REMOTE_ARTIFACT_OPEN_VERB
    }

    fn usage(&self) -> &'static str {
        "_remote-artifact-open <host> <artifact_id>   open a remote diff artifact view on its host (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [host_name, artifact_id] = argv else {
            let _ = writeln!(
                io.stderr,
                "usage: tx {REMOTE_ARTIFACT_OPEN_VERB} <host> <artifact_id>"
            );
            return Ok(2);
        };
        if !is_valid_artifact_id(artifact_id) {
            return Err(VerbError::Failed(format!(
                "invalid remote artifact id {artifact_id:?}"
            )));
        }
        let host = resolve_enabled_host(core, host_name)?;
        let opened = noted(core, host_name, ssh::open_artifact(host_name, &host, artifact_id))
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        if let Err(error) = ssh::where_session(host_name, &host, &opened.view_name) {
            if !opened.already_open {
                let _ = ssh::run_tx(host_name, &host, &["process", "close", &opened.view_name]);
            }
            return Err(VerbError::Failed(error.to_string()));
        }
        let _ = writeln!(io.stdout, "{}", opened.view_name);
        Ok(0)
    }
}

pub struct RemoteSyncVerb;

impl Verb for RemoteSyncVerb {
    fn name(&self) -> &'static str {
        "_remote-sync"
    }

    fn usage(&self) -> &'static str {
        "_remote-sync [--host <host>] [--agent <agent>] [--artifacts-only]   refresh local cache of remote agents and artifacts (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let mut filter_host: Option<&str> = None;
        let mut filter_agent: Option<&str> = None;
        let mut artifacts_only = false;
        let mut index = 0;
        while index < argv.len() {
            match argv[index].as_str() {
                "--host" => {
                    let Some(host) = argv.get(index + 1) else {
                        let _ = writeln!(
                            io.stderr,
                            "usage: tx _remote-sync [--host <host>] [--agent <agent>] [--artifacts-only]"
                        );
                        return Ok(2);
                    };
                    filter_host = Some(host.as_str());
                    index += 2;
                }
                "--agent" => {
                    let Some(agent) = argv.get(index + 1) else {
                        let _ = writeln!(
                            io.stderr,
                            "usage: tx _remote-sync [--host <host>] [--agent <agent>] [--artifacts-only]"
                        );
                        return Ok(2);
                    };
                    filter_agent = Some(agent.as_str());
                    index += 2;
                }
                "--artifacts-only" => {
                    artifacts_only = true;
                    index += 1;
                }
                other => {
                    let _ = writeln!(
                        io.stderr,
                        "tx _remote-sync: unknown argument {other:?}\nusage: tx _remote-sync [--host <host>] [--agent <agent>] [--artifacts-only]"
                    );
                    return Ok(2);
                }
            }
        }
        let errors = sync::sync_enabled_hosts(core, filter_host, filter_agent, artifacts_only);
        for message in &errors {
            let _ = writeln!(io.stderr, "{message}");
        }
        Ok(if errors.is_empty() { 0 } else { 1 })
    }
}

pub struct RemoteArtifactWatchVerb;

impl Verb for RemoteArtifactWatchVerb {
    fn name(&self) -> &'static str {
        REMOTE_ARTIFACT_WATCH_VERB
    }

    fn usage(&self) -> &'static str {
        "_remote-artifact-watch <host>   stream real-time remote artifact updates into local mirror (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [host_name] = argv else {
            let _ = writeln!(io.stderr, "usage: tx {REMOTE_ARTIFACT_WATCH_VERB} <host>");
            return Ok(2);
        };
        let host = resolve_enabled_host(core, host_name)?;
        let lock_path = watch_lock_path(core, host_name);
        let Some(_lock_guard) = sync::acquire_flock(&lock_path, false)
            .map_err(|error| VerbError::Failed(format!("watch lock: {error}")))?
        else {
            return Ok(0);
        };
        watch_stop::install_signal_handlers();

        let pid_path = watch_pid_path(core, host_name);
        let connected_path = watch_connected_path(core, host_name);
        let _ = atomic_write_bytes(&pid_path, format!("{}\n", std::process::id()).as_bytes());

        let mut backoff_seconds: u64 = 1;
        'watch: while !watch_stop::requested() && lock_path.exists() {
            let manifest = scan_mirrored_artifacts_manifest(core, host_name);
            let mut watcher = match ssh::ArtifactWatcher::start(host_name, &host, &manifest) {
                Ok(watcher) => watcher,
                Err(_) => {
                    if !should_keep_watching(core, host_name, &host) {
                        break;
                    }
                    sleep_interruptible(backoff_seconds);
                    backoff_seconds = (backoff_seconds * 2).min(30);
                    continue;
                }
            };
            let mut state = read_artifacts_mirror_state(core, host_name).unwrap_or_default();
            let mut synced_once = false;
            let mut initial_live_ids: Option<BTreeSet<String>> = None;
            loop {
                if watch_stop::requested() || !lock_path.exists() {
                    break;
                }
                match watcher.next_event() {
                    Ok(Some(ssh::ArtifactSyncEvent::End)) | Ok(None) => break,
                    Ok(Some(event)) => {
                        let is_synced = matches!(event, ssh::ArtifactSyncEvent::Synced);
                        if !synced_once
                            && let ssh::ArtifactSyncEvent::LiveAgents(ref agents) = event
                        {
                            initial_live_ids =
                                Some(agents.iter().map(|entry| entry.id.clone()).collect());
                        }
                        let agent_updated =
                            sync::apply_sync_event(core, host_name, &host, &mut state, event);
                        if synced_once && agent_updated {
                            Ui::from_core(core).refresh_labels();
                        }
                        if is_synced {
                            if let Some(live_ids) = initial_live_ids.take() {
                                let _ = sync::prune_cached_agents(core, host_name, &live_ids);
                            }
                            state.full_synced = true;
                            state.synced_at = tx_core::events::now();
                            let _ = write_artifacts_mirror_state(core, host_name, &state);
                            availability::clear(core, host_name);
                            let _ = atomic_write_bytes(&connected_path, b"1\n");
                            Ui::from_core(core).refresh_labels();
                            synced_once = true;
                            backoff_seconds = 1;
                        }
                    }
                    Err(ssh::SshError::Unavailable { reason, .. }) => {
                        availability::record(core, host_name, &reason);
                        break 'watch;
                    }
                    Err(_) => break,
                }
            }
            let _ = std::fs::remove_file(&connected_path);
            drop(watcher);

            if watch_stop::requested() || !lock_path.exists() {
                break;
            }
            if !should_keep_watching(core, host_name, &host) {
                break;
            }
            if synced_once {
                backoff_seconds = 1;
            }
            sleep_interruptible(backoff_seconds);
            backoff_seconds = (backoff_seconds * 2).min(30);
        }

        let _ = std::fs::remove_file(&connected_path);
        let _ = std::fs::remove_file(&pid_path);
        Ok(0)
    }
}

fn sleep_interruptible(seconds: u64) {
    let steps = seconds * 10;
    for _ in 0..steps {
        if watch_stop::requested() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn should_keep_watching(core: &TxCore, host_name: &str, host: &RemoteHost) -> bool {
    if ssh::is_connected(host_name, host) {
        return true;
    }
    let ui = Ui::from_core(core);
    let Ok(open_views) = views::list(&ui) else {
        return false;
    };
    let proxy_suffix = format!("@{host_name}");
    open_views.iter().any(|view| {
        (view.kind == ViewKind::Remote
            && (view.name.ends_with(&proxy_suffix)
                || view
                    .bound
                    .as_deref()
                    .and_then(tx_client::remote::split_target)
                    .is_some_and(|(bound_host, _)| bound_host == host_name)))
            || view
                .bound
                .as_deref()
                .and_then(parse_remote_artifact_bound)
                .is_some_and(|(bound_host, _)| bound_host == host_name)
    })
}

pub struct RemoteArtifactFetchVerb;

impl Verb for RemoteArtifactFetchVerb {
    fn name(&self) -> &'static str {
        REMOTE_ARTIFACT_FETCH_VERB
    }

    fn usage(&self) -> &'static str {
        "_remote-artifact-fetch <host> <artifact_id> [--if-changed]   fetch a remote artifact into local cache (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let mut host_name: Option<&str> = None;
        let mut artifact_id: Option<&str> = None;
        let mut if_changed = false;
        for argument in argv {
            match argument.as_str() {
                "--if-changed" => if_changed = true,
                flag if flag.starts_with('-') => {
                    let _ = writeln!(io.stderr, "tx {REMOTE_ARTIFACT_FETCH_VERB}: unknown flag {flag:?}");
                    return Ok(2);
                }
                value => {
                    if host_name.is_none() {
                        host_name = Some(value);
                    } else if artifact_id.is_none() {
                        artifact_id = Some(value);
                    } else {
                        let _ = writeln!(
                            io.stderr,
                            "usage: tx {REMOTE_ARTIFACT_FETCH_VERB} <host> <artifact_id> [--if-changed]"
                        );
                        return Ok(2);
                    }
                }
            }
        }
        let (Some(host_name), Some(artifact_id)) = (host_name, artifact_id) else {
            let _ = writeln!(
                io.stderr,
                "usage: tx {REMOTE_ARTIFACT_FETCH_VERB} <host> <artifact_id> [--if-changed]"
            );
            return Ok(2);
        };
        if !is_valid_artifact_id(artifact_id) {
            return Err(VerbError::Failed(format!(
                "invalid remote artifact id {artifact_id:?}"
            )));
        }
        let host = resolve_enabled_host(core, host_name)?;
        let artifact_directory = remote_artifacts_cache_directory(core, host_name).join(artifact_id);
        let stamp_path = artifact_directory.join(".stamp");
        let meta_path = artifact_directory.join(".meta.json");

        let cached_meta = if if_changed {
            read_cached_meta(&meta_path)
                .filter(|meta| meta.local_path.is_file())
        } else {
            None
        };
        let held_stamp = if cached_meta.is_some() {
            std::fs::read_to_string(&stamp_path)
                .ok()
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        } else {
            None
        };

        let fetched = ssh::fetch_artifact(host_name, &host, artifact_id, held_stamp.as_deref());
        let transfer = noted(core, host_name, fetched)
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        let fetched = match transfer {
            ssh::RemoteArtifactTransfer::Unchanged { .. } => {
                let mut meta = cached_meta.ok_or_else(|| {
                    VerbError::Failed("remote reported unchanged without local cache".to_owned())
                })?;
                meta.changed = false;
                meta
            }
            ssh::RemoteArtifactTransfer::Changed {
                stamp,
                record,
                content,
            } => {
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
                let local_path = artifact_directory.join(format!("current{extension}"));
                atomic_write_bytes(&local_path, &content)
                    .map_err(|error| VerbError::Failed(format!("write cache: {error}")))?;
                let fetched = FetchedRemoteArtifact {
                    host: host_name.to_owned(),
                    id,
                    kind,
                    title,
                    filename,
                    local_path,
                    changed: true,
                };
                let encoded_meta = serde_json::to_vec(&fetched)
                    .map_err(|error| VerbError::Failed(error.to_string()))?;
                atomic_write_bytes(&meta_path, &encoded_meta)
                    .map_err(|error| VerbError::Failed(format!("write meta: {error}")))?;
                atomic_write_bytes(&stamp_path, stamp.as_bytes())
                    .map_err(|error| VerbError::Failed(format!("write stamp: {error}")))?;
                if let Ok(encoded_record) = serde_json::to_vec_pretty(&record) {
                    let _ = atomic_write_bytes(
                        &remote_artifact_record_path(core, host_name, &fetched.id),
                        &encoded_record,
                    );
                }
                fetched
            }
        };
        let encoded = serde_json::to_string(&fetched)
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        let _ = writeln!(io.stdout, "{encoded}");
        Ok(0)
    }
}

fn read_cached_meta(path: &Path) -> Option<FetchedRemoteArtifact> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn resolve_host<'a>(core: &'a TxCore, host_name: &str) -> Result<&'a RemoteHost, VerbError> {
    core.config().remotes.get(host_name).ok_or_else(|| {
        VerbError::Failed(format!(
            "unknown remote host {host_name:?} (configure it under `remotes:` in config.yaml)"
        ))
    })
}

fn resolve_enabled_host(core: &TxCore, host_name: &str) -> Result<RemoteHost, VerbError> {
    let host = resolve_host(core, host_name)?;
    if !host.enabled {
        return Err(VerbError::Failed(format!(
            "remote host {host_name:?} is disabled (run `tx remote enable {host_name}`)"
        )));
    }
    Ok(host.clone())
}

fn list_hosts(core: &TxCore, io: &mut VerbIo<'_>) -> Result<i32, VerbError> {
    let remotes = &core.config().remotes;
    if remotes.is_empty() {
        let _ = writeln!(
            io.stdout,
            "no remote hosts configured (add `remotes:` entries in `tx config --path`)"
        );
        return Ok(0);
    }
    for (host_name, host) in remotes {
        let enabled = if host.enabled { "enabled" } else { "disabled" };
        let connection = if ssh::is_connected(host_name, host) {
            "connected"
        } else {
            "idle"
        };
        let tag = host.effective_tag(host_name);
        let appname = host
            .appname
            .as_ref()
            .map(|appname| format!("\tappname={appname}"))
            .unwrap_or_default();
        let unavailable = std::fs::read_to_string(unavailable_path(core, host_name))
            .map(|reason| format!("\tunavailable={reason}"))
            .unwrap_or_default();
        let _ = writeln!(
            io.stdout,
            "{host_name}\t{}\t{enabled}\t{connection}\t{tag}{appname}{unavailable}",
            host.ssh
        );
    }
    Ok(0)
}

fn set_host_enabled(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
    target_state: Option<bool>,
) -> Result<i32, VerbError> {
    let [host_name] = argv else {
        let _ = writeln!(io.stderr, "usage: tx remote enable|disable|toggle <host>");
        return Ok(2);
    };
    let host = resolve_host(core, host_name)?;
    let new_enabled = target_state.unwrap_or(!host.enabled);
    let config_path = tx_core::host::setup::config_file(&Global::default(), core.config());
    config_edit::write_remote_enabled(&config_path, host_name, new_enabled)
        .map_err(VerbError::Failed)?;
    if !new_enabled {
        stop_artifact_watcher(core, host_name);
        mark_proxies_disconnected(core, host_name);
        let _ = ssh::disconnect(host_name, host);
        remove_host_cache(&cache_directory(core), host_name);
    }
    let label = if new_enabled { "enabled" } else { "disabled" };
    let _ = writeln!(io.stdout, "{host_name}: {label}");
    Ok(0)
}

fn list_remote_agents(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let mut filter_host: Option<&str> = None;
    let mut ended = false;
    let mut as_json = false;
    for argument in argv {
        match argument.as_str() {
            "--ended" => ended = true,
            "--json" => as_json = true,
            value if value.starts_with('-') => {
                let _ = writeln!(io.stderr, "tx remote agents: unknown flag {value:?}");
                return Ok(2);
            }
            value => {
                if filter_host.replace(value).is_some() {
                    let _ = writeln!(io.stderr, "usage: tx remote agents [<host>] [--ended] [--json]");
                    return Ok(2);
                }
            }
        }
    }

    let targets: Vec<(&str, &RemoteHost)> = match filter_host {
        Some(host_name) => {
            let host = resolve_host(core, host_name)?;
            if !host.enabled {
                return Err(VerbError::Failed(format!(
                    "remote host {host_name:?} is disabled (run `tx remote enable {host_name}`)"
                )));
            }
            vec![(host_name, host)]
        }
        None => core
            .config()
            .remotes
            .iter()
            .filter(|(_, host)| host.enabled)
            .map(|(name, host)| (name.as_str(), host))
            .collect(),
    };

    let mut json_rows = Vec::new();
    let mut had_error = false;
    for (host_name, host) in targets {
        match noted(core, host_name, ssh::list_agents(host_name, host, ended)) {
            Ok(agents) => {
                for agent in agents {
                    let tags = &agent.tags;
                    let qualified = format!("{host_name}:{}", agent.name);
                    if as_json {
                        json_rows.push(json!({
                            "host": host_name,
                            "target": qualified,
                            "id": agent.id,
                            "name": agent.name,
                            "state": agent.state,
                            "waiting_on": agent.waiting_on,
                            "working_directory": agent.working_directory,
                            "tags": tags,
                        }));
                    } else {
                        let state_text = match (
                            agent.state.as_str(),
                            agent.waiting_on.and_then(tx_core::WaitingOn::summary),
                        ) {
                            ("waiting", Some(summary)) => format!("waiting · {summary}"),
                            _ => agent.state.clone(),
                        };
                        let _ = writeln!(
                            io.stdout,
                            "{qualified}\t{state_text}\t{}\t{}",
                            tags.join(","),
                            agent.working_directory
                        );
                    }
                }
            }
            Err(error) => {
                had_error = true;
                let _ = writeln!(io.stderr, "tx remote: {error}");
            }
        }
    }

    if as_json {
        let serialized = serde_json::to_string_pretty(&json_rows)
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        let _ = writeln!(io.stdout, "{serialized}");
    }
    Ok(if had_error { 1 } else { 0 })
}

fn list_remote_artifacts(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
) -> Result<i32, VerbError> {
    let mut target_token: Option<&str> = None;
    let mut as_json = false;
    for argument in argv {
        match argument.as_str() {
            "--json" => as_json = true,
            value if value.starts_with('-') => {
                let _ = writeln!(io.stderr, "tx remote artifacts: unknown flag {value:?}");
                return Ok(2);
            }
            value => {
                if target_token.replace(value).is_some() {
                    let _ = writeln!(
                        io.stderr,
                        "usage: tx remote artifacts <host>:<agent> [--json]"
                    );
                    return Ok(2);
                }
            }
        }
    }
    let Some(target_token) = target_token else {
        let _ = writeln!(
            io.stderr,
            "usage: tx remote artifacts <host>:<agent> [--json]"
        );
        return Ok(2);
    };
    let (host_name, agent) = parse_target(target_token).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;
    let payload = noted(core, host_name, ssh::list_agent_artifacts(host_name, &host, agent))
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    let _ = write_remote_agent_artifacts_cache(core, host_name, agent, &payload);
    ensure_artifact_watcher(core, host_name);
    if as_json {
        let serialized = serde_json::to_string_pretty(&payload)
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        let _ = writeln!(io.stdout, "{serialized}");
    } else if payload.artifacts.is_empty() {
        let _ = writeln!(io.stdout, "no artifacts of {agent} on {host_name}");
    } else {
        for artifact in &payload.artifacts {
            let short_id: String = artifact.id.chars().take(8).collect();
            let _ = writeln!(
                io.stdout,
                "{short_id}\t{}\t{}\t{}",
                artifact.kind,
                artifact.display_name(),
                artifact.authors.join(",")
            );
        }
    }
    Ok(0)
}

fn open_remote_agent(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
    direct_attach: bool,
) -> Result<i32, VerbError> {
    let mut target_token: Option<&str> = None;
    let mut show_mode = Show::Open;
    let mut detach = false;
    let mut index = 0;
    while index < argv.len() {
        match argv[index].as_str() {
            "--show" => {
                let Some(value) = argv.get(index + 1) else {
                    let _ = writeln!(io.stderr, "tx remote open: --show requires focus|open|attach-to|popup");
                    return Ok(2);
                };
                show_mode = Show::parse(value).ok_or_else(|| {
                    VerbError::Failed(format!(
                        "unknown --show mode {value:?} (expected focus, open, attach-to or popup)"
                    ))
                })?;
                index += 2;
            }
            "--detach" => {
                detach = true;
                index += 1;
            }
            value if value.starts_with('-') => {
                let _ = writeln!(io.stderr, "tx remote open: unknown flag {value:?}");
                return Ok(2);
            }
            value => {
                if target_token.replace(value).is_some() {
                    let _ = writeln!(
                        io.stderr,
                        "usage: tx remote open <host>:<agent> [--show focus|open|attach-to|popup] [--detach]"
                    );
                    return Ok(2);
                }
                index += 1;
            }
        }
    }
    let Some(target_token) = target_token else {
        let _ = writeln!(
            io.stderr,
            "usage: tx remote open <host>:<agent> [--show focus|open|attach-to|popup] [--detach]"
        );
        return Ok(2);
    };
    let (host_name, agent) = parse_target(target_token).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;

    let ui = Ui::from_core(core);
    let session = proxy_session_name(host_name, agent);
    open_proxy(core, io, &ui, host_name, &host, agent)?;

    if !detach && ui.inside() {
        let pane = std::env::var("TMUX_PANE").ok();
        let client = pane
            .as_deref()
            .and_then(|pane_id| ui.client_for_pane(pane_id))
            .or_else(|| ui.display_message("#{client_name}", None));
        if let Some(client) = client {
            ui.show_session(&client, show_mode, &session, pane.as_deref())
                .map_err(VerbError::Failed)?;
            return Ok(0);
        }
    }

    if !detach && direct_attach {
        let error = ui.attach_exec(&format!("={session}"));
        return Err(VerbError::Failed(format!("cannot attach tmux: {error}")));
    }

    let _ = writeln!(io.stdout, "{session}");
    Ok(0)
}

/// Makes `<agent>@<host>` the proxy of the agent that has the name `agent` on its host now. Another
/// agent's proxy under that session name is moved, never reused.
fn open_proxy(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    ui: &Ui,
    host_name: &str,
    host: &RemoteHost,
    agent: &str,
) -> Result<(), VerbError> {
    let session = proxy_session_name(host_name, agent);
    let record = match noted(core, host_name, ssh::show_agent(host_name, host, agent)) {
        Ok(record) => record,
        // An open proxy still has the scrollback to read while its host can't be asked.
        Err(error @ (ssh::SshError::Unreachable { .. } | ssh::SshError::Unavailable { .. }))
            if ui.has_session(&session) =>
        {
            let _ = writeln!(
                io.stderr,
                "tx remote open: could not check who is named {agent} now, opening the proxy that is there: {error}"
            );
            return Ok(());
        }
        Err(error) => return Err(VerbError::Failed(error.to_string())),
    };

    // Step aside to an id first: two agents may have swapped names.
    let displaced_id = ui
        .session_option(&session, REMOTE_AGENT_ID_OPTION)
        .filter(|agent_id| agent_id != record.id.as_str());
    if let Some(agent_id) = &displaced_id {
        rename_proxy(ui, &session, host_name, agent_id)?;
    }
    let renamed_proxy = proxy::find(ui, record.id.as_str()).filter(|_| record.name == agent);
    let opened = if ui.has_session(&session) {
        Ok(())
    } else if let Some(renamed_proxy) = renamed_proxy {
        rename_proxy(ui, &renamed_proxy, host_name, agent)
    } else {
        create_proxy(core, ui, host_name, host, agent, &record)
    };
    if let Some(agent_id) = displaced_id {
        settle_displaced_proxy(core, ui, host_name, host, &agent_id)?;
    }
    opened
}

fn create_proxy(
    core: &TxCore,
    ui: &Ui,
    host_name: &str,
    host: &RemoteHost,
    agent: &str,
    record: &Agent,
) -> Result<(), VerbError> {
    if record.state == LlmEngineState::Ended {
        return Err(VerbError::Failed(format!("{host_name}:{agent} is not running")));
    }
    let session = proxy_session_name(host_name, agent);
    let argv = tx_argv(core, &["_remote-proxy", host_name, agent, record.id.as_str()]);
    let remote_tag = host.effective_tag(host_name);
    let working_directory = core.config().directories.data.clone();
    views::open(
        ui,
        &ViewRequest {
            name: &session,
            kind: ViewKind::Remote,
            program: &argv[0],
            arguments: &argv[1..],
            working_directory: &working_directory,
            tags: &record.tags,
            parent_id: None,
            bound: None,
        },
    )
    .map_err(|error| VerbError::Failed(error.to_string()))?;

    // The proxy's pane is the agent's pane here, so the scroll keys treat it as one.
    let pane = ui
        .display_message("#{pane_id}", Some(&format!("={session}:")))
        .ok_or_else(|| VerbError::Failed(format!("{session} closed as it opened")))?;
    for (option, value) in [
        (AGENT_PANE_OPTION, pane.as_str()),
        (REMOTE_HOST_OPTION, host_name),
        (REMOTE_AGENT_ID_OPTION, record.id.as_str()),
        (REMOTE_TAG_OPTION, remote_tag.as_str()),
    ] {
        ui.set_session_option(&session, option, value)
            .map_err(|error| VerbError::Failed(error.to_string()))?;
    }
    name_proxy(ui, host_name, agent)
}

/// Writes on the proxy `<agent>@<host>` everything that names its agent.
fn name_proxy(ui: &Ui, host_name: &str, agent: &str) -> Result<(), VerbError> {
    let session = proxy_session_name(host_name, agent);
    let target = format!("{host_name}:{agent}");
    for (option, value) in [
        (REMOTE_AGENT_OPTION, agent),
        (BOUND_OPTION, target.as_str()),
        ("@tx-name", target.as_str()),
    ] {
        ui.set_session_option(&session, option, value)
            .map_err(|error| VerbError::Failed(error.to_string()))?;
    }
    Ok(())
}

fn rename_proxy(ui: &Ui, session: &str, host_name: &str, agent: &str) -> Result<(), VerbError> {
    views::rename(ui, session, &proxy_session_name(host_name, agent))
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    name_proxy(ui, host_name, agent)
}

/// Gives a proxy that stepped aside the name its agent has now, or lets it close once nobody
/// is attached if that agent ended.
fn settle_displaced_proxy(
    core: &TxCore,
    ui: &Ui,
    host_name: &str,
    host: &RemoteHost,
    agent_id: &str,
) -> Result<(), VerbError> {
    // A host that can't tell leaves the proxy under the id, where it still works.
    let Ok(record) = noted(core, host_name, ssh::show_agent(host_name, host, agent_id)) else {
        return Ok(());
    };
    if record.state == LlmEngineState::Ended {
        proxy::close_when_unattached(ui, &BTreeSet::from([agent_id]));
    } else if !ui.has_session(&proxy_session_name(host_name, &record.name)) {
        let session = proxy_session_name(host_name, agent_id);
        rename_proxy(ui, &session, host_name, &record.name)?;
    }
    Ok(())
}

fn create_remote_agent(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let Some((target_token, rest)) = argv.split_first() else {
        let _ = writeln!(
            io.stderr,
            "usage: tx remote create <host>:<name> --cwd <remote-dir> --prompt <text> [flags...]"
        );
        return Ok(2);
    };
    let (host_name, agent_name) = parse_target(target_token).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;
    let mut forwarded = Vec::with_capacity(2 + rest.len());
    forwarded.push("create");
    forwarded.push(agent_name);
    for argument in rest {
        forwarded.push(argument.as_str());
    }
    forward_verb(core, io, host_name, &host, &forwarded)
}

#[derive(Debug, PartialEq, Eq)]
enum SendOrigin<'a> {
    User,
    Via(&'a str),
    FromAgent(&'a str),
}

struct SendArguments<'a> {
    origin: SendOrigin<'a>,
    no_wait: bool,
    target: &'a str,
    rest: &'a [String],
}

fn parse_send_arguments(argv: &[String]) -> Result<SendArguments<'_>, &'static str> {
    const USAGE: &str = "usage: tx remote send [--via <name> | --from-agent <name>] [--no-wait] <host>:<agent> [--] <text...>";
    let mut origin = SendOrigin::User;
    let mut no_wait = false;
    let mut remaining = argv;
    loop {
        match remaining.first().map(String::as_str) {
            Some("--via") => {
                if !matches!(origin, SendOrigin::User) {
                    return Err(USAGE);
                }
                let Some(name) = remaining
                    .get(1)
                    .map(String::as_str)
                    .filter(|name| !name.is_empty())
                else {
                    return Err(USAGE);
                };
                origin = SendOrigin::Via(name);
                remaining = &remaining[2..];
            }
            Some("--from-agent") => {
                if !matches!(origin, SendOrigin::User) {
                    return Err(USAGE);
                }
                let Some(name) = remaining
                    .get(1)
                    .map(String::as_str)
                    .filter(|name| !name.is_empty())
                else {
                    return Err(USAGE);
                };
                origin = SendOrigin::FromAgent(name);
                remaining = &remaining[2..];
            }
            Some("--no-wait") => {
                no_wait = true;
                remaining = &remaining[1..];
            }
            _ => break,
        }
    }
    let Some((target, rest)) = remaining.split_first() else {
        return Err(USAGE);
    };
    let has_message = match rest.first().map(String::as_str) {
        Some("--") => rest.len() > 1,
        Some(_) => true,
        None => false,
    };
    if !has_message {
        return Err(USAGE);
    }
    Ok(SendArguments {
        origin,
        no_wait,
        target: target.as_str(),
        rest,
    })
}

fn build_forwarded_send_arguments<'a>(
    agent: &'a str,
    origin: &SendOrigin<'a>,
    no_wait: bool,
    rest: &'a [String],
) -> Vec<&'a str> {
    let flag_words = usize::from(!matches!(origin, SendOrigin::User)) * 2 + usize::from(no_wait);
    let mut forwarded = Vec::with_capacity(2 + flag_words + rest.len());
    forwarded.push("send");
    match origin {
        SendOrigin::User => {}
        SendOrigin::Via(label) => {
            forwarded.push("--via");
            forwarded.push(label);
        }
        SendOrigin::FromAgent(name) => {
            forwarded.push("--from-agent");
            forwarded.push(name);
        }
    }
    if no_wait {
        forwarded.push("--no-wait");
    }
    forwarded.push(agent);
    for argument in rest {
        forwarded.push(argument.as_str());
    }
    forwarded
}

fn send_remote_message(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let parsed = match parse_send_arguments(argv) {
        Ok(parsed) => parsed,
        Err(usage) => {
            let _ = writeln!(io.stderr, "{usage}");
            return Ok(2);
        }
    };
    let (host_name, agent) = parse_target(parsed.target).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;
    let forwarded =
        build_forwarded_send_arguments(agent, &parsed.origin, parsed.no_wait, parsed.rest);
    forward_verb(core, io, host_name, &host, &forwarded)
}

/// The host and agent of a verb whose only argument is `<host>:<agent>`; `None` once the usage
/// has been printed.
fn resolve_single_target<'a>(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &'a [String],
    verb: &str,
) -> Result<Option<(&'a str, RemoteHost, &'a str)>, VerbError> {
    let [target_token] = argv else {
        let _ = writeln!(io.stderr, "usage: tx remote {verb} <host>:<agent>");
        return Ok(None);
    };
    let (host_name, agent) = parse_target(target_token).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;
    Ok(Some((host_name, host, agent)))
}

fn interrupt_remote_agent(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
) -> Result<i32, VerbError> {
    let Some((host_name, host, agent)) = resolve_single_target(core, io, argv, "interrupt")? else {
        return Ok(2);
    };
    forward_verb(core, io, host_name, &host, &["interrupt", agent])
}

fn stop_remote_agent(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
) -> Result<i32, VerbError> {
    let Some((host_name, host, agent)) = resolve_single_target(core, io, argv, "stop")? else {
        return Ok(2);
    };
    let record = noted(core, host_name, ssh::show_agent(host_name, &host, agent))
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    let ended_at = if record.state == LlmEngineState::Ended {
        let _ = writeln!(io.stdout, "{}\tended", record.id);
        record.ended_at.unwrap_or_else(tx_core::events::now)
    } else {
        let status = forward_verb(core, io, host_name, &host, &["stop", record.id.as_str()])?;
        if status != 0 {
            return Ok(status);
        }
        tx_core::events::now()
    };
    let _ = tx_client::remote::mark_cached_agent_ended(core, host_name, &record.id, ended_at);
    proxy::close(&Ui::from_core(core), record.id.as_str());
    Ok(0)
}

fn forward_verb(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    host_name: &str,
    host: &RemoteHost,
    arguments: &[&str],
) -> Result<i32, VerbError> {
    let output = noted(core, host_name, ssh::run_tx(host_name, host, arguments))
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    let _ = io.stdout.write_all(&output.stdout);
    let _ = io.stderr.write_all(&output.stderr);
    if output.status.success() {
        ensure_artifact_watcher(core, host_name);
    }
    Ok(output.status.code().unwrap_or(1))
}

fn mark_proxies_disconnected(core: &TxCore, host_name: &str) {
    let ui = Ui::from_core(core);
    for session in ui.live_targets().into_keys() {
        if ui.session_option(&session, REMOTE_HOST_OPTION).as_deref() == Some(host_name) {
            let _ = ui.set_session_option(&session, REMOTE_STATE_OPTION, "disconnected");
        }
    }
}

fn disconnect_host(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let [host_name] = argv else {
        let _ = writeln!(io.stderr, "usage: tx remote disconnect <host>");
        return Ok(2);
    };
    let host = resolve_host(core, host_name)?;
    stop_artifact_watcher(core, host_name);
    mark_proxies_disconnected(core, host_name);
    let closed = ssh::disconnect(host_name, host)
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    if closed {
        let _ = writeln!(io.stdout, "{host_name}: disconnected");
    } else {
        let _ = writeln!(io.stdout, "{host_name}: not connected");
    }
    Ok(0)
}

fn tx_argv(core: &TxCore, verb_arguments: &[&str]) -> Vec<String> {
    let mut argv = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    argv.extend(core.config().cli_arguments());
    argv.extend(verb_arguments.iter().map(|argument| (*argument).to_owned()));
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn parses_send_arguments_with_and_without_via() {
        let plain = strings(&["studio:agent", "--", "hello world"]);
        let parsed = parse_send_arguments(&plain).unwrap();
        assert_eq!(parsed.origin, SendOrigin::User);
        assert!(!parsed.no_wait);
        assert_eq!(parsed.target, "studio:agent");
        assert_eq!(
            build_forwarded_send_arguments("agent", &parsed.origin, parsed.no_wait, parsed.rest),
            vec!["send", "agent", "--", "hello world"]
        );

        let with_via = strings(&["--via", "studio--plan", "studio:agent", "--", "question"]);
        let parsed = parse_send_arguments(&with_via).unwrap();
        assert_eq!(parsed.origin, SendOrigin::Via("studio--plan"));
        assert_eq!(parsed.target, "studio:agent");
        assert_eq!(
            build_forwarded_send_arguments("agent", &parsed.origin, parsed.no_wait, parsed.rest),
            vec!["send", "--via", "studio--plan", "agent", "--", "question"]
        );

        let from_agent = strings(&[
            "--from-agent",
            "local-a",
            "--no-wait",
            "studio:agent",
            "--",
            "peer hi",
        ]);
        let parsed = parse_send_arguments(&from_agent).unwrap();
        assert_eq!(parsed.origin, SendOrigin::FromAgent("local-a"));
        assert!(parsed.no_wait);
        assert_eq!(parsed.target, "studio:agent");
        assert_eq!(
            build_forwarded_send_arguments("agent", &parsed.origin, parsed.no_wait, parsed.rest),
            vec![
                "send",
                "--from-agent",
                "local-a",
                "--no-wait",
                "agent",
                "--",
                "peer hi"
            ]
        );
    }

    #[test]
    fn rejects_incomplete_send_arguments() {
        for bad in [
            strings(&[]),
            strings(&["--via"]),
            strings(&["--via", ""]),
            strings(&["--via", "plan.md"]),
            strings(&["--via", "plan.md", "studio:agent"]),
            strings(&["--via", "plan.md", "studio:agent", "--"]),
            strings(&["--from-agent"]),
            strings(&["--from-agent", ""]),
            strings(&["--from-agent", "local-a", "studio:agent"]),
            strings(&["--from-agent", "local-a", "studio:agent", "--"]),
            strings(&["studio:agent"]),
            strings(&["studio:agent", "--"]),
        ] {
            assert!(parse_send_arguments(&bad).is_err(), "{bad:?}");
        }
    }
}
