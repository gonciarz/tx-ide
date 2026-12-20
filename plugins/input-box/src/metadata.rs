//! In-process metadata thread (replaces `agent_stream.sh`, `message_times.py`, and
//! `background_tasks.py`).
//!
//! Tails the agent's transcript JSONL for user-message send timestamps and live running
//! subagent/background-shell counts across Claude, Codex, and Antigravity.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;
use tx_core::{Agent, CoreConfig, TxCore};

use crate::ansi::parse_iso8601_epoch;
use crate::tmux_cmd::TmuxServer;

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const RECORD_CHECK_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub enum MetadataEvent {
    SentMessage {
        epoch: f64,
        first_line: String,
    },
    BackgroundCount {
        agents: usize,
        shells: usize,
        updated_at: f64,
    },
    ModelStatus(String),
}

pub struct MetadataOptions {
    pub message_times: bool,
    pub background_tasks: bool,
}

pub fn spawn(
    config: CoreConfig,
    outer_server: TmuxServer,
    outer_pane: String,
    agent_name: String,
    options: MetadataOptions,
    sender: Sender<MetadataEvent>,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let Ok(core) = TxCore::open(config) else {
            return;
        };
        run(
            core,
            outer_server,
            outer_pane,
            agent_name,
            options,
            sender,
            stop,
        );
    })
}

