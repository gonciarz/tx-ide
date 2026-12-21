//! Turn and background activity spans: when the agent held the floor ([`Turns`]) and when
//! background shells, subagents, or operator prompts were in flight ([`Activities`]).
//! Claude marks the final message of a turn with `stop_reason: end_turn`; Codex writes
//! `task_started` / `task_complete` / `turn_aborted` events; Antigravity opens on user/system
//! input and closes on tool-less `PLANNER_RESPONSE`.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::clock::parse_iso;
use super::rows::{is_antigravity_entry, iso_timestamp};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActivityKind {
    Shell,
    Subagent,
    Operator,
}

impl ActivityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ActivityKind::Shell => "shell",
            ActivityKind::Subagent => "subagent",
            ActivityKind::Operator => "operator",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "shell" => Some(ActivityKind::Shell),
            "subagent" => Some(ActivityKind::Subagent),
            "operator" => Some(ActivityKind::Operator),
            _ => None,
        }
    }
}

/// One typed activity span, in epoch seconds (inside [`Activities`]) or window minutes (inside
/// [`crate::model::Lane`]).
#[derive(Clone, Debug, PartialEq)]
pub struct ActivitySpan {
    pub kind: ActivityKind,
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenActivity {
    pub kind: ActivityKind,
    pub start: f64,
    pub background: bool,
}

static CLAUDE_NOTIFICATION_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<task-notification>.*?</task-notification>").unwrap());
static CLAUDE_TASK_ID_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<task-id>([^<\s]+)</task-id>").unwrap());
static CLAUDE_TOOL_USE_ID_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<tool-use-id>([^<\s]+)</tool-use-id>").unwrap());
static CLAUDE_STATUS_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<status>\w+</status>").unwrap());
static AGY_TASK_ID_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"background task with task id:\s*(\S+)").unwrap());
static AGY_SUBAGENT_ID_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""conversationId"\s*:\s*"([^"]+)""#).unwrap());
static AGY_SENDER_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bsender=(\S+)").unwrap());
static AGY_MESSAGE_TIME_RX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\btimestamp=(\S+)").unwrap());

const AGY_OPERATOR_KEY: &str = "agy:ask_question";

/// Background shell, subagent, and operator-wait spans extracted incrementally from one transcript.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Activities {
    /// Closed spans, epoch seconds.
    pub spans: Vec<ActivitySpan>,
    /// Currently open spans keyed by task / tool / conversation id.
    pub open: HashMap<String, OpenActivity>,
    /// Secondary ids (e.g. Claude `backgroundTaskId` / `agentId`) pointing to a primary `open` key.
    aliases: HashMap<String, String>,
    /// The last timestamped entry seen — bounds how far an unconfirmed open span may reach.
    pub last_at: f64,
}

impl Activities {
    pub fn update(&mut self, entry: &Value) {
        if entry["isSidechain"].as_bool() == Some(true) {
            return;
        }
        if is_antigravity_entry(entry) {
            self.update_antigravity(entry);
        } else if entry.get("payload").is_some() {
            self.update_codex(entry);
        } else {
            self.update_claude(entry);
        }
    }

    fn open_span(&mut self, key: String, kind: ActivityKind, at: f64, background: bool) {
        self.open.entry(key).or_insert(OpenActivity {
            kind,
            start: at,
            background,
        });
    }

    fn close_span(&mut self, key: &str, at: f64, foreground_only: bool) -> bool {
        let resolved = self
            .aliases
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.to_owned());
        if foreground_only
            && self
                .open
                .get(&resolved)
                .is_some_and(|activity| activity.background)
        {
            return false;
        }
        if let Some(activity) = self.open.remove(&resolved) {
            self.aliases.retain(|_, target| target != &resolved);
            self.spans.push(ActivitySpan {
                kind: activity.kind,
                start: activity.start,
                end: at.max(activity.start),
            });
            return true;
        }
        false
    }

    fn update_claude(&mut self, entry: &Value) {
        let Some(at) = iso_timestamp(entry.get("timestamp")) else {
            return;
        };
        self.last_at = self.last_at.max(at);
        match entry["type"].as_str() {
            Some("assistant") => {
                let Some(blocks) = entry["message"]["content"].as_array() else {
                    return;
                };
                for block in blocks {
                    if block["type"].as_str() != Some("tool_use") {
                        continue;
                    }
                    let Some(id) = block["id"].as_str().filter(|value| !value.is_empty()) else {
                        continue;
                    };
                    let name = block["name"].as_str().unwrap_or("");
                    let input = &block["input"];
                    let background = input["run_in_background"].as_bool() == Some(true)
                        || input["run_in_background"].as_str() == Some("true");
                    match name {
                        "Bash" if background => {
                            self.open_span(id.to_owned(), ActivityKind::Shell, at, true);
                        }
                        "Agent" | "Task" => {
                            self.open_span(id.to_owned(), ActivityKind::Subagent, at, background);
                        }
                        "AskUserQuestion" | "ExitPlanMode" => {
                            self.open_span(id.to_owned(), ActivityKind::Operator, at, false);
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let result_tool_use_id = entry["message"]["content"]
                    .as_array()
                    .and_then(|blocks| {
                        blocks.iter().find_map(|block| {
                            (block["type"].as_str() == Some("tool_result"))
                                .then(|| block["tool_use_id"].as_str())
                                .flatten()
                        })
                    })
                    .map(str::to_owned);
                if let Some(result) = entry.get("toolUseResult").and_then(Value::as_object) {
                    if let Some(task_id) = result
                        .get("backgroundTaskId")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        self.register_claude_async(
                            task_id,
                            result_tool_use_id.as_deref(),
                            ActivityKind::Shell,
                            at,
                        );
                    } else if result.get("isAsync").and_then(Value::as_bool) == Some(true)
                        && let Some(agent_id) = result
                            .get("agentId")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                    {
                        self.register_claude_async(
                            agent_id,
                            result_tool_use_id.as_deref(),
                            ActivityKind::Subagent,
                            at,
                        );
                    }
                }
                match &entry["message"]["content"] {
                    Value::Array(blocks) => {
                        for block in blocks {
                            if block["type"].as_str() == Some("tool_result")
                                && let Some(tool_use_id) = block["tool_use_id"].as_str()
                            {
                                self.close_span(tool_use_id, at, true);
                            }
                        }
                    }
                    Value::String(text) => self.close_claude_notifications(text, at),
                    _ => {}
                }
            }
            Some("queue-operation") => {
                if let Some(text) = entry["content"].as_str() {
                    self.close_claude_notifications(text, at);
                }
            }
            _ => {}
        }
    }

    fn register_claude_async(
        &mut self,
        task_id: &str,
        tool_use_id: Option<&str>,
        kind: ActivityKind,
        at: f64,
    ) {
        if let Some(tool_use_id) = tool_use_id
            && let Some(existing) = self.open.get_mut(tool_use_id)
        {
            existing.background = true;
            self.aliases
                .insert(task_id.to_owned(), tool_use_id.to_owned());
            return;
        }
        self.open_span(task_id.to_owned(), kind, at, true);
    }

    fn close_claude_notifications(&mut self, text: &str, at: f64) {
        for matched in CLAUDE_NOTIFICATION_RX.find_iter(text) {
            let block = matched.as_str();
            if !CLAUDE_STATUS_RX.is_match(block)
                || block.contains("is waiting on its own background work</summary>")
            {
                continue;
            }
            let closed_by_tool = CLAUDE_TOOL_USE_ID_RX
                .captures(block)
                .and_then(|captures| captures.get(1))
                .is_some_and(|id| self.close_span(id.as_str(), at, false));
            if !closed_by_tool
                && let Some(task_id) = CLAUDE_TASK_ID_RX
                    .captures(block)
                    .and_then(|captures| captures.get(1))
            {
                self.close_span(task_id.as_str(), at, false);
            }
        }
    }

    fn update_codex(&mut self, entry: &Value) {
        let Some(at) = iso_timestamp(entry.get("timestamp")) else {
            return;
        };
        self.last_at = self.last_at.max(at);
        let payload = &entry["payload"];
        match entry["type"].as_str() {
            Some("world_state") => {
                if let Some(sessions) = payload
                    .pointer("/state/command_sessions/sessions")
                    .and_then(Value::as_object)
                {
                    for (shell_id, session) in sessions {
                        match session["status"].as_str() {
                            Some("Running") => {
                                self.open_span(shell_id.clone(), ActivityKind::Shell, at, true);
                            }
                            None | Some("Exited") => {
                                self.close_span(shell_id, at, false);
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("event_msg") if payload["type"].as_str() == Some("item_completed") => {
                let item = &payload["item"];
                match item["type"].as_str() {
                    Some("CommandExecution") => {
                        if let Some(process_id) = item["process_id"].as_str() {
                            self.close_span(process_id, at, false);
                        }
                    }
                    Some("SubAgentActivity") => {
                        let Some(thread_id) = item["agent_thread_id"].as_str() else {
                            return;
                        };
                        match item["kind"].as_str() {
                            Some("started") => {
                                self.open_span(
                                    thread_id.to_owned(),
                                    ActivityKind::Subagent,
                                    at,
                                    true,
                                );
                            }
                            Some("completed" | "interrupted") => {
                                self.close_span(thread_id, at, false);
                            }
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }
            Some("response_item") => match payload["type"].as_str() {
                Some("function_call") if payload["name"].as_str() == Some("request_user_input") => {
                    if let Some(call_id) = payload["call_id"].as_str() {
                        self.open_span(call_id.to_owned(), ActivityKind::Operator, at, false);
                    }
                }
                Some("function_call_output") => {
                    if let Some(call_id) = payload["call_id"].as_str() {
                        self.close_span(call_id, at, true);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn update_antigravity(&mut self, entry: &Value) {
        let Some(at) = iso_timestamp(entry.get("created_at")) else {
            return;
        };
        self.last_at = self.last_at.max(at);
        match entry["type"].as_str() {
            Some("PLANNER_RESPONSE") => {
                if let Some(tool_calls) = entry["tool_calls"].as_array()
                    && tool_calls
                        .iter()
                        .any(|call| call["name"].as_str() == Some("ask_question"))
                {
                    self.open_span(AGY_OPERATOR_KEY.to_owned(), ActivityKind::Operator, at, false);
                }
            }
            Some("GENERIC") => {
                let content = entry["content"].as_str().unwrap_or("");
                let mut launched_background = false;
                if let Some(task_id) = AGY_TASK_ID_RX
                    .captures(content)
                    .and_then(|captures| captures.get(1))
                {
                    let key = task_id
                        .as_str()
                        .rsplit('/')
                        .next()
                        .unwrap_or(task_id.as_str());
                    self.open_span(key.to_owned(), ActivityKind::Shell, at, true);
                    launched_background = true;
                } else if entry["status"].as_str() == Some("RUNNING")
                    && let Some(step_index) = entry["step_index"].as_i64()
                {
                    self.open_span(format!("task-{step_index}"), ActivityKind::Shell, at, true);
                    launched_background = true;
                }
                if content.contains("Created the following subagent:")
                    && let Some(conversation_id) = AGY_SUBAGENT_ID_RX
                        .captures(content)
                        .and_then(|captures| captures.get(1))
                {
                    self.open_span(
                        conversation_id.as_str().to_owned(),
                        ActivityKind::Subagent,
                        at,
                        true,
                    );
                    launched_background = true;
                }
                if !launched_background {
                    self.close_span(AGY_OPERATOR_KEY, at, true);
                }
            }
            Some("SYSTEM_MESSAGE") => {
                let content = entry["content"].as_str().unwrap_or("");
                let finished_at = AGY_MESSAGE_TIME_RX
                    .captures(content)
                    .and_then(|captures| captures.get(1))
                    .and_then(|value| parse_iso(value.as_str()))
                    .unwrap_or(at);
                if let Some(sender) = AGY_SENDER_RX
                    .captures(content)
                    .and_then(|captures| captures.get(1))
                {
                    let sender = sender.as_str();
                    if !self.close_span(sender, finished_at, false)
                        && let Some(suffix) = sender.rsplit('/').next()
                    {
                        self.close_span(suffix, finished_at, false);
                    }
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Turns {
    /// Closed spans, epoch seconds, in transcript order.
    pub spans: Vec<(f64, f64)>,
    /// The turn in progress: when it opened.
    pub open: Option<f64>,
    /// The last timestamped entry seen — bounds how far an open span may reach.
    pub last_at: f64,
}

impl Turns {
    pub fn update(&mut self, entry: &Value) {
        if entry["isSidechain"].as_bool() == Some(true) {
            return;
        }
        if is_antigravity_entry(entry) {
            let Some(at) = iso_timestamp(entry.get("created_at")) else {
                return;
            };
            self.last_at = self.last_at.max(at);
            let holds = match entry["type"].as_str().unwrap_or("") {
                "USER_INPUT" | "SYSTEM_MESSAGE" => true,
                "PLANNER_RESPONSE" => entry
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|calls| !calls.is_empty()),
                _ => return,
            };
            self.apply(holds, at);
            return;
        }
        let Some(at) = iso_timestamp(entry.get("timestamp")) else {
            return;
        };
        self.last_at = self.last_at.max(at);
        let kind = entry["type"].as_str().unwrap_or("");
        let holds = if entry.get("payload").is_some() {
            match (kind, entry["payload"]["type"].as_str()) {
                ("event_msg", Some("task_started")) => true,
                ("event_msg", Some("task_complete" | "turn_aborted")) => false,
                _ => return,
            }
        } else {
            match kind {
                "user" => !user_text(entry)
                    .trim_start()
                    .starts_with("[Request interrupted"),
                "assistant" => {
                    let message = &entry["message"];
                    message["stop_reason"].as_str() != Some("end_turn")
                        && message["model"].as_str() != Some("<synthetic>")
                }
                _ => return,
            }
        };
        self.apply(holds, at);
    }

    fn apply(&mut self, holds: bool, at: f64) {
        match (holds, self.open) {
            (true, None) => self.open = Some(at),
            (false, Some(start)) => {
                self.spans.push((start, at.max(start)));
                self.open = None;
            }
            _ => {}
        }
    }
}

/// The typed text of a Claude `user` entry: a string, or its text blocks joined.
fn user_text(entry: &Value) -> String {
    match &entry["message"]["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn claude(kind: &str, second: u32, extra: Value) -> Value {
        let mut entry = json!({
            "type": kind,
            "timestamp": format!("2026-10-11T08:00:{second:02}Z"),
            "message": {"content": "hi"},
        });
        for (key, value) in extra["message"].as_object().into_iter().flatten() {
            entry["message"][key] = value.clone();
        }
        entry
    }

    #[test]
    fn claude_turns_close_on_end_turn() {
        let mut turns = Turns::default();
        turns.update(&claude("user", 0, json!({})));
        turns.update(&claude(
            "assistant",
            5,
            json!({"message": {"stop_reason": "tool_use"}}),
        ));
        turns.update(&claude("user", 9, json!({})));
        turns.update(&claude(
            "assistant",
            20,
            json!({"message": {"stop_reason": "end_turn"}}),
        ));
        turns.update(&claude("user", 40, json!({})));
        let start = iso_timestamp(Some(&json!("2026-10-11T08:00:00Z"))).unwrap();
        assert_eq!(turns.spans, vec![(start, start + 20.0)]);
        assert_eq!(turns.open, Some(start + 40.0));
        assert_eq!(turns.last_at, start + 40.0);
    }

    #[test]
    fn interrupt_and_synthetic_error_close() {
        let mut turns = Turns::default();
        turns.update(&claude("user", 0, json!({})));
        turns.update(&claude(
            "user",
            3,
            json!({"message": {"content": "[Request interrupted by user]"}}),
        ));
        assert_eq!(turns.spans.len(), 1);
        assert_eq!(turns.open, None);
        turns.update(&claude("user", 10, json!({})));
        turns.update(&claude(
            "assistant",
            12,
            json!({"message": {"model": "<synthetic>"}}),
        ));
        assert_eq!(turns.spans.len(), 2);
        assert_eq!(turns.open, None);
    }

    #[test]
    fn codex_turns_follow_task_events() {
        let codex = |second: u32, kind: &str| {
            json!({
                "type": "event_msg",
                "timestamp": format!("2026-10-11T08:00:{second:02}Z"),
                "payload": {"type": kind},
            })
        };
        let mut turns = Turns::default();
        turns.update(&codex(0, "task_started"));
        turns.update(&codex(4, "token_count"));
        turns.update(&codex(8, "task_complete"));
        turns.update(&codex(9, "task_started"));
        turns.update(&codex(11, "turn_aborted"));
        assert_eq!(turns.spans.len(), 2);
        assert_eq!(turns.open, None);
    }

    #[test]
    fn antigravity_turns_open_on_input_and_system_wakeups_and_close_on_final_planner_response() {
        let agy = |second: u32, kind: &str, extra: Value| {
            let mut entry = json!({
                "step_index": second,
                "type": kind,
                "created_at": format!("2026-12-21T08:00:{second:02}Z"),
            });
            for (key, value) in extra.as_object().into_iter().flatten() {
                entry[key] = value.clone();
            }
            entry
        };
        let mut turns = Turns::default();
        turns.update(&agy(0, "USER_INPUT", json!({"content": "hi"})));
        turns.update(&agy(
            5,
            "PLANNER_RESPONSE",
            json!({"tool_calls": [{"name": "run_command", "args": {}}]}),
        ));
        turns.update(&agy(9, "GENERIC", json!({"content": "ok"})));
        turns.update(&agy(15, "PLANNER_RESPONSE", json!({"content": "done"})));
        turns.update(&agy(
            30,
            "SYSTEM_MESSAGE",
            json!({"content": "bg finished"}),
        ));
        turns.update(&agy(35, "PLANNER_RESPONSE", json!({"content": "bg ok"})));
        turns.update(&agy(45, "USER_INPUT", json!({"content": "next"})));
        let start = iso_timestamp(Some(&json!("2026-12-21T08:00:00Z"))).unwrap();
        assert_eq!(
            turns.spans,
            vec![(start, start + 15.0), (start + 30.0, start + 35.0)]
        );
        assert_eq!(turns.open, Some(start + 45.0));
        assert_eq!(turns.last_at, start + 45.0);
    }

    #[test]
    fn claude_activities_track_background_shells_subagents_and_operator_prompts() {
        let mut activities = Activities::default();
        activities.update(&json!({
            "type": "assistant",
            "timestamp": "2026-12-21T08:00:00Z",
            "message": {"content": [
                {"type": "tool_use", "id": "tu_shell", "name": "Bash", "input": {"command": "cargo test", "run_in_background": true}},
                {"type": "tool_use", "id": "tu_sub", "name": "Agent", "input": {"prompt": "check", "run_in_background": true}},
                {"type": "tool_use", "id": "tu_ask", "name": "AskUserQuestion", "input": {}}
            ]}
        }));
        activities.update(&json!({
            "type": "user",
            "timestamp": "2026-12-21T08:00:02Z",
            "toolUseResult": {"backgroundTaskId": "bg_shell_1"},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "tu_shell", "content": "launched"}]}
        }));
        activities.update(&json!({
            "type": "user",
            "timestamp": "2026-12-21T08:00:03Z",
            "toolUseResult": {"isAsync": true, "agentId": "bg_agent_1"},
            "message": {"content": [{"type": "tool_result", "tool_use_id": "tu_sub", "content": "launched"}]}
        }));
        // Foreground operator question closes on tool_result; background tasks stay open.
        activities.update(&json!({
            "type": "user",
            "timestamp": "2026-12-21T08:00:10Z",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "tu_ask", "content": "yes"}]}
        }));
        assert_eq!(activities.spans.len(), 1);
        assert_eq!(activities.spans[0].kind, ActivityKind::Operator);
        assert_eq!(activities.open.len(), 2);

        activities.update(&json!({
            "type": "user",
            "timestamp": "2026-12-21T08:01:00Z",
            "message": {"content": "<task-notification><task-id>bg_shell_1</task-id><tool-use-id>tu_shell</tool-use-id><status>completed</status></task-notification>"}
        }));
        activities.update(&json!({
            "type": "queue-operation",
            "timestamp": "2026-12-21T08:02:00Z",
            "content": "<task-notification><task-id>bg_agent_1</task-id><status>completed</status></task-notification>"
        }));
        let start = iso_timestamp(Some(&json!("2026-12-21T08:00:00Z"))).unwrap();
        assert!(activities.open.is_empty());
        assert_eq!(
            activities.spans,
            vec![
                ActivitySpan {
                    kind: ActivityKind::Operator,
                    start,
                    end: start + 10.0,
                },
                ActivitySpan {
                    kind: ActivityKind::Shell,
                    start,
                    end: start + 60.0,
                },
                ActivitySpan {
                    kind: ActivityKind::Subagent,
                    start,
                    end: start + 120.0,
                },
            ]
        );
    }

    #[test]
    fn codex_activities_track_shells_and_subagents() {
        let mut activities = Activities::default();
        activities.update(&json!({
            "type": "world_state",
            "timestamp": "2026-12-21T08:00:00Z",
            "payload": {"state": {"command_sessions": {"sessions": {"proc-1": {"status": "Running"}}}}}
        }));
        activities.update(&json!({
            "type": "event_msg",
            "timestamp": "2026-12-21T08:00:10Z",
            "payload": {"type": "item_completed", "item": {"type": "SubAgentActivity", "agent_thread_id": "sub-1", "kind": "started"}}
        }));
        activities.update(&json!({
            "type": "event_msg",
            "timestamp": "2026-12-21T08:00:40Z",
            "payload": {"type": "item_completed", "item": {"type": "CommandExecution", "process_id": "proc-1"}}
        }));
        activities.update(&json!({
            "type": "event_msg",
            "timestamp": "2026-12-21T08:01:00Z",
            "payload": {"type": "item_completed", "item": {"type": "SubAgentActivity", "agent_thread_id": "sub-1", "kind": "completed"}}
        }));
        let start = iso_timestamp(Some(&json!("2026-12-21T08:00:00Z"))).unwrap();
        assert!(activities.open.is_empty());
        assert_eq!(
            activities.spans,
            vec![
                ActivitySpan {
                    kind: ActivityKind::Shell,
                    start,
                    end: start + 40.0,
                },
                ActivitySpan {
                    kind: ActivityKind::Subagent,
                    start: start + 10.0,
                    end: start + 60.0,
                },
            ]
        );
    }

    #[test]
    fn antigravity_activities_track_background_tasks_subagents_and_questions() {
        let mut activities = Activities::default();
        activities.update(&json!({
            "step_index": 10,
            "type": "GENERIC",
            "status": "RUNNING",
            "created_at": "2026-12-21T08:00:00Z",
            "content": "Tool is running as a background task with task id: conv-root/task-10"
        }));
        activities.update(&json!({
            "step_index": 11,
            "type": "GENERIC",
            "status": "DONE",
            "created_at": "2026-12-21T08:00:05Z",
            "content": "Created the following subagent: { \"conversationId\": \"sub-conv-1\" }"
        }));
        activities.update(&json!({
            "step_index": 12,
            "type": "SYSTEM_MESSAGE",
            "created_at": "2026-12-21T08:00:35Z",
            "content": "<SYSTEM_MESSAGE> [Message] timestamp=2026-12-21T08:00:30Z sender=conv-root/task-10 content=done"
        }));
        activities.update(&json!({
            "step_index": 13,
            "type": "SYSTEM_MESSAGE",
            "created_at": "2026-12-21T08:01:00Z",
            "content": "<SYSTEM_MESSAGE> [Message] timestamp=2026-12-21T08:01:00Z sender=sub-conv-1 content=done"
        }));
        let start = iso_timestamp(Some(&json!("2026-12-21T08:00:00Z"))).unwrap();
        assert!(activities.open.is_empty());
        assert_eq!(
            activities.spans,
            vec![
                ActivitySpan {
                    kind: ActivityKind::Shell,
                    start,
                    end: start + 30.0,
                },
                ActivitySpan {
                    kind: ActivityKind::Subagent,
                    start: start + 5.0,
                    end: start + 60.0,
                },
            ]
        );
    }
}
