//! `tx config`: the config as tx reads it. The defaults are assembled, never stored: the core's
//! own (`defaults.yaml`: `agent:`, `worktree:` and `theme:`) and, for every installed plugin, the
//! `settings` of its manifest. The user's `<config>/config.yaml` holds only what they change
//! and is laid over them ([`crate::merge_settings`]), so nothing ever has to write the defaults
//! into that file.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::Path;

use serde_json::Value;

use crate::host::user_config::{ConfigError, RETIRED};
use crate::plugin::{Index, MANIFEST_FILE};

/// The core's own defaults, with the comments that document each key.
pub const CORE_DEFAULTS: &str = include_str!("../../defaults.yaml");

/// Every value tx wrote into a new `config.yaml` before the split, per key: the list of values the
/// key was ever given. Frozen. It tells the values an older install wrote from the ones the user
/// did, for [`seeded_lines`]; nothing is dropped on its word.
const SEEDED: &str = include_str!("../../seeded.yaml");

const PLUGINS_KEY: &str = "plugins";
const SETTINGS_KEY: &str = "settings";
const ENABLED_KEY: &str = "enabled";

/// Every default spelled out, as one commented config file: what `tx config --defaults` prints.
/// A plugin's settings are the `settings:` block of its `plugin.yaml` as written, comments and
/// all, when that block alone reads as the settings the manifest parsed to; any other way of
/// writing them (a flow mapping that goes on over several lines, an alias to an anchor elsewhere
/// in the file) is printed as the parsed value, without its comments. Only this printout reads
/// the manifests' text: the defaults tx works with are [`defaults_value`]. A plugin whose manifest
/// does not read has no defaults to print: it is listed as in error, with the reason.
pub fn defaults_text(index: &Index) -> String {
    let mut text = format!(
        "# tx's defaults, for this build and the plugins installed here. Your own config.yaml\n\
         # (`tx config --path`) holds only the keys you change; `tx config` shows the two merged.\n\n\
         {CORE_DEFAULTS}\n\
         # The plugins that are installed. `enabled: false` switches one off; `tx plugins` shows the\n\
         # result.\n\
         {PLUGINS_KEY}:"
    );
    let mut any = false;
    let mut in_user = false;
    let mut seen = BTreeSet::new();
    // A second directory of an id is not the plugin.
    for installed in index
        .plugins
        .iter()
        .filter(|installed| seen.insert(installed.id.as_str()))
    {
        if index.is_user(installed) && !in_user {
            in_user = true;
            text.push_str("\n  # your plugins");
        }
        any = true;
        let manifest = match &installed.manifest {
            Ok(manifest) => manifest,
            Err(reason) => {
                let line = format!("  {}:", installed.id);
                write!(text, "\n{line:<44} # error: {}", manifest_error(reason)).unwrap();
                continue;
            }
        };
        if manifest.settings.is_null() {
            write!(text, "\n  {}: {{ enabled: true }}", installed.id).unwrap();
            continue;
        }
        write!(text, "\n  {}:\n    enabled: true", installed.id).unwrap();
        let written = std::fs::read_to_string(installed.directory.join(MANIFEST_FILE))
            .ok()
            .and_then(|text| settings_block(&text))
            .filter(|block| block.value().as_ref() == Some(&manifest.settings));
        match written {
            Some(Block::Inline(value)) => write!(text, "\n    {SETTINGS_KEY}: {value}").unwrap(),
            Some(Block::Lines(lines)) => {
                write!(text, "\n    {SETTINGS_KEY}:").unwrap();
                for line in lines {
                    if line.is_empty() {
                        text.push('\n');
                    } else {
                        write!(text, "\n      {line}").unwrap();
                    }
                }
            }
            // The block is not the settings on its own, or the file changed under the index: the
            // values without their comments.
            None => {
                write!(text, "\n    {SETTINGS_KEY}:").unwrap();
                let settings = serde_norway::to_string(&manifest.settings)
                    .expect("settings that were read from YAML are written as YAML");
                for line in settings.lines() {
                    write!(text, "\n      {line}").unwrap();
                }
            }
        }
    }
    if !any {
        text.push_str(" {}");
    }
    text.push('\n');
    text
}

