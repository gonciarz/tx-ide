//! `tx harness check` for plugins: what is wrong with the installed ones (a problem, exit 1) and what
//! is only odd (a warning). It reads the installation and the files under it and opens no core:
//! nothing is created and no plugin program runs.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use serde_json::Value;

use crate::config::SHIPPED_PLUGINS_DIR;
use crate::host::bundle::Stamp;
use crate::host::setup::{Failure, Installation};
use crate::host::user_config::RETIRED;
use crate::keys::KEYS;
use crate::plugin::manifest::{BIN_DIR, MANIFEST_FILE};
use crate::plugin::{Manifest, PluginStatus};
use crate::program::on_path;
use crate::{roles, updates};

/// What a plugin check found.
pub struct Report {
    /// Lines printed that fail the check; warnings are not counted.
    pub problems: usize,
    /// Installed plugins whose manifest loads, enabled or not.
    pub loaded: usize,
}

/// The first of `ids` that is not an installed plugin.
pub fn unknown<'a>(installation: &Installation, ids: &'a [String]) -> Option<&'a str> {
    ids.iter()
        .map(String::as_str)
        .find(|id| !installation.index.contains(id))
}

/// Prints the problems and warnings of the installed plugins, in plugin order, one line each. With
/// `ids`, only those plugins are checked, and not the config file or the shipped stamp, which
/// belong to no plugin.
pub fn plugins(
    installation: &Installation,
    config_file: &Path,
    ids: &[String],
    out: &mut dyn Write,
) -> Result<Report, Failure> {
    let mut checking = Checking {
        installation,
        out,
        problems: 0,
    };
    let mut loaded = 0;
    let mut owners: BTreeMap<&str, &str> = roles::SHIPPED
        .iter()
        .map(|(name, _)| (*name, roles::PLUGIN_ID))
        .collect();
    let index = &installation.index;
    for state in &installation.activation.plugins {
        let Some(position) = state.installed else {
            continue;
        };
        let installed = &index.plugins[position];
        if !ids.is_empty() && !ids.contains(&installed.id) {
            continue;
        }
        let path = installed.directory.join(MANIFEST_FILE);
        let Ok(manifest) = &installed.manifest else {
            checking.unreadable(position, &path);
            continue;
        };
        loaded += 1;
        // Its settings in config.yaml were refused: the plugin is in error, the file is to fix.
        if let Some(reason) = installation
            .entries
            .get(&installed.id)
            .and_then(|entry| entry.refused.as_ref())
        {
            checking.problem(config_file, format!("plugins.{}.{reason}", installed.id));
        }
        if state.status != PluginStatus::Active {
            continue;
        }
        checking.active(&path, &installed.directory, manifest);
        for problem in &installation.activation.problems {
            if problem.plugin() == installed.id {
                checking.problem(&path, problem);
            }
        }
        for resource in &manifest.resources {
            if let Some(owner) = owners.insert(resource.as_str(), installed.id.as_str()) {
                checking.warning(&path, format!("{resource} replaces \"{owner}\"'s"));
            }
        }
    }
    if ids.is_empty() {
        checking.config(config_file);
        checking.stamp()?;
    }
    Ok(Report {
        problems: checking.problems,
        loaded,
    })
}

struct Checking<'a> {
    installation: &'a Installation,
    out: &'a mut dyn Write,
    problems: usize,
}

