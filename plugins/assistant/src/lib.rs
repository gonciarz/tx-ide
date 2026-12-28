//! tx-core plugin `assistant`: the `tx-assistant` agent session. `assistant warm` starts it
//! unless it is running and prints its name; `tx ui attach` calls it to land the operator in
//! the assistant. `assistant ask` delivers one line to it as the operator: prefix+/ (the
//! `keys/assistant.tmux` fragment) parks the typed line in a paste buffer and runs
//! `assistant ask --from-buffer --pane <firing pane>`; the line goes out as typed in that pane's
//! session, behind the focus envelope (`focus`). Ships the `tx-assistant` agent definition as a
//! `harness/` resource.
//!
//! Every agent runs in a worktree of a git checkout, so the assistant has a small repository of
//! its own under the plugin's data directory (`home/`), made on first use. A stopped assistant
//! keeps its worktree and its name: `warm` finds the running assistant by its role, else
//! respawns the newest ended one in place, else creates it. Concurrent warms take turns on a lock
//! file, so they never make two.
//!
//! Settings (`plugins.assistant.settings` in `config.yaml`): `model` (default `opus`) and
//! `effort` (default `2`, medium; a number 1-5 or the engine's word), used when a new assistant
//! is created.

mod focus;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use tx_client::tmux::Ui;
use tx_core::harness::DefinitionChoice;
use tx_core::{
    Agent, AgentId, CoreError, CreateOptions, EngineKind, LaunchOptions, ListFilter,
    LlmEngineState, Plugin, PluginError, Registry, SendOptions, Sender, TxCore, Verb, VerbError,
    VerbIo,
};
use tx_engine_claude::claude_config_file_from_env;
use tx_engine_claude::trust::trust_project;

pub const PLUGIN_ID: &str = "assistant";
pub const SESSION_NAME: &str = "tx-assistant";
pub const AGENT_DEFINITION: &str = "tx-assistant";
pub const COMMON_ROLE: &str = "COMMON";
pub const TAG: &str = "tx-system";
pub const ENGINE: EngineKind = EngineKind::CLAUDE;
pub const DEFAULT_MODEL: &str = "opus";
pub const DEFAULT_EFFORT: &str = "2";
/// The first turn, typed by core at launch: an agent needs an initial prompt.
pub const GREETING: &str = "You are starting up. Reply with the single word READY.";
/// Under the plugin's data directory: the assistant's own repository, the checkout its
/// worktrees branch from.
pub const HOME_DIR: &str = "home";
/// Under the plugin's data directory: the reason the last `assistant warm` failed, removed when a
/// warm succeeds. The home header reads it.
pub const FAILURE_FILE: &str = "warm.failed";
/// Under the plugin's data directory: held for the length of a warm.
const WARM_LOCK_FILE: &str = "warm.lock";
/// The paste buffer prefix+/ fills on the core's server; `ask --from-buffer` reads and deletes it.
pub const INPUT_BUFFER: &str = "tx-assistant-input";
/// How long `ask` waits for a freshly started assistant to take input before it fails.
pub const START_TIMEOUT: Duration = Duration::from_secs(20);

/// `plugins.assistant.settings`: the model and effort the assistant is launched with.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub model: String,
    /// A number on the tx scale or an engine's word, as text; the engine checks it.
    #[serde(deserialize_with = "tx_core::deserialize_effort")]
    pub effort: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.to_owned(),
            effort: DEFAULT_EFFORT.to_owned(),
        }
    }
}