/// What a view says after `# error: ` for a plugin whose manifest does not read; the file is the
/// `plugin.yaml` of the plugin the line names.
pub fn manifest_error(reason: &str) -> String {
    format!("{MANIFEST_FILE}: {reason}")
}

/// The `settings:` of a manifest as its file has it.
#[derive(Debug, PartialEq, Eq)]
enum Block {
    /// On the key's own line: `settings: { editor: nvim }`.
    Inline(String),
    /// On the lines under the key, with their common indentation removed.
    Lines(Vec<String>),
}

impl Block {
    /// What the block reads as when it stands alone under `settings:`; `None` when that is not
    /// YAML.
    fn value(&self) -> Option<Value> {
        let mut text = format!("{SETTINGS_KEY}:");
        match self {
            Block::Inline(value) => write!(text, " {value}").unwrap(),
            Block::Lines(lines) => {
                for line in lines {
                    write!(text, "\n  {line}").unwrap();
                }
            }
        }
        let mut read: Value = serde_norway::from_str(&text).ok()?;
        Some(read[SETTINGS_KEY].take())
    }
}

/// The top-level `settings:` of a manifest's text: its value as written, comments included.
fn settings_block(manifest: &str) -> Option<Block> {
    let mut lines = manifest.lines();
    let rest = lines.find_map(|line| line.strip_prefix("settings:"))?;
    let inline = rest.trim();
    if !inline.is_empty() && !inline.starts_with('#') {
        return Some(Block::Inline(inline.to_owned()));
    }
    let top_level = |line: &str| !line.starts_with([' ', '#']) && !line.trim().is_empty();
    let mut block: Vec<&str> = lines.take_while(|line| !top_level(line)).collect();
    while block
        .last()
        .is_some_and(|line| line.trim().is_empty() || !line.starts_with(' '))
    {
        block.pop();
    }
    let indent = block
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()?;
    Some(Block::Lines(
        block
            .iter()
            .map(|line| line.get(indent..).unwrap_or("").trim_end().to_owned())
            .collect(),
    ))
}

/// A config file's text as a value; `Null` for an empty one. `path` only names the file in
/// errors.
pub fn value(text: &str, path: &Path) -> Result<Value, ConfigError> {
    serde_norway::from_str(text)
        .map_err(|error| ConfigError(format!("{}: {error}", path.display())))
}

/// The user's `config.yaml` as a value: `Null` when there is none, or it is empty.
pub fn read_user(path: &Path) -> Result<Value, ConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => value(&text, path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(ConfigError(format!("{}: {error}", path.display()))),
    }
}

/// The defaults as one value: the core's own, and for every installed plugin whose manifest
/// loaded, `enabled: true` and the settings that manifest parsed to. This is what the user's file
/// is compared with and laid over, so it never reads a manifest's text: however a plugin writes
/// its `settings:`, a manifest that loaded has defaults. A plugin whose manifest does not read
/// has none: it is there as an empty mapping, which keeps its place among the plugins for
/// [`effective_text`] to show it in error and gives the user's file nothing to repeat.
pub fn defaults_value(index: &Index) -> Value {
    let mut defaults = value(CORE_DEFAULTS, Path::new("the built-in defaults"))
        .expect("the core's own defaults parse");
    let mut seen = BTreeSet::new();
    let plugins: serde_json::Map<String, Value> = index
        .plugins
        .iter()
        // A second directory of an id is not the plugin.
        .filter(|installed| seen.insert(installed.id.as_str()))
        .map(|installed| {
            let mut entry = serde_json::json!({});
            if let Ok(manifest) = &installed.manifest {
                entry[ENABLED_KEY] = Value::Bool(true);
                if !manifest.settings.is_null() {
                    entry[SETTINGS_KEY] = manifest.settings.clone();
                }
            }
            (installed.id.clone(), entry)
        })
        .collect();
    defaults[PLUGINS_KEY] = Value::Object(plugins);
    defaults
}

