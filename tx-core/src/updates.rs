//! One-time update steps: what a newer tx needs done once per machine (move files, rewrite a
//! setting, retire leftovers), so nobody does it by hand.
//!
//! `<data>/update-version` holds one integer, the last step applied; absent reads 0.
//! `UPDATE_STEPS` is append-only, versions strictly increasing from 1. Each step is
//! idempotent (it checks before it acts): `<config>` may be shared across machines, so a second
//! machine may find the work already done.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::config::{Directories, SHIPPED_PLUGINS_DIR, USER_HARNESS_DIR};
use crate::host::user_config;

/// Under the data directory: the last update step applied, one integer and a newline.
pub const STAMP_FILE: &str = "update-version";

/// What an update step, or a plugin's updater, asks of the operator once it ran.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// Running agents carry paths or environment the step changed: respawn them.
    pub respawn_agents: bool,
}

/// What an update step reports once it ran.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub outcome: Outcome,
    /// What the step did on this machine, for a step that does one thing here and another
    /// there: `tx update` says it after the description, on the step's line.
    pub did: Option<String>,
}

/// One update step. `run` sees only the directories, never an open core.
pub struct UpdateStep {
    pub version: u32,
    pub description: &'static str,
    pub run: fn(&Directories) -> io::Result<Done>,
}

/// Every update step, in order. Append only.
pub const UPDATE_STEPS: &[UpdateStep] = &[
    UpdateStep {
        version: 1,
        description: "the harness: move <config>/definitions to <config>/harness, remove <data>/definitions",
        run: definitions_to_harness,
    },
    UpdateStep {
        version: 2,
        description: "plugins run as their own programs",
        run: plugins_run_as_their_own_programs,
    },
    UpdateStep {
        version: 3,
        // This step used to copy C-a into the user's tmux.conf. Keep its number for
        // existing stamps. The IDE now supplies that default without a personal override.
        description: "the IDE defaults to C-a without writing a personal tmux.conf",
        run: |_| Ok(Done::default()),
    },
    UpdateStep {
        version: 4,
        description: "roles move into the harness: move <config>/roles to <config>/harness/roles, remove <data>/roles",
        run: roles_to_harness,
    },
    UpdateStep {
        version: 5,
        description: "the ide plugin was renamed to ui: rename plugins.ide to plugins.ui in config.yaml",
        run: ide_to_ui,
    },
    UpdateStep {
        version: 6,
        description: "tx-assistant is an agent definition: move TX-ASSISTANT extensions and migrate assistant records",
        run: assistant_role_to_agent,
    },
];

/// What a step that has nothing else to say reports when running agents must be respawned.
const RESPAWN: Done = Done {
    outcome: Outcome {
        respawn_agents: true,
    },
    did: None,
};

/// The harness directories' name before step 1.
const DEFINITIONS_DIR: &str = "definitions";
/// The roles directory name before step 4.
const ROLES_DIR: &str = "roles";
/// The terminal background polarity file before and after step 5.
const OLD_POLARITY_FILE: &str = "plugins/ide/terminal-background";
const NEW_POLARITY_FILE: &str = "plugins/ui/terminal-background";

/// Step 6: `tx-assistant` became a standalone agent definition (`agents/tx-assistant.md`) and
/// the `TX-ASSISTANT` role was retired. Moves `<config>/harness/roles/TX-ASSISTANT.d/*` and
/// `TX-ASSISTANT.local.md` under `<config>/harness/agents/tx-assistant.d/` and
/// `tx-assistant.local.md`, and migrates stored assistant records (`roles` holding
/// `TX-ASSISTANT`) to `definition: { "agent": "tx-assistant" }`.
fn assistant_role_to_agent(directories: &Directories) -> io::Result<Done> {
    let harness = directories.config.join(USER_HARNESS_DIR);
    let old_dropins = harness.join("roles/TX-ASSISTANT.d");
    let new_dropins = harness.join("agents/tx-assistant.d");
    let mut moved_files = 0usize;

    if old_dropins.is_dir() {
        std::fs::create_dir_all(&new_dropins)?;
        for entry in std::fs::read_dir(&old_dropins)? {
            let entry = entry?;
            let destination = new_dropins.join(entry.file_name());
            if destination.symlink_metadata().is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "both {} and {} exist: merge them by hand, then remove the old file",
                        entry.path().display(),
                        destination.display()
                    ),
                ));
            }
            std::fs::rename(entry.path(), &destination)?;
            moved_files += 1;
        }
        let _ = std::fs::remove_dir(&old_dropins);
    }

    let old_local = harness.join("roles/TX-ASSISTANT.local.md");
    let new_local = harness.join("agents/tx-assistant.local.md");
    if old_local.symlink_metadata().is_ok() {
        if new_local.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "both {} and {} exist: merge them by hand, then remove the old file",
                    old_local.display(),
                    new_local.display()
                ),
            ));
        }
        if let Some(parent) = new_local.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&old_local, &new_local)?;
        moved_files += 1;
    }

    let migrated_records = migrate_assistant_records(directories)?;
    let mut parts = Vec::new();
    if moved_files > 0 {
        parts.push(format!("moved {moved_files} extension file(s)"));
    }
    if migrated_records > 0 {
        parts.push(format!("migrated {migrated_records} assistant record(s)"));
    }
    let did = if parts.is_empty() {
        Some("nothing to migrate".to_owned())
    } else {
        Some(parts.join(", "))
    };
    Ok(Done {
        outcome: Outcome {
            respawn_agents: moved_files > 0 || migrated_records > 0,
        },
        did,
    })
}

