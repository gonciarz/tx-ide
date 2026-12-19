//! Bridges `prefix+a` out of the nested private tmux server back to the outer server's
//! `tmux-artifact-menu` (replaces `outer_menu.sh`).

use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

use crate::tmux_cmd::TmuxServer;

pub fn run(outer_socket: &str, view_name: &str, agent_name: &str) -> Result<i32, String> {
    let outer = TmuxServer::by_path(outer_socket);
    let data_dir = outer
        .output(&["show-option", "-gv", "@tx-data"])
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "outer tmux server has no @tx-data".to_owned())?;
    let target = format!("={view_name}");
    let client = outer
        .output(&["list-clients", "-t", &target, "-F", "#{client_name}"])
        .and_then(|value| value.lines().next().map(str::to_owned))
        .unwrap_or_default();

    let script = PathBuf::from(data_dir)
        .join("bin")
        .join("tmux-artifact-menu");
    let tmux_env = format!("{outer_socket},0,0");
    let error = Command::new(&script)
        .env("TMUX", tmux_env)
        .args([agent_name, &client])
        .exec();
    Err(format!("exec {}: {error}", script.display()))
}
