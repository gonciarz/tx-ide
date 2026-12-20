//! prefix+s: tx servers and their views, with the current server expanded.
mod instances;
mod tree;

use tx_client::tmux::{Ui, shell_quote};
use tx_core::{TxCore, VerbError};

use instances::Instance;

pub(crate) fn run(core: &TxCore, client: &str) -> Result<i32, VerbError> {
    let ui = Ui::from_core(core);
    let (terminal, current) = ui
        .outer_client(client)
        .ok_or_else(|| VerbError::Failed("no terminal client".into()))?;
    let local = Instance::read(&core.socket_path().to_string_lossy())
        .ok_or_else(|| VerbError::Failed("could not list this instance".into()))?;
    let instances = instances::discover(local);
    let choice =
        tree::choose(&instances, &current).map_err(|error| VerbError::Failed(error.to_string()))?;
    let Some((destination, view)) = choice else {
        return Ok(0);
    };
    let source = &instances[0];
    let result = if destination.server == source.server {
        if view.name == current {
            return Ok(0);
        }
        ui.run(&["switch-client", "-c", &terminal, "-t", &view.id])
    } else {
        // Session ids are unique for the lifetime of a server. Don't silently land in
        // another session if a test server was restarted while the tree was open.
        let Some(fresh) = Instance::read(&destination.socket).filter(|fresh| {
            fresh.server == destination.server
                && fresh.views.iter().any(|candidate| candidate.id == view.id)
        }) else {
            ui.display_status(&terminal, "The selected tx destination closed");
            return Ok(1);
        };
        let command = handoff(&fresh, &view.id, source, &current);
        ui.run(&["detach-client", "-t", &terminal, "-E", &command])
    };
    if let Err(error) = result {
        ui.display_status(&terminal, &error.to_string());
        return Ok(1);
    }
    Ok(0)
}

// detach-client -E runs in the original terminal. A normal hop execs the next client,
// so switching back and forth doesn't accumulate waiting shells. Older builds have no
// switcher: keep a return command for that visit and resume the source on prefix+d.
fn handoff(destination: &Instance, target: &str, source: &Instance, current: &str) -> String {
    let socket = shell_quote(&destination.socket);
    let target = shell_quote(target);
    let attach = "attach-session -f no-detach-on-destroy";
    let enter = format!("tmux -N -S {socket} {attach} -t {target}");
    let resume = format!(
        "exec tmux -N -S {} {attach} -t {}",
        shell_quote(&source.socket),
        shell_quote(&format!("={current}"))
    );
    if !destination.switch_key.is_empty() {
        format!("unset TMUX; tmux -N -S {socket} has-session -t {target} && exec {enter}; {resume}")
    } else {
        format!("unset TMUX; {enter}; {resume}")
    }
}