fn migrate_assistant_records(directories: &Directories) -> io::Result<usize> {
    let agents_dir = directories.data.join("agents");
    let entries = match std::fs::read_dir(&agents_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut migrated = 0usize;
    for entry in entries {
        let record_path = entry?.path().join("agent.json");
        let text = match std::fs::read_to_string(&record_path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let Ok(mut record) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let has_assistant_role = record
            .get("roles")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|roles| {
                roles
                    .iter()
                    .any(|role| role.as_str() == Some("TX-ASSISTANT"))
            });
        if !has_assistant_role {
            continue;
        }
        if let Some(object) = record.as_object_mut() {
            let remaining: Vec<serde_json::Value> = object
                .get("roles")
                .and_then(serde_json::Value::as_array)
                .map(|roles| {
                    roles
                        .iter()
                        .filter(|role| {
                            !matches!(role.as_str(), Some("TX-ASSISTANT") | Some("COMMON"))
                        })
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            object.insert("roles".to_owned(), serde_json::Value::Array(remaining));
            object.insert(
                "definition".to_owned(),
                serde_json::json!({ "agent": "tx-assistant" }),
            );
        }
        let mut serialized = serde_json::to_string_pretty(&record)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
        serialized.push('\n');
        std::fs::write(&record_path, serialized)?;
        migrated += 1;
    }
    Ok(migrated)
}

/// Step 5: the `ide` plugin was renamed to `ui`. Moves `<data>/plugins/ide/terminal-background`
/// to `<data>/plugins/ui/terminal-background` when present, and renames `plugins.ide` to
/// `plugins.ui` in `<config>/config.yaml` while preserving comments and layout.
///
/// - When both `plugins.ide` and `plugins.ui` exist, refuses so the user merges them by hand.
/// - When `<config>/config.yaml` cannot be written (read-only file or store), warns on stderr
///   and counts as applied so future updates are not blocked.
fn ide_to_ui(directories: &Directories) -> io::Result<Done> {
    move_polarity_file(directories)?;

    let file = directories.config.join(user_config::FILE_NAME);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Done {
                outcome: Outcome::default(),
                did: Some("no config.yaml, nothing to change".to_owned()),
            });
        }
        Err(error) => return Err(error),
    };
    let parsed = user_config::parse(&text, &file)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    if !parsed.plugins.contains_key("ide") {
        return Ok(Done {
            outcome: Outcome::default(),
            did: Some("no plugins.ide entry in config.yaml".to_owned()),
        });
    }
    if parsed.plugins.contains_key("ui") {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{}: both plugins.ide and plugins.ui exist: merge plugins.ide into plugins.ui by hand, then remove plugins.ide",
                file.display()
            ),
        ));
    }

    let path = file.display();
    let Some(rewritten) = rename_plugin_key(&text, "ide", "ui").filter(|candidate| {
        user_config::parse(candidate, &file)
            .is_ok_and(|config| config.plugins.contains_key("ui") && !config.plugins.contains_key("ide"))
    }) else {
        eprintln!(
            "tx: update: step 5 could not rewrite {path} automatically\n\
             tx: update: the ide plugin was renamed to ui; rename plugins.ide to plugins.ui in that file yourself"
        );
        return Ok(Done {
            outcome: Outcome::default(),
            did: Some(format!(
                "could not rewrite {path}: rename plugins.ide to plugins.ui by hand"
            )),
        });
    };

    if let Err(error) = write_config_preserving_link(&file, &rewritten) {
        eprintln!(
            "tx: update: step 5 could not write {path}: {error}\n\
             tx: update: the ide plugin was renamed to ui; rename plugins.ide to plugins.ui in that file yourself"
        );
        return Ok(Done {
            outcome: Outcome::default(),
            did: Some(format!(
                "could not write {path}: rename plugins.ide to plugins.ui by hand"
            )),
        });
    }

    Ok(Done {
        outcome: Outcome::default(),
        did: Some(format!("renamed plugins.ide to plugins.ui in {path}")),
    })
}

fn move_polarity_file(directories: &Directories) -> io::Result<()> {
    let old = directories.data.join(OLD_POLARITY_FILE);
    let new = directories.data.join(NEW_POLARITY_FILE);
    if old.symlink_metadata().is_ok() && new.symlink_metadata().is_err() {
        if let Some(parent) = new.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&old, &new)?;
        if let Some(old_directory) = old.parent() {
            let _ = std::fs::remove_dir(old_directory);
        }
    }
    Ok(())
}

/// Replaces `file` (or the target behind a symlink) atomically with `content`, preserving file
/// permissions and refusing to overwrite a read-only file.
fn write_config_preserving_link(file: &Path, content: &str) -> io::Result<()> {
    let target = if file.symlink_metadata()?.file_type().is_symlink() {
        std::fs::canonicalize(file)?
    } else {
        file.to_path_buf()
    };
    let metadata = std::fs::metadata(&target)?;
    if metadata.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "file is read-only",
        ));
    }
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "config path has no parent")
    })?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".config.yaml.")
        .suffix(".tmp")
        .tempfile_in(parent)?;
    temporary.write_all(content.as_bytes())?;
    temporary
        .as_file()
        .set_permissions(metadata.permissions())?;
    temporary
        .persist(&target)
        .map_err(|error| error.error)?;
    Ok(())
}

