//! `client-session-changed` hook handler (replaces `local_view.sh`).
//!
//! When a client on tx's server switches to a running inline local agent, opens `local-<agent>`
//! on demand and switches the client there. Views, non-agent sessions, full-screen agents, and
//! nested clients attached with `-f active-pane` are left alone.

use tx_client::tmux::Ui;
use tx_core::{ListFilter, TxCore};

use crate::Settings;
use crate::launch::{agent_pane_and_inline, open_view, view_name_for};
use crate::tmux_cmd::TmuxServer;

pub fn handle(core: &TxCore, settings: &Settings, outer_socket: &str, client: &str) -> i32 {
    let server = TmuxServer::by_path(outer_socket);
    let Some(clients) = server.output(&[
        "list-clients",
        "-F",
        "#{client_name}\t#{client_session}\t#{client_flags}",
    ]) else {
        return 0;
    };
    let Some((session, flags)) = clients.lines().find_map(|line| {
        let mut parts = line.split('\t');
        let name = parts.next()?;
        let session = parts.next()?;
        let flags = parts.next().unwrap_or("");
        (name == client).then(|| (session.to_owned(), flags.to_owned()))
    }) else {
        return 0;
    };

    if flags.contains("active-pane") {
        return 0;
    }

    let Ok(running) = core.list_agents_full(&ListFilter::new().running()) else {
        return 0;
    };
    let Some(agent) = running.into_iter().find(|agent| agent.name == session) else {
        return 0;
    };

    let ui = Ui::from_core(core);
    let Some((_, is_inline)) = agent_pane_and_inline(&ui, &agent) else {
        return 0;
    };
    if !is_inline {
        return 0;
    }

    let view_name = view_name_for(&agent.name);
    if !ui.has_session(&view_name) && open_view(core, &ui, settings, &agent).is_err() {
        return 0;
    }

    let target = format!("={view_name}");
    let _ = server.status(&["switch-client", "-c", client, "-t", &target]);
    0
}