/// `user` without the values equal to today's default: dropping one changes nothing tx does. Any
/// other value stays, one an older install wrote included ([`seeded_lines`] names those). A
/// mapping left empty goes too; `Null` when nothing is left.
pub fn minimized(user: Value, defaults: &Value) -> Value {
    strip(user, Some(defaults)).unwrap_or(Value::Null)
}

fn strip(user: Value, default: Option<&Value>) -> Option<Value> {
    match user {
        Value::Object(entries) => {
            let kept: serde_json::Map<String, Value> = entries
                .into_iter()
                .filter_map(|(key, value)| {
                    let default = default.and_then(|default| default.get(&key));
                    strip(value, default).map(|value| (key, value))
                })
                .collect();
            (!kept.is_empty()).then_some(Value::Object(kept))
        }
        value => (default != Some(&value)).then_some(value),
    }
}

/// The values of `config` that an older install wrote there ([`SEEDED`]) and that are not today's
/// default, one line each: `<dotted.key>: <value>`, then what it is and what to do. Such a value
/// changes what tx does, and tx cannot tell whether the user left it on purpose, so
/// `--minimize` keeps it and prints these lines. Most are a matter of taste. One that names
/// something that no longer exists is not: `breaks` says, by dotted key, what such a value
/// breaks (`breaks tx create: …`), and its line leads with that.
pub fn seeded_lines(
    config: &Value,
    defaults: &Value,
    breaks: &BTreeMap<&str, String>,
) -> Vec<String> {
    let seeded = value(SEEDED, Path::new("seeded.yaml")).expect("the frozen seeded values parse");
    let mut lines = Vec::new();
    seeded_under(
        &mut lines,
        "",
        config,
        Some(defaults),
        Some(&seeded),
        breaks,
    );
    lines
}

fn seeded_under(
    lines: &mut Vec<String>,
    key: &str,
    config: &Value,
    default: Option<&Value>,
    seeded: Option<&Value>,
    breaks: &BTreeMap<&str, String>,
) {
    if let Value::Object(entries) = config {
        for (name, value) in entries {
            let key = if key.is_empty() {
                name.clone()
            } else {
                format!("{key}.{name}")
            };
            seeded_under(
                lines,
                &key,
                value,
                default.and_then(|default| default.get(name)),
                seeded.and_then(|seeded| seeded.get(name)),
                breaks,
            );
        }
        return;
    }
    let was_seeded = seeded
        .and_then(Value::as_array)
        .is_some_and(|values| values.contains(config));
    if !was_seeded || default == Some(config) {
        return;
    }
    let today = match default {
        Some(default) => format!("today's default is {}", flow(default)),
        None => "tx has no default for it today".to_owned(),
    };
    lines.push(match breaks.get(key) {
        Some(breaks) => format!(
            "{key}: {} — {breaks}; an older install wrote this; {today}; delete the line",
            flow(config)
        ),
        None => format!(
            "{key}: {} — an older install wrote this; {today}; delete the line to follow tx",
            flow(config)
        ),
    });
}

/// How many values a config holds: its leaves, a list counting as one and a `null` under a key
/// too, since it replaces a default. An empty file holds none.
pub fn count(config: &Value) -> usize {
    match config {
        Value::Object(entries) => entries
            .values()
            .map(|value| if value.is_null() { 1 } else { count(value) })
            .sum(),
        Value::Null => 0,
        _ => 1,
    }
}