fn without_yaml_comment(line: &str) -> &str {
    let trimmed = line.trim();
    if trimmed.starts_with('#') {
        return "";
    }
    trimmed
        .find(" #")
        .map_or(trimmed, |index| trimmed[..index].trim_end())
}

/// Renames `plugins.<old>` to `plugins.<new>` in YAML text while keeping comments and layout.
fn rename_plugin_key(text: &str, old: &str, new: &str) -> Option<String> {
    let trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();

    if let Some(block) = lines
        .iter()
        .position(|line| !line.starts_with([' ', '\t']) && without_yaml_comment(line) == "plugins:")
    {
        let end = (block + 1..lines.len())
            .find(|&index| {
                let line = &lines[index];
                !line.starts_with([' ', '\t']) && !without_yaml_comment(line).is_empty()
            })
            .unwrap_or(lines.len());
        let indent = (block + 1..end)
            .map(|index| &lines[index])
            .find(|line| !without_yaml_comment(line).is_empty())
            .map(|line| line.len() - line.trim_start().len())?;
        for line in &mut lines[block + 1..end] {
            if without_yaml_comment(line).is_empty() {
                continue;
            }
            let leading = line.len() - line.trim_start().len();
            if leading != indent {
                continue;
            }
            let rest = &line[leading..];
            for pattern in [format!("{old}:"), format!("\"{old}\":"), format!("'{old}':")] {
                if let Some(after) = rest.strip_prefix(&pattern)
                    && (after.is_empty() || after.starts_with([' ', '\t', '#']))
                {
                    *line = format!("{}{new}:{after}", &line[..leading]);
                    return Some(rejoin_lines(lines, trailing_newline));
                }
            }
        }
        return None;
    }

    // Inline flow mapping: `plugins: { ide: ... }`.
    let flow_index = lines.iter().position(|line| {
        !line.starts_with([' ', '\t']) && without_yaml_comment(line).starts_with("plugins:")
    })?;
    let replaced = rename_flow_plugin_key(&lines[flow_index], old, new)?;
    lines[flow_index] = replaced;
    Some(rejoin_lines(lines, trailing_newline))
}

fn rename_flow_plugin_key(line: &str, old: &str, new: &str) -> Option<String> {
    let code_end = line.find(" #").unwrap_or(line.len());
    let code = &line[..code_end];
    let open = code.find('{')?;
    let close = code.rfind('}')?;
    let inner = &line[open + 1..close];
    let bytes = inner.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => {
                let at_boundary = index == 0 || matches!(bytes[index - 1], b' ' | b'\t' | b',');
                if at_boundary {
                    for pattern in [format!("{old}:"), format!("\"{old}\":"), format!("'{old}':")] {
                        if let Some(after) = inner[index..].strip_prefix(&pattern)
                            && (after.is_empty() || after.starts_with([' ', '\t', '{', '}']))
                        {
                            let end = index + pattern.len();
                            return Some(format!(
                                "{}{{{}{new}:{}}}{}",
                                &line[..open],
                                &inner[..index],
                                &inner[end..],
                                &line[close + 1..]
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn rejoin_lines(lines: Vec<String>, trailing_newline: bool) -> String {
    let mut joined = lines.join("\n");
    if trailing_newline {
        joined.push('\n');
    }
    joined
}

/// Step 4: roles moved into the unified harness tree (`harness/roles/`). The user's
/// `<config>/roles/` moves into `<config>/harness/roles/`; the old shipped `<data>/roles/` is
/// removed (shipped roles now publish under `<data>/harness/roles/`), and a symlink there goes
/// without its target.
fn roles_to_harness(directories: &Directories) -> io::Result<Done> {
    let old = directories.config.join(ROLES_DIR);
    let harness = directories.config.join(USER_HARNESS_DIR);
    let new = harness.join(ROLES_DIR);
    if old.symlink_metadata().is_ok() {
        if new.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "both {} and {} exist: merge the first into the second by hand, then remove it",
                    old.display(),
                    new.display()
                ),
            ));
        }
        std::fs::create_dir_all(&harness)?;
        std::fs::rename(&old, &new)?;
    }
    let shipped = directories.data.join(ROLES_DIR);
    match shipped.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&shipped)?,
        Ok(_) => std::fs::remove_file(&shipped)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(Done::default())
}

/// Step 1: `definitions/` became `harness/`. The user's tree moves; the shipped one is written
/// again under `<data>/harness/` by the IDE's updater, so the old one goes, and a symlink there
/// goes without its target. Running agents link skills under the old path: respawn them.
fn definitions_to_harness(directories: &Directories) -> io::Result<Done> {
    let old = directories.config.join(DEFINITIONS_DIR);
    let new = directories.config.join(USER_HARNESS_DIR);
    if old.symlink_metadata().is_ok() {
        if new.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "both {} and {} exist: merge the first into the second by hand, then remove it",
                    old.display(),
                    new.display()
                ),
            ));
        }
        std::fs::rename(&old, &new)?;
    }
    let shipped = directories.data.join(DEFINITIONS_DIR);
    match shipped.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&shipped)?,
        Ok(_) => std::fs::remove_file(&shipped)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(RESPAWN)
}

/// Step 2. Changes no file. Agents started before the upgrade keep reporting through `txi hook`;
/// one respawned wires its engine's own program as its hook command.
fn plugins_run_as_their_own_programs(_: &Directories) -> io::Result<Done> {
    Ok(RESPAWN)
}

