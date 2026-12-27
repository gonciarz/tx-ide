//! `client-session-changed` hook handler.
//!
//! When a client on tx's server switches or attaches to a running inline agent (local or remote
//! proxy `<agent>@<host>`) that does not already have an `input-box` window open, creates the
//! `input-box` window inside that same session.

use tx_client::tmux::{PREVIEW_CLIENT_TERM, Ui};
use tx_core::TxCore;

use crate::Settings;
use crate::launch::{agent_pane_and_inline, open_box_window, open_view, resolve_session};
use crate::tmux_cmd::TmuxServer;

pub fn handle(core: &TxCore, settings: &Settings, outer_socket: &str, client: &str) -> i32 {
    let server = TmuxServer::by_path(outer_socket);
    // Neither the timeline's preview nor someone only watching needs a box.
    let format = format!(
        "#{{?#{{||:#{{==:#{{client_termname}},{PREVIEW_CLIENT_TERM}}},#{{m:*read-only*,#{{client_flags}}}}}},,#{{client_name}}\t#{{client_session}}}}"
    );
    let Some(clients) = server.output(&["list-clients", "-F", &format]) else {
        return 0;
    };
    let Some(session) = clients.lines().find_map(|line| {
        let (name, session) = line.split_once('\t')?;
        (name == client).then(|| session.to_owned())
    }) else {
        return 0;
    };

    let ui = Ui::from_core(core);
    if open_box_window(&ui, &session).is_some() {
        return 0;
    }

    let Some(target) = resolve_session(core, &ui, &session) else {
        return 0;
    };

    let Some((_, _, _, is_inline)) = agent_pane_and_inline(&ui, &target.session_name) else {
        return 0;
    };
    if !is_inline {
        return 0;
    }

    let _ = open_view(core, &ui, settings, &target);
    0
}
