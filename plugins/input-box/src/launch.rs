//! Opens and closes the in-session `input-box` window inside an agent's own tmux session
//! (local agent or remote proxy `<agent>@<host>`).
//!
//! No wrapper session and no private tmux server are created: Window 1 holds the untouched agent
//! pane (`@tx-agent-pane`), and Window 2 (`input-box`) holds `_input-box-viewer` and
//! `_input-box-editor` talking directly to Window 1 on tx's own tmux server.

use std::path::PathBuf;

use tx_client::remote::{cached_agents, proxy_session_name, split_target};
use tx_client::tmux::Ui;
use tx_client::views::{REMOTE_AGENT_OPTION, REMOTE_HOST_OPTION};
use tx_core::tmux::AGENT_PANE_OPTION;
use tx_core::{Agent, ListFilter, TxCore};

use crate::tmux_cmd::{TmuxServer, shell_quote};
use crate::{Position, Settings};

pub const INPUT_BOX_WINDOW_OPTION: &str = "@tx-input-box";
pub const BOX_WINDOW_OPTION: &str = "@tx-input-box-win";
pub const COMPOSER_PANE_OPTION: &str = "@tx-input-box-composer";

const BOX_WINDOW_NAME: &str = "input-box";

/// Resolved target session (local agent or remote proxy `<agent>@<host>`) that can host an
/// in-session `input-box` window.
pub struct BoxTarget {
    pub session_name: String,
    pub agent_id: String,
    pub engine: String,
    pub working_directory: PathBuf,
}

impl BoxTarget {
    pub fn from_agent(agent: &Agent) -> Self {
        Self {
            session_name: agent.name.clone(),
            agent_id: agent.id.as_str().to_owned(),
            engine: agent.engine.as_str().to_owned(),
            working_directory: agent.working_directory.clone(),
        }
    }
}

/// Resolves a live remote proxy tmux session (`@tx-remote-host` + `@tx-remote-agent`) into a
/// [`BoxTarget`], enriching engine and id from the local remote cache when available.
fn remote_target_for_session(core: &TxCore, ui: &Ui, session_name: &str) -> Option<BoxTarget> {
    let host = ui.session_option(session_name, REMOTE_HOST_OPTION)?;
    let remote_agent = ui.session_option(session_name, REMOTE_AGENT_OPTION)?;
    let cached = cached_agents(core)
        .into_iter()
        .find(|entry| entry.host == host && entry.agent.name == remote_agent);
    let (agent_id, engine) = match cached {
        Some(entry) => {
            let display = entry.to_display_agent();
            (
                display.id.as_str().to_owned(),
                display.engine.as_str().to_owned(),
            )
        }
        None => (format!("{host}--{remote_agent}"), "claude".to_owned()),
    };
    Some(BoxTarget {
        session_name: session_name.to_owned(),
        agent_id,
        engine,
        working_directory: core.config().directories.data.clone(),
    })
}

/// Resolves a live tmux `session_name` into a [`BoxTarget`] (local running agent or remote proxy).
pub fn resolve_session(core: &TxCore, ui: &Ui, session_name: &str) -> Option<BoxTarget> {
    if let Ok(running) = core.list_agents_full(&ListFilter::new().running())
        && let Some(agent) = running.into_iter().find(|agent| agent.name == session_name)
    {
        return Some(BoxTarget::from_agent(&agent));
    }
    remote_target_for_session(core, ui, session_name)
}

/// Resolves a user token (local agent name/id, `<host>:<agent>`, or live `<agent>@<host>` proxy
/// session name) into a [`BoxTarget`].
pub fn resolve_token(core: &TxCore, ui: &Ui, token: &str) -> Result<BoxTarget, String> {
    if let Ok(id) = core.resolve(token)
        && let Ok(agent) = core.get_agent(&id)
    {
        return Ok(BoxTarget::from_agent(&agent));
    }
    let session_name = match split_target(token) {
        Some((host, agent)) => proxy_session_name(host, agent),
        None => token.to_owned(),
    };
    remote_target_for_session(core, ui, &session_name)
        .ok_or_else(|| format!("agent or remote proxy '{token}' not found"))
}

/// Derives the agent's raw window ID from `@tx-agent-pane` on `session_id`.
pub fn raw_window_for(server: &TmuxServer, session_id: &str) -> Option<String> {
    let agent_pane = server
        .output(&["show-options", "-vqt", session_id, AGENT_PANE_OPTION])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())?;
    server
        .output(&["display-message", "-p", "-t", &agent_pane, "#{window_id}"])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Returns `(session_id, raw_window_id, raw_pane_id, is_inline)` for a running agent or remote