/// A step that ran, as `apply_pending` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    pub version: u32,
    pub description: &'static str,
    pub outcome: Outcome,
    /// See [`Done::did`].
    pub did: Option<String>,
}

impl Applied {
    /// The step's line in what `tx update` prints: its description, then what it did here.
    pub fn line(&self) -> String {
        let Self {
            version,
            description,
            ..
        } = self;
        match &self.did {
            Some(did) => format!("update {version}: {description}: {did}"),
            None => format!("update {version}: {description}"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: not an update version: {text:?}", path.display())]
    Malformed { path: PathBuf, text: String },
    #[error("update step {version} ({description}) failed: {source}")]
    Failed {
        version: u32,
        description: &'static str,
        source: io::Error,
    },
}

/// The last update step this tx knows.
pub fn latest() -> u32 {
    latest_of(UPDATE_STEPS)
}

fn latest_of(steps: &[UpdateStep]) -> u32 {
    steps.last().map_or(0, |step| step.version)
}

pub fn stamp_path(directories: &Directories) -> PathBuf {
    directories.data.join(STAMP_FILE)
}

/// The stamp; absent reads 0.
pub fn current(directories: &Directories) -> Result<u32, UpdateError> {
    Ok(read_stamp(directories)?.unwrap_or(0))
}

fn read_stamp(directories: &Directories) -> Result<Option<u32>, UpdateError> {
    let path = stamp_path(directories);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(UpdateError::Io { path, source }),
    };
    match text.trim().parse() {
        Ok(version) => Ok(Some(version)),
        Err(_) => Err(UpdateError::Malformed { path, text }),
    }
}

/// Nothing to update: `<data>` is absent or empty, and `<config>` holds no subdirectory (a lone
/// `config.yaml` is the operator's settings, not tx's files). `<data>/shipped` does not count:
/// `tx setup` and `tx update` lay the shipped plugins out there before any step runs. Nor does
/// the stamp: it is tx's own note about the install, not data.
pub fn is_fresh(directories: &Directories) -> Result<bool, UpdateError> {
    let data_empty = entries(&directories.data)?
        .iter()
        .all(|path| path.ends_with(SHIPPED_PLUGINS_DIR) || path.ends_with(STAMP_FILE));
    let config_has_directory = entries(&directories.config)?
        .iter()
        .any(|path| path.is_dir());
    Ok(data_empty && !config_has_directory)
}

/// A directory's entries; an absent directory has none.
fn entries(directory: &Path) -> Result<Vec<PathBuf>, UpdateError> {
    let failed = |source| UpdateError::Io {
        path: directory.to_path_buf(),
        source,
    };
    let reader = match std::fs::read_dir(directory) {
        Ok(reader) => reader,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(failed(error)),
    };
    reader
        .map(|entry| entry.map(|entry| entry.path()).map_err(failed))
        .collect()
}

/// `(current, latest)` when steps are pending; `None` when up to date, fresh, or ahead of
/// this tx.
pub fn behind(directories: &Directories) -> Result<Option<(u32, u32)>, UpdateError> {
    behind_of(directories, UPDATE_STEPS)
}

fn behind_of(
    directories: &Directories,
    steps: &[UpdateStep],
) -> Result<Option<(u32, u32)>, UpdateError> {
    let latest = latest_of(steps);
    let current = match read_stamp(directories)? {
        Some(version) => version,
        None if is_fresh(directories)? => return Ok(None),
        None => 0,
    };
    Ok((current < latest).then_some((current, latest)))
}

/// Runs every pending step in order, writing the stamp after each, so a failure leaves it
/// at the last success; `report` hears of each as it lands. A fresh install is stamped at the
/// latest version without running any.
pub fn apply_pending(
    directories: &Directories,
    report: impl FnMut(Applied),
) -> Result<(), UpdateError> {
    apply_pending_with(directories, UPDATE_STEPS, report)
}

fn apply_pending_with(
    directories: &Directories,
    steps: &[UpdateStep],
    mut report: impl FnMut(Applied),
) -> Result<(), UpdateError> {
    let stamp = read_stamp(directories)?;
    let latest = latest_of(steps);
    let current = match stamp {
        Some(version) => version,
        None if is_fresh(directories)? => latest,
        None => 0,
    };
    for step in steps.iter().filter(|step| step.version > current) {
        let done = (step.run)(directories).map_err(|source| UpdateError::Failed {
            version: step.version,
            description: step.description,
            source,
        })?;
        write_stamp(directories, step.version)?;
        report(Applied {
            version: step.version,
            description: step.description,
            outcome: done.outcome,
            did: done.did,
        });
    }
    // An absent stamp is written even when nothing ran (fresh, or no step pending).
    if stamp.is_none() {
        write_stamp(directories, latest)?;
    }
    Ok(())
}

/// Temp file in `<data>` plus rename: a reader sees the old stamp or the new one.
fn write_stamp(directories: &Directories, version: u32) -> Result<(), UpdateError> {
    let data = &directories.data;
    let failed = |path: &Path| {
        let path = path.to_path_buf();
        move |source| UpdateError::Io { path, source }
    };
    std::fs::create_dir_all(data).map_err(failed(data))?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".update-version.")
        .suffix(".tmp")
        .tempfile_in(data)
        .map_err(failed(data))?;
    writeln!(temporary, "{version}").map_err(failed(temporary.path()))?;
    let path = stamp_path(directories);
    temporary
        .persist(&path)
        .map_err(|error| failed(&path)(error.error))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> (tempfile::TempDir, Directories) {
        let root = tempfile::tempdir().unwrap();
        let directories = Directories::under(root.path());
        (root, directories)
    }

    /// Not fresh: a record directory exists.
    fn used_layout() -> (tempfile::TempDir, Directories) {
        let (root, directories) = layout();
        std::fs::create_dir_all(directories.data.join("agents")).unwrap();
        (root, directories)
    }

    fn stamp(directories: &Directories) -> String {
        std::fs::read_to_string(stamp_path(directories)).unwrap()
    }

    /// Idempotent: checks before it acts.
    fn touch(directories: &Directories, name: &str) -> io::Result<()> {
        let path = directories.data.join(name);
        if path.exists() {
            return Ok(());
        }
        std::fs::write(path, "")
    }

    fn first(directories: &Directories) -> io::Result<Done> {
        // Ran after the stamp of nothing: the stamp must still read 0 here.
        assert_eq!(current(directories).unwrap(), 0);
        touch(directories, "first")?;
        Ok(Done::default())
    }

    fn second(directories: &Directories) -> io::Result<Done> {
        assert_eq!(current(directories).unwrap(), 1, "stamped after the first");
        assert!(directories.data.join("first").exists(), "ran in order");
        touch(directories, "second")?;
        Ok(Done {
            did: Some("here".to_owned()),
            ..RESPAWN
        })
    }

    fn broken(_: &Directories) -> io::Result<Done> {
        Err(io::Error::other("boom"))
    }

    const TWO: &[UpdateStep] = &[
        UpdateStep {
            version: 1,
            description: "first",
            run: first,
        },
        UpdateStep {
            version: 2,
            description: "second",
            run: second,
        },
    ];

    fn collect(directories: &Directories, steps: &[UpdateStep]) -> Vec<Applied> {
        let mut applied = Vec::new();
        apply_pending_with(directories, steps, |one| applied.push(one)).unwrap();
        applied
    }

    #[test]
    fn shipped_versions_count_up_from_one() {
        for (index, step) in UPDATE_STEPS.iter().enumerate() {
            assert_eq!(step.version as usize, index + 1, "{}", step.description);
        }
        assert_eq!(latest(), UPDATE_STEPS.len() as u32);
    }

    #[test]
    fn step_two_changes_no_file_and_asks_for_a_respawn() {
        let (_root, directories) = used_layout();
        let before = entries(&directories.data).unwrap();
        let applied = collect(&directories, UPDATE_STEPS);
        assert_eq!(applied.len(), UPDATE_STEPS.len());
        assert_eq!(applied[1].version, 2);
        assert_eq!(applied[1].description, "plugins run as their own programs");
        assert!(applied[1].outcome.respawn_agents);
        let mut after = entries(&directories.data).unwrap();
        after.retain(|path| !path.ends_with(STAMP_FILE));
        assert_eq!(after, before);
        assert_eq!(stamp(&directories), format!("{}\n", latest()));
    }

    #[test]
    fn an_absent_stamp_reads_zero() {
        let (_root, directories) = layout();
        assert_eq!(current(&directories).unwrap(), 0);
    }

    #[test]
    fn a_malformed_stamp_is_an_error() {
        let (_root, directories) = used_layout();
        std::fs::write(stamp_path(&directories), "two\n").unwrap();
        assert!(matches!(
            current(&directories),
            Err(UpdateError::Malformed { .. })
        ));
    }

    #[test]
    fn runs_pending_in_order_and_stamps_after_each() {
        let (_root, directories) = used_layout();
        let applied = collect(&directories, TWO);
        assert_eq!(
            applied,
            vec![
                Applied {
                    version: 1,
                    description: "first",
                    outcome: Outcome::default(),
                    did: None,
                },
                Applied {
                    version: 2,
                    description: "second",
                    outcome: Outcome {
                        respawn_agents: true
                    },
                    did: Some("here".to_owned()),
                },
            ]
        );
        assert_eq!(applied[0].line(), "update 1: first");
        assert_eq!(applied[1].line(), "update 2: second: here");
        assert_eq!(stamp(&directories), "2\n");
        assert_eq!(behind_of(&directories, TWO).unwrap(), None);
    }

    #[test]
    fn runs_only_what_the_stamp_has_not_seen() {
        let (_root, directories) = used_layout();
        std::fs::write(directories.data.join("first"), "").unwrap();
        std::fs::write(stamp_path(&directories), "1\n").unwrap();
        assert_eq!(behind_of(&directories, TWO).unwrap(), Some((1, 2)));
        let applied = collect(&directories, TWO);
        assert_eq!(
            applied.iter().map(|one| one.version).collect::<Vec<_>>(),
            [2]
        );
    }

    #[test]
    fn a_failure_keeps_the_stamp_at_the_last_success() {
        let (_root, directories) = used_layout();
        let steps = &[
            UpdateStep {
                version: 1,
                description: "first",
                run: first,
            },
            UpdateStep {
                version: 2,
                description: "broken",
                run: broken,
            },
        ];
        let mut applied = Vec::new();
        let error = apply_pending_with(&directories, steps, |one| applied.push(one)).unwrap_err();
        assert!(
            matches!(error, UpdateError::Failed { version: 2, .. }),
            "{error}"
        );
        assert_eq!(error.to_string(), "update step 2 (broken) failed: boom");
        assert_eq!(applied.len(), 1, "the first was reported");
        assert_eq!(stamp(&directories), "1\n");
    }

    #[test]
    fn a_rerun_does_nothing() {
        let (_root, directories) = used_layout();
        collect(&directories, TWO);
        assert!(collect(&directories, TWO).is_empty());
        assert_eq!(stamp(&directories), "2\n");
    }

    #[test]
    fn a_rerun_after_a_lost_stamp_is_idempotent() {
        let (_root, directories) = used_layout();
        collect(&directories, TWO);
        std::fs::remove_file(stamp_path(&directories)).unwrap();
        // The steps check before they act, so running them again changes nothing; only
        // `first`'s own stamp assertion needs the stamp gone, which it is.
        assert_eq!(collect(&directories, TWO).len(), 2);
        assert_eq!(stamp(&directories), "2\n");
    }

    #[test]
    fn a_fresh_install_is_stamped_at_the_latest_without_running() {
        let (_root, directories) = layout();
        std::fs::create_dir_all(&directories.config).unwrap();
        std::fs::write(directories.config.join("config.yaml"), "").unwrap();
        assert!(is_fresh(&directories).unwrap());
        assert_eq!(behind_of(&directories, TWO).unwrap(), None);
        assert!(collect(&directories, TWO).is_empty());
        assert_eq!(stamp(&directories), "2\n");
        assert!(!directories.data.join("first").exists());
    }

    #[test]
    fn shipped_plugins_laid_out_first_leave_the_install_fresh() {
        let (_root, directories) = layout();
        let shipped = directories.data.join(SHIPPED_PLUGINS_DIR);
        std::fs::create_dir_all(shipped.join("mockup")).unwrap();
        std::fs::write(shipped.join(".selection"), "{}").unwrap();
        assert!(is_fresh(&directories).unwrap());
        assert!(collect(&directories, TWO).is_empty());
        assert_eq!(stamp(&directories), "2\n");
        assert!(!directories.data.join("first").exists());
    }

    #[test]
    fn a_lost_stamp_with_nothing_pending_is_written_back() {
        let (_root, directories) = used_layout();
        assert!(collect(&directories, &[]).is_empty());
        assert_eq!(stamp(&directories), "0\n");
    }

    fn old_layout() -> (tempfile::TempDir, Directories) {
        let (root, directories) = used_layout();
        let user = directories.config.join("definitions/agents");
        std::fs::create_dir_all(&user).unwrap();
        std::fs::write(user.join("x.md"), "mine").unwrap();
        let shipped = directories.data.join("definitions/skills/s");
        std::fs::create_dir_all(&shipped).unwrap();
        std::fs::write(shipped.join("SKILL.md"), "shipped").unwrap();
        (root, directories)
    }

    #[test]
    fn step_one_moves_the_users_definitions_and_drops_the_shipped_ones() {
        let (_root, directories) = old_layout();
        let applied = collect(&directories, UPDATE_STEPS);
        assert_eq!(applied.len(), UPDATE_STEPS.len());
        assert_eq!(applied[0].version, 1);
        assert!(applied[0].outcome.respawn_agents);
        assert_eq!(
            std::fs::read_to_string(directories.config.join("harness/agents/x.md")).unwrap(),
            "mine"
        );
        assert!(!directories.config.join("definitions").exists());
        assert!(!directories.data.join("definitions").exists());
        assert_eq!(stamp(&directories), format!("{}\n", latest()));
        assert!(
            collect(&directories, UPDATE_STEPS).is_empty(),
            "a rerun does nothing"
        );
    }

    #[test]
    fn step_one_again_after_a_lost_stamp_changes_nothing() {
        let (_root, directories) = old_layout();
        collect(&directories, UPDATE_STEPS);
        std::fs::remove_file(stamp_path(&directories)).unwrap();
        std::fs::create_dir_all(directories.data.join("harness")).unwrap();
        assert_eq!(collect(&directories, UPDATE_STEPS).len(), UPDATE_STEPS.len());
        assert!(directories.config.join("harness/agents/x.md").exists());
        assert!(directories.data.join("harness").exists());
    }

    #[test]
    fn step_one_refuses_when_both_trees_exist() {
        let (_root, directories) = old_layout();
        std::fs::create_dir_all(directories.config.join("harness")).unwrap();
        let error = apply_pending(&directories, |_| {}).unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains(&directories.config.join("definitions").display().to_string()),
            "{text}"
        );
        assert!(
            text.contains(&directories.config.join("harness").display().to_string()),
            "{text}"
        );
        assert!(directories.config.join("definitions/agents/x.md").exists());
        assert!(
            directories.data.join("definitions").exists(),
            "nothing removed"
        );
        assert_eq!(current(&directories).unwrap(), 0);
    }