/// The text `tx config --minimize` writes: a header naming the file it replaced, then what is left.
pub fn minimized_text(minimized: &Value, backup: &Path) -> String {
    let mut text = format!(
        "# Your changes to tx's defaults (`tx config --defaults` lists them all). Written by\n\
         # `tx config --minimize`; the file before, comments and all, is {}.\n",
        backup.display()
    );
    if !minimized.is_null() {
        text.push_str(
            &serde_norway::to_string(minimized).expect("a config read from YAML writes as YAML"),
        );
    }
    text
}

/// The user's config laid over the defaults, one line per value; a value the user's file sets is
/// marked as theirs, and as redundant when it only repeats the default. A plugin in `errors` is
/// shown as in error with what the map says of it (the setting `config.yaml` got wrong, or why
/// its `plugin.yaml` does not read) instead of its merged settings; plugins in `user_plugins`
/// are separated under `# your plugins`.
pub fn effective_text(
    defaults: &Value,
    mut user: Value,
    path: &Path,
    errors: &BTreeMap<&str, String>,
    user_plugins: &BTreeSet<&str>,
) -> String {
    if let Some(plugins) = user.get_mut(PLUGINS_KEY).and_then(Value::as_object_mut) {
        plugins.retain(|id, _| !RETIRED.contains(&id.as_str()));
        // `settings: null` is no settings of the user's: the plugin's own stay.
        for entry in plugins.values_mut().filter_map(Value::as_object_mut) {
            entry.retain(|key, value| key != SETTINGS_KEY || !value.is_null());
        }
    }
    let mut merged = defaults.clone();
    // An empty file is null, which would replace the defaults whole.
    if !user.is_null() {
        crate::merge_settings(&mut merged, user.clone());
    }
    let mut text = format!(
        "# tx's defaults with {} laid over them. `tx config --defaults` documents every key.\n",
        path.display()
    );
    for (key, value) in merged.as_object().into_iter().flatten() {
        let section = (key == PLUGINS_KEY).then_some((errors, user_plugins));
        emit(
            &mut text,
            0,
            key,
            value,
            defaults.get(key),
            user.get(key),
            section,
        );
    }
    text
}

fn emit(
    text: &mut String,
    depth: usize,
    key: &str,
    merged: &Value,
    default: Option<&Value>,
    user: Option<&Value>,
    plugins: Option<(&BTreeMap<&str, String>, &BTreeSet<&str>)>,
) {
    let indent = "  ".repeat(depth);
    let key = scalar(&Value::String(key.to_owned()));
    if let Some(entries) = merged.as_object().filter(|entries| !entries.is_empty()) {
        writeln!(text, "{indent}{key}:").unwrap();
        let mut in_user = false;
        let mut past_user = false;
        for (name, value) in entries {
            if let Some((_, user_plugins)) = plugins {
                let is_user = user_plugins.contains(name.as_str());
                if is_user && !in_user {
                    in_user = true;
                    writeln!(text, "  {indent}# your plugins").unwrap();
                } else if !is_user && in_user && !past_user {
                    past_user = true;
                    writeln!(text, "  {indent}# not installed").unwrap();
                }
            }
            if let Some(error) = plugins.and_then(|(errors, _)| errors.get(name.as_str())) {
                let plugin_key = scalar(&Value::String(name.to_owned()));
                let line = format!("  {indent}{plugin_key}:");
                writeln!(text, "{line:<44} # error: {error}").unwrap();
                continue;
            }
            emit(
                text,
                depth + 1,
                name,
                value,
                default.and_then(|default| default.get(name)),
                user.and_then(|user| user.get(name)),
                None,
            );
        }
        return;
    }
    let line = format!("{indent}{key}: {}", flow(merged));
    match user {
        None => writeln!(text, "{line}").unwrap(),
        Some(user) if Some(user) == default => {
            writeln!(text, "{line:<44} # yours, same as the default").unwrap();
        }
        Some(_) => writeln!(text, "{line:<44} # yours").unwrap(),
    }
}