/// proxy session.
pub fn agent_pane_and_inline(
    ui: &Ui,
    session_name: &str,
) -> Option<(String, String, String, bool)> {
    let session_id = ui.live_targets().get(session_name)?.clone();
    let pane_id = ui
        .session_option(session_name, AGENT_PANE_OPTION)
        .or_else(|| ui.display_message("#{pane_id}", Some(&format!("{session_id}:"))))?;
    let info = ui.display_message("#{window_id}\t#{alternate_on}", Some(&pane_id))?;
    let (window_id, alternate) = info.split_once('\t')?;
    Some((
        session_id,
        window_id.to_owned(),
        pane_id,
        alternate.trim() == "0",
    ))
}

/// Returns the live `input-box` window id on `session_name`, if one is currently open.
pub fn open_box_window(ui: &Ui, session_name: &str) -> Option<String> {
    let window_id = ui.session_option(session_name, BOX_WINDOW_OPTION)?;
    let exists = ui.quiet(&["display-message", "-p", "-t", &window_id, "#{window_id}"]);
    (exists.0 && exists.1.trim() == window_id).then_some(window_id)
}

/// Opens (or focuses) the `input-box` window inside `target`'s own tmux session.
pub fn open_view(
    core: &TxCore,
    ui: &Ui,
    settings: &Settings,
    target: &BoxTarget,
) -> Result<String, String> {
    let outer_socket = core.config().socket_path().to_string_lossy().into_owned();
    let (session_id, raw_window, raw_pane, is_inline) =
        agent_pane_and_inline(ui, &target.session_name)
            .ok_or_else(|| format!("session '{}' is not running in tmux", target.session_name))?;
    let server = TmuxServer::by_path(&outer_socket);

    if let Some(existing_box_window) = open_box_window(ui, &target.session_name) {
        focus_box_window(
            &server,
            &session_id,
            &raw_window,
            &existing_box_window,
            ui,
            &target.session_name,
        );
        return Ok(target.session_name.clone());
    }

    if !is_inline {
        return Err(format!(
            "session '{}' is running in full-screen mode (alternate screen); enable inline mode first",
            target.session_name
        ));
    }

    let self_command = build_self_command(core)?;

    // Ensure `@tx-agent-pane` is pinned before creating Window 2 (covers remote proxies and agents
    // created before this build).
    server.run(&[
        "set-option",
        "-t",
        &session_id,
        AGENT_PANE_OPTION,
        &raw_pane,
    ])?;

    let (window_width, window_height) =
        window_dimensions(&server, &raw_window).unwrap_or((200, 50));
    server.run(&[
        "set-option",
        "-w",
        "-t",
        &raw_window,
        "window-size",
        "manual",
    ])?;
    let target_height = window_height.saturating_sub(1).max(1);
    let _ = server.status(&[
        "resize-window",
        "-t",
        &raw_window,
        "-x",
        &window_width.to_string(),
        "-y",
        &target_height.to_string(),
    ]);

    // Tear down the whole session the instant the agent's window exits (issue #261).
    let unlink_hook = format!(
        "if-shell -F '#{{==:#{{hook_window}},{raw_window}}}' 'kill-session -t {session_id}'"
    );
    server.run(&[
        "set-hook",
        "-t",
        &session_id,
        "window-unlinked",
        &unlink_hook,
    ])?;

    let viewer_command = format!(
        "{self_command} _input-box-viewer {} {} {} {} {} {}",
        shell_quote(&outer_socket),
        shell_quote(&session_id),
        shell_quote(&raw_window),
        shell_quote(&raw_pane),
        shell_quote(&target.agent_id),
        shell_quote(&target.engine),
    );
    let working_directory = target.working_directory.to_string_lossy().into_owned();
    let created = server
        .output(&[
            "new-window",
            "-t",
            &format!("{session_id}:"),
            "-n",
            BOX_WINDOW_NAME,
            "-c",
            &working_directory,
            "-P",
            "-F",
            "#{window_id}\t#{pane_id}",
            &viewer_command,
        ])
        .ok_or_else(|| format!("create input-box window in '{}'", target.session_name))?;
    let (box_window, view_pane) = created
        .trim()
        .split_once('\t')
        .ok_or_else(|| format!("unexpected new-window output: {created:?}"))?;
    let box_window = box_window.to_owned();
    let view_pane = view_pane.to_owned();

    for (option, value) in [
        (INPUT_BOX_WINDOW_OPTION, "1"),
        ("allow-rename", "off"),
        ("automatic-rename", "off"),
        ("remain-on-exit", "off"),
    ] {
        server.run(&["set-option", "-w", "-t", &box_window, option, value])?;
    }

    let editor_command = format!(
        "{self_command} _input-box-editor {} {} {} {} {} {}",
        shell_quote(&outer_socket),
        shell_quote(&session_id),
        shell_quote(&raw_pane),
        shell_quote(&target.engine),
        shell_quote(&view_pane),
        shell_quote(&target.agent_id),
    );
    let mut split_arguments = vec!["split-window", "-v"];
    if settings.position == Position::Top {
        split_arguments.push("-b");
    }
    split_arguments.extend([
        "-l",
        "3",
        "-t",
        &view_pane,
        "-c",
        &working_directory,
        "-P",
        "-F",
        "#{pane_id}",
        &editor_command,
    ]);
    let composer_pane = server
        .output(&split_arguments)
        .ok_or_else(|| format!("split input-box composer pane in '{}'", target.session_name))?
        .trim()
        .to_owned();

    for (option, value) in [
        (BOX_WINDOW_OPTION, box_window.as_str()),
        (COMPOSER_PANE_OPTION, composer_pane.as_str()),
    ] {
        server.run(&["set-option", "-t", &session_id, option, value])?;
    }

    // Guard against the agent pane dying while Window 2 was being constructed.
    if server
        .output(&["display-message", "-p", "-t", &raw_pane, "#{pane_id}"])
        .is_none()
    {
        let _ = server.status(&["kill-window", "-t", &box_window]);
        return Err(format!(
            "session '{}' exited while opening input-box",
            target.session_name
        ));
    }

    Ok(target.session_name.clone())
}

