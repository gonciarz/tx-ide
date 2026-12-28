//! tx-core plugin `kill`: prefix+X checks guards, confirms with Ctrl-Y, then runs `tx kill` on
//! the session in the active pane. Both `tx kill` and prefix+X go through [`tx_client::stop`],
//! sharing confirmation, guarded-session rules (`home`, `layout`, `tutor`, `tx-assistant`), and
//! local/remote stop handling with `picker` and `timeline`. Publishes `keys/kill.tmux` and its
//! helper script.

use std::sync::Arc;

use tx_client::stop::{self, StopError};
use tx_client::tmux::{Ui, shell_quote};
use tx_core::{Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

pub const PLUGIN_ID: &str = "kill";

const KILL_PANE_VERB: &str = "_kill-pane";
const KILL_CONFIRM_VERB: &str = "_kill-confirm";

#[derive(Clone, Copy, Debug, Default)]
pub struct KillPlugin;

impl Plugin for KillPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        registry.verb(Arc::new(Kill));
        registry.verb(Arc::new(KillPane));
        registry.verb(Arc::new(KillConfirm));
        Ok(())
    }
}

fn write_out(io: &mut VerbIo<'_>, text: &str) -> Result<(), VerbError> {
    io.stdout
        .write_all(text.as_bytes())
        .map_err(|error| VerbError::Failed(format!("write: {error}")))
}

fn tx_command(core: &TxCore, arguments: &[&str]) -> String {
    let mut words = vec![tx_core::sdk::tx_bin().to_string_lossy().into_owned()];
    words.extend(core.config().cli_arguments());
    words.extend(arguments.iter().map(|word| (*word).to_owned()));
    words
        .iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The session attached inside `pane_id` when it hosts a nested `tmux attach`, else `outer`.
fn pane_target_session(ui: &Ui, pane_id: &str, outer: &str) -> String {
    let Some(pane_tty) = ui
        .display_message("#{pane_tty}", Some(pane_id))
        .filter(|tty| !tty.is_empty())
    else {
        return outer.to_owned();
    };
    let (_, clients) = ui.quiet(&["list-clients", "-F", "#{client_tty}\t#{client_session}"]);
    clients
        .lines()
        .find_map(|line| {
            let (tty, session) = line.split_once('\t')?;
            (tty == pane_tty && !session.is_empty()).then(|| session.to_owned())
        })
        .unwrap_or_else(|| outer.to_owned())
}

fn resolve_client(ui: &Ui, outer: &str, explicit: Option<&str>) -> Option<String> {
    if let Some(client) = explicit.filter(|client| !client.is_empty()) {
        return Some(client.to_owned());
    }
    let (_, clients) = ui.quiet(&[
        "list-clients",
        "-t",
        &format!("={outer}"),
        "-F",
        "#{client_name}",
    ]);
    clients
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| {
            ui.display_message("#{client_name}", None)
                .filter(|client| !client.is_empty())
        })
}

fn show_status(ui: &Ui, client: Option<&str>, message: &str) {
    match client {
        Some(client) => ui.display_status(client, message),
        None => {
            ui.quiet(&["display-message", message]);
        }
    }
}

pub struct Kill;

impl Verb for Kill {
    fn name(&self) -> &'static str {
        "kill"
    }

    fn usage(&self) -> &'static str {
        "kill <name>   stop a process or agent through the shared guarded path"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [token] = argv else {
            let _ = writeln!(io.stderr, "usage: tx kill <name>");
            return Ok(2);
        };
        let ui = Ui::from_core(core);
        match stop::stop_session(core, &ui, token) {
            Ok(stopped) => {
                write_out(io, &format!("Killed '{}'\n", stopped.reported_name))?;
                Ok(0)
            }
            Err(
                error @ (StopError::NotFound(_) | StopError::Guarded(_) | StopError::NotRunning(_)),
            ) => {
                let _ = writeln!(io.stderr, "{error}");
                Ok(1)
            }
            Err(StopError::Remote(message)) => Err(VerbError::Failed(message)),
            Err(StopError::View(error)) => Err(VerbError::Failed(error.to_string())),
            Err(StopError::Core(error)) => Err(error.into()),
        }
    }
}

/// `_kill-pane <pane_id> <outer> [<client>]`: prefix+X entry point. Checks guards, then opens a
/// compact Ctrl-Y confirmation popup on the pressing client.
pub struct KillPane;

impl Verb for KillPane {
    fn name(&self) -> &'static str {
        KILL_PANE_VERB
    }

    fn usage(&self) -> &'static str {
        "_kill-pane <pane_id> <outer> [<client>]   prefix+X: check guards and confirm before stopping (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let (pane_id, outer, explicit_client) = match argv {
            [pane_id, outer] => (pane_id.as_str(), outer.as_str(), None),
            [pane_id, outer, client] => (pane_id.as_str(), outer.as_str(), Some(client.as_str())),
            _ => {
                let _ = writeln!(
                    io.stderr,
                    "usage: tx {KILL_PANE_VERB} <pane_id> <outer> [<client>]"
                );
                return Ok(2);
            }
        };
        if pane_id.is_empty() || outer.is_empty() {
            return Ok(0);
        }
        let ui = Ui::from_core(core);
        let client = resolve_client(&ui, outer, explicit_client);
        let target = pane_target_session(&ui, pane_id, outer);
        let checked = match stop::check_target(core, &ui, &target) {
            Ok(checked) => checked,
            Err(error) => {
                show_status(&ui, client.as_deref(), &format!("tx: {error}"));
                return Ok(0);
            }
        };
        let Some(client) = client else {
            return Err(VerbError::Failed("no active tmux client".to_owned()));
        };
        let banner_width = stop::confirm_banner(&checked.display_name).chars().count() + 6;
        let width = banner_width.clamp(40, 100).to_string();
        let command = tx_command(
            core,
            &[KILL_CONFIRM_VERB, &target, &checked.display_name, pane_id],
        );
        if let Err(error) = ui.display_popup(&client, &width, "3", "kill", &command) {
            show_status(&ui, Some(&client), &format!("tx: {error}"));
            return Ok(1);
        }
        Ok(0)
    }
}

/// `_kill-confirm <target> <display_name> <pane_id>`: runs inside the prefix+X confirmation popup.
/// Confirms only on Ctrl-Y; runs `tx kill` in the background on `pane_id` so slow remote hosts
/// never block input and errors remain visible in that pane until dismissed with `q`.
pub struct KillConfirm;

impl Verb for KillConfirm {
    fn name(&self) -> &'static str {
        KILL_CONFIRM_VERB
    }

    fn usage(&self) -> &'static str {
        "_kill-confirm <target> <display_name> <pane_id>   confirm stopping a session with Ctrl-Y (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [target, display_name, pane_id] = argv else {
            let _ = writeln!(
                io.stderr,
                "usage: tx {KILL_CONFIRM_VERB} <target> <display_name> <pane_id>"
            );
            return Ok(2);
        };
        let confirmed = stop::confirm_in_terminal(display_name)
            .map_err(|error| VerbError::Failed(format!("confirm: {error}")))?;
        if !confirmed {
            return Ok(0);
        }
        let ui = Ui::from_core(core);
        let kill_command = format!("{} 2>&1 >/dev/null", tx_command(core, &["kill", target]));
        ui.run(&["run-shell", "-b", "-t", pane_id, &kill_command])
            .map_err(|error| VerbError::Failed(error.to_string()))?;
        Ok(0)
    }
}
