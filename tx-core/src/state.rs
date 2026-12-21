//! The agent's state: one vocabulary core owns, moved by the engine adapter. A hook the adapter
//! wired fires inside the session; [`crate::LlmEngine::on_hook`] answers with an
//! [`LlmEngineChange`]: the new state, if any, why an `Idle` one is idle, and the engine's own
//! data, if it changed; core writes them to the record under the session lock.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What the agent is doing. Fixed in core, so every consumer reads every engine the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LlmEngineState {
    /// Launched; the CLI has not reported yet.
    Starting,
    /// The operator's move: a finished turn, or a turn stopped on an approval or a question.
    Idle,
    Working,
    /// The turn ended, but a background shell or subagent started by the agent is still running.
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

/// What a [`LlmEngineState::Waiting`] agent is waiting on: running background shells and/or
/// subagents. Core keeps it on the record only while `state` is `Waiting`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WaitingOn {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub shells: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub subagents: u32,
}

impl WaitingOn {
    pub const fn new(shells: u32, subagents: u32) -> Self {
        Self { shells, subagents }
    }

    pub const fn is_empty(self) -> bool {
        self.shells == 0 && self.subagents == 0
    }

    /// Human-readable breakdown (`"2 shells"`, `"1 subagent"`, `"1 shell, 2 subagents"`), or
    /// `None` when counts are unknown.
    pub fn summary(self) -> Option<String> {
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
}

/// Why an `Idle` agent is idle; core keeps it on the record only while the state is `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdleReason {
    /// The turn ended: finished, failed, or the session just started.
    Finished,
    /// The turn stopped mid-way on the operator: an approval, a question, a plan to accept.
    Waiting,
}

impl IdleReason {
    pub const ALL: [IdleReason; 2] = [IdleReason::Finished, IdleReason::Waiting];

    pub fn as_str(self) -> &'static str {
        match self {
            IdleReason::Finished => "finished",
            IdleReason::Waiting => "waiting",
        }
    }
}

/// The state as people read it: `idle (waiting)` when the reason is known, else the state's
/// name. `--json` and the record keep the two apart.
pub fn state_label(state: LlmEngineState, idle_reason: Option<IdleReason>) -> String {
    match idle_reason {
        Some(reason) => format!("{} ({})", state.as_str(), reason.as_str()),
        None => state.as_str().to_owned(),
    }
}

/// The state with `waiting · N shells` when `state` is [`LlmEngineState::Waiting`] and counts are
/// known, else [`state_label`].
pub fn state_label_full(
    state: LlmEngineState,
    idle_reason: Option<IdleReason>,
    waiting_on: Option<WaitingOn>,
) -> String {
    if state == LlmEngineState::Waiting
        && let Some(summary) = waiting_on.and_then(WaitingOn::summary)
    {
        return format!("{} · {summary}", state.as_str());
    }
    state_label(state, idle_reason)
}

/// Compact CLI display of a state (`waiting · 2 shells`, else `state.as_str()`).
pub fn state_display(state: LlmEngineState, waiting_on: Option<WaitingOn>) -> String {
    if state == LlmEngineState::Waiting
        && let Some(summary) = waiting_on.and_then(WaitingOn::summary)
    {
        return format!("{} · {summary}", state.as_str());
    }
    state.as_str().to_owned()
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
    /// Why the new state is `Idle`; read only when `state` is `Some(Idle)`.
    pub idle_reason: Option<IdleReason>,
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
        idle_reason: None,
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

    /// The state moves to `Idle`, for `reason`.
    pub fn idle(reason: IdleReason) -> Self {
        Self {
            state: Some(LlmEngineState::Idle),
            idle_reason: Some(reason),
            waiting_on: None,
            engine_data: None,
        }
    }

    /// The state moves to `Waiting`, waiting on background shells and/or subagents.
    pub fn waiting(waiting_on: Option<WaitingOn>) -> Self {
        Self {
            state: Some(LlmEngineState::Waiting),
            idle_reason: None,
            waiting_on: waiting_on.filter(|value| !value.is_empty()),
            engine_data: None,
        }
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
        for reason in IdleReason::ALL {
            let text = serde_json::to_string(&reason).unwrap();
            assert_eq!(text, format!("\"{}\"", reason.as_str()));
            assert_eq!(serde_json::from_str::<IdleReason>(&text).unwrap(), reason);
        }
    }

    #[test]
    fn labels_carry_a_known_reason() {
        assert_eq!(state_label(LlmEngineState::Working, None), "working");
        assert_eq!(state_label(LlmEngineState::Idle, None), "idle");
        assert_eq!(
            state_label(LlmEngineState::Idle, Some(IdleReason::Waiting)),
            "idle (waiting)"
        );
        assert_eq!(
            state_label_full(LlmEngineState::Waiting, None, None),
            "waiting"
        );
        assert_eq!(
            state_label_full(
                LlmEngineState::Waiting,
                None,
                Some(WaitingOn::new(2, 0))
            ),
            "waiting · 2 shells"
        );
        assert_eq!(
            state_label_full(
                LlmEngineState::Waiting,
                None,
                Some(WaitingOn::new(1, 1))
            ),
            "waiting · 1 shell, 1 subagent"
        );
    }
}
