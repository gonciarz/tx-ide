//! A tool's settings: declared once ([`Setting`]), kept in the operator's one config file
//! ([`Store`]: `plugins.<id>.settings` of `config.yaml`) and changed in a panel
//! ([`crate::settings_panel::Panel`]).
//!
//! The store rewrites only the keys it changes: `yaml-edit` edits the file in place, so the
//! operator's comments, ordering and flow mappings stay byte for byte. Each write is checked by
//! reading the result back, then lands by a rename, so a crash never leaves half a file.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::SystemTime;

use serde_json::{Map, Value};
use tx_core::TxCore;
use tx_core::host::setup::CONFIG_FILE_ENV;
use tx_core::host::user_config::FILE_NAME;
use yaml_edit::path::{PathError, YamlPath};
use yaml_edit::{ScalarValue, YamlFile, YamlValue};

/// Setting values by key: a toggle is a bool, a choice a string, several choices a list of
/// strings.
pub type Values = Map<String, Value>;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Toggle,
    /// One of `options`; a value written by hand outside them is kept and shown as is.
    Choice(Vec<String>),
    /// Any of `options`; the empty list means all of them.
    Several(Vec<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub key: &'static str,
    /// The panel groups rows under their section's heading, in declaration order.
    pub section: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub kind: Kind,
    pub default: Value,
}

/// `key`'s value in `values`, else its declared default.
pub fn value_of<'a>(settings: &'a [Setting], values: &'a Values, key: &str) -> &'a Value {
    values.get(key).unwrap_or_else(|| {
        &settings
            .iter()
            .find(|setting| setting.key == key)
            .expect("a declared setting")
            .default
    })
}