impl Settings {
    /// No settings (`null`) are the defaults; an unknown key or a wrong type is refused. `keys`,
    /// the plugin's key table, is the IDE's to read (`tx_core::keys`) and is left alone here.
    pub fn from_value(value: &serde_json::Value) -> Result<Self, PluginError> {
        if value.is_null() {
            return Ok(Self::default());
        }
        let mut value = value.clone();
        if let Some(settings) = value.as_object_mut() {
            settings.remove(tx_core::keys::KEYS);
        }
        serde_json::from_value(value).map_err(|error| PluginError::Register {
            plugin: PLUGIN_ID.to_owned(),
            reason: format!("settings: {error}"),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AssistantPlugin;

impl Plugin for AssistantPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, r: &mut Registry) -> Result<(), PluginError> {
        let settings = Settings::from_value(r.settings())?;
        r.verb(Arc::new(Assistant { settings }));
        Ok(())
    }
}

/// `<data>/plugins/assistant/home`: the assistant's own repository.
pub fn home(core: &TxCore) -> PathBuf {
    core.config().plugin_data_dir(PLUGIN_ID).join(HOME_DIR)
}

/// The assistant's repository, made with one commit when it does not exist yet, and trusted in
/// Claude's config on every call (a changed `CLAUDE_CONFIG_DIR`, or a record written by an older
/// build, is covered too). Git's own identity settings are not needed: the commit names tx.
pub fn ensure_home(core: &TxCore) -> Result<PathBuf, CoreError> {
    let home = home(core);
    if !home.join(".git").is_dir() {
        create_home(&home)?;
    }
    if let Err(error) = trust_project(&claude_config_file_from_env(), &home) {
        eprintln!(
            "tx: assistant: claude trust for {}: {error}",
            home.display()
        );
    }
    Ok(home)
}

fn create_home(home: &Path) -> Result<(), CoreError> {
    std::fs::create_dir_all(home).map_err(|source| io_error(home, source))?;
    let readme = home.join("README.md");
    std::fs::write(
        &readme,
        "The tx-assistant's home repository. Each assistant runs in a worktree of it.\n",
    )
    .map_err(|source| io_error(&readme, source))?;
    git(home, &["init", "-q", "-b", "main"])?;
    git(home, &["add", "README.md"])?;
    git(home, &["commit", "-q", "-m", "tx-assistant home"])?;
    Ok(())
}

fn git(home: &Path, args: &[&str]) -> Result<(), CoreError> {
    let output = Command::new("git")
        .arg("-C")
        .arg(home)
        .args(args)
        .env("GIT_AUTHOR_NAME", "tx")
        .env("GIT_AUTHOR_EMAIL", "tx@localhost")
        .env("GIT_COMMITTER_NAME", "tx")
        .env("GIT_COMMITTER_EMAIL", "tx@localhost")
        .output()
        .map_err(tx_core::WorktreeError::Spawn)?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(tx_core::WorktreeError::Git(stderr).into())
}

fn io_error(path: &Path, source: std::io::Error) -> CoreError {
    tx_core::WorktreeError::Io {
        path: path.to_owned(),
        source,
    }
    .into()
}

/// The assistant session: `tx-assistant` agent definition (which carries COMMON) on claude,
/// greeted with `GREETING`, tagged `tx-system`, in a worktree of its own repository (so the
/// engine's skill links land there, not in `$HOME`).
pub fn create_options(core: &TxCore, settings: &Settings) -> Result<CreateOptions, CoreError> {
    let launch = LaunchOptions::agent(ENGINE)
        .definition(DefinitionChoice::new(AGENT_DEFINITION))
        .option("model", settings.model.as_str())
        .option("effort", settings.effort.as_str())
        .initial_prompt(GREETING);
    Ok(CreateOptions::new(SESSION_NAME, ensure_home(core)?, launch).tags([TAG]))
}

/// An agent launched with the `tx-assistant` agent definition, whatever its name ended up as.
fn is_assistant(session: &Agent) -> bool {
    session
        .definition
        .as_ref()
        .is_some_and(|choice| choice.agent == AGENT_DEFINITION)
}

/// The running assistant's id, after a liveness check; `None` when there is none. Found by its
/// tag and role, not its name.
pub fn running(core: &TxCore) -> Result<Option<AgentId>, CoreError> {
    let filter = ListFilter::new().tag(TAG).running();
    for id in core.list_agents(&filter)? {
        let session = core.refresh_agent(&id)?.agent().clone();
        if session.state != LlmEngineState::Ended && is_assistant(&session) {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// The newest ended assistant, by tag and role; `None` when there is none.
pub fn latest_ended(core: &TxCore) -> Result<Option<AgentId>, CoreError> {
    let filter = ListFilter::new().tag(TAG).ended();
    let mut newest: Option<Agent> = None;
    for id in core.list_agents(&filter)? {
        let session = core.get_agent(&id)?;
        if is_assistant(&session)
            && newest
                .as_ref()
                .is_none_or(|best| session.last_modified_at > best.last_modified_at)
        {
            newest = Some(session);
        }
    }
    Ok(newest.map(|session| session.id))
}

/// The lock file `warm` holds, taken (waiting for another warm to finish) and released when the
/// returned file is dropped.
fn warm_lock(core: &TxCore) -> Result<File, CoreError> {
    let directory = core.config().plugin_data_dir(PLUGIN_ID);
    std::fs::create_dir_all(&directory).map_err(|source| io_error(&directory, source))?;
    let path = directory.join(WARM_LOCK_FILE);
    let lock = File::create(&path).map_err(|source| io_error(&path, source))?;
    lock.lock().map_err(|source| io_error(&path, source))?;
    Ok(lock)
}

/// The running assistant; else the newest ended one, respawned in place (same name, same
/// worktree); else a new one. One warm at a time. The outcome is left in `FAILURE_FILE` for
/// every caller: the reason on failure, no file after a success.
pub fn warm(core: &TxCore, settings: &Settings) -> Result<AgentId, CoreError> {
    let warmed = start(core, settings);
    record_outcome(core, &warmed);
    warmed
}

fn start(core: &TxCore, settings: &Settings) -> Result<AgentId, CoreError> {
    let _lock = warm_lock(core)?;
    ensure_home(core)?;
    if let Some(id) = running(core)? {
        return Ok(id);
    }
    match latest_ended(core)? {
        Some(id) => Ok(core.respawn_agent(&id)?.id),
        None => core.create_agent(create_options(core, settings)?),
    }
}

/// A new assistant, whatever ran or ended before: a running one is stopped first, an ended one
/// stays ended (`tx nuke` wants a fresh conversation, not the last one). Under warm's lock, with
/// its outcome left like a warm's.
pub fn renew(core: &TxCore, settings: &Settings) -> Result<AgentId, CoreError> {
    let renewed = start_new(core, settings);
    record_outcome(core, &renewed);
    renewed
}

fn start_new(core: &TxCore, settings: &Settings) -> Result<AgentId, CoreError> {
    let _lock = warm_lock(core)?;
    if let Some(id) = running(core)? {
        core.stop_agent(&id)?;
    }
    core.create_agent(create_options(core, settings)?)
}

/// Which focus context `ask_with_focus` attaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskFocus<'a> {
    /// Firing tmux pane (`prefix+/`): `<from-user session="…"><tx-command-prompt …/> …</from-user>`.
    Pane(&'a str),
    /// Targeted session (`@` in the timeline or picker): `<from-user session="SESSION">…</from-user>`.
    Session(&'a str),
}

/// Delivers `text` to the running assistant (started when there is none) as the operator. Typed
/// in `pane`: via that pane's session, behind its focus envelope; else via the key that asks
/// (`prefix+/`, [`tx_core::keys::label`]): a line with no firing pane to name (`ask TEXT…`, or a
/// pane gone before it was read). A new
/// assistant is given [`START_TIMEOUT`] to take input.
pub fn ask(
    core: &TxCore,
    settings: &Settings,
    text: &str,
    pane: Option<&str>,
) -> Result<AgentId, CoreError> {
    ask_with_focus(core, settings, text, pane.map(AskFocus::Pane))
}

/// Delivers `text` to the running assistant (started when there is none) as the operator,
/// carrying either a firing pane's `<tx-command-prompt …/>` focus envelope or a targeted
/// `<from-user session="…">` session name.
pub fn ask_with_focus(
    core: &TxCore,
    settings: &Settings,
    text: &str,
    focus: Option<AskFocus<'_>>,
) -> Result<AgentId, CoreError> {
    let ui = Ui::from_core(core);
    let (via, body) = match focus {
        Some(AskFocus::Pane(pane)) => match focus::focus(&ui, pane) {
            Some(resolved) => (
                resolved.session_name,
                format!("{} {text}", resolved.envelope),
            ),
            None => (
                tx_core::keys::label(core, PLUGIN_ID, "ask"),
                text.to_owned(),
            ),
        },
        Some(AskFocus::Session(session)) => (session.to_owned(), text.to_owned()),
        None => (
            tx_core::keys::label(core, PLUGIN_ID, "ask"),
            text.to_owned(),
        ),
    };
    let id = warm(core, settings)?;
    let options = SendOptions::from(Sender::User { via: Some(via) }).start_wait(START_TIMEOUT);
    core.send_message(&id, &body, options)?;
    Ok(id)
}

/// The line prefix+/ parked in `INPUT_BUFFER` on the core's server, deleted once read; empty when
/// there is no buffer.
fn take_input_buffer(core: &TxCore) -> String {
    let ui = Ui::from_core(core);
    let (found, text) = ui.quiet(&["show-buffer", "-b", INPUT_BUFFER]);
    if found {
        ui.quiet(&["delete-buffer", "-b", INPUT_BUFFER]);
    }
    text
}

/// `ask` with the line prefix+/ parked; nothing when the line is blank.
fn ask_from_buffer(
    core: &TxCore,
    settings: &Settings,
    focus: Option<AskFocus<'_>>,
) -> Result<(), CoreError> {
    let text = take_input_buffer(core);
    if text.trim().is_empty() {
        return Ok(());
    }
    ask_with_focus(core, settings, text.trim_end_matches('\n'), focus)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AskArguments {
    from_buffer: bool,
    pane: Option<String>,
    session: Option<String>,
    words: Vec<String>,
}

fn parse_ask_arguments(arguments: &[String]) -> Option<AskArguments> {
    let mut from_buffer = false;
    let mut pane: Option<String> = None;
    let mut session: Option<String> = None;
    let mut words = Vec::new();
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--" => {
                words.extend(arguments[index + 1..].iter().cloned());
                break;
            }
            "--from-buffer" if words.is_empty() => {
                from_buffer = true;
                index += 1;
            }
            "--pane" if words.is_empty() => {
                let value = arguments.get(index + 1)?;
                if value.is_empty() {
                    return None;
                }
                pane = Some(value.clone());
                index += 2;
            }
            "--session" if words.is_empty() => {
                let value = arguments.get(index + 1)?;
                if value.is_empty() {
                    return None;
                }
                session = Some(value.clone());
                index += 2;
            }
            _ => {
                words.extend(arguments[index..].iter().cloned());
                break;
            }
        }
    }
    if pane.is_some() && session.is_some() {
        return None;
    }
    if from_buffer != words.is_empty() {
        return None;
    }
    Some(AskArguments {
        from_buffer,
        pane,
        session,
        words,
    })
}

/// Leaves the reason a warm failed in `FAILURE_FILE`, or removes the file after a warm that
/// worked. Best effort: the file is a hint for the home header.
fn record_outcome(core: &TxCore, warmed: &Result<AgentId, CoreError>) {
    let directory = core.config().plugin_data_dir(PLUGIN_ID);
    let file = directory.join(FAILURE_FILE);
    match warmed {
        Ok(_) => {
            let _ = std::fs::remove_file(&file);
        }
        Err(error) => {
            let _ = std::fs::create_dir_all(&directory);
            let _ = std::fs::write(&file, error.to_string());
        }
    }
}

pub struct Assistant {
    settings: Settings,
}

impl Verb for Assistant {
    fn name(&self) -> &'static str {
        "assistant"
    }

    fn usage(&self) -> &'static str {
        "assistant warm | new | ask --from-buffer [--pane PANE | --session SESSION] | ask [--pane PANE | --session SESSION] [--] TEXT…   start the tx-assistant \
         session unless it is running (a stopped one is respawned in place) and print its name; \
         new: a new one, the running one stopped first, and print its name; \
         deliver a line to it as the operator (from the tx-assistant-input paste buffer, \
         or the words given): typed in PANE's session behind its focus envelope, or for SESSION, else via prefix+/"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        match argv {
            [sub] if sub == "warm" => {
                let id = warm(core, &self.settings)?;
                let name = core.get_agent(&id)?.name;
                writeln!(io.stdout, "{name}")
                    .map_err(|error| VerbError::Failed(format!("write: {error}")))?;
                Ok(0)
            }
            [sub] if sub == "new" => {
                let id = renew(core, &self.settings)?;
                let name = core.get_agent(&id)?.name;
                writeln!(io.stdout, "{name}")
                    .map_err(|error| VerbError::Failed(format!("write: {error}")))?;
                Ok(0)
            }
            [sub, rest @ ..] if sub == "ask" => {
                let Some(parsed) = parse_ask_arguments(rest) else {
                    let _ = writeln!(
                        io.stderr,
                        "usage: tx assistant warm | new | ask --from-buffer [--pane PANE | --session SESSION] | ask [--pane PANE | --session SESSION] [--] TEXT…"
                    );
                    return Ok(2);
                };
                let focus = match (parsed.pane.as_deref(), parsed.session.as_deref()) {
                    (Some(pane), None) => Some(AskFocus::Pane(pane)),
                    (None, Some(session)) => Some(AskFocus::Session(session)),
                    _ => None,
                };
                if parsed.from_buffer {
                    ask_from_buffer(core, &self.settings, focus)?;
                } else {
                    let text = parsed.words.join(" ");
                    if !text.trim().is_empty() {
                        ask_with_focus(core, &self.settings, &text, focus)?;
                    }
                }
                Ok(0)
            }
            _ => {
                let _ = writeln!(
                    io.stderr,
                    "usage: tx assistant warm | new | ask --from-buffer [--pane PANE | --session SESSION] | ask [--pane PANE | --session SESSION] [--] TEXT…"
                );
                Ok(2)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn no_settings_are_the_defaults() {
        assert_eq!(
            Settings::from_value(&serde_json::Value::Null).unwrap(),
            Settings {
                model: "opus".to_owned(),
                effort: "2".to_owned(),
            }
        );
    }

    #[test]
    fn the_key_table_is_accepted_and_not_read() {
        let settings =
            Settings::from_value(&json!({"model": "sonnet", "keys": {"ask": "/"}})).unwrap();
        assert_eq!(settings.model, "sonnet");
        assert!(Settings::from_value(&json!({"keyz": {}})).is_err());
    }

    #[test]
    fn a_key_left_out_keeps_its_default() {
        let settings = Settings::from_value(&json!({"model": "sonnet"})).unwrap();
        assert_eq!(settings.model, "sonnet");
        assert_eq!(settings.effort, DEFAULT_EFFORT);
    }

    #[test]
    fn effort_is_a_number_or_a_word() {
        assert_eq!(
            Settings::from_value(&json!({"effort": 4})).unwrap().effort,
            "4"
        );
        assert_eq!(
            Settings::from_value(&json!({"effort": "max"}))
                .unwrap()
                .effort,
            "max"
        );
    }

    #[test]
    fn an_unknown_key_or_a_wrong_type_is_refused() {
        for value in [json!({"modle": "x"}), json!({"effort": true})] {
            let error = Settings::from_value(&value).unwrap_err();
            assert!(
                matches!(&error, PluginError::Register { plugin, .. } if plugin == "assistant"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn parse_ask_arguments_supports_buffer_pane_session_and_separator() {
        let words = |items: &[&str]| {
            items
                .iter()
                .map(|item| (*item).to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse_ask_arguments(&words(&["--from-buffer", "--pane", "%5"])),
            Some(AskArguments {
                from_buffer: true,
                pane: Some("%5".to_owned()),
                session: None,
                words: Vec::new(),
            })
        );
        assert_eq!(
            parse_ask_arguments(&words(&[
                "--session",
                "tailscale-topology-fix",
                "--",
                "--check",
                "this",
            ])),
            Some(AskArguments {
                from_buffer: false,
                pane: None,
                session: Some("tailscale-topology-fix".to_owned()),
                words: words(&["--check", "this"]),
            })
        );
        assert_eq!(
            parse_ask_arguments(&words(&["hello", "world"])),
            Some(AskArguments {
                from_buffer: false,
                pane: None,
                session: None,
                words: words(&["hello", "world"]),
            })
        );
        assert_eq!(parse_ask_arguments(&words(&[])), None);
        assert_eq!(
            parse_ask_arguments(&words(&["--pane", "%5", "--session", "a", "hi"])),
            None
        );
        assert_eq!(
            parse_ask_arguments(&words(&["--from-buffer", "extra"])),
            None
        );
        assert_eq!(parse_ask_arguments(&words(&["--session"])), None);
    }
}