impl Checking<'_> {
    fn problem(&mut self, path: &Path, text: impl std::fmt::Display) {
        self.problems += 1;
        writeln!(self.out, "{}: {text}", path.display()).ok();
    }

    fn warning(&mut self, path: &Path, text: impl std::fmt::Display) {
        writeln!(self.out, "{}: warning: {text}", path.display()).ok();
    }

    /// A plugin whose manifest does not load: the manifest's own error, found again by reading
    /// it (the index keeps only the reason), or, for a second copy of an id, where the first is.
    fn unreadable(&mut self, position: usize, path: &Path) {
        let plugins = &self.installation.index.plugins;
        let installed = &plugins[position];
        match plugins[..position]
            .iter()
            .find(|earlier| earlier.id == installed.id)
        {
            Some(first) => {
                self.problems += 1;
                writeln!(
                    self.out,
                    "{}: plugin \"{}\" is also installed in {}",
                    installed.directory.display(),
                    installed.id,
                    first.directory.display()
                )
                .ok();
            }
            None => {
                let error = Manifest::read(path).expect_err("the index found it unreadable");
                self.problems += 1;
                writeln!(self.out, "{error}").ok();
            }
        }
    }

    /// What an active plugin needs from the machine and from the other plugins.
    fn active(&mut self, path: &Path, directory: &Path, manifest: &Manifest) {
        for name in manifest.bins() {
            let program = directory.join(BIN_DIR).join(name);
            match std::fs::metadata(&program) {
                Err(_) => self.problem(path, format!("bin/{name} is missing")),
                Ok(metadata) if metadata.permissions().mode() & 0o111 == 0 => {
                    self.problem(path, format!("bin/{name} is not executable"));
                }
                Ok(_) => {}
            }
        }
        for resource in &manifest.resources {
            if std::fs::metadata(directory.join(resource)).is_err() {
                self.problem(path, format!("resource {resource} is missing"));
            }
        }
        for required in &manifest.requires {
            let state = self
                .installation
                .activation
                .plugins
                .iter()
                .find(|state| state.installed.is_some() && state.id == *required);
            let why = match state.map(|state| &state.status) {
                None => "which is not installed",
                Some(PluginStatus::Disabled) => "which is disabled",
                Some(PluginStatus::Error(_)) => "which does not load",
                Some(_) => continue,
            };
            self.problem(path, format!("requires \"{required}\", {why}"));
        }
        for program in &manifest.needs {
            if !on_path(program) {
                self.warning(path, format!("needs {program}, which is not on PATH"));
            }
        }
    }

    /// `config.yaml`: the engine every launch defaults to must exist, and an entry that names no
    /// plugin is worth a word (never an error: a plugin may be installed on another machine).
    fn config(&mut self, file: &Path) {
        let installation = self.installation;
        // The kinds of the active plugins' engines, sorted.
        let active = &installation.activation.engines;
        let wanted = installation.file.agent.engine;
        if !active.contains_key(&wanted) {
            let names: Vec<String> = active.keys().map(ToString::to_string).collect();
            self.problem(
                file,
                format!(
                    "agent.engine \"{wanted}\" is not an active engine (active: {})",
                    names.join(", ")
                ),
            );
        }
        for warning in config_warnings(installation, file) {
            self.warning(file, warning);
        }
    }

    /// The shipped plugins must come from this tx, and an install that has data must have them.
    fn stamp(&mut self) -> Result<(), Failure> {
        let directories = &self.installation.config.directories;
        let shipped = directories.data.join(SHIPPED_PLUGINS_DIR);
        match Stamp::read(&shipped) {
            Err(error) => {
                self.problems += 1;
                writeln!(self.out, "{error}").ok();
            }
            Ok(Some(stamp)) if stamp.tx_version != crate::VERSION => self.problem(
                &shipped,
                format!(
                    "plugins are from tx {}, this is tx {}: run install --upgrade",
                    stamp.tx_version,
                    crate::VERSION
                ),
            ),
            Ok(Some(_)) => {}
            Ok(None) => {
                if !updates::is_fresh(directories).map_err(Failure::Update)? {
                    self.problem(&shipped, "no shipped plugins are installed: run install");
                }
            }
        }
        Ok(())
    }
}

/// What the `plugins:` of `config.yaml` holds that looks like a slip, one line each, from
/// `plugins.` on. An id that names no installed plugin, with the installed id it is close to. And
/// a setting the plugin's own settings do not have, when its manifest gives it a mapping of them:
/// such a setting is marked as the user's and may well do nothing. Never an error: a plugin may be
/// installed on another machine, and a plugin may read settings its manifest does not list.
/// And a key that is empty because `file`, the config's text, has it as a bare `#` or `~`
/// ([`bare_key`]). `tx config`, `tx harness check` and `tx update` print these.
pub fn config_warnings(installation: &Installation, file: &Path) -> Vec<String> {
    let index = &installation.index;
    // No file is no entries: nothing below asks for its text.
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let mut warnings = Vec::new();
    for (id, entry) in crate::host::user_config::entries(&installation.file.plugins) {
        let unbound = entry.settings.get(KEYS).and_then(Value::as_object);
        for (action, _) in unbound
            .into_iter()
            .flatten()
            .filter(|(_, key)| key.is_null())
        {
            if let Some(key) = bare_key(&text, action) {
                warnings.push(format!(
                    "plugins.{id}.settings.{KEYS}.{action}: the value is empty: quote \"{key}\""
                ));
            }
        }
        let Some(installed) = index.plugins.iter().find(|installed| installed.id == id) else {
            let hint = if RETIRED.contains(&id.as_str()) {
                format!(" (retired: {})", retirement(&id))
            } else {
                did_you_mean(
                    &id,
                    index.plugins.iter().map(|installed| installed.id.as_str()),
                )
            };
            warnings.push(format!("plugins.{id}: no such plugin{hint}"));
            continue;
        };
        let defaults = installed
            .manifest
            .as_ref()
            .ok()
            .and_then(|manifest| manifest.settings.as_object());
        let (Some(defaults), Some(settings)) = (defaults, entry.settings.as_object()) else {
            continue;
        };
        for name in settings.keys().filter(|name| !defaults.contains_key(*name)) {
            let mut hint = did_you_mean(name, defaults.keys().map(String::as_str));
            if hint.is_empty() {
                let names: Vec<&str> = defaults.keys().map(String::as_str).collect();
                hint = format!(" (it has: {})", names.join(", "));
            }
            warnings.push(format!(
                "plugins.{id}.settings.{name}: the plugin's defaults have no such setting{hint}"
            ));
        }
    }
    warnings
}