    #[test]
    fn step_one_removes_a_shipped_symlink_without_following_it() {
        let (root, directories) = used_layout();
        let target = root.path().join("elsewhere");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("kept"), "").unwrap();
        std::os::unix::fs::symlink(&target, directories.data.join("definitions")).unwrap();
        collect(&directories, UPDATE_STEPS);
        assert!(
            directories
                .data
                .join("definitions")
                .symlink_metadata()
                .is_err()
        );
        assert!(target.join("kept").exists());
    }

    #[test]
    fn a_data_directory_holding_only_the_stamp_is_fresh() {
        let (_root, directories) = layout();
        write_stamp(&directories, 1).unwrap();
        assert!(is_fresh(&directories).unwrap());
    }

    #[test]
    fn a_config_subdirectory_is_not_fresh() {
        let (_root, directories) = layout();
        std::fs::create_dir_all(directories.config.join("roles")).unwrap();
        assert!(!is_fresh(&directories).unwrap());
        assert_eq!(behind_of(&directories, TWO).unwrap(), Some((0, 2)));
    }

    #[test]
    fn step_four_moves_roles_into_harness_and_removes_shipped_roles() {
        let (_root, directories) = used_layout();
        let user_roles = directories.config.join("roles");
        std::fs::create_dir_all(&user_roles).unwrap();
        std::fs::write(user_roles.join("COMMON.local.md"), "my rules").unwrap();
        let shipped_roles = directories.data.join("roles");
        std::fs::create_dir_all(&shipped_roles).unwrap();
        std::fs::write(shipped_roles.join("COMMON.md"), "old shipped").unwrap();
        std::fs::write(stamp_path(&directories), "3\n").unwrap();

        let applied = collect(&directories, UPDATE_STEPS);
        assert_eq!(applied.len(), UPDATE_STEPS.len() - 3);
        assert_eq!(applied[0].version, 4);
        assert_eq!(applied[1].version, 5);
        assert_eq!(
            std::fs::read_to_string(directories.config.join("harness/roles/COMMON.local.md"))
                .unwrap(),
            "my rules"
        );
        assert!(!directories.config.join("roles").exists());
        assert!(!directories.data.join("roles").exists());
        assert_eq!(stamp(&directories), format!("{}\n", latest()));
        assert!(collect(&directories, UPDATE_STEPS).is_empty());
    }

    #[test]
    fn step_four_refuses_when_both_roles_trees_exist() {
        let (_root, directories) = used_layout();
        std::fs::create_dir_all(directories.config.join("roles")).unwrap();
        std::fs::write(directories.config.join("roles/A.md"), "old").unwrap();
        std::fs::create_dir_all(directories.config.join("harness/roles")).unwrap();
        std::fs::write(stamp_path(&directories), "3\n").unwrap();

        let error = apply_pending(&directories, |_| {}).unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains(&directories.config.join("roles").display().to_string()),
            "{text}"
        );
        assert!(
            text.contains(
                &directories
                    .config
                    .join("harness/roles")
                    .display()
                    .to_string()
            ),
            "{text}"
        );
        assert!(directories.config.join("roles/A.md").exists());
        assert_eq!(current(&directories).unwrap(), 3);
    }

    #[test]
    fn step_four_removes_shipped_roles_symlink_without_following_it() {
        let (root, directories) = used_layout();
        let target = root.path().join("kept-roles");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("kept"), "").unwrap();
        std::os::unix::fs::symlink(&target, directories.data.join("roles")).unwrap();
        std::fs::write(stamp_path(&directories), "3\n").unwrap();

        collect(&directories, UPDATE_STEPS);
        assert!(directories.data.join("roles").symlink_metadata().is_err());
        assert!(target.join("kept").exists());
    }

    #[test]
    fn step_five_renames_plugins_ide_to_ui_preserving_comments_and_moves_polarity() {
        let (_root, directories) = used_layout();
        std::fs::create_dir_all(&directories.config).unwrap();
        let config_path = directories.config.join(user_config::FILE_NAME);
        std::fs::write(
            &config_path,
            "# my config\nagent:\n  engine: claude\nplugins:\n  # ui layer\n  ide: # custom\n    settings:\n      default_view: work\n      keys:\n        pane_left: M-h\n  picker: { enabled: false }\n",
        )
        .unwrap();
        let old_polarity = directories.data.join(OLD_POLARITY_FILE);
        std::fs::create_dir_all(old_polarity.parent().unwrap()).unwrap();
        std::fs::write(&old_polarity, "dark").unwrap();
        std::fs::write(stamp_path(&directories), "4\n").unwrap();

        let applied = collect(&directories, &UPDATE_STEPS[..5]);
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].version, 5);
        assert_eq!(
            applied[0].did.as_deref(),
            Some(format!("renamed plugins.ide to plugins.ui in {}", config_path.display()).as_str())
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "# my config\nagent:\n  engine: claude\nplugins:\n  # ui layer\n  ui: # custom\n    settings:\n      default_view: work\n      keys:\n        pane_left: M-h\n  picker: { enabled: false }\n"
        );
        assert_eq!(
            std::fs::read_to_string(directories.data.join(NEW_POLARITY_FILE)).unwrap(),
            "dark"
        );
        assert!(!old_polarity.exists());
        assert!(!old_polarity.parent().unwrap().exists());
        assert_eq!(stamp(&directories), "5\n");
        assert!(collect(&directories, &UPDATE_STEPS[..5]).is_empty());
    }

    #[test]
    fn step_five_handles_flow_entries_and_inline_plugins_mapping() {
        for (before, after) in [
            (
                "plugins:\n  ide: { enabled: false } # off\n",
                "plugins:\n  ui: { enabled: false } # off\n",
            ),
            (
                "plugins:\n  \"ide\": { settings: { default_view: work } }\n",
                "plugins:\n  ui: { settings: { default_view: work } }\n",
            ),
            (
                "plugins: { ide: { enabled: false }, picker: { enabled: true } }\n",
                "plugins: { ui: { enabled: false }, picker: { enabled: true } }\n",
            ),
        ] {
            let (_root, directories) = used_layout();
            std::fs::create_dir_all(&directories.config).unwrap();
            let config_path = directories.config.join(user_config::FILE_NAME);
            std::fs::write(&config_path, before).unwrap();
            std::fs::write(stamp_path(&directories), "4\n").unwrap();

            collect(&directories, UPDATE_STEPS);
            assert_eq!(std::fs::read_to_string(&config_path).unwrap(), after, "{before}");
        }
    }

    #[test]
    fn step_five_refuses_when_both_ide_and_ui_entries_exist() {
        let (_root, directories) = used_layout();
        std::fs::create_dir_all(&directories.config).unwrap();
        let config_path = directories.config.join(user_config::FILE_NAME);
        std::fs::write(
            &config_path,
            "plugins:\n  ide: { enabled: false }\n  ui: { settings: { default_view: work } }\n",
        )
        .unwrap();
        std::fs::write(stamp_path(&directories), "4\n").unwrap();

        let error = apply_pending(&directories, |_| {}).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("both plugins.ide and plugins.ui exist"), "{message}");
        assert_eq!(current(&directories).unwrap(), 4);
    }

    #[test]
    fn step_five_with_read_only_config_warns_and_counts_as_applied() {
        use std::os::unix::fs::PermissionsExt;

        let (_root, directories) = used_layout();
        std::fs::create_dir_all(&directories.config).unwrap();
        let config_path = directories.config.join(user_config::FILE_NAME);
        let original = "plugins:\n  ide: { enabled: false }\n";
        std::fs::write(&config_path, original).unwrap();
        std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::write(stamp_path(&directories), "4\n").unwrap();

        let applied = collect(&directories, &UPDATE_STEPS[..5]);
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].version, 5);
        assert!(
            applied[0]
                .did
                .as_deref()
                .is_some_and(|did| did.starts_with("could not write ")),
            "{:?}",
            applied[0].did
        );
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
        assert_eq!(stamp(&directories), "5\n");
    }

    #[test]
    fn step_five_is_a_no_op_without_plugins_ide() {
        let (_root, directories) = used_layout();
        std::fs::create_dir_all(&directories.config).unwrap();
        let config_path = directories.config.join(user_config::FILE_NAME);
        let original = "plugins:\n  picker: { enabled: false }\n";
        std::fs::write(&config_path, original).unwrap();
        std::fs::write(stamp_path(&directories), "4\n").unwrap();

        let applied = collect(&directories, &UPDATE_STEPS[..5]);
        assert_eq!(applied.len(), 1);
        assert_eq!(
            applied[0].did.as_deref(),
            Some("no plugins.ide entry in config.yaml")
        );
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original);
    }

    #[test]
    fn step_six_migrates_tx_assistant_extensions_and_records() {
        let (_root, directories) = used_layout();
        let old_fragment = directories
            .config
            .join("harness/roles/TX-ASSISTANT.d/worker-engines.md");
        std::fs::create_dir_all(old_fragment.parent().unwrap()).unwrap();
        std::fs::write(&old_fragment, "Use neon.\n").unwrap();
        let old_local = directories
            .config
            .join("harness/roles/TX-ASSISTANT.local.md");
        std::fs::write(&old_local, "Local note.\n").unwrap();

        let assistant_record = directories
            .data
            .join("agents/00000000-0000-4000-8000-000000000001/agent.json");
        std::fs::create_dir_all(assistant_record.parent().unwrap()).unwrap();
        std::fs::write(
            &assistant_record,
            r#"{"version":2,"id":"00000000-0000-4000-8000-000000000001","name":"tx-assistant","roles":["COMMON","TX-ASSISTANT"],"definition":{"agent":"developer"}}"#,
        )
        .unwrap();
        let worker_record = directories
            .data
            .join("agents/00000000-0000-4000-8000-000000000002/agent.json");
        std::fs::create_dir_all(worker_record.parent().unwrap()).unwrap();
        let original_worker = r#"{"version":2,"id":"00000000-0000-4000-8000-000000000002","name":"dev","roles":[],"definition":{"agent":"developer"}}"#;
        std::fs::write(&worker_record, original_worker).unwrap();
        std::fs::write(stamp_path(&directories), "5\n").unwrap();

        let applied = collect(&directories, UPDATE_STEPS);
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].version, 6);
        assert!(applied[0].outcome.respawn_agents);
        assert!(!old_fragment.exists());
        assert!(!old_local.exists());
        assert_eq!(
            std::fs::read_to_string(
                directories
                    .config
                    .join("harness/agents/tx-assistant.d/worker-engines.md")
            )
            .unwrap(),
            "Use neon.\n"
        );
        assert_eq!(
            std::fs::read_to_string(
                directories
                    .config
                    .join("harness/agents/tx-assistant.local.md")
            )
            .unwrap(),
            "Local note.\n"
        );

        let migrated: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&assistant_record).unwrap()).unwrap();
        assert_eq!(migrated["roles"], serde_json::json!([]));
        assert_eq!(migrated["definition"]["agent"], "tx-assistant");
        assert_eq!(
            std::fs::read_to_string(&worker_record).unwrap(),
            original_worker
        );
        assert!(collect(&directories, UPDATE_STEPS).is_empty());
    }
}
