//! tx-core plugin `switch`: plugins on and off without editing `config.yaml` by hand.
//! `tx switch <id> on|off` writes `plugins.<id>.enabled` ([`edit`]) and runs `tx update`, which
//! publishes or retires the plugin's keys and files; `tx switch` alone picks in a list
//! ([`list`]), the popup of prefix+P. A config file that can't be written (a read-only config)
//! is an error that carries the lines to add by hand. Publishes `keys/switch.tmux`.

pub mod edit;
pub mod list;

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use tx_core::host::args::Global;
use tx_core::{Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

pub const PLUGIN_ID: &str = "switch";

#[derive(Clone, Copy, Debug, Default)]
pub struct SwitchPlugin;

impl Plugin for SwitchPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        r.verb(Arc::new(Switch));
        Ok(())
    }
}

fn failed(error: impl std::fmt::Display) -> VerbError {
    VerbError::Failed(error.to_string())
}

pub struct Switch;

impl Verb for Switch {
    fn name(&self) -> &'static str {
        "switch"
    }

    fn usage(&self) -> &'static str {
        "switch [<id> on|off]   switch a plugin in config.yaml, then tx update; no arguments: pick in a list (prefix+P)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let mut plugins = core.plugin_status().to_vec();
        plugins.sort_by(|left, right| left.0.cmp(&right.0));
        let changes = match argv {
            [] => {
                let index = tx_core::plugin::Index::read(core.config(), tx_core::VERSION);
                let user_plugins = index.user_plugin_ids();
                let items: Vec<list::Item> = plugins
                    .iter()
                    .map(|(id, status)| list::Item {
                        id: id.clone(),
                        status: status.clone(),
                        user: user_plugins.contains(id.as_str()),
                    })
                    .collect();
                let changes = list::run(&items).map_err(failed)?;
                if changes.is_empty() {
                    return Ok(0);
                }
                changes
            }
            [id, state] if matches!(state.as_str(), "on" | "off") => {
                if !plugins.iter().any(|(known, _)| known == id) {
                    let _ = writeln!(io.stderr, "tx switch: no plugin named {id:?}");
                    return Ok(1);
                }
                vec![(id.clone(), state == "on")]
            }
            _ => {
                let _ = writeln!(io.stderr, "usage: tx switch [<id> on|off]");
                return Ok(2);
            }
        };
        let outcome = apply(core, io, &changes);
        if !argv.is_empty() {
            return outcome;
        }
        // The popup of prefix+P closes when this program exits, so what happened, a failure
        // included, stays on screen until Enter.
        let code = outcome.unwrap_or_else(|error| {
            let _ = writeln!(io.stdout, "tx switch: {error}");
            1
        });
        let _ = write!(io.stdout, "\nEnter closes ");
        let _ = io.stdout.flush();
        let _ = io.stdin.read(&mut [0]);
        Ok(code)
    }
}

/// Writes `changes` into the config file, then runs `tx update` and passes its output on.
fn apply(core: &TxCore, io: &mut VerbIo<'_>, changes: &[(String, bool)]) -> Result<i32, VerbError> {
    let path = tx_core::host::setup::config_file(&Global::default(), core.config());
    write_changes(&path, changes)
        .map_err(|error| failed(format!("{error}\n{}", by_hand(changes))))?;
    for (id, enabled) in changes {
        let _ = writeln!(io.stdout, "{id}: {}", if *enabled { "on" } else { "off" });
    }
    let output = std::process::Command::new(tx_core::sdk::tx_bin())
        .args(core.config().cli_arguments())
        .arg("update")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| failed(format!("tx update: {error}")))?;
    let _ = io.stdout.write_all(&output.stdout);
    let _ = io.stdout.write_all(&output.stderr);
    Ok(output.status.code().unwrap_or(1))
}

/// What the user can do in the config file by hand when tx could not write `changes` there:
/// the YAML that switches a plugin off, as [`edit::set_enabled`] writes it into an empty file,
/// and the line to delete for one switched on.
fn by_hand(changes: &[(String, bool)]) -> String {
    let mut lines = Vec::new();
    let off = changes
        .iter()
        .filter(|(_, enabled)| !enabled)
        .fold(String::new(), |text, (id, _)| {
            edit::set_enabled(&text, id, false)
        });
    if !off.is_empty() {
        lines.push("to switch by hand, add to that file:".to_owned());
        lines.push(off.trim_end().to_owned());
    }
    for (id, _) in changes.iter().filter(|(_, enabled)| *enabled) {
        lines.push(format!(
            "to switch {id} on by hand, delete `enabled: false` under plugins.{id} in that file"
        ));
    }
    lines.push("then run `tx update`".to_owned());
    lines.join("\n")
}

fn write_changes(path: &Path, changes: &[(String, bool)]) -> Result<(), VerbError> {
    let mut text = match std::fs::read_to_string(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        read => read.map_err(|error| failed(format!("{}: {error}", path.display())))?,
    };
    for (id, enabled) in changes {
        text = edit::set_enabled(&text, id, *enabled);
    }
    let entries = tx_core::host::user_config::entries(
        &tx_core::host::user_config::parse(&text, path)
            .map_err(failed)?
            .plugins,
    );
    if let Some((id, _)) = changes.iter().find(|(id, enabled)| {
        entries.get(id).is_none_or(|entry| entry.enabled) != *enabled
    }) {
        return Err(failed(format!(
            "{}: could not switch {id}; edit it by hand",
            path.display()
        )));
    }
    let directory = path.parent().expect("a config file has a directory");
    std::fs::create_dir_all(directory)
        .map_err(|error| failed(format!("{}: {error}", directory.display())))?;
    std::fs::write(path, text).map_err(|error| failed(format!("{}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::{by_hand, write_changes};

    #[test]
    fn by_hand_names_the_lines_to_add_and_to_delete() {
        assert_eq!(
            by_hand(&[
                ("board".to_owned(), false),
                ("graph".to_owned(), true),
                ("tune".to_owned(), false),
            ]),
            "to switch by hand, add to that file:\n\
             plugins:\n  board: { enabled: false }\n  tune: { enabled: false }\n\
             to switch graph on by hand, delete `enabled: false` under plugins.graph in that file\n\
             then run `tx update`"
        );
        assert_eq!(
            by_hand(&[("graph".to_owned(), true)]),
            "to switch graph on by hand, delete `enabled: false` under plugins.graph in that file\n\
             then run `tx update`"
        );
    }

    #[test]
    fn switching_creates_a_missing_config_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing/config.yaml");
        write_changes(&path, &[("timeline".to_owned(), false)]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "plugins:\n  timeline: { enabled: false }\n"
        );
        write_changes(&path, &[("timeline".to_owned(), true)]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
    }
}
