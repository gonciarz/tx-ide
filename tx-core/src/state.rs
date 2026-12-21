//! The agent's state: one vocabulary core owns, moved by the engine adapter. A hook the adapter
//! wired fires inside the session; [`crate::LlmEngine::on_hook`] answers with an
//! [`LlmEngineChange`]: the new state, if any, what a `Waiting` one is waiting on, and the
//! engine's own data, if it changed; core writes them to the record under the session lock.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What the agent is doing. Fixed in core, so every consumer reads every engine the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmEngineState {
    /// Launched; the CLI has not reported yet.
    Starting,
    /// Resting at its prompt, ready for input.
    Idle,
    /// Actively generating or running foreground tools.
    Working,
    /// Blocked waiting on the operator (question, approval, plan) and/or background shells or
    /// subagents; [`WaitingOn`] says what.
    Waiting,
    /// The CLI is exiting or the process is gone.
    Ended,
}

impl LlmEngineState {
    pub const ALL: [LlmEngineState; 5] = [
        LlmEngineState::Starting,
        LlmEngineState::Idle,
        LlmEngineState::Working,
        LlmEngineState::Waiting,
        LlmEngineState::Ended,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LlmEngineState::Starting => "starting",
            LlmEngineState::Idle => "idle",
            LlmEngineState::Working => "working",
            LlmEngineState::Waiting => "waiting",
            LlmEngineState::Ended => "ended",
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn count_noun(count: u32, singular: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {singular}s")
    }
}

/// What a [`LlmEngineState::Waiting`] agent is waiting on: the operator (a question, approval,
/// or plan) and/or running background shells or subagents. Core keeps it on the record only
/// while `state` is `Waiting`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WaitingOn {
    #[serde(default, skip_serializing_if = "is_false")]
    pub operator: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub shells: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub subagents: u32,
}

impl WaitingOn {
    pub const fn new(shells: u32, subagents: u32) -> Self {
        Self {
            operator: false,
            shells,
            subagents,
        }
    }

    pub const fn operator() -> Self {
        Self {
            operator: true,
            shells: 0,
            subagents: 0,
        }
    }

    pub const fn is_empty(self) -> bool {
        !self.operator && self.shells == 0 && self.subagents == 0
    }

    pub const fn needs_operator(self) -> bool {
        self.operator
    }

    /// Human-readable breakdown of background tasks only (`"2 shells"`, `"1 subagent"`,
    /// `"1 shell, 2 subagents"`), or `None` when none are tracked.
    pub fn task_summary(self) -> Option<String> {
        match (self.shells, self.subagents) {
            (0, 0) => None,
            (shells, 0) => Some(count_noun(shells, "shell")),
            (0, subagents) => Some(count_noun(subagents, "subagent")),
            (shells, subagents) => Some(format!(
                "{}, {}",
                count_noun(shells, "shell"),
                count_noun(subagents, "subagent")
            )),
        }
    }

    /// Human-readable breakdown of everything awaited (`"needs you"`, `"2 shells"`,
    /// `"1 shell, 2 subagents"`, `"needs you, 1 shell"`), or `None` when empty.
    pub fn summary(self) -> Option<String> {
        let mut parts = Vec::with_capacity(3);
        if self.operator {
            parts.push("needs you".to_owned());
        }
        if self.shells > 0 {
            parts.push(count_noun(self.shells, "shell"));
        }
        if self.subagents > 0 {
            parts.push(count_noun(self.subagents, "subagent"));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }
}

/// The state as people read it in logs and CLI listings: `waiting · needs you`,
/// `waiting · 2 shells`, else the state's name. `--json` and the record keep `state` and
/// `waiting_on` apart.
pub fn state_label(state: LlmEngineState, waiting_on: Option<WaitingOn>) -> String {
    if state == LlmEngineState::Waiting
        && let Some(summary) = waiting_on.and_then(WaitingOn::summary)
    {
        return format!("{} · {summary}", state.as_str());
    }
    state.as_str().to_owned()
}

/// Compact CLI display of a state (`waiting · 2 shells`, `waiting · needs you`, else
/// `state.as_str()`).
pub fn state_display(state: LlmEngineState, waiting_on: Option<WaitingOn>) -> String {
    state_label(state, waiting_on)
}

/// One hook firing, as the CLI delivered it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LlmEngineHook {
    /// The CLI's own event name: "Stop", "PermissionRequest", …
    pub name: String,
    /// The CLI's JSON payload, untouched; always an object.
    pub payload: Value,
    pub at: f64,
}

/// What the engine decided about one hook. Every field optional: a hook may change nothing, and
/// on the wire `{}` says so.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlmEngineChange {
    pub state: Option<LlmEngineState>,
    /// What a `Waiting` agent is waiting on; read only when `state` is `Some(Waiting)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<WaitingOn>,
    /// The complete new value of `ext[engine.ext_key()]`; `None` leaves it as it is.
    pub engine_data: Option<Value>,
}

impl LlmEngineChange {
    /// Nothing changes.
    pub const NONE: LlmEngineChange = LlmEngineChange {
        state: None,
        waiting_on: None,
        engine_data: None,
    };

    /// Only the state moves.
    pub fn to(state: LlmEngineState) -> Self {
        Self {
            state: Some(state),
            ..Self::NONE
        }
    }

    /// The state moves to `Idle` (resting at its prompt).
    pub fn idle() -> Self {
        Self::to(LlmEngineState::Idle)
    }

    /// The state moves to `Waiting`, waiting on the operator and/or background shells or subagents.
    pub fn waiting(waiting_on: Option<WaitingOn>) -> Self {
        Self {
            state: Some(LlmEngineState::Waiting),
            waiting_on: waiting_on.filter(|value| !value.is_empty()),
            engine_data: None,
        }
    }

    /// The state moves to `Waiting`, blocked on the operator (a question, approval, or plan).
    pub fn needs_operator() -> Self {
        Self::waiting(Some(WaitingOn::operator()))
    }

    pub fn engine_data(mut self, engine_data: Value) -> Self {
        self.engine_data = Some(engine_data);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip_through_serde() {
        for state in LlmEngineState::ALL {
            let text = serde_json::to_string(&state).unwrap();
            assert_eq!(text, format!("\"{}\"", state.as_str()));
            assert_eq!(
                serde_json::from_str::<LlmEngineState>(&text).unwrap(),
                state
            );
        }
    }

    #[test]
    fn labels_carry_what_waiting_waits_on() {
        assert_eq!(state_label(LlmEngineState::Working, None), "working");
        assert_eq!(state_label(LlmEngineState::Idle, None), "idle");
        assert_eq!(state_label(LlmEngineState::Waiting, None), "waiting");
        assert_eq!(
            state_label(LlmEngineState::Waiting, Some(WaitingOn::operator())),
            "waiting · needs you"
        );
        assert_eq!(
            state_label(LlmEngineState::Waiting, Some(WaitingOn::new(2, 0))),
            "waiting · 2 shells"
        );
        assert_eq!(
            state_label(LlmEngineState::Waiting, Some(WaitingOn::new(1, 1))),
            "waiting · 1 shell, 1 subagent"
        );
        assert_eq!(
            state_label(
                LlmEngineState::Waiting,
                Some(WaitingOn {
                    operator: true,
                    shells: 1,
                    subagents: 0,
                })
            ),
            "waiting · needs you, 1 shell"
        );
    }
}
