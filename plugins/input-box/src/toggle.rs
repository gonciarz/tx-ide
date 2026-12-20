//! Direct-mode toggle (`ctrl-]` by default).
//!
//! Going direct: signals `SIGUSR2` to the editor pane so its unsent draft is handed over to the
//! engine's input, selects the agent's raw window inside the same session, and shows a
//! session-local `DIRECT` banner. Coming back: sets `@tx_pull_until = now + 4` on the session,
//! restores the `input-box` window with focus on the composer pane, and clears the banner.

use crate::launch::{
    BOX_WINDOW_OPTION, COMPOSER_PANE_OPTION, DIRECT_BANNER_OPTION, RAW_WINDOW_OPTION,
    clear_direct_status_on_server,
};
use crate::tmux_cmd::TmuxServer;

const PULL_WINDOW_SECONDS: f64 = 4.0;

pub fn run(outer_socket: &str, session_id: &str) -> i32 {
    let server = TmuxServer::by_path(outer_socket);
    let Some(raw_window) = session_option(&server, session_id, RAW_WINDOW_OPTION) else {
        return 0;
    };
    let Some(box_window) = session_option(&server, session_id, BOX_WINDOW_OPTION) else {
        return 0;
    };
    let Some(composer_pane) = session_option(&server, session_id, COMPOSER_PANE_OPTION) else {
        return 0;
    };
    let current_window = server
        .output_lossy(&["display-message", "-p", "-t", session_id, "#{window_id}"])
        .trim()
        .to_owned();

    if current_window != raw_window {
        if let Some(pid_text) =
            server.output(&["display-message", "-p", "-t", &composer_pane, "#{pane_pid}"])
            && let Ok(pid) = pid_text.trim().parse::<libc::pid_t>()
        {
            unsafe {
                libc::kill(pid, libc::SIGUSR2);
            }
        }
        let banner = session_option(&server, session_id, DIRECT_BANNER_OPTION)
            .unwrap_or_else(|| " #[fg=colour214,bold]DIRECT#[default] C-] back ".to_owned());
        let _ = server.status(&[
            "set-option",
            "-w",
            "-t",
            &raw_window,
            "window-size",
            "latest",
        ]);
        for (option, value) in [
            ("status", "on"),
            ("status-position", "top"),
            ("status-style", "bg=default,fg=colour244"),
            ("status-left-length", "120"),
            ("status-left", banner.as_str()),
            ("status-right", ""),
            ("window-status-format", ""),
            ("window-status-current-format", ""),
        ] {
            let _ = server.status(&["set-option", "-t", session_id, option, value]);
        }
        let _ = server.status(&["select-window", "-t", &raw_window]);
    } else {
        let until = format!("{:.3}", tx_core::events::now() + PULL_WINDOW_SECONDS);
        let _ = server.status(&["set-option", "-t", session_id, "@tx_pull_until", &until]);
        let _ = server.status(&[
            "set-option",
            "-w",
            "-t",
            &raw_window,
            "window-size",
            "manual",
        ]);
        clear_direct_status_on_server(&server, session_id);
        let _ = server.status(&["select-window", "-t", &box_window]);
        let _ = server.status(&["select-pane", "-t", &composer_pane]);
    }
    0
}

fn session_option(server: &TmuxServer, session_id: &str, option: &str) -> Option<String> {
    server
        .output(&["show-options", "-vqt", session_id, option])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}
