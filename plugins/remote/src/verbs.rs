//! `tx remote` and `tx _remote-proxy` CLI verbs.

use serde_json::json;
use tx_client::remote::{
    CachedRemoteAgent, HostCache, cache_directory, remove_host_cache, write_host_cache,
    write_host_timeline_cache,
};
use tx_client::show::Show;
use tx_client::tmux::Ui;
use tx_client::views::{
    self, REMOTE_AGENT_OPTION, REMOTE_HOST_OPTION, REMOTE_STATE_OPTION, REMOTE_TAG_OPTION,
    ViewKind, ViewRequest,
};
use tx_core::host::args::Global;
use tx_core::{RemoteHost, TxCore, Verb, VerbError, VerbIo};

use crate::{config_edit, parse_target, proxy, proxy_session_name, ssh};

const REMOTE_USAGE: &str = "\
usage: tx remote <subcommand> ...

subcommands:
  ls                                             list configured remote hosts and status
  enable <host> | disable <host> | toggle <host> switch a remote host on or off in config.yaml
  agents [<host>] [--ended] [--json]             list agents on enabled remote host(s)
  open <host>:<agent> [--show focus|attach-to|popup] [--detach]
                                                 open or focus local tmux proxy for a remote agent
  attach <host>:<agent>                          open and attach terminal to a remote agent
  create <host>:<name> [tx create flags...]      create an agent on <host> using its own harness
  send <host>:<agent> [--] <text...>             send a message to a remote agent
  interrupt <host>:<agent>                       interrupt a remote agent's turn
  stop <host>:<agent>                            stop a remote agent on its host
  disconnect <host>                              close the SSH control connection for <host>
";

pub struct RemoteVerb;

impl Verb for RemoteVerb {
    fn name(&self) -> &'static str {
        "remote"
    }

    fn usage(&self) -> &'static str {
        "remote [ls|enable|disable|toggle|agents|open|attach|create|send|interrupt|stop|disconnect]   manage and open remote agents"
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
            "open" => open_remote_agent(core, io, rest, false),
            "attach" => open_remote_agent(core, io, rest, true),
            "create" => create_remote_agent(core, io, rest),
            "send" => send_remote_message(core, io, rest),
            "interrupt" => forward_single_target(core, io, rest, "interrupt"),
            "stop" => forward_single_target(core, io, rest, "stop"),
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
        "_remote-proxy"
    }

    fn usage(&self) -> &'static str {
        "_remote-proxy <host> <agent>   local tmux stdio proxy for a remote agent (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [host_name, agent] = argv else {
            let _ = writeln!(io.stderr, "usage: tx _remote-proxy <host> <agent>");
            return Ok(2);
        };
        let host = resolve_enabled_host(core, host_name)?;
        proxy::run(core, host_name, &host, agent).map_err(VerbError::Failed)
    }
}

pub struct RemoteSyncVerb;

