//! tx-core plugin `input-box`: local zero-latency input box and instant-scroll view for inline
//! agents, with `ctrl-]` direct-mode switching and pane-border metadata chrome.

pub mod ansi;
pub mod editor;
pub mod hook;
pub mod launch;
pub mod metadata;
pub mod profile;
pub mod scrollback;
pub mod terminal;
pub mod tmux_cmd;
pub mod toggle;
pub mod viewer;

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use tx_client::remote::{proxy_session_name, split_target};
use tx_client::tmux::Ui;
use tx_core::{Plugin, PluginError, Registry, TxCore, Verb, VerbError, VerbIo};

use crate::editor::EditorConfig;
use crate::launch::{close_view, open_box_window, open_view, resolve_token};
use crate::viewer::ViewerConfig;

pub const PLUGIN_ID: &str = "input-box";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[default]
    Top,
    Bottom,
}

impl Position {
    fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default)]
    pub position: Position,
    #[serde(default)]
    pub auto_open: bool,
    #[serde(default = "default_toggle_key")]
    pub toggle_key: String,
    #[serde(default = "default_true")]
    pub show_host: bool,
    #[serde(default = "default_true")]
    pub message_times: bool,
    #[serde(default = "default_true")]
    pub background_tasks: bool,
    #[serde(default = "default_true")]
    pub sticky_message: bool,
    #[serde(default)]
    pub keys: Value,
}

fn default_toggle_key() -> String {
    "C-]".to_owned()
}

fn default_true() -> bool {
    true
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            position: Position::Top,
            auto_open: false,
            toggle_key: default_toggle_key(),
            show_host: true,
            message_times: true,
            background_tasks: true,
            sticky_message: true,
            keys: Value::Null,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct InputBoxPlugin;

impl Plugin for InputBoxPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, registry: &mut Registry) -> Result<(), PluginError> {
        let settings: Settings = match registry.settings() {
            Value::Null => Settings::default(),
            value => {
                serde_json::from_value(value.clone()).map_err(|error| PluginError::Register {
                    plugin: PLUGIN_ID.to_owned(),
                    reason: format!("settings: {error}"),
                })?
            }
        };
        let shared = Arc::new(settings);
        registry.verb(Arc::new(CliVerb(Arc::clone(&shared))));
        registry.verb(Arc::new(ProgramVerb(Arc::clone(&shared))));
        registry.verb(Arc::new(HookVerb(Arc::clone(&shared))));
        registry.verb(Arc::new(EditorVerb(Arc::clone(&shared))));
        registry.verb(Arc::new(ViewerVerb(Arc::clone(&shared))));
        registry.verb(Arc::new(ToggleVerb(shared)));
        Ok(())
    }
}

struct CliVerb(Arc<Settings>);

impl Verb for CliVerb {
    fn name(&self) -> &'static str {
        "input-box"
    }

    fn usage(&self) -> &'static str {
        "input-box open [AGENT] | close [AGENT] | status   manage the custom input-box view"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let Some(subcommand) = argv.first().map(String::as_str) else {
            let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
            return Ok(2);
        };
        let ui = Ui::from_core(core);
        match subcommand {
            "open" => {
                let mut agent_token: Option<String> = None;
                let mut pane: Option<String> = None;
                let mut client: Option<String> = None;
                let mut index = 1;
                while index < argv.len() {
                    match argv[index].as_str() {
                        "--pane" => {
                            pane = argv.get(index + 1).cloned();
                            index += 2;
                        }
                        "--client" => {
                            client = argv.get(index + 1).cloned();
                            index += 2;
                        }
                        token => {
                            agent_token = Some(token.to_owned());
                            index += 1;
                        }
                    }
                }
                let resolved_name = agent_token
                    .or_else(|| {
                        pane.as_deref()
                            .and_then(|pane_id| ui.session_in_pane(pane_id))
                    })
                    .or_else(|| ui.current_session_name());
                let Some(token) = resolved_name else {
                    let _ = writeln!(io.stderr, "tx input-box open: specify an agent name");
                    return Ok(2);
                };
                let target = match resolve_token(core, &ui, &token) {
                    Ok(target) => target,
                    Err(error) => {
                        if let Some(client_name) = client.as_deref() {
                            ui.display_status(client_name, &format!("input-box: {error}"));
                        } else {
                            let _ = writeln!(io.stderr, "tx input-box open: {error}");
                        }
                        return Ok(1);
                    }
                };
                if let Err(error) = open_view(core, &ui, &self.0, &target) {
                    if let Some(client_name) = client.as_deref() {
                        ui.display_status(client_name, &format!("input-box: {error}"));
                    } else {
                        let _ = writeln!(io.stderr, "tx input-box open: {error}");
                    }
                    return Ok(1);
                }
                let hosted_in_pane = pane
                    .as_deref()
                    .and_then(|pane_id| ui.inner_for_pane(pane_id))
                    .is_some_and(|inner| inner == target.session_name);
                if hosted_in_pane {
                    // Already visible in the pane that invoked `input-box open` (e.g. a `home` tile).
                } else if let Some(client_name) =
                    client.as_deref().filter(|name| !name.is_empty())
                {
                    let current = ui.display_message("#{client_session}", Some(client_name));
                    if current.as_deref() != Some(target.session_name.as_str()) {
                        let session_target = format!("={}", target.session_name);
                        let _ = ui.run(&["switch-client", "-c", client_name, "-t", &session_target]);
                    }
                } else if ui.inside() {
                    if ui.current_session_name().as_deref() != Some(target.session_name.as_str()) {
                        let _ = ui.switch_client(&target.session_name);
                    }
                } else {
                    let _ = writeln!(io.stdout, "{}", target.session_name);
                }
                Ok(0)
            }
            "close" => {
                let token = argv
                    .get(1)
                    .cloned()
                    .or_else(|| ui.current_session_name())
                    .ok_or_else(|| VerbError::Failed("specify an agent name".into()))?;
                let target = match core.resolve(&token).and_then(|id| core.get_agent(&id)) {
                    Ok(agent) => agent.name,
                    Err(_) => match split_target(&token) {
                        Some((host, agent)) => proxy_session_name(host, agent),
                        None => token,
                    },
                };
                close_view(&ui, &target).map_err(VerbError::Failed)?;
                Ok(0)
            }
            "status" => {
                let _ = writeln!(
                    io.stdout,
                    "position: {}\nauto_open: {}\ntoggle_key: {}\nshow_host: {}\nmessage_times: {}\nbackground_tasks: {}\nsticky_message: {}",
                    self.0.position.as_str(),
                    self.0.auto_open,
                    self.0.toggle_key,
                    self.0.show_host,
                    self.0.message_times,
                    self.0.background_tasks,
                    self.0.sticky_message,
                );
                let mut sessions: Vec<String> = ui.live_targets().into_keys().collect();
                sessions.sort();
                for session_name in sessions {
                    if let Some(box_window) = open_box_window(&ui, &session_name) {
                        let _ = writeln!(io.stdout, "open: {session_name} ({box_window})");
                    }
                }
                Ok(0)
            }
            other => {
                let _ = writeln!(io.stderr, "tx input-box: unknown subcommand '{other}'");
                Ok(2)
            }
        }
    }
}