/// Closes the `input-box` window inside `session_name`, leaving the agent running in Window 1.
pub fn close_view(ui: &Ui, session_name: &str) -> Result<(), String> {
    let Some(session_id) = ui.live_targets().get(session_name).cloned() else {
        return Ok(());
    };
    let box_window = ui.session_option(session_name, BOX_WINDOW_OPTION);
    let raw_window = ui
        .session_option(session_name, AGENT_PANE_OPTION)
        .and_then(|pane| ui.display_message("#{window_id}", Some(&pane)));

    let _ = ui.quiet(&["set-hook", "-u", "-t", &session_id, "window-unlinked"]);
    if let Some(raw_window) = raw_window.as_deref() {
        let _ = ui.quiet(&[
            "set-option",
            "-w",
            "-t",
            raw_window,
            "window-size",
            "latest",
        ]);
        let _ = ui.quiet(&["select-window", "-t", raw_window]);
    }
    clear_direct_status(ui, &session_id);
    for option in [
        BOX_WINDOW_OPTION,
        COMPOSER_PANE_OPTION,
        "@tx_status",
        "@tx_engine_stale",
        "@tx_pull_until",
    ] {
        let _ = ui.quiet(&["set-option", "-u", "-t", &session_id, option]);
    }
    if let Some(box_window) = box_window.as_deref() {
        let _ = ui.quiet(&["kill-window", "-t", box_window]);
    }
    Ok(())
}

pub fn clear_direct_status_on_server(server: &TmuxServer, session_id: &str) {
    for option in [
        "status",
        "status-position",
        "status-style",
        "status-left-length",
        "status-left",
        "status-right",
        "window-status-format",
        "window-status-current-format",
    ] {
        let _ = server.status(&["set-option", "-u", "-t", session_id, option]);
    }
}

fn clear_direct_status(ui: &Ui, session_id: &str) {
    for option in [
        "status",
        "status-position",
        "status-style",
        "status-left-length",
        "status-left",
        "status-right",
        "window-status-format",
        "window-status-current-format",
    ] {
        let _ = ui.quiet(&["set-option", "-u", "-t", session_id, option]);
    }
}

fn focus_box_window(
    server: &TmuxServer,
    session_id: &str,
    raw_window: &str,
    box_window: &str,
    ui: &Ui,
    session_name: &str,
) {
    let _ = server.status(&[
        "set-option",
        "-w",
        "-t",
        raw_window,
        "window-size",
        "manual",
    ]);
    clear_direct_status_on_server(server, session_id);
    let _ = server.status(&["select-window", "-t", box_window]);
    if let Some(composer_pane) = ui.session_option(session_name, COMPOSER_PANE_OPTION) {
        let _ = server.status(&["select-pane", "-t", &composer_pane]);
    }
}

fn window_dimensions(server: &TmuxServer, window_id: &str) -> Option<(usize, usize)> {
    let output = server.output(&[
        "display-message",
        "-p",
        "-t",
        window_id,
        "#{window_width}\t#{window_height}",
    ])?;
    let (width, height) = output.trim().split_once('\t')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

fn build_self_command(core: &TxCore) -> Result<String, String> {
    let executable =
        std::env::current_exe().map_err(|error| format!("resolve current_exe: {error}"))?;
    let mut parts = vec![shell_quote(&executable.to_string_lossy())];
    for argument in core.config().cli_arguments() {
        parts.push(shell_quote(&argument));
    }
    Ok(parts.join(" "))
}
