//! Shared session-stopping path for `kill` (`prefix+X` and `tx kill`), `picker` (`d`), and
//! `timeline` (`d`): one guard policy for views (`home`, `layout`, `tutor`) and `tx-assistant`
//! (local or remote), one Ctrl-Y confirmation prompt immune to pasted text, and one execution
//! path that keeps agent records intact so `tx respawn` still works.

use std::io::{self, Write};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use tx_core::{Agent, AgentId, CoreError, LlmEngineState, TxCore};

use crate::remote;
use crate::render::{BOLD, RESET};
use crate::theme::{Role, active};
use crate::tmux::Ui;
use crate::views::{self, ViewError, ViewKind};

pub const ASSISTANT_NAME: &str = "tx-assistant";
pub const ASSISTANT_DEFINITION: &str = "tx-assistant";

/// Why a session cannot be stopped from the interactive kill path.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GuardReason {
    #[error("'{name}' is a view. Use tx ui view close {name}.")]
    View { name: String },
    #[error("'{name}' is guarded. Use {command} to stop it.")]
    Assistant { name: String, command: String },
}

#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error(transparent)]
    Guarded(#[from] GuardReason),
    #[error("session '{0}' not found")]
    NotFound(String),
    #[error("{0}: not running")]
    NotRunning(String),
    #[error("{0}")]
    Remote(String),
    #[error(transparent)]
    View(#[from] ViewError),
    #[error(transparent)]
    Core(#[from] CoreError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetKind {
    RemoteProxy {
        session: String,
        remote_target: String,
    },
    RemoteAgent {
        target: String,
    },
    LocalAgent {
        id: AgentId,
        name: String,
    },
    LocalProcess {
        session: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedTarget {
    pub display_name: String,
    pub kind: TargetKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoppedSession {
    pub display_name: String,
    /// Name reported by `tx kill` (`Killed '<reported_name>'`).
    pub reported_name: String,
}

/// Strips a `<host>:` remote prefix and a `@MonDD` date suffix, returning whether the bare name
/// is `tx-assistant`.
pub fn is_assistant_name(name: &str) -> bool {
    let bare = remote::split_target(name).map_or(name, |(_, agent)| agent);
    let base = match bare.rsplit_once('@') {
        Some((prefix, suffix))
            if !suffix.is_empty()
                && suffix
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_') =>
        {
            prefix
        }
        _ => bare,
    };
    base == ASSISTANT_NAME
}

/// Whether `agent` is the guarded `tx-assistant` (matched by definition or name).
pub fn is_assistant_agent(agent: &Agent) -> bool {
    agent
        .definition
        .as_ref()
        .is_some_and(|choice| choice.agent == ASSISTANT_DEFINITION)
        || is_assistant_name(&agent.name)
}

pub fn assistant_guard_reason(display_name: &str, remote: bool) -> GuardReason {
    let command = if remote {
        format!("tx remote stop {display_name}")
    } else {
        format!("tx stop {display_name}")
    };
    GuardReason::Assistant {
        name: display_name.to_owned(),
        command,
    }
}

/// The confirmation question shared by picker `d`, timeline `d`, and `prefix+X`.
pub fn confirm_prompt(display_name: &str) -> String {
    format!("Kill \"{display_name}\"? [ctrl-y/N]")
}

/// The confirmation banner with the active theme's signal glyph (`▲  Kill "name"? [ctrl-y/N]`).
pub fn confirm_banner(display_name: &str) -> String {
    format!(
        "{}  {}",
        active().glyphs.needs_you,
        confirm_prompt(display_name)
    )
}

/// Only Ctrl-Y confirms a stop; ordinary pasted or dictated text does not contain it.
pub fn is_confirm_key(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('y' | 'Y'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT)
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableBracketedPaste, Show);
        let _ = disable_raw_mode();
    }
}

/// Shows the shared `Kill "<name>"? [ctrl-y/N]` prompt in raw mode with bracketed paste enabled.
/// Returns `true` only on Ctrl-Y; pasted text and every other key cancel.
pub fn confirm_in_terminal(display_name: &str) -> io::Result<bool> {
    enable_raw_mode()?;
    let _guard = TerminalGuard;
    let mut stdout = io::stdout();
    execute!(stdout, Hide, EnableBracketedPaste)?;
    let theme = active();
    let signal = theme.ansi_fg(Role::Signal);
    let banner = confirm_banner(display_name);
    write!(stdout, "{signal}{BOLD} {banner}{RESET}")?;
    stdout.flush()?;
    loop {
        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                return Ok(is_confirm_key(key));
            }
            Event::Paste(_) => return Ok(false),
            _ => {}
        }
    }
}

fn check_local_agent(core: &TxCore, id: AgentId) -> Result<CheckedTarget, StopError> {
    let agent = core.get_agent(&id)?;
    if is_assistant_agent(&agent) {
        return Err(assistant_guard_reason(&agent.name, false).into());
    }
    if agent.state == LlmEngineState::Ended {
        return Err(StopError::NotRunning(agent.name));
    }
    let display_name = agent.name.clone();
    Ok(CheckedTarget {
        display_name,
        kind: TargetKind::LocalAgent {
            id,
            name: agent.name,
        },
    })
}

/// Validates and classifies `token` without stopping it, enforcing the guarded-session rules
/// for attachable views (`home`, `layout`, `tutor`) and `tx-assistant` (local or remote).
pub fn check_target(core: &TxCore, ui: &Ui, token: &str) -> Result<CheckedTarget, StopError> {
    if let Some(remote_target) = remote::proxy_target(ui, token) {
        let host = ui
            .session_option(token, views::REMOTE_HOST_OPTION)
            .unwrap_or_default();
        let agent_name = ui.session_option(token, views::REMOTE_AGENT_OPTION);
        let agent_id = ui.session_option(token, views::REMOTE_AGENT_ID_OPTION);
        let cached = remote::cached_agents(core);
        let cached_entry = cached.iter().find(|entry| {
            entry.host == host
                && (agent_id
                    .as_deref()
                    .is_some_and(|id| entry.agent.id.as_str() == id)
                    || agent_name
                        .as_deref()
                        .is_some_and(|name| entry.agent.name == name))
        });
        let display_agent = cached_entry
            .map(|entry| entry.agent.name.as_str())
            .or(agent_name.as_deref())
            .unwrap_or(token);
        let display_name = if host.is_empty() {
            display_agent.to_owned()
        } else {
            format!("{host}:{display_agent}")
        };
        let guarded = is_assistant_name(display_agent)
            || agent_name.as_deref().is_some_and(is_assistant_name)
            || cached_entry.is_some_and(|entry| is_assistant_agent(&entry.agent));
        if guarded {
            return Err(assistant_guard_reason(&display_name, true).into());
        }
        return Ok(CheckedTarget {
            display_name,
            kind: TargetKind::RemoteProxy {
                session: token.to_owned(),
                remote_target,
            },
        });
    }

    if let Some((host, agent_token)) = remote::split_target(token) {
        let cached = remote::cached_agents(core);
        let cached_entry = cached.iter().find(|entry| {
            entry.host == host
                && (entry.agent.name == agent_token || entry.agent.id.as_str() == agent_token)
        });
        let display_agent = cached_entry
            .map(|entry| entry.agent.name.as_str())
            .unwrap_or(agent_token);
        let display_name = format!("{host}:{display_agent}");
        let guarded = is_assistant_name(agent_token)
            || cached_entry.is_some_and(|entry| is_assistant_agent(&entry.agent));
        if guarded {
            return Err(assistant_guard_reason(&display_name, true).into());
        }
        return Ok(CheckedTarget {
            display_name,
            kind: TargetKind::RemoteAgent {
                target: token.to_owned(),
            },
        });
    }

    match core.resolve(token) {
        Ok(id) => return check_local_agent(core, id),
        Err(CoreError::NotFound(_)) => {}
        Err(error) => return Err(error.into()),
    }

    if !ui.has_session(token) {
        return Err(StopError::NotFound(token.to_owned()));
    }
    if let Some(core_id) = ui.session_option(token, views::CORE_ID_OPTION) {
        return match core.resolve(&core_id) {
            Ok(id) => check_local_agent(core, id),
            Err(CoreError::NotFound(_)) => Err(ViewError::OwnedByCore(token.to_owned()).into()),
            Err(error) => Err(error.into()),
        };
    }
    if ui.session_option(token, views::VIEW_OPTION).as_deref() != Some("1") {
        return Err(StopError::NotFound(token.to_owned()));
    }
    if ui
        .session_option(token, views::KIND_OPTION)
        .and_then(|kind| kind.parse::<ViewKind>().ok())
        .is_some_and(ViewKind::is_attachable)
    {
        return Err(GuardReason::View {
            name: token.to_owned(),
        }
        .into());
    }

    Ok(CheckedTarget {
        display_name: token.to_owned(),
        kind: TargetKind::LocalProcess {
            session: token.to_owned(),
        },
    })
}

/// Checks guards and stops `token`: local agents go through `core.stop_agent` (keeping records so
/// `tx respawn` works), remote agents and proxies stop on their remote host and close their local
/// proxy, and managed non-view processes close through `views::close`.
pub fn stop_session(core: &TxCore, ui: &Ui, token: &str) -> Result<StoppedSession, StopError> {
    let checked = check_target(core, ui, token)?;
    match checked.kind {
        TargetKind::RemoteProxy {
            session,
            remote_target,
        } => {
            remote::stop_agent(core, &remote_target).map_err(StopError::Remote)?;
            // Stopping finds proxies by agent id, which one opened by an older tx has not got.
            if ui.has_session(&session) {
                views::close(ui, &session)?;
            }
            Ok(StoppedSession {
                display_name: checked.display_name,
                reported_name: session,
            })
        }
        TargetKind::RemoteAgent { target } => {
            remote::stop_agent(core, &target).map_err(StopError::Remote)?;
            // Also close any legacy proxy opened without `@tx-remote-agent-id`.
            if let Some((host, agent)) = remote::split_target(&target) {
                let proxy = remote::proxy_session_name(host, agent);
                if ui.has_session(&proxy)
                    && ui
                        .session_option(&proxy, views::REMOTE_HOST_OPTION)
                        .as_deref()
                        == Some(host)
                    && ui
                        .session_option(&proxy, views::REMOTE_AGENT_OPTION)
                        .as_deref()
                        == Some(agent)
                    && ui
                        .session_option(&proxy, views::REMOTE_AGENT_ID_OPTION)
                        .is_none()
                {
                    let _ = views::close(ui, &proxy);
                }
            }
            Ok(StoppedSession {
                display_name: checked.display_name,
                reported_name: target,
            })
        }
        TargetKind::LocalAgent { id, .. } => {
            let stopped = core.stop_agent(&id)?;
            Ok(StoppedSession {
                display_name: stopped.name.clone(),
                reported_name: stopped.name,
            })
        }
        TargetKind::LocalProcess { session } => {
            views::close(ui, &session)?;
            Ok(StoppedSession {
                display_name: session.clone(),
                reported_name: session,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_agent(name: &str, definition: Option<&str>) -> Agent {
        let mut payload = serde_json::json!({
            "version": 2,
            "id": "11111111-2222-3333-4444-555555555555",
            "name": name,
            "engine": "claude",
            "working_directory": "/repo",
            "roles": [],
            "state": "idle",
            "created_at": 100.0,
            "last_modified_at": 100.0,
            "tags": [],
        });
        if let Some(definition) = definition {
            payload["definition"] = serde_json::json!({ "agent": definition });
        }
        Agent::from_json(&payload.to_string()).unwrap()
    }

    #[test]
    fn recognizes_assistant_by_name_suffix_remote_and_definition() {
        assert!(is_assistant_name("tx-assistant"));
        assert!(is_assistant_name("tx-assistant@Dec26"));
        assert!(is_assistant_name("studio:tx-assistant"));
        assert!(is_assistant_name("studio:tx-assistant@Dec26"));
        assert!(!is_assistant_name("tx-assistant-helper"));
        assert!(!is_assistant_name("worker"));
        assert!(!is_assistant_name("studio:worker"));

        assert!(is_assistant_agent(&sample_agent("tx-assistant", None)));
        assert!(is_assistant_agent(&sample_agent(
            "renamed-helper",
            Some("tx-assistant")
        )));
        assert!(!is_assistant_agent(&sample_agent(
            "worker",
            Some("developer")
        )));
    }

    #[test]
    fn only_ctrl_y_confirms() {
        assert!(is_confirm_key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::CONTROL
        )));
        assert!(is_confirm_key(KeyEvent::new(
            KeyCode::Char('Y'),
            KeyModifiers::CONTROL
        )));
        assert!(!is_confirm_key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::NONE
        )));
        assert!(!is_confirm_key(KeyEvent::new(
            KeyCode::Char('y'),
            KeyModifiers::CONTROL | KeyModifiers::ALT
        )));
        assert!(!is_confirm_key(KeyEvent::new(
            KeyCode::Char('n'),
            KeyModifiers::NONE
        )));
        assert!(!is_confirm_key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE
        )));
    }

    #[test]
    fn confirm_prompt_and_guard_messages_are_consistent() {
        assert_eq!(confirm_prompt("worker"), "Kill \"worker\"? [ctrl-y/N]");
        assert_eq!(
            confirm_prompt("studio:worker"),
            "Kill \"studio:worker\"? [ctrl-y/N]"
        );
        assert_eq!(
            GuardReason::View {
                name: "home".to_owned()
            }
            .to_string(),
            "'home' is a view. Use tx ui view close home."
        );
        assert_eq!(
            assistant_guard_reason("tx-assistant", false).to_string(),
            "'tx-assistant' is guarded. Use tx stop tx-assistant to stop it."
        );
        assert_eq!(
            assistant_guard_reason("studio:tx-assistant", true).to_string(),
            "'studio:tx-assistant' is guarded. Use tx remote stop studio:tx-assistant to stop it."
        );
    }
}
