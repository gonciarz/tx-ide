//! Direct-mode toggle (`ctrl-]`, replaces `toggle.sh`).
//!
//! Going direct: signals `SIGUSR2` to the editor pane so its unsent draft is handed over to the
//! engine's input, selects the `raw` window, and enables the inner `DIRECT` status bar.
//! Coming back: sets `@tx_pull_until = now + 4`, returns to `main` with focus on the editor pane,
//! and hides the inner status bar.

use crate::tmux_cmd::TmuxServer;

const PULL_WINDOW_SECONDS: f64 = 4.0;

pub fn run(socket_name: &str, raw_window: &str, main_window: &str, composer_pane: &str) -> i32 {
    let server = TmuxServer::by_name(socket_name);
    let current_window = server
        .output_lossy(&["display", "-p", "#{window_id}"])
        .trim()
        .to_owned();

    if current_window != raw_window {
        if let Some(pid_text) =
            server.output(&["display", "-p", "-t", composer_pane, "#{pane_pid}"])
            && let Ok(pid) = pid_text.trim().parse::<libc::pid_t>()
        {
            unsafe {
                libc::kill(pid, libc::SIGUSR2);
            }
        }
        let _ = server.status(&["select-window", "-t", raw_window]);
        let _ = server.status(&["set", "-g", "status", "on"]);
    } else {
        let until = format!("{:.3}", tx_core::events::now() + PULL_WINDOW_SECONDS);
        let _ = server.status(&["set", "-g", "@tx_pull_until", &until]);
        let _ = server.status(&["select-window", "-t", main_window]);
        let _ = server.status(&["select-pane", "-t", composer_pane]);
        let _ = server.status(&["set", "-g", "status", "off"]);
    }
    0
}
