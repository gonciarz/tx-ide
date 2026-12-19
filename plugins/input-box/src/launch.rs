//! Sets up the private per-view tmux server (`tx-input-box-<view>`) and opens the outer tx view.

use tx_client::tmux::{SHOWS_OPTION, Ui};
use tx_client::views::{self, ViewKind, ViewRequest};
use tx_core::{Agent, TxCore};

use crate::tmux_cmd::{TmuxServer, shell_quote};
use crate::{Position, Settings};

const INNER_SESSION: &str = "remote-chat";

pub fn view_name_for(agent_name: &str) -> String {
    format!("local-{agent_name}")
}

pub fn socket_name_for(view_name: &str) -> String {
    format!("tx-input-box-{view_name}")
}

/// Checks whether `agent`'s pane on `outer_server` is running inline (`alternate_on == 0`).
pub fn agent_pane_and_inline(ui: &Ui, agent: &Agent) -> Option<(String, bool)> {
    let target = ui.live_targets().get(&agent.name)?.clone();
    let pane = ui.display_message("#{pane_id}", Some(&target))?;
    let alternate = ui.display_message("#{alternate_on}", Some(&pane))?;
    Some((pane, alternate.trim() == "0"))
}

/// Opens (or recreates) the `local-<agent>` view backed by its private tmux server.
pub fn open_view(
    core: &TxCore,
    ui: &Ui,
    settings: &Settings,
    agent: &Agent,
) -> Result<String, String> {
    let view_name = view_name_for(&agent.name);
    let socket_name = socket_name_for(&view_name);
    let outer_socket = core.config().socket_path().to_string_lossy().into_owned();
    let (outer_pane, is_inline) = agent_pane_and_inline(ui, agent)
        .ok_or_else(|| format!("agent '{}' is not running in tmux", agent.name))?;
    if !is_inline {
        return Err(format!(
            "agent '{}' is running in full-screen mode (alternate screen); enable inline mode first",
            agent.name
        ));
    }

    let outer_server = TmuxServer::by_path(&outer_socket);
    let inner_server = TmuxServer::by_name(&socket_name);

    let outer_prefix = outer_server
        .output(&["show-options", "-gv", "prefix"])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "C-a".to_owned());
    let artifacts_key = outer_server
        .output(&["show-options", "-gqv", "@tx-key-artifacts-menu"])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "a".to_owned());

    let self_command = build_self_command(core)?;

    let _ = inner_server.status(&["kill-server"]);
    inner_server.run(&[
        "-f",
        "/dev/null",
        "new-session",
        "-d",
        "-s",
        INNER_SESSION,
        "-x",
        "200",
        "-y",
        "50",
        "-n",
        "main",
    ])?;

    if let Some(tx_bin) = tx_core::sdk::try_tx_bin() {
        let tx_bin_string = tx_bin.to_string_lossy().into_owned();
        let _ = inner_server.status(&["set-environment", "-g", "TX_BIN", &tx_bin_string]);
    }

    // Mirror the outer server's prefix so forwarded navigation and prefix+a never leak into the box.
    inner_server.run(&["set", "-g", "prefix", &outer_prefix])?;
    inner_server.run(&["unbind", "-a", "-T", "prefix"])?;
    for key in ["C-h", "C-j", "C-k", "C-l"] {
        inner_server.run(&["bind", "-T", "prefix", key, "send-keys", key])?;
    }
    let outer_menu_cmd = format!(
        "{self_command} _input-box-outer-menu {} {} {}",
        shell_quote(&outer_socket),
        shell_quote(&view_name),
        shell_quote(&agent.name),
    );
    inner_server.run(&[
        "bind",
        "-T",
        "prefix",
        &artifacts_key,
        "run-shell",
        "-b",
        &outer_menu_cmd,
    ])?;

    let direct_banner = format!(
        " #[fg=colour214,bold]DIRECT#[default] {} back ",
        settings.toggle_key
    );
    for (option, value) in [
        ("escape-time", "0"),
        ("@tx_session", view_name.as_str()),
        ("@tx_host", "local"),
        ("status-position", "top"),
        ("status-style", "bg=default,fg=colour244"),
        ("status-left-length", "120"),
        ("history-limit", "50000"),
        ("status", "off"),
        ("status-left", direct_banner.as_str()),
        ("status-right", ""),
        ("window-status-format", ""),
        ("window-status-current-format", ""),
        ("pane-border-lines", "spaces"),
        ("pane-border-indicators", "off"),
        ("mouse", "on"),
    ] {
        inner_server.run(&["set", "-g", option, value])?;
    }
    for mouse_key in ["WheelUpPane", "WheelDownPane", "MouseDown1Pane"] {
        inner_server.run(&["bind", "-n", mouse_key, "send", "-M"])?;
    }

    // Hidden `raw` window: nested client of the outer server marked with `active-pane` so
    // `_input-box-hook` never redirects it back into this view. Passed directly as argv so no
    // shell (e.g. zsh `=cmd` expansion) interprets `=<agent>`.
    let exact_agent = format!("={}", agent.name);
    inner_server.run(&[
        "new-window",
        "-d",
        "-n",
        "raw",
        "env",
        "-u",
        "TMUX",
        "tmux",
        "-S",
        &outer_socket,
        "attach",
        "-f",
        "active-pane",
        "-t",
        &exact_agent,
    ])?;

    let resize_cmd = format!(
        "run-shell 'tmux -L {} resize-window -t {INNER_SESSION}:raw -x #{{client_width}} -y #{{e|-:#{{client_height}},1}}'",
        shell_quote(&socket_name),
    );
    inner_server.run(&["set-hook", "-g", "client-resized", &resize_cmd])?;
    inner_server.run(&["set-hook", "-g", "client-attached", &resize_cmd])?;
    inner_server.run(&[
        "set-hook",
        "-ag",
        "client-attached",
        "set -g exit-unattached on",
    ])?;

    let raw_pane = display_trimmed(&inner_server, &format!("{INNER_SESSION}:raw"), "#{pane_id}")?;
    let raw_window = display_trimmed(
        &inner_server,
        &format!("{INNER_SESSION}:raw"),
        "#{window_id}",
    )?;
    let main_window = display_trimmed(
        &inner_server,
        &format!("{INNER_SESSION}:main"),
        "#{window_id}",
    )?;
    let view_pane = display_trimmed(
        &inner_server,
        &format!("{INNER_SESSION}:main"),
        "#{pane_id}",
    )?;

    let viewer_cmd = format!(
        "{self_command} _input-box-viewer {} {} {} {} {} {} {}",
        shell_quote(&socket_name),
        shell_quote(&raw_pane),
        shell_quote(&outer_socket),
        shell_quote(&outer_pane),
        shell_quote(&agent.name),
        shell_quote(agent.engine.as_str()),
        shell_quote(&view_name),
    );
    inner_server.run(&["respawn-pane", "-k", "-t", &view_pane, &viewer_cmd])?;

    let editor_cmd = format!(
        "{self_command} _input-box-editor {} {} {} {} {}",
        shell_quote(&socket_name),
        shell_quote(&raw_pane),
        shell_quote(agent.engine.as_str()),
        shell_quote(&view_pane),
        shell_quote(&view_name),
    );
    let mut split_args = vec!["split-window", "-v"];
    if settings.position == Position::Top {
        split_args.push("-b");
    }
    split_args.extend(["-l", "3", "-t", &view_pane, &editor_cmd]);
    inner_server.run(&split_args)?;

    let composer_pane = display_trimmed(
        &inner_server,
        &format!("{INNER_SESSION}:main"),
        "#{pane_id}",
    )?;
    inner_server.run(&[
        "set",
        "-w",
        "-t",
        &format!("{INNER_SESSION}:main"),
        "remain-on-exit",
        "on",
    ])?;

    let toggle_cmd = format!(
        "{self_command} _input-box-toggle {} {} {} {}",
        shell_quote(&socket_name),
        shell_quote(&raw_window),
        shell_quote(&main_window),
        shell_quote(&composer_pane),
    );
    inner_server.run(&["bind", "-n", &settings.toggle_key, "run-shell", &toggle_cmd])?;

    // Open the outer tx view carrying the agent's tags and `@tx-shows`.
    let _ = views::close(ui, &view_name);
    let attach_args = vec![
        "-u".to_owned(),
        "TMUX".to_owned(),
        "tmux".to_owned(),
        "-L".to_owned(),
        socket_name,
        "attach".to_owned(),
        "-t".to_owned(),
        INNER_SESSION.to_owned(),
    ];
    let request = ViewRequest {
        name: &view_name,
        kind: ViewKind::Shell,
        working_directory: &agent.working_directory,
        program: "env",
        arguments: &attach_args,
        tags: &agent.tags,
        parent_id: None,
        bound: None,
    };
    views::open(ui, &request).map_err(|error| format!("open view '{view_name}': {error}"))?;
    ui.set_session_option(&view_name, SHOWS_OPTION, &agent.name)
        .map_err(|error| format!("set {SHOWS_OPTION}: {error}"))?;

    Ok(view_name)
}

pub fn close_view(ui: &Ui, agent_name: &str) -> Result<(), String> {
    let view_name = view_name_for(agent_name);
    let socket_name = socket_name_for(&view_name);
    let _ = views::close(ui, &view_name);
    let _ = TmuxServer::by_name(&socket_name).status(&["kill-server"]);
    Ok(())
}

fn display_trimmed(server: &TmuxServer, target: &str, format: &str) -> Result<String, String> {
    let value = server
        .output(&["display", "-p", "-t", target, format])
        .ok_or_else(|| format!("tmux display {format} failed on {target}"))?;
    Ok(value.trim().to_owned())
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