/// A value as the panel shows it: `on`/`off`, the choice, or the chosen list (`all` when empty).
pub fn display(value: &Value) -> String {
    match value {
        Value::Bool(true) => "on".to_owned(),
        Value::Bool(false) => "off".to_owned(),
        Value::String(text) => text.clone(),
        Value::Array(items) if items.is_empty() => "all".to_owned(),
        Value::Array(items) => items.iter().map(display).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {message}")]
    Yaml { path: PathBuf, message: String },
}

/// One plugin's settings block in `config.yaml`, with the file's modification time when it was
/// last read or written.
#[derive(Debug)]
pub struct Store {
    path: PathBuf,
    plugin: String,
    modified: Option<SystemTime>,
    saved: Values,
}

/// `$TX_CONFIG_FILE` (which tx hands a plugin program for `--config`), else
/// `<config>/config.yaml`.
pub fn config_file(core: &TxCore) -> PathBuf {
    std::env::var_os(CONFIG_FILE_ENV).map_or_else(
        || core.config().directories.config.join(FILE_NAME),
        PathBuf::from,
    )
}

impl Store {
    pub fn open(core: &TxCore, plugin: &str) -> Result<Self, SettingsError> {
        Self::at(config_file(core), plugin)
    }

    pub fn at(path: PathBuf, plugin: &str) -> Result<Self, SettingsError> {
        let mut store = Self {
            path,
            plugin: plugin.to_owned(),
            modified: None,
            saved: Values::new(),
        };
        store.read()?;
        Ok(store)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What the file holds for the plugin: only the keys written there.
    pub fn saved(&self) -> &Values {
        &self.saved
    }

    /// Create the file's directory, which a fresh install does not have, so that an editor
    /// opened on the file can save it.
    pub fn create_directory(&self) -> Result<(), SettingsError> {
        let directory = self.path.parent().expect("a config file has a directory");
        std::fs::create_dir_all(directory).map_err(|source| SettingsError::Io {
            path: directory.to_owned(),
            source,
        })
    }

    fn modified_on_disk(&self) -> Option<SystemTime> {
        std::fs::metadata(&self.path)
            .and_then(|metadata| metadata.modified())
            .ok()
    }

    fn read_text(&self) -> Result<String, SettingsError> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => Ok(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(source) => Err(SettingsError::Io {
                path: self.path.clone(),
                source,
            }),
        }
    }

    fn block(&self, text: &str) -> Result<Values, SettingsError> {
        let document: serde_norway::Value =
            serde_norway::from_str(text).map_err(|error| self.yaml_error(error))?;
        let block = document
            .get("plugins")
            .and_then(|plugins| plugins.get(&self.plugin))
            .and_then(|entry| entry.get("settings"));
        match block.map(serde_json::to_value) {
            None | Some(Ok(Value::Null)) => Ok(Values::new()),
            Some(Ok(Value::Object(values))) => Ok(values),
            Some(Ok(_)) => Err(SettingsError::Yaml {
                path: self.path.clone(),
                message: format!("plugins.{}.settings is not a mapping", self.plugin),
            }),
            Some(Err(error)) => Err(self.yaml_error(error)),
        }
    }

    fn yaml_error(&self, error: impl std::fmt::Display) -> SettingsError {
        SettingsError::Yaml {
            path: self.path.clone(),
            message: error.to_string(),
        }
    }

    fn read(&mut self) -> Result<(), SettingsError> {
        let modified = self.modified_on_disk();
        let text = self.read_text()?;
        self.saved = self.block(&text)?;
        self.modified = modified;
        Ok(())
    }

    /// Re-read the file if it changed on disk since the last read or write: the keys whose
    /// value changed (added, edited or removed). Empty when nothing did.
    pub fn reload(&mut self) -> Result<Vec<String>, SettingsError> {
        if self.modified_on_disk() == self.modified {
            return Ok(Vec::new());
        }
        let before = std::mem::take(&mut self.saved);
        // a failed read keeps the last good block, so the next tick tries again
        if let Err(error) = self.read() {
            self.saved = before;
            return Err(error);
        }
        let mut changed: Vec<String> = before
            .keys()
            .chain(self.saved.keys())
            .filter(|key| before.get(*key) != self.saved.get(*key))
            .cloned()
            .collect();
        changed.sort_unstable();
        changed.dedup();
        Ok(changed)
    }

    /// What the operator can do in the file by hand when a change could not be saved (a
    /// read-only config, a file that does not parse): the YAML that sets `key` to `value`, or
    /// for `None` the key to delete so that its default comes back.
    pub fn by_hand(&self, key: &str, value: Option<&Value>) -> String {
        let plugin = &self.plugin;
        match value {
            // a JSON value is YAML's flow style, so it reads back as the same value
            Some(value) => format!(
                "to set it by hand, add: plugins: {{ {plugin}: {{ settings: {{ {key}: {value} }} }} }}"
            ),
            None => format!("to reset it by hand, delete plugins.{plugin}.settings.{key}"),
        }
    }

    /// Write `key: value` into the plugin's block, leaving the rest of the file untouched.
    pub fn save(&mut self, key: &str, value: &Value) -> Result<(), SettingsError> {
        let text = self.read_text()?;
        let file = YamlFile::from_str(&text).map_err(|error| self.yaml_error(error))?;
        let document = file.ensure_document();
        let path = format!("plugins.{}.settings.{key}", self.plugin);
        document
            .try_set_path(&path, yaml_value(value))
            .map_err(|error| self.yaml_error(format!("{path}: {error}")))?;
        let written = file.to_string();
        let block = self.block(&written)?;
        if block.get(key) != Some(value) {
            return Err(self.yaml_error(format!(
                "{path}: the edit would not read back as {value}; file left as it was"
            )));
        }
        self.replace(&written)?;
        self.saved = block;
        self.modified = self.modified_on_disk();
        Ok(())
    }

    /// Remove `key` from the plugin's block and prune any parent mappings (`settings`, `<id>`,
    /// `plugins`) left empty, leaving the rest of the file untouched.
    pub fn remove(&mut self, key: &str) -> Result<(), SettingsError> {
        let text = self.read_text()?;
        let file = YamlFile::from_str(&text).map_err(|error| self.yaml_error(error))?;
        let Some(document) = file.document() else {
            return Ok(());
        };
        let path = format!("plugins.{}.settings.{key}", self.plugin);
        match document.try_remove_path(&path) {
            Ok(_) => {}
            Err(PathError::NotFound { .. } | PathError::NoRoot) => return Ok(()),
            Err(error) => return Err(self.yaml_error(format!("{path}: {error}"))),
        }
        for ancestor in [
            format!("plugins.{}.settings", self.plugin),
            format!("plugins.{}", self.plugin),
            "plugins".to_owned(),
        ] {
            let empty = match document.try_get_path(&ancestor) {
                Ok(node) => node.as_mapping().is_some_and(|mapping| mapping.is_empty())
                    || node
                        .as_scalar()
                        .is_some_and(|scalar| scalar.as_string().is_empty()),
                Err(_) => false,
            };
            if !empty {
                break;
            }
            document
                .try_remove_path(&ancestor)
                .map_err(|error| self.yaml_error(format!("{ancestor}: {error}")))?;
        }
        let written = file.to_string();
        let block = self.block(&written)?;
        if block.contains_key(key) {
            return Err(self.yaml_error(format!(
                "{path}: the edit would still read back; file left as it was"
            )));
        }
        self.replace(&written)?;
        self.saved = block;
        self.modified = self.modified_on_disk();
        Ok(())
    }

    /// The new text lands by a rename next to the real file (a symlinked `config.yaml` keeps
    /// its link), with the old file's permissions.
    fn replace(&self, text: &str) -> Result<(), SettingsError> {
        let io = |source| SettingsError::Io {
            path: self.path.clone(),
            source,
        };
        let target = std::fs::canonicalize(&self.path).unwrap_or_else(|_| self.path.clone());
        let directory = target.parent().expect("a config file has a directory");
        std::fs::create_dir_all(directory).map_err(io)?;
        let temporary = directory.join(format!(
            ".{}.{}.tmp",
            target
                .file_name()
                .expect("a config file has a name")
                .to_string_lossy(),
            std::process::id()
        ));
        std::fs::write(&temporary, text).map_err(io)?;
        if let Ok(metadata) = std::fs::metadata(&target) {
            std::fs::set_permissions(&temporary, metadata.permissions()).map_err(io)?;
        }
        std::fs::rename(&temporary, &target).map_err(io)
    }
}

fn yaml_value(value: &Value) -> YamlValue {
    match value {
        Value::Bool(flag) => YamlValue::scalar(ScalarValue::from(*flag)),
        Value::String(text) => YamlValue::scalar(ScalarValue::from(text.as_str())),
        Value::Array(items) => YamlValue::Sequence(items.iter().map(yaml_value).collect()),
        Value::Null | Value::Number(_) | Value::Object(_) => {
            unreachable!("settings values are bools, strings or lists")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "\
# my config
plugins:
  home: { enabled: true }   # keep me
  timeline:
    settings:
      window: 2h   # hand-set
theme: terminal
";

    fn store(text: &str) -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.yaml");
        std::fs::write(&path, text).unwrap();
        let store = Store::at(path, "timeline").unwrap();
        (directory, store)
    }

    #[test]
    fn save_changes_only_the_key_and_keeps_comments() {
        let (_directory, mut store) = store(CONFIG);
        assert_eq!(store.saved().get("window"), Some(&Value::from("2h")));
        store.save("hide_idle", &Value::Bool(true)).unwrap();
        store
            .save("states", &serde_json::json!(["working", "idle"]))
            .unwrap();
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(text.contains("# my config\n"), "{text}");
        assert!(
            text.contains("home: { enabled: true }   # keep me"),
            "{text}"
        );
        assert!(text.contains("window: 2h   # hand-set"), "{text}");
        assert!(text.contains("theme: terminal"), "{text}");
        assert_eq!(store.saved().get("hide_idle"), Some(&Value::Bool(true)));
        assert_eq!(
            Store::at(store.path().to_owned(), "timeline")
                .unwrap()
                .saved(),
            store.saved()
        );
    }

    #[test]
    fn save_into_a_missing_file_creates_the_block() {
        let directory = tempfile::tempdir().unwrap();
        let mut store = Store::at(directory.path().join("config.yaml"), "timeline").unwrap();
        assert!(store.saved().is_empty());
        store.save("window", &Value::from("1h")).unwrap();
        let reread = Store::at(store.path().to_owned(), "timeline").unwrap();
        assert_eq!(reread.saved().get("window"), Some(&Value::from("1h")));
    }

    #[test]
    fn create_directory_makes_room_for_a_first_config_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing/tx-ide/config.yaml");
        let store = Store::at(path.clone(), "timeline").unwrap();
        assert!(!path.parent().unwrap().exists());
        store.create_directory().unwrap();
        // what an editor does on save
        std::fs::write(&path, "theme: { name: terminal }\n").unwrap();
        store.create_directory().unwrap();
        assert!(path.exists());
    }

    #[test]
    fn by_hand_gives_yaml_that_reads_back_as_the_value() {
        let (_directory, store) = store(CONFIG);
        for (key, value) in [
            ("window", Value::from("1h")),
            ("hide_ended", Value::Bool(true)),
            ("states", serde_json::json!(["working", "idle"])),
        ] {
            let line = store.by_hand(key, Some(&value));
            let yaml = line.strip_prefix("to set it by hand, add: ").unwrap();
            assert_eq!(store.block(yaml).unwrap().get(key), Some(&value), "{line}");
        }
        assert_eq!(
            store.by_hand("window", Some(&Value::from("1h"))),
            "to set it by hand, add: plugins: { timeline: { settings: { window: \"1h\" } } }"
        );
        assert_eq!(
            store.by_hand("window", None),
            "to reset it by hand, delete plugins.timeline.settings.window"
        );
    }

    #[test]
    fn reload_reports_the_keys_a_hand_edit_changed() {
        let (_directory, mut store) = store(CONFIG);
        assert!(store.reload().unwrap().is_empty());
        store.save("window", &Value::from("4h")).unwrap();
        // our own write is not a change from outside
        assert!(store.reload().unwrap().is_empty());
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            store.path(),
            "plugins:\n  timeline:\n    settings: { hide_idle: true }\n",
        )
        .unwrap();
        assert_eq!(store.reload().unwrap(), vec!["hide_idle", "window"]);
        assert_eq!(store.saved().get("window"), None);
    }

    #[test]
    fn remove_deletes_the_key_and_prunes_empty_mappings() {
        // Other plugins stay when timeline becomes empty.
        let (_directory, mut settings_store) = store(CONFIG);
        settings_store.remove("window").unwrap();
        let text = std::fs::read_to_string(settings_store.path()).unwrap();
        assert!(text.contains("# my config\n"), "{text}");
        assert!(
            text.contains("home: { enabled: true }   # keep me"),
            "{text}"
        );
        assert!(text.contains("theme: terminal"), "{text}");
        assert!(!text.contains("timeline"), "{text}");
        assert!(!text.contains("window"), "{text}");
        assert!(settings_store.saved().is_empty());
        assert!(settings_store.reload().unwrap().is_empty());

        // When timeline was the only plugin, `plugins:` is pruned too.
        let (_directory, mut settings_store) = store(
            "# top\nplugins:\n  timeline:\n    settings:\n      window: 2h\ntheme: terminal\n",
        );
        settings_store.remove("window").unwrap();
        let text = std::fs::read_to_string(settings_store.path()).unwrap();
        assert!(!text.contains("plugins"), "{text}");
        assert!(text.contains("# top\n"), "{text}");
        assert!(text.contains("theme: terminal"), "{text}");

        // Sibling settings keep the block intact.
        let (_directory, mut settings_store) =
            store("plugins:\n  timeline:\n    settings:\n      window: 2h\n      arrows: false\n");
        settings_store.remove("window").unwrap();
        let text = std::fs::read_to_string(settings_store.path()).unwrap();
        assert!(!text.contains("window"), "{text}");
        assert!(text.contains("arrows: false"), "{text}");
        assert_eq!(settings_store.saved().get("arrows"), Some(&Value::Bool(false)));

        // Sibling plugin fields (`enabled: false`) keep the plugin entry when `settings:` goes.
        let (_directory, mut settings_store) = store(
            "plugins:\n  timeline:\n    enabled: false\n    settings:\n      window: 2h\n",
        );
        settings_store.remove("window").unwrap();
        let text = std::fs::read_to_string(settings_store.path()).unwrap();
        assert!(!text.contains("settings"), "{text}");
        assert!(!text.contains("window"), "{text}");
        assert!(text.contains("enabled: false"), "{text}");

        // Flow mapping and sole-entry file both prune cleanly.
        let (_directory, mut settings_store) =
            store("plugins: { timeline: { settings: { window: 2h } } }\n");
        settings_store.remove("window").unwrap();
        let text = std::fs::read_to_string(settings_store.path()).unwrap();
        assert!(!text.contains("window"), "{text}");
        assert!(!text.contains("plugins"), "{text}");
        assert!(settings_store.saved().is_empty());
    }
}
