//! `client-session-changed` hook handler.
//!
//! When a client on tx's server switches to a running inline local agent that does not already
//! have an `input-box` window open, creates the `input-box` window inside that same session.

use tx_client::tmux::Ui;
use tx_core::{ListFilter, TxCore};

use crate::Settings;
use crate::launch::{agent_pane_and_inline, open_box_window, open_view};
use crate::tmux_cmd::TmuxServer;

pub fn handle(core: &TxCore, settings: &Settings, outer_socket: &str, client: &str) -> i32 {
    let server = TmuxServer::by_path(outer_socket);
    let Some(clients) = server.output(&["list-clients", "-F", "#{client_name}\t#{client_session}"])
    else {
        return 0;
    };
    let Some(session) = clients.lines().find_map(|line| {
        let (name, session) = line.split_once('\t')?;
        (name == client).then(|| session.to_owned())
    }) else {
        return 0;
    };

    let Ok(running) = core.list_agents_full(&ListFilter::new().running()) else {
        return 0;
    };
    let Some(agent) = running.into_iter().find(|agent| agent.name == session) else {
        return 0;
    };

    let ui = Ui::from_core(core);
    if open_box_window(&ui, &agent.name).is_some() {
        return 0;
    }

    let Some((_, _, _, is_inline)) = agent_pane_and_inline(&ui, &agent) else {
        return 0;
    };
    if !is_inline {
        return 0;
    }

    let _ = open_view(core, &ui, settings, &agent);
    0
}