/// The key a line of the config's `text` gives `action` when that key is one YAML reads as
/// nothing: `#` opens a comment and `~` is null, so `open: #` unbinds the action without a word.
/// Only a line that holds the action and that one character counts; whose `keys` the line is
/// under is not looked at, the caller knows the action is null.
fn bare_key(text: &str, action: &str) -> Option<&'static str> {
    text.lines().find_map(|line| {
        let value = line.trim().strip_prefix(action)?.strip_prefix(':')?.trim();
        ["#", "~"].into_iter().find(|key| *key == value)
    })
}

/// ` (did you mean "<candidate>"?)` for the one of `candidates` a mistyped `name` most likely
/// meant; empty when none is close. Close is at most two edits, and fewer than half of the
/// name's letters: `tune` is not a slip for `tour`.
fn did_you_mean<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> String {
    candidates
        .map(|candidate| (edit_distance(name, candidate), candidate))
        .filter(|(distance, _)| *distance <= 2 && 2 * distance < name.len())
        .min()
        .map(|(_, candidate)| format!(" (did you mean {candidate:?}?)"))
        .unwrap_or_default()
}

/// How many letters have to be added, dropped or replaced to turn `from` into `to`.
fn edit_distance(from: &str, to: &str) -> usize {
    let to: Vec<char> = to.chars().collect();
    let mut row: Vec<usize> = (0..=to.len()).collect();
    for (position, letter) in from.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = position + 1;
        for (column, other) in to.iter().enumerate() {
            let replaced = diagonal + usize::from(letter != *other);
            diagonal = row[column + 1];
            row[column + 1] = replaced.min(diagonal + 1).min(row[column] + 1);
        }
    }
    row[to.len()]
}

/// Why an id that no plugin has any more was once one.
fn retirement(id: &str) -> &'static str {
    match id {
        "hooks" => "agent state moved into core and the engine adapters",
        "history" => "the transcript mirror; core archives conversations through the engines",
        "menu" => "renamed home; an old menu entry no longer configures anything",
        "ide" => "renamed ui; an old ide entry no longer configures anything",
        _ => unreachable!("not in RETIRED"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slip_is_matched_with_the_name_it_is_close_to() {
        assert_eq!(edit_distance("timline", "timeline"), 1);
        assert_eq!(edit_distance("modle", "model"), 2);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("same", "same"), 0);
        let plugins = ["timeline", "tune", "tour", "chat"];
        let hint = |name: &str| did_you_mean(name, plugins.into_iter());
        assert_eq!(hint("timline"), " (did you mean \"timeline\"?)");
        assert_eq!(hint("cht"), " (did you mean \"chat\"?)");
        // Two edits of four letters is another word, not a slip.
        assert_eq!(hint("tone"), " (did you mean \"tune\"?)");
        assert_eq!(hint("tuor"), "");
        assert_eq!(hint("focus-timer"), "");
    }

    #[test]
    fn a_bare_comment_or_null_character_is_found_on_the_actions_line() {
        let text = "plugins:\n  timeline:\n    settings:\n      keys:\n        open: #\n        close:   ~  \n        other: null\n        said: # unbound on purpose\n";
        assert_eq!(bare_key(text, "open"), Some("#"));
        assert_eq!(bare_key(text, "close"), Some("~"));
        assert_eq!(bare_key(text, "other"), None);
        assert_eq!(bare_key(text, "said"), None);
        assert_eq!(bare_key(text, "absent"), None);
    }

    #[test]
    fn a_retired_id_has_a_reason() {
        for id in RETIRED {
            assert!(!retirement(id).is_empty());
        }
    }
}