struct ProgramVerb(Arc<Settings>);

impl Verb for ProgramVerb {
    fn name(&self) -> &'static str {
        "_input-box-program"
    }

    fn usage(&self) -> &'static str {
        "_input-box-program   binary path, auto_open flag, and toggle_key for keys/input-box.tmux (internal)"
    }

    fn run(&self, _core: &TxCore, io: &mut VerbIo<'_>, _argv: &[String]) -> Result<i32, VerbError> {
        let program = std::env::current_exe()
            .map_err(|error| VerbError::Failed(format!("current_exe: {error}")))?;
        let auto_open = if self.0.auto_open { 1 } else { 0 };
        let _ = writeln!(
            io.stdout,
            "{}\t{auto_open}\t{}",
            program.display(),
            self.0.toggle_key
        );
        Ok(0)
    }
}

struct HookVerb(Arc<Settings>);

impl Verb for HookVerb {
    fn name(&self) -> &'static str {
        "_input-box-hook"
    }

    fn usage(&self) -> &'static str {
        "_input-box-hook <socket> <client>   client-session-changed hook (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [outer_socket, client] = argv else {
            let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
            return Ok(2);
        };
        Ok(hook::handle(core, &self.0, outer_socket, client))
    }
}

struct EditorVerb(Arc<Settings>);

impl Verb for EditorVerb {
    fn name(&self) -> &'static str {
        "_input-box-editor"
    }

    fn usage(&self) -> &'static str {
        "_input-box-editor <socket> <session-id> <raw-pane> <engine> <view-pane> <agent-id>   input box pane (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [
            outer_socket,
            session_id,
            agent_pane,
            engine,
            view_pane,
            agent_id,
        ] = argv
        else {
            let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
            return Ok(2);
        };
        let config = EditorConfig {
            outer_socket: outer_socket.clone(),
            session_id: session_id.clone(),
            agent_pane: agent_pane.clone(),
            engine: engine.clone(),
            view_pane: view_pane.clone(),
            agent_id: agent_id.clone(),
            plugin_data_dir: core.config().plugin_data_dir(PLUGIN_ID),
            show_host: self.0.show_host,
        };
        editor::run(config).map_err(VerbError::Failed)
    }
}

struct ViewerVerb(Arc<Settings>);

impl Verb for ViewerVerb {
    fn name(&self) -> &'static str {
        "_input-box-viewer"
    }

    fn usage(&self) -> &'static str {
        "_input-box-viewer <socket> <session-id> <raw-window> <raw-pane> <agent-id> <engine>   viewer pane (internal)"
    }

    fn run(&self, core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [
            outer_socket,
            session_id,
            raw_window,
            raw_pane,
            agent_id,
            engine,
        ] = argv
        else {
            let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
            return Ok(2);
        };
        let config = ViewerConfig {
            core_config: core.config().clone(),
            outer_socket: outer_socket.clone(),
            session_id: session_id.clone(),
            raw_window: raw_window.clone(),
            raw_pane: raw_pane.clone(),
            agent_id: agent_id.clone(),
            engine: engine.clone(),
            plugin_data_dir: core.config().plugin_data_dir(PLUGIN_ID),
            message_times: self.0.message_times,
            background_tasks: self.0.background_tasks,
            sticky_message: self.0.sticky_message,
        };
        viewer::run(config).map_err(VerbError::Failed)
    }
}

struct ToggleVerb(Arc<Settings>);

impl Verb for ToggleVerb {
    fn name(&self) -> &'static str {
        "_input-box-toggle"
    }

    fn usage(&self) -> &'static str {
        "_input-box-toggle <socket> <session-id>   direct-mode toggle (internal)"
    }

    fn run(&self, _core: &TxCore, io: &mut VerbIo<'_>, argv: &[String]) -> Result<i32, VerbError> {
        let [outer_socket, session_id] = argv else {
            let _ = writeln!(io.stderr, "usage: tx {}", self.usage());
            return Ok(2);
        };
        Ok(toggle::run(outer_socket, session_id, &self.0.toggle_key))
    }
}