impl Verb for RemoteSyncVerb {
    fn name(&self) -> &'static str {
        "_remote-sync"
    }

    fn usage(&self) -> &'static str {
        "_remote-sync [--host <host>]   refresh local cache of remote agents (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let filter_host = match argv {
            [] => None,
            [flag, host] if flag == "--host" => Some(host.as_str()),
            _ => {
                let _ = writeln!(io.stderr, "usage: tx _remote-sync [--host <host>]");
                return Ok(2);
            }
        };
        let directory = cache_directory(core);
        let run_directory = &core.config().directories.run;
        let mut had_error = false;
        for (host_name, host) in &core.config().remotes {
            if filter_host.is_some_and(|only| only != host_name) {
                continue;
            }
            if !host.enabled {
                remove_host_cache(&directory, host_name);
                continue;
            }
            match ssh::list_full_agents(run_directory, host_name, host) {
                Ok(records) => {
                    let remote_tag = host.effective_tag(host_name);
                    let agents = records
                        .into_iter()
                        .map(|agent| CachedRemoteAgent {
                            host: host_name.clone(),
                            target: format!("{host_name}:{}", agent.name),
                            remote_tag: remote_tag.clone(),
                            agent,
                        })
                        .collect();
                    let cache = HostCache {
                        host: host_name.clone(),
                        ssh: host.ssh.clone(),
                        fetched_at: tx_core::events::now(),
                        agents,
                    };
                    if let Err(error) = write_host_cache(&directory, &cache) {
                        had_error = true;
                        let _ = writeln!(io.stderr, "tx _remote-sync: {host_name}: {error}");
                    }
                    // Best-effort: hosts without the timeline plugin keep working for agent sync.
                    if let Ok(timeline) = ssh::fetch_timeline_json(run_directory, host_name, host, 14) {
                        let _ = write_host_timeline_cache(&directory, host_name, &timeline);
                    }
                }
                Err(error) => {
                    had_error = true;
                    let _ = writeln!(io.stderr, "tx _remote-sync: {error}");
                }
            }
        }
        Ok(if had_error { 1 } else { 0 })
    }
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
    let run_directory = &core.config().directories.run;
    for (host_name, host) in remotes {
        let enabled = if host.enabled { "enabled" } else { "disabled" };
        let connection = if ssh::is_connected(run_directory, host_name, host) {
            "connected"
        } else {
            "idle"
        };
        let tag = host.effective_tag(host_name);
        let _ = writeln!(
            io.stdout,
            "{host_name}\t{}\t{enabled}\t{connection}\t{tag}",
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
        let _ = ssh::disconnect(&core.config().directories.run, host_name, host);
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

    let run_directory = &core.config().directories.run;
    let mut json_rows = Vec::new();
    let mut had_error = false;
    for (host_name, host) in targets {
        let remote_tag = host.effective_tag(host_name);
        match ssh::list_agents(run_directory, host_name, host, ended) {
            Ok(agents) => {
                for agent in agents {
                    let mut tags = vec![remote_tag.clone()];
                    for tag in &agent.tags {
                        if tag != &remote_tag {
                            tags.push(tag.clone());
                        }
                    }
                    let qualified = format!("{host_name}:{}", agent.name);
                    if as_json {
                        json_rows.push(json!({
                            "host": host_name,
                            "target": qualified,
                            "id": agent.id,
                            "name": agent.name,
                            "state": agent.state,
                            "idle_reason": agent.idle_reason,
                            "working_directory": agent.working_directory,
                            "tags": tags,
                        }));
                    } else {
                        let _ = writeln!(
                            io.stdout,
                            "{qualified}\t{}\t{}\t{}",
                            agent.state,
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

fn open_remote_agent(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
    direct_attach: bool,
) -> Result<i32, VerbError> {
    let mut target_token: Option<&str> = None;
    let mut show_mode = Show::Focus;
    let mut detach = false;
    let mut index = 0;
    while index < argv.len() {
        match argv[index].as_str() {
            "--show" => {
                let Some(value) = argv.get(index + 1) else {
                    let _ = writeln!(io.stderr, "tx remote open: --show requires focus|attach-to|popup");
                    return Ok(2);
                };
                show_mode = Show::parse(value).ok_or_else(|| {
                    VerbError::Failed(format!(
                        "unknown --show mode {value:?} (expected focus, attach-to or popup)"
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
                        "usage: tx remote open <host>:<agent> [--show focus|attach-to|popup] [--detach]"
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
            "usage: tx remote open <host>:<agent> [--show focus|attach-to|popup] [--detach]"
        );
        return Ok(2);
    };
    let (host_name, agent) = parse_target(target_token).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;

    let ui = Ui::from_core(core);
    let session = proxy_session_name(host_name, agent);
    if !ui.has_session(&session) {
        // Validate the remote agent is live before creating a local proxy session.
        ssh::where_agent(&core.config().directories.run, host_name, &host, agent)
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        let argv = tx_argv(core, &["_remote-proxy", host_name, agent]);
        let remote_tag = host.effective_tag(host_name);
        let tags = vec![remote_tag.clone()];
        let working_directory = core.config().directories.data.clone();
        views::open(
            &ui,
            &ViewRequest {
                name: &session,
                kind: ViewKind::Remote,
                program: &argv[0],
                arguments: &argv[1..],
                working_directory: &working_directory,
                tags: &tags,
                parent_id: None,
                bound: Some(&format!("{host_name}:{agent}")),
            },
        )
        .map_err(|error| VerbError::Failed(error.to_string()))?;

        let display_name = format!("{host_name}:{agent}");
        for (option, value) in [
            (REMOTE_HOST_OPTION, host_name),
            (REMOTE_AGENT_OPTION, agent),
            (REMOTE_TAG_OPTION, remote_tag.as_str()),
            (REMOTE_STATE_OPTION, "connecting"),
            ("@tx-name", display_name.as_str()),
        ] {
            ui.set_session_option(&session, option, value)
                .map_err(|error| VerbError::Failed(error.to_string()))?;
        }
    }

    if !detach
        && ui.inside()
        && let Some(client) = ui.display_message("#{client_name}", None)
    {
        let pane = std::env::var("TMUX_PANE").ok();
        ui.show_session(&client, show_mode, &session, pane.as_deref())
            .map_err(VerbError::Failed)?;
        return Ok(0);
    }

    if !detach && direct_attach {
        let error = ui.attach_exec(&format!("={session}"));
        return Err(VerbError::Failed(format!("cannot attach tmux: {error}")));
    }

    let _ = writeln!(io.stdout, "{session}");
    Ok(0)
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
    let output = ssh::run_tx(&core.config().directories.run, host_name, &host, &forwarded)
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    let _ = io.stdout.write_all(&output.stdout);
    let _ = io.stderr.write_all(&output.stderr);
    Ok(output.status.code().unwrap_or(1))
}

fn send_remote_message(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let Some((target_token, rest)) = argv.split_first() else {
        let _ = writeln!(io.stderr, "usage: tx remote send <host>:<agent> [--] <text...>");
        return Ok(2);
    };
    if rest.is_empty() {
        let _ = writeln!(io.stderr, "usage: tx remote send <host>:<agent> [--] <text...>");
        return Ok(2);
    }
    let (host_name, agent) = parse_target(target_token).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;
    let mut forwarded = Vec::with_capacity(2 + rest.len());
    forwarded.push("send");
    forwarded.push(agent);
    for argument in rest {
        forwarded.push(argument.as_str());
    }
    let output = ssh::run_tx(&core.config().directories.run, host_name, &host, &forwarded)
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    let _ = io.stdout.write_all(&output.stdout);
    let _ = io.stderr.write_all(&output.stderr);
    Ok(output.status.code().unwrap_or(1))
}

fn forward_single_target(
    core: &TxCore,
    io: &mut VerbIo<'_>,
    argv: &[String],
    verb: &str,
) -> Result<i32, VerbError> {
    let [target_token] = argv else {
        let _ = writeln!(io.stderr, "usage: tx remote {verb} <host>:<agent>");
        return Ok(2);
    };
    let (host_name, agent) = parse_target(target_token).map_err(VerbError::Failed)?;
    let host = resolve_enabled_host(core, host_name)?;
    let output = ssh::run_tx(&core.config().directories.run, host_name, &host, &[verb, agent])
        .map_err(|error| VerbError::Failed(error.to_string()))?;
    let _ = io.stdout.write_all(&output.stdout);
    let _ = io.stderr.write_all(&output.stderr);
    Ok(output.status.code().unwrap_or(1))
}

fn disconnect_host(core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
    let [host_name] = argv else {
        let _ = writeln!(io.stderr, "usage: tx remote disconnect <host>");
        return Ok(2);
    };
    let host = resolve_host(core, host_name)?;
    let closed = ssh::disconnect(&core.config().directories.run, host_name, host)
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