/// A value on one line: a scalar as YAML writes it, a list in YAML's flow style, an empty
/// mapping as `{}`.
fn flow(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(flow).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(entries) => {
            let entries: Vec<String> = entries
                .iter()
                .map(|(key, value)| {
                    format!("{}: {}", scalar(&Value::String(key.clone())), flow(value))
                })
                .collect();
            format!("{{{}}}", entries.join(", "))
        }
        scalar_value => scalar(scalar_value),
    }
}

fn scalar(value: &Value) -> String {
    serde_norway::to_string(value)
        .expect("a scalar serialises")
        .trim_end()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::user_config::{self, AgentDefaults, ThemeSettings, WorktreeSettings};
    use serde_json::json;

    fn path() -> &'static Path {
        Path::new("/c/config.yaml")
    }

    /// The core's own defaults say exactly what a missing config file means.
    #[test]
    fn the_core_defaults_are_the_built_in_defaults() {
        let config = user_config::parse(CORE_DEFAULTS, path()).unwrap();
        assert_eq!(config.agent, AgentDefaults::default());
        assert_eq!(config.worktree, WorktreeSettings::default());
        assert_eq!(config.theme, ThemeSettings::default());
        assert!(config.plugins.is_empty());
    }

    #[test]
    fn a_manifests_settings_are_taken_as_written() {
        assert_eq!(
            settings_block("id: a\nsettings: { editor: nvim }   # the editor\nverbs: []\n"),
            Some(Block::Inline("{ editor: nvim }   # the editor".to_owned()))
        );
        assert_eq!(
            settings_block(
                "id: a\nsettings:\n  # what it runs\n  editor: nvim\n\n  keys:\n    open: t  # prefix+t\n\n# next\nverbs: []\n"
            ),
            Some(Block::Lines(
                [
                    "# what it runs",
                    "editor: nvim",
                    "",
                    "keys:",
                    "  open: t  # prefix+t"
                ]
                .map(str::to_owned)
                .to_vec()
            ))
        );
        assert_eq!(settings_block("id: a\nverbs: []\n"), None);
        assert_eq!(settings_block("id: a\nsettings:\nverbs: []\n"), None);
    }

    /// A block is printed as written only when it alone reads as the settings: one cut out of a
    /// value that goes on elsewhere does not.
    #[test]
    fn a_block_reads_as_the_settings_or_is_not_one() {
        let read = |manifest: &str| settings_block(manifest).unwrap().value();
        assert_eq!(
            read("id: a\nsettings: { editor: nvim }   # the editor\nverbs: []\n"),
            Some(json!({"editor": "nvim"}))
        );
        assert_eq!(
            read("id: a\nsettings:\n  # what it runs\n  editor: nvim\n\n  keys:\n    open: t\n"),
            Some(json!({"editor": "nvim", "keys": {"open": "t"}}))
        );
        // A flow mapping over several lines: the key's own line holds only its opening brace.
        assert_eq!(
            settings_block("id: a\nsettings: {\n  editor: nvim,\n  depth: 2 }\nverbs: []\n"),
            Some(Block::Inline("{".to_owned()))
        );
        assert_eq!(
            read("id: a\nsettings: {\n  editor: nvim,\n  depth: 2 }\nverbs: []\n"),
            None
        );
        // An alias reads, but not as the settings without the anchor it names.
        assert_eq!(
            read("id: a\nshared: &shared { editor: nvim }\nsettings: *shared\n"),
            None
        );
    }

    #[test]
    fn the_users_values_are_laid_over_the_defaults_and_marked() {
        let defaults = value(
            "agent: { engine: claude, effort: 3, roles: [] }\n\
             plugins:\n  assistant: { enabled: true, settings: { model: opus, effort: 2 } }\n  chat: { enabled: true }\n",
            path(),
        )
        .unwrap();
        let user = value(
            "agent: { effort: 4, engine: claude }\n\
             plugins:\n  assistant: { settings: { effort: 3 } }\n  chat: { enabled: false, settings: null }\n  hooks: { enabled: true }\n",
            path(),
        )
        .unwrap();
        let text = effective_text(&defaults, user, path(), &BTreeMap::new(), &BTreeSet::new());
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "agent:",
                "  engine: claude                             # yours, same as the default",
                "  effort: 4                                  # yours",
                "  roles: []",
                "plugins:",
                "  assistant:",
                "    enabled: true",
                "    settings:",
                "      model: opus",
                "      effort: 3                              # yours",
                "  chat:",
                "    enabled: false                           # yours",
            ],
            "a retired plugin's entry is left out\n{text}"
        );
    }

    #[test]
    fn a_refused_plugin_is_marked_in_error_instead_of_enabled() {
        let defaults = value(
            "plugins:\n  assistant: { enabled: true, settings: { keys: { ask: '/' } } }\n  chat: { enabled: true }\n",
            path(),
        )
        .unwrap();
        let user = value(
            "plugins:\n  assistant: { settings: { keys: { open: '?' } } }\n",
            path(),
        )
        .unwrap();
        let errors = BTreeMap::from([(
            "assistant",
            "config.yaml: plugins.assistant.settings.keys.open: no such action (this plugin has: ask)"
                .to_owned(),
        )]);
        let text = effective_text(&defaults, user, path(), &errors, &BTreeSet::new());
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "plugins:",
                "  assistant:                                 # error: config.yaml: plugins.assistant.settings.keys.open: no such action (this plugin has: ask)",
                "  chat:",
                "    enabled: true",
            ],
            "{text}"
        );
    }

    /// A plugin whose manifest does not read has no defaults, only its place among the plugins:
    /// it is in error there, whether or not the user's file names it.
    #[test]
    fn a_plugin_whose_manifest_does_not_read_is_marked_in_error_in_its_place() {
        let defaults = value(
            "plugins:\n  chat: { enabled: true }\n  broken: {}\n  mytool: {}\n  other: { enabled: true }\n",
            path(),
        )
        .unwrap();
        let user = value(
            "plugins:\n  mytool: { settings: { greeting: hey } }\n",
            path(),
        )
        .unwrap();
        let errors = BTreeMap::from([
            ("broken", manifest_error("line 2: unknown field `verbz`")),
            ("mytool", manifest_error("line 1: missing field `api`")),
        ]);
        let user_plugins = BTreeSet::from(["mytool", "other"]);
        let text = effective_text(&defaults, user, path(), &errors, &user_plugins);
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "plugins:",
                "  chat:",
                "    enabled: true",
                "  broken:                                    # error: plugin.yaml: line 2: unknown field `verbz`",
                "  # your plugins",
                "  mytool:                                    # error: plugin.yaml: line 1: missing field `api`",
                "  other:",
                "    enabled: true",
            ],
            "{text}"
        );
    }

    #[test]
    fn user_plugins_are_separated_under_your_plugins() {
        let defaults = value(
            "plugins:\n  chat: { enabled: true }\n  mytool: { enabled: true, settings: { greeting: hello } }\n",
            path(),
        )
        .unwrap();
        let user = value(
            "plugins:\n  mytool: { settings: { greeting: hey } }\n",
            path(),
        )
        .unwrap();
        let user_plugins = BTreeSet::from(["mytool"]);
        let text = effective_text(&defaults, user, path(), &BTreeMap::new(), &user_plugins);
        let lines: Vec<&str> = text.lines().skip(1).collect();
        assert_eq!(
            lines,
            [
                "plugins:",
                "  chat:",
                "    enabled: true",
                "  # your plugins",
                "  mytool:",
                "    enabled: true",
                "    settings:",
                "      greeting: hey                          # yours",
            ],
            "{text}"
        );
    }

    #[test]
    fn an_empty_user_file_shows_the_defaults_unmarked() {
        let defaults = value(CORE_DEFAULTS, path()).unwrap();
        let text = effective_text(
            &defaults,
            Value::Null,
            path(),
            &BTreeMap::new(),
            &BTreeSet::new(),
        );
        assert!(!text.contains("# yours"), "{text}");
        assert!(text.contains("  definition: developer\n"), "{text}");
        assert!(
            text.contains("  build_outputs: [target, node_modules, .venv, dist, .next]\n"),
            "{text}"
        );
    }

    /// Only a value equal to today's default goes: dropping it changes nothing. What an older
    /// install wrote and today's default no longer is stays in the file, and is named as that.
    #[test]
    fn minimizing_drops_todays_defaults_and_names_what_an_older_install_wrote() {
        let defaults = json!({
            "agent": {"engine": "claude", "roles": [], "effort": 3, "model": "claude-opus-5-5"},
            "plugins": {
                "assistant": {"enabled": true, "settings": {"effort": 3}},
                "attention": {"enabled": true, "settings": {"command": null}},
            },
        });
        let user = json!({
            "agent": {
                "engine": "claude",
                "roles": ["COMMON", "DEVELOPER"],
                "effort": "high",
                "model": null,
            },
            "plugins": {
                "assistant": {"enabled": true, "settings": {"effort": 3, "model": "sonnet"}},
                "attention": {"settings": {"command": null}},
                "engine-codex": {"enabled": false},
                "kill": {"enabled": true},
            },
        });
        assert_eq!(count(&user), 10);
        let kept = minimized(user, &defaults);
        assert_eq!(
            kept,
            json!({
                "agent": {"roles": ["COMMON", "DEVELOPER"], "effort": "high", "model": null},
                "plugins": {
                    "assistant": {"settings": {"model": "sonnet"}},
                    "engine-codex": {"enabled": false},
                    "kill": {"enabled": true},
                },
            })
        );
        assert_eq!(count(&kept), 6);
        // The user's own values (the assistant's model, the switched-off engine) are not named.
        assert_eq!(
            seeded_lines(&kept, &defaults, &BTreeMap::new()),
            [
                "agent.roles: [COMMON, DEVELOPER] — an older install wrote this; today's default \
                 is []; delete the line to follow tx",
                "agent.effort: high — an older install wrote this; today's default is 3; delete \
                 the line to follow tx",
                "agent.model: null — an older install wrote this; today's default is \
                 claude-opus-5-5; delete the line to follow tx",
                "plugins.kill.enabled: true — an older install wrote this; tx has no default for \
                 it today; delete the line to follow tx",
            ]
        );
        assert_eq!(
            minimized(json!({"agent": {"engine": "claude"}}), &defaults),
            Value::Null
        );
        assert_eq!(
            seeded_lines(&Value::Null, &defaults, &BTreeMap::new()),
            [""; 0]
        );
    }

    /// A value an older install wrote that names something gone is no matter of taste: its line
    /// leads with what it breaks. A key that breaks something but was never seeded is the
    /// user's own, and is not named.
    #[test]
    fn a_seeded_value_that_breaks_something_says_so() {
        let defaults = json!({"agent": {"roles": [], "effort": 3, "model": "claude-opus-5-5"}});
        let config = json!({
            "agent": {"roles": ["COMMON", "DEVELOPER"], "effort": "high", "model": "mine"},
        });
        let breaks = BTreeMap::from([
            (
                "agent.roles",
                "breaks tx create: there is no role DEVELOPER".to_owned(),
            ),
            ("agent.model", "breaks something".to_owned()),
        ]);
        assert_eq!(
            seeded_lines(&config, &defaults, &breaks),
            [
                "agent.roles: [COMMON, DEVELOPER] — breaks tx create: there is no role DEVELOPER; \
                 an older install wrote this; today's default is []; delete the line",
                "agent.effort: high — an older install wrote this; today's default is 3; delete \
                 the line to follow tx",
            ]
        );
    }
}