fn run(
    core: TxCore,
    outer_server: TmuxServer,
    outer_pane: String,
    agent_name: String,
    options: MetadataOptions,
    sender: Sender<MetadataEvent>,
    stop: Arc<AtomicBool>,
) {
    let started_epoch = engine_start_epoch(&outer_server, &outer_pane).unwrap_or(0.0);
    let wrapper_regex =
        Regex::new(r#"^<(pasted_content id="[^"]*"|USER_REQUEST)>$"#).expect("wrapper regex");

    let mut current_path: Option<PathBuf> = None;
    let mut reader: Option<BufReader<File>> = None;
    let mut pending = String::new();
    let mut last_sent_epoch = 0.0_f64;

    let mut tracker: Option<BackgroundTracker> = None;
    let mut last_background: Option<(usize, usize)> = None;
    let mut latest_model: Option<String> = None;
    let mut latest_tokens: Option<u64> = None;
    let mut last_model_status: Option<String> = None;
    let mut last_heartbeat = Instant::now() - HEARTBEAT_INTERVAL;
    let mut last_record_check = Instant::now() - RECORD_CHECK_INTERVAL;

    while !stop.load(Ordering::Relaxed) {
        let now_instant = Instant::now();
        let should_check_record = options.background_tasks
            || current_path.is_none()
            || now_instant.duration_since(last_record_check) >= RECORD_CHECK_INTERVAL;

        if should_check_record {
            last_record_check = now_instant;
            if let Some(agent) = load_agent(&core, &agent_name) {
                if latest_model.is_none()
                    && let Some(model) = configured_model(&agent)
                {
                    latest_model = Some(format_model_name(&model));
                }
                let next_path = transcript_path(&agent);
                if next_path != current_path || (next_path.is_some() && reader.is_none()) {
                    current_path = next_path.clone();
                    pending.clear();
                    latest_tokens = None;
                    reader = current_path
                        .as_deref()
                        .and_then(|path| File::open(path).ok())
                        .map(BufReader::new);
                    tracker = if options.background_tasks {
                        current_path.as_deref().and_then(|path| {
                            BackgroundTracker::for_engine(agent.engine.as_str(), path)
                        })
                    } else {
                        None
                    };
                }
            }
        }

        if let Some(file_reader) = reader.as_mut() {
            loop {
                let mut chunk = String::new();
                match file_reader.read_line(&mut chunk) {
                    Ok(0) => break,
                    Ok(_) => {
                        pending.push_str(&chunk);
                        if !chunk.ends_with('\n') {
                            break;
                        }
                        let line = std::mem::take(&mut pending);
                        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
                            continue;
                        };
                        if options.message_times
                            && let Some((sent_epoch, text)) = extract_user_message(&entry)
                            && sent_epoch > last_sent_epoch
                        {
                            let first = text
                                .lines()
                                .find(|row| !row.trim().is_empty() && !wrapper_regex.is_match(row))
                                .unwrap_or("")
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ");
                            if sender
                                .send(MetadataEvent::SentMessage {
                                    epoch: sent_epoch,
                                    first_line: first,
                                })
                                .is_err()
                            {
                                return;
                            }
                            last_sent_epoch = sent_epoch;
                        }
                        if let Some((model, tokens)) = extract_model_and_tokens(&entry) {
                            if let Some(model_name) = model {
                                latest_model = Some(format_model_name(&model_name));
                            }
                            if let Some(token_count) = tokens
                                && token_count > 0
                            {
                                latest_tokens = Some(token_count);
                            }
                        }
                        if let Some(active_tracker) = tracker.as_mut() {
                            let when = entry
                                .get("timestamp")
                                .or_else(|| entry.get("created_at"))
                                .and_then(Value::as_str)
                                .and_then(parse_iso8601_epoch);
                            if when.is_some_and(|epoch| epoch >= started_epoch) {
                                active_tracker.read(&entry);
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        if let Some(formatted_status) = format_model_status(latest_model.as_deref(), latest_tokens)
            && last_model_status.as_deref() != Some(&formatted_status)
        {
            last_model_status = Some(formatted_status.clone());
            if sender
                .send(MetadataEvent::ModelStatus(formatted_status))
                .is_err()
            {
                return;
            }
        }

        if options.background_tasks {
            let count = tracker.as_mut().map_or((0, 0), BackgroundTracker::count);
            let now_epoch = tx_core::events::now();
            if Some(count) != last_background
                || now_instant.duration_since(last_heartbeat) >= HEARTBEAT_INTERVAL
            {
                last_background = Some(count);
                last_heartbeat = now_instant;
                if sender
                    .send(MetadataEvent::BackgroundCount {
                        agents: count.0,
                        shells: count.1,
                        updated_at: now_epoch,
                    })
                    .is_err()
                {
                    return;
                }
            }
        }

        thread::sleep(POLL_INTERVAL);
    }
}

fn load_agent(core: &TxCore, token: &str) -> Option<Agent> {
    let id = core.resolve(token).ok()?;
    core.get_agent(&id).ok()
}

fn configured_model(agent: &Agent) -> Option<String> {
    agent
        .ext
        .get(agent.engine.as_str())
        .and_then(|block| block.get("model"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn extract_model_and_tokens(entry: &Value) -> Option<(Option<String>, Option<u64>)> {
    if entry.get("type").and_then(Value::as_str) == Some("assistant")
        && let Some(message) = entry.get("message")
    {
        let model = message
            .get("model")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && !value.starts_with('<'))
            .map(str::to_owned);
        let tokens = message.get("usage").and_then(|usage| {
            let input = usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_create = usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read = usage
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let total = input + cache_create + cache_read;
            (total > 0).then_some(total)
        });
        if model.is_some() || tokens.is_some() {
            return Some((model, tokens));
        }
    }
    None
}

fn format_model_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("claude-") {
        let parts: Vec<&str> = rest.split('-').collect();
        if let Some((&family, rest_parts)) = parts.split_first() {
            let mut chars = family.chars();
            let capitalized = match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            };
            let numeric: Vec<&str> = rest_parts
                .iter()
                .copied()
                .take_while(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
                .collect();
            if !numeric.is_empty() {
                return format!("{capitalized} {}", numeric.join("."));
            }
            return capitalized;
        }
    }
    if let Some(rest) = trimmed.strip_prefix("gemini-") {
        let words: Vec<String> = rest
            .split('-')
            .map(|word| {
                let mut chars = word.chars();
                match chars.next() {
                    Some(first) if first.is_ascii_alphabetic() => {
                        first.to_uppercase().collect::<String>() + chars.as_str()
                    }
                    _ => word.to_owned(),
                }
            })
            .collect();
        return words.join(" ");
    }
    trimmed.to_owned()
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_model_status(model: Option<&str>, tokens: Option<u64>) -> Option<String> {
    match (model, tokens) {
        (Some(model), Some(tokens)) if tokens > 0 => {
            Some(format!("{model} - {}", format_tokens(tokens)))
        }
        (Some(model), _) => Some(model.to_owned()),
        (None, Some(tokens)) if tokens > 0 => Some(format_tokens(tokens)),
        _ => None,
    }
}

fn transcript_path(agent: &Agent) -> Option<PathBuf> {
    if let Some(path) = agent
        .ext
        .get(agent.engine.as_str())
        .and_then(|block| block.get("transcript_path"))
        .and_then(Value::as_str)
    {
        return Some(PathBuf::from(path));
    }
    agent
        .ext
        .values()
        .find_map(|block| block.get("transcript_path").and_then(Value::as_str))
        .map(PathBuf::from)
}

fn first_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_owned());
    }
    let parts = content.as_array()?;
    parts
        .iter()
        .find(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|part| part.get("text").and_then(Value::as_str))
        .map(str::to_owned)
}

fn extract_user_message(entry: &Value) -> Option<(f64, String)> {
    let kind = entry.get("type").and_then(Value::as_str)?;
    match kind {
        "user" => {
            let when = entry.get("timestamp").and_then(Value::as_str)?;
            let content = entry.get("message")?.get("content")?;
            Some((parse_iso8601_epoch(when)?, first_text(content)?))
        }
        "queue-operation" if entry.get("operation").and_then(Value::as_str) == Some("enqueue") => {
            let when = entry.get("timestamp").and_then(Value::as_str)?;
            let content = entry.get("content").and_then(Value::as_str)?;
            Some((parse_iso8601_epoch(when)?, content.to_owned()))
        }
        "USER_INPUT" => {
            let when = entry.get("created_at").and_then(Value::as_str)?;
            let content = entry.get("content").and_then(Value::as_str)?;
            Some((parse_iso8601_epoch(when)?, content.to_owned()))
        }
        "event_msg" => {
            let payload = entry.get("payload")?;
            if payload.get("type").and_then(Value::as_str) != Some("item_completed") {
                return None;
            }
            let item = payload.get("item")?;
            if item.get("type").and_then(Value::as_str) != Some("UserMessage") {
                return None;
            }
            let when = entry.get("timestamp").and_then(Value::as_str)?;
            Some((
                parse_iso8601_epoch(when)?,
                first_text(item.get("content")?)?,
            ))
        }
        _ => None,
    }
}

/// Determines when the agent pane's engine process started using `ps -o lstart=` under `LC_ALL=C`.
fn engine_start_epoch(outer_server: &TmuxServer, outer_pane: &str) -> Option<f64> {
    let pid = outer_server
        .output(&["display", "-p", "-t", outer_pane, "#{pane_pid}"])?
        .trim()
        .to_owned();
    if pid.is_empty() {
        return None;
    }
    let output = Command::new("ps")
        .env("LC_ALL", "C")
        .args(["-o", "lstart=", "-p", &pid])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let started = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    parse_ps_lstart(&started)
}

/// Parses `LC_ALL=C ps -o lstart=` (e.g. `"Sat Dec 20 00:03:06 2026"`) into local Unix epoch.
fn parse_ps_lstart(text: &str) -> Option<f64> {
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 5 {
        return None;
    }
    let month = match parts[1] {
        "Jan" => 0,
        "Feb" => 1,
        "Mar" => 2,
        "Apr" => 3,
        "May" => 4,
        "Jun" => 5,
        "Jul" => 6,
        "Aug" => 7,
        "Sep" => 8,
        "Oct" => 9,
        "Nov" => 10,
        "Dec" => 11,
        _ => return None,
    };
    let day: i32 = parts[2].parse().ok()?;
    let time_parts: Vec<&str> = parts[3].split(':').collect();
    if time_parts.len() != 3 {
        return None;
    }
    let hour: i32 = time_parts[0].parse().ok()?;
    let minute: i32 = time_parts[1].parse().ok()?;
    let second: i32 = time_parts[2].parse().ok()?;
    let year: i32 = parts[4].parse().ok()?;

    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month;
    tm.tm_mday = day;
    tm.tm_hour = hour;
    tm.tm_min = minute;
    tm.tm_sec = second;
    tm.tm_isdst = -1;
    let epoch = unsafe { libc::mktime(&mut tm) };
    if epoch < 0 { None } else { Some(epoch as f64) }
}

enum BackgroundTracker {
    Claude(ClaudeTracker),
    Codex(CodexTracker),
    Antigravity(AntigravityTracker),
}

impl BackgroundTracker {
    fn for_engine(engine: &str, transcript_path: &Path) -> Option<Self> {
        match engine {
            "claude" => Some(Self::Claude(ClaudeTracker::new())),
            "codex" => Some(Self::Codex(CodexTracker::default())),
            "antigravity" | "agy" => {
                Some(Self::Antigravity(AntigravityTracker::new(transcript_path)))
            }
            _ => None,
        }
    }

    fn read(&mut self, entry: &Value) {
        match self {
            Self::Claude(tracker) => tracker.read(entry),
            Self::Codex(tracker) => tracker.read(entry),
            Self::Antigravity(tracker) => tracker.read(entry),
        }
    }

    fn count(&mut self) -> (usize, usize) {
        match self {
            Self::Claude(tracker) => tracker.count(),
            Self::Codex(tracker) => tracker.count(),
            Self::Antigravity(tracker) => tracker.count(),
        }
    }
}

struct ClaudeTracker {
    agents: HashSet<String>,
    shells: HashSet<String>,
    notification_regex: Regex,
    task_id_regex: Regex,
    status_regex: Regex,
}

impl ClaudeTracker {
    fn new() -> Self {
        Self {
            agents: HashSet::new(),
            shells: HashSet::new(),
            notification_regex: Regex::new(r"(?s)<task-notification>.*?</task-notification>")
                .expect("claude notification regex"),
            task_id_regex: Regex::new(r"<task-id>(\w+)</task-id>").expect("claude task_id regex"),
            status_regex: Regex::new(r"<status>\w+</status>").expect("claude status regex"),
        }
    }

    fn read(&mut self, entry: &Value) {
        if let Some(result) = entry.get("toolUseResult").and_then(Value::as_object) {
            if let Some(task_id) = result.get("backgroundTaskId").and_then(Value::as_str) {
                if !task_id.is_empty() {
                    self.shells.insert(task_id.to_owned());
                }
            } else if result.get("isAsync").and_then(Value::as_bool) == Some(true)
                && let Some(agent_id) = result.get("agentId").and_then(Value::as_str)
            {
                self.agents.insert(agent_id.to_owned());
            }
            return;
        }
        match entry.get("type").and_then(Value::as_str) {
            Some("queue-operation") => {
                if let Some(text) = entry.get("content").and_then(Value::as_str) {
                    self.record_end(text);
                }
            }
            Some("user") => {
                if let Some(text) = entry
                    .get("message")
                    .and_then(|message| message.get("content"))
                    .and_then(Value::as_str)
                {
                    self.record_end(text);
                }
            }
            _ => {}
        }
    }

    fn record_end(&mut self, text: &str) {
        for matched in self.notification_regex.find_iter(text) {
            let block = matched.as_str();
            if !self.status_regex.is_match(block)
                || block.contains("is waiting on its own background work</summary>")
            {
                continue;
            }
            if let Some(task_id) = self
                .task_id_regex
                .captures(block)
                .and_then(|captures| captures.get(1))
            {
                self.agents.remove(task_id.as_str());
                self.shells.remove(task_id.as_str());
            }
        }
    }

    fn count(&self) -> (usize, usize) {
        (self.agents.len(), self.shells.len())
    }
}

#[derive(Default)]
struct CodexTracker {
    agents: HashSet<String>,
    shells: HashSet<String>,
}

impl CodexTracker {
    fn read(&mut self, entry: &Value) {
        let Some(payload) = entry.get("payload") else {
            return;
        };
        if entry.get("type").and_then(Value::as_str) == Some("world_state") {
            if let Some(sessions) = payload
                .get("state")
                .and_then(|state| state.get("command_sessions"))
                .and_then(|sessions| sessions.get("sessions"))
                .and_then(Value::as_object)
            {
                for (shell_id, session) in sessions {
                    match session.get("status").and_then(Value::as_str) {
                        None | Some("Exited") => {
                            self.shells.remove(shell_id);
                        }
                        Some("Running") => {
                            self.shells.insert(shell_id.clone());
                        }
                        _ => {}
                    }
                }
            }
        } else if payload.get("type").and_then(Value::as_str) == Some("item_completed") {
            let Some(item) = payload.get("item") else {
                return;
            };
            match item.get("type").and_then(Value::as_str) {
                Some("CommandExecution") => {
                    if let Some(process_id) = item.get("process_id").and_then(Value::as_str) {
                        self.shells.remove(process_id);
                    }
                }
                Some("SubAgentActivity") => {
                    let Some(thread_id) = item.get("agent_thread_id").and_then(Value::as_str)
                    else {
                        return;
                    };
                    match item.get("kind").and_then(Value::as_str) {
                        Some("started") => {
                            self.agents.insert(thread_id.to_owned());
                        }
                        Some("completed" | "interrupted") => {
                            self.agents.remove(thread_id);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn count(&self) -> (usize, usize) {
        (self.agents.len(), self.shells.len())
    }
}

struct AntigravityTracker {
    directory: PathBuf,
    database: PathBuf,
    steps: HashSet<i64>,
    shells: HashSet<String>,
}

impl AntigravityTracker {
    fn new(transcript_path: &Path) -> Self {
        let directory = transcript_path
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let home = directory
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let database = home.join("conversation_summaries.db");
        Self {
            directory,
            database,
            steps: HashSet::new(),
            shells: HashSet::new(),
        }
    }

    fn read(&mut self, entry: &Value) {
        let Some(step_index) = entry.get("step_index").and_then(Value::as_i64) else {
            return;
        };
        self.steps.insert(step_index);
        if entry.get("status").and_then(Value::as_str) == Some("RUNNING") {
            self.shells.insert(format!("task-{step_index}"));
        }
    }

    fn count(&mut self) -> (usize, usize) {
        if !self.shells.is_empty()
            && let Ok(entries) = std::fs::read_dir(self.directory.join("messages"))
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.ends_with(".json")
                    && name.contains('-')
                    && let Ok(text) = std::fs::read_to_string(entry.path())
                    && let Ok(parsed) = serde_json::from_str::<Value>(&text)
                    && let Some(sender) = parsed.get("sender").and_then(Value::as_str)
                    && let Some(last) = sender.rsplit('/').next()
                {
                    self.shells.remove(last);
                }
            }
        }

        let mut agents = Vec::new();
        if let Ok(entries) = std::fs::read_dir(self.directory.join("subagents")) {
            for entry in entries.flatten() {
                if entry.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(entry.path())
                    && let Ok(parsed) = serde_json::from_str::<Value>(&text)
                {
                    let spawned = parsed
                        .get("spawnStepIndex")
                        .and_then(Value::as_i64)
                        .is_some_and(|step| self.steps.contains(&step));
                    if spawned
                        && let Some(id) = parsed.get("conversationId").and_then(Value::as_str)
                    {
                        agents.push(id.to_owned());
                    }
                }
            }
        }

        let running_agents = if agents.is_empty() {
            0
        } else {
            self.count_running_agents(&agents)
        };
        (running_agents, self.shells.len())
    }

    fn count_running_agents(&self, agents: &[String]) -> usize {
        if !self.database.is_file() {
            return 0;
        }
        let quoted: Vec<String> = agents
            .iter()
            .map(|id| format!("'{}'", id.replace('\'', "''")))
            .collect();
        let query = format!(
            "select count(*) from conversation_summaries where not_fully_idle = 1 and conversation_id in ({})",
            quoted.join(",")
        );
        let Ok(output) = Command::new("sqlite3")
            .args(["-readonly", &self.database.to_string_lossy(), &query])
            .output()
        else {
            return 0;
        };
        if !output.status.success() {
            return 0;
        }
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<usize>()
            .unwrap_or(0)
    }
}
