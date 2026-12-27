//! The Neywa Labs engine for tx-core: local MLX models, served by Nativ or `mlx_vlm server`,
//! driven by Claude Code. Neywa ships a model server and no terminal agent of its own; the
//! server speaks the Anthropic Messages API, so the agent is `claude` pointed at it.
//!
//! Everything about the launch is the Claude engine's ([`ClaudeAdapter`]): the command line, the
//! hooks, the conversation, the archive. This adapter adds what makes it work well locally:
//!
//! - the environment that keeps every request on the local server ([`BASE_URL_VARIABLE`],
//!   [`AUTH_TOKEN_VARIABLE`], an empty [`API_KEY_VARIABLE`], and [`MODEL_VARIABLES`]), preserves
//!   Nativ's Automatic Prefix Cache (`CLAUDE_CODE_ATTRIBUTION_HEADER=0`,
//!   `--exclude-dynamic-system-prompt-sections`), disables non-essential cloud traffic and
//!   updates, bounds `max_tokens`, and disables unbounded adaptive thinking on low-effort turns;
//! - optional `default_model`, `models` alias map, and per-model `endpoints` routing in
//!   `plugins.engine-neywa.settings` so `tx create --engine neywa` works cleanly even when the
//!   global `agent.model` names a Claude cloud model;
//! - `prepare` verifies `/v1/models` and `/health`, rejects non-text (STT/TTS) models, optionally
//!   auto-starts Nativ or preloads the model via `POST /v1/models/load`, and ensures a tool parser
//!   and sufficient context window are active before launching;
//! - `check` and `warnings` delegate Claude Code harness validation and add local server health
//!   and APC diagnostics;
//! - a status line under Claude Code's prompt ([`STATUS_LINE_COMMAND`]) that names the engine,
//!   the model and the server's figures, so an agent on a local model looks like one.

pub mod bar;
pub mod ide;
pub mod live;
pub mod local;
pub mod models;
pub mod speech;
pub mod typist;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;
use tx_core::engine::{DefinitionsRequest, EngineCheck, EngineTools, Finding, ToolsRequest};
use tx_core::{
    Agent, EngineError, EngineKind, Input, LaunchPlan, LaunchRequest, LlmEngine, LlmEngineChange,
    LlmEngineHook, LlmEngineState, engine_data,
};
use tx_engine_claude::{ClaudeAdapter, EFFORT_KEY, MODEL_KEY, NO_CHROME_FLAG};

pub const KIND: EngineKind = EngineKind::NEYWA;
/// The `ext` key this engine owns.
pub const EXT_KEY: &str = "neywa";
/// The key of the engine data, and the launch option, naming the model server.
pub const BASE_URL_KEY: &str = "base_url";
/// Launch option to disable Claude Code's adaptive thinking (`--option thinking=false`).
pub const THINKING_KEY: &str = "thinking";
/// Where Nativ serves unless told otherwise.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8080";
/// The key Nativ writes into the tool configurations it generates; the server asks for none.
pub const DEFAULT_API_KEY: &str = "nativ";
/// Default output token cap sent via `CLAUDE_CODE_MAX_OUTPUT_TOKENS` so Claude Code does not
/// request 32K–128K output tokens on every turn against a bounded `MAX_KV_SIZE`.
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 16_384;
/// Minimum context window required for a Claude Code coding session (base prompt + tools + code).
pub const MIN_CODING_CONTEXT_TOKENS: u64 = 32_768;
/// Recommended resident APC checkpoint count for hybrid local models (Qwen 3.5/3.6/3.8/4).
pub const RECOMMENDED_APC_CHECKPOINTS: u64 = 8;
/// Recommended resident APC RAM budget in GiB before advising a tuning bump.
pub const RECOMMENDED_APC_MEMORY_GB: f64 = 16.0;

/// The plugin's id: where its settings are, and what its keys are named after.
pub const PLUGIN_ID: &str = "engine-neywa";
/// How ffmpeg reads audio input here: `avfoundation` on macOS, PulseAudio (which PipeWire
/// serves too) elsewhere.
pub const AUDIO_INPUT: &str = if cfg!(target_os = "macos") {
    "avfoundation"
} else {
    "pulse"
};
/// The system's default audio input, in [`AUDIO_INPUT`]'s words.
pub const DEFAULT_MICROPHONE: &str = if cfg!(target_os = "macos") {
    ":default"
} else {
    "default"
};
/// What `transcribe` and `talk` ask unless told otherwise: Cohere Transcribe 2 Nano, open weights
/// that the server fetches (0.6 GB) and loads when it is first asked.
pub const DEFAULT_SPEECH_MODEL: &str = "mlx-community/cohere-transcribe-2.0-nano-8bit";
pub const CURL_BIN: &str = "curl";
/// Seconds the server has to answer metadata requests (`/v1/models`, `/health`, `/v1/settings`).
pub const SERVER_TIMEOUT_SECONDS: &str = "5";
/// Seconds the server has to answer interactive `models` queries from the new-agent form.
pub const MODELS_RPC_TIMEOUT_SECONDS: &str = "2";
/// Seconds the server has to cold-load a model via `POST /v1/models/load`.
pub const LOAD_TIMEOUT_SECONDS: &str = "180";
/// Where Nativ is installed.
const NATIV_APP: &str = "/Applications/Nativ.app";
/// Seconds `auto_start` waits for Nativ to come up after `open -g -a Nativ`.
pub const AUTO_START_TIMEOUT_SECONDS: u64 = 15;

pub const BASE_URL_VARIABLE: &str = "ANTHROPIC_BASE_URL";
pub const AUTH_TOKEN_VARIABLE: &str = "ANTHROPIC_AUTH_TOKEN";
/// Set empty: an API key of the operator's own would otherwise be sent to the server.
pub const API_KEY_VARIABLE: &str = "ANTHROPIC_API_KEY";
/// Stops Claude Code from prepending a per-turn rolling attribution header that busts APC.
pub const ATTRIBUTION_HEADER_VARIABLE: &str = "CLAUDE_CODE_ATTRIBUTION_HEADER";
/// Disables telemetry, update checks, and background non-essential requests.
pub const DISABLE_NONESSENTIAL_TRAFFIC_VARIABLE: &str = "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC";
pub const DISABLE_AUTOUPDATER_VARIABLE: &str = "DISABLE_AUTOUPDATER";
/// Stops Claude Code from firing background "You are naming a coding session" side requests
/// against the local GPU (`tx` already names every session).
pub const DISABLE_TERMINAL_TITLE_VARIABLE: &str = "CLAUDE_CODE_DISABLE_TERMINAL_TITLE";
pub const MAX_OUTPUT_TOKENS_VARIABLE: &str = "CLAUDE_CODE_MAX_OUTPUT_TOKENS";
pub const AUTOCOMPACT_PCT_VARIABLE: &str = "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE";
pub const MAX_THINKING_TOKENS_VARIABLE: &str = "MAX_THINKING_TOKENS";
pub const DISABLE_THINKING_VARIABLE: &str = "CLAUDE_CODE_DISABLE_THINKING";
/// Moves per-worktree dynamic sections (cwd, git status) out of the system prompt so concurrent
/// `tx` agents share one prefix cache.
pub const EXCLUDE_DYNAMIC_PROMPT_FLAG: &str = "--exclude-dynamic-system-prompt-sections";

/// Every variable Claude Code reads a model id from: the session's own, and the ones behind its
/// `opus`, `sonnet` and `haiku` names (background requests, subagents).
pub const MODEL_VARIABLES: [&str; 5] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
];

const CLAUDE_CLOUD_ALIASES: [&str; 4] = ["fable", "opus", "sonnet", "haiku"];

/// This plugin's settings in `config.yaml` (`plugins.engine-neywa.settings`); an unknown key is
/// refused.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Settings {
    /// The model server of an agent created without `--option base_url=URL`.
    pub base_url: String,
    /// Sent to the server as the bearer token.
    pub api_key: String,
    /// Local model used when `--model` is omitted or inherits a Claude cloud default.
    pub default_model: Option<String>,
    /// Short aliases mapped to server model ids (e.g. `qwen4 -> lmstudio-community/Qwen4-35B-A3B-MLX-6bit`).
    pub models: BTreeMap<String, String>,
    /// Optional per-model (or per-alias) server URLs for multi-port local setups.
    pub endpoints: BTreeMap<String, String>,
    /// Output token budget passed via `CLAUDE_CODE_MAX_OUTPUT_TOKENS`.
    pub max_output_tokens: u32,
    /// Optional `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` (1–100) to trigger compaction earlier locally.
    pub autocompact_pct: Option<u8>,
    /// When true and `base_url` is localhost, attempt `open -g -a Nativ` if the server is down.
    pub auto_start: bool,
    /// When true, preload the target model via `POST /v1/models/load` during `prepare`.
    pub preload: bool,
    /// The speech model `transcribe` and `talk` ask; none: the one the server holds.
    pub speech_model: Option<String>,
    /// The language spoken, as the server takes it (`en`, `pl`); none: the model's own default.
    pub speech_language: Option<String>,
    /// A speech model that transcribes while it is fed (a streaming one), for `talk`. None:
    /// `talk` asks `speech_model` again and again for what was said so far.
    pub live_speech_model: Option<String>,
    /// The audio input `talk` records, as ffmpeg's [`AUDIO_INPUT`] names it; none: the system's
    /// default ([`DEFAULT_MICROPHONE`]). On macOS `:<index>` from `ffmpeg -f avfoundation
    /// -list_devices true -i ""`; elsewhere a source's name from `pactl list short sources`.
    pub microphone: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_owned(),
            api_key: DEFAULT_API_KEY.to_owned(),
            default_model: None,
            models: BTreeMap::new(),
            endpoints: BTreeMap::new(),
            max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS,
            autocompact_pct: None,
            auto_start: false,
            preload: true,
            speech_model: Some(DEFAULT_SPEECH_MODEL.to_owned()),
            speech_language: None,
            live_speech_model: None,
            microphone: None,
        }
    }
}

impl Settings {
    /// The audio input `talk` records: the one named, else the system's default.
    pub fn microphone(&self) -> &str {
        self.microphone.as_deref().unwrap_or(DEFAULT_MICROPHONE)
    }
}

/// Snapshot of `GET <base_url>/health`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServerHealth {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub loaded_model: Option<String>,
    #[serde(default)]
    pub model_ready: Option<bool>,
    #[serde(default)]
    pub preload_in_progress: Option<bool>,
    #[serde(default)]
    pub effective_context_limit: Option<u64>,
    #[serde(default)]
    pub loaded_tool_parser: Option<String>,
    #[serde(default)]
    pub apc_enabled: Option<bool>,
    #[serde(default)]
    pub loaded_models: BTreeMap<String, LoadedModelSlot>,
    #[serde(default)]
    pub model_load_progress: Option<LoadProgress>,
}

/// How far the server's last load of a model is: a `stage` other than `ready`, `failed` or
/// `cancelled` is a load under way.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct LoadProgress {
    #[serde(default)]
    pub stage: Option<String>,
    #[serde(default)]
    pub stage_percent: Option<f64>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct LoadedModelSlot {
    pub model: String,
    #[serde(default)]
    pub model_kind: Option<String>,
}

/// Subset of `GET <base_url>/v1/settings` (`current`) checked for APC health.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServerSettings {
    #[serde(default)]
    pub apc_enabled: Option<bool>,
    #[serde(default)]
    pub apc_checkpoint_entries: Option<u64>,
    #[serde(default)]
    pub apc_memory_max_gb: Option<f64>,
}

/// Claude Code against a Neywa model server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeywaAdapter {
    pub claude: ClaudeAdapter,
    pub settings: Settings,
}

/// The `statusLine` of every launch's `--settings`: Claude Code draws what the command prints
/// under its prompt, so the pane itself says that the agent is on a local model, which one, and
/// how its server is doing, in any terminal that shows the pane. The command is a shell's, in
/// the session's environment, which names tx and the agent; with the `tune` plugin off it
/// prints nothing and there is no line. Claude Code runs it again after each message, and every
/// [`STATUS_LINE_SECONDS`], which is what shows a model loading or a server gone.
pub const STATUS_LINE_COMMAND: &str =
    r#""${TX_BIN:-tx}" tune stats --line "$TX_SESSION_ID" 2>/dev/null"#;
pub const STATUS_LINE_SECONDS: u64 = 5;

impl NeywaAdapter {
    pub fn new(mut claude: ClaudeAdapter, settings: Settings) -> Self {
        claude.claude_settings.insert(
            "statusLine".to_owned(),
            serde_json::json!({
                "type": "command",
                "command": STATUS_LINE_COMMAND,
                "refreshInterval": STATUS_LINE_SECONDS,
            }),
        );
        Self { claude, settings }
    }

    /// `session` as the Claude engine reads it: this engine's data under the Claude engine's
    /// key. The Claude engine keeps the keys it does not know, so `base_url` comes back in
    /// every data object it returns.
    fn as_claude(&self, session: &Agent) -> Agent {
        let mut session = session.clone();
        session.ext.insert(
            self.claude.ext_key().to_owned(),
            engine_data(self, &session).clone(),
        );
        session
    }

    /// `plan` with the flags and environment that keep the session on the local server and
    /// preserve prefix caching across turns and worktrees.
    fn local(&self, session: &Agent, mut plan: LaunchPlan) -> LaunchPlan {
        let data = engine_data(self, session);
        if !plan
            .args
            .iter()
            .any(|argument| argument == EXCLUDE_DYNAMIC_PROMPT_FLAG)
        {
            if let Some(position) = plan
                .args
                .iter()
                .position(|argument| argument == NO_CHROME_FLAG)
            {
                plan.args
                    .insert(position + 1, EXCLUDE_DYNAMIC_PROMPT_FLAG.to_owned());
            } else {
                plan.args.push(EXCLUDE_DYNAMIC_PROMPT_FLAG.to_owned());
            }
        }
        let session_sets = |variable: &str| session.env.iter().any(|(key, _)| key == variable);
        let mut plan = plan
            .env(BASE_URL_VARIABLE, recorded(data, BASE_URL_KEY))
            .env(AUTH_TOKEN_VARIABLE, &self.settings.api_key)
            .env(API_KEY_VARIABLE, "")
            .env(ATTRIBUTION_HEADER_VARIABLE, "0")
            .env(DISABLE_NONESSENTIAL_TRAFFIC_VARIABLE, "1")
            .env(DISABLE_AUTOUPDATER_VARIABLE, "1")
            .env(DISABLE_TERMINAL_TITLE_VARIABLE, "1");
        if !session_sets(MAX_OUTPUT_TOKENS_VARIABLE) {
            plan = plan.env(
                MAX_OUTPUT_TOKENS_VARIABLE,
                self.settings.max_output_tokens.to_string(),
            );
        }
        if let Some(percent) = self.settings.autocompact_pct
            && !session_sets(AUTOCOMPACT_PCT_VARIABLE)
        {
            plan = plan.env(AUTOCOMPACT_PCT_VARIABLE, percent.to_string());
        }
        let thinking_disabled = data.get(THINKING_KEY) == Some(&Value::Bool(false))
            || data.get(EFFORT_KEY).and_then(Value::as_str) == Some("low");
        if thinking_disabled {
            if !session_sets(MAX_THINKING_TOKENS_VARIABLE) {
                plan = plan.env(MAX_THINKING_TOKENS_VARIABLE, "0");
            }
            if !session_sets(DISABLE_THINKING_VARIABLE) {
                plan = plan.env(DISABLE_THINKING_VARIABLE, "1");
            }
        }
        MODEL_VARIABLES.into_iter().fold(plan, |plan, variable| {
            plan.env(variable, recorded(data, MODEL_KEY))
        })
    }

    fn resolve_model(&self, requested: Option<&str>) -> Option<(String, Option<String>)> {
        let chosen = match requested {
            None => self.settings.default_model.as_deref()?,
            Some(name) if is_claude_cloud_model(name) => {
                if let Some(default_model) = self.settings.default_model.as_deref() {
                    default_model
                } else {
                    name
                }
            }
            Some(name) => name,
        };
        match self.settings.models.get(chosen) {
            Some(resolved) => Some((resolved.clone(), Some(chosen.to_owned()))),
            None => Some((chosen.to_owned(), None)),
        }
    }

    fn resolve_endpoint(&self, resolved_model: &str, alias: Option<&str>) -> &str {
        alias
            .and_then(|key| self.settings.endpoints.get(key))
            .or_else(|| self.settings.endpoints.get(resolved_model))
            .map(String::as_str)
            .unwrap_or(&self.settings.base_url)
    }

    fn ordered_models_at(&self, base_url: &str) -> Vec<String> {
        let Ok(served) =
            served_models_within(base_url, &self.settings.api_key, MODELS_RPC_TIMEOUT_SECONDS)
        else {
            return Vec::new();
        };
        let health =
            server_health_within(base_url, &self.settings.api_key, MODELS_RPC_TIMEOUT_SECONDS).ok();
        let candidates: Vec<String> = served
            .into_iter()
            .filter(|model| {
                health
                    .as_ref()
                    .and_then(|status| non_text_model_kind(status, model))
                    .is_none()
            })
            .collect();

        let mut ordered = Vec::with_capacity(candidates.len());
        let mut push_if_served = |candidate: &str| {
            if candidates.iter().any(|model| model == candidate)
                && !ordered.iter().any(|model| model == candidate)
            {
                ordered.push(candidate.to_owned());
            }
        };
        if let Some((default_model, _)) = self.resolve_model(None) {
            push_if_served(&default_model);
        }
        if let Some(loaded) = health
            .as_ref()
            .and_then(|status| status.loaded_model.as_deref())
        {
            push_if_served(loaded);
        }
        for model in candidates {
            if !ordered.iter().any(|existing| existing == &model) {
                ordered.push(model);
            }
        }
        ordered
    }
}

fn is_claude_cloud_model(model: &str) -> bool {
    model.starts_with("claude-") || CLAUDE_CLOUD_ALIASES.contains(&model)
}

fn is_localhost_url(base_url: &str) -> bool {
    let without_scheme = base_url
        .strip_prefix("http://")
        .or_else(|| base_url.strip_prefix("https://"))
        .unwrap_or(base_url);
    let host = without_scheme.split(['/', ':']).next().unwrap_or_default();
    matches!(host, "127.0.0.1" | "localhost")
}

/// A string `configure` always records.
fn recorded<'a>(data: &'a Value, key: &str) -> &'a str {
    data[key].as_str().expect("configure records it")
}

fn curl_json(
    method: &str,
    url: &str,
    api_key: &str,
    timeout_seconds: &str,
    body: Option<&Value>,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new(CURL_BIN);
    command
        .args(["--silent", "--show-error", "--fail-with-body", "--max-time"])
        .arg(timeout_seconds)
        .args(["--request", method, "--header", "@-"]);
    if let Some(payload) = body {
        command
            .args(["--header", "Content-Type: application/json", "--data-raw"])
            .arg(payload.to_string());
    }
    command.arg(url);
    curl(command, api_key)
}

/// Runs a `curl` that reads its headers from stdin (`--header @-`), where the key goes: what
/// the server answered, else what it or curl complained of.
fn curl(mut command: Command, api_key: &str) -> Result<Vec<u8>, String> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| format!("{CURL_BIN}: {error}"))?;
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(format!("Authorization: Bearer {api_key}\n").as_bytes())
        .map_err(|error| format!("{CURL_BIN}: {error}"))?;
    let output = child
        .wait_with_output()
        .map_err(|error| format!("{CURL_BIN}: {error}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let message = if !detail.is_empty() { detail } else { stderr };
        return Err(message);
    }
    Ok(output.stdout)
}

/// The ids of the models the server at `base_url` lists (`GET /v1/models`), asked through
/// `curl`; the key goes in on stdin, not on the command line.
pub fn served_models(base_url: &str, api_key: &str) -> Result<Vec<String>, EngineError> {
    served_models_within(base_url, api_key, SERVER_TIMEOUT_SECONDS)
}

fn served_models_within(
    base_url: &str,
    api_key: &str,
    timeout_seconds: &str,
) -> Result<Vec<String>, EngineError> {
    #[derive(Deserialize)]
    struct Models {
        data: Vec<Model>,
    }
    #[derive(Deserialize)]
    struct Model {
        id: String,
    }

    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let refused = |reason: String| EngineError::Refused(format!("neywa: {reason}"));
    let bytes = curl_json("GET", &url, api_key, timeout_seconds, None).map_err(|detail| {
        refused(format!(
            "no model server at {base_url} ({detail}): start Nativ or `mlx_vlm server`, or name \
             the server with plugins.engine-neywa.settings.base_url or --option base_url=URL"
        ))
    })?;
    let models: Models = serde_json::from_slice(&bytes)
        .map_err(|error| refused(format!("{url} is not a model list: {error}")))?;
    Ok(models.data.into_iter().map(|model| model.id).collect())
}

/// Queries `GET <base_url>/health`.
pub fn server_health(base_url: &str, api_key: &str) -> Result<ServerHealth, EngineError> {
    server_health_within(base_url, api_key, SERVER_TIMEOUT_SECONDS)
}

fn server_health_within(
    base_url: &str,
    api_key: &str,
    timeout_seconds: &str,
) -> Result<ServerHealth, EngineError> {
    let url = format!("{}/health", base_url.trim_end_matches('/'));
    let refused = |reason: String| EngineError::Refused(format!("neywa: {reason}"));
    let bytes = curl_json("GET", &url, api_key, timeout_seconds, None)
        .map_err(|detail| refused(format!("health check failed at {base_url}: {detail}")))?;
    serde_json::from_slice(&bytes)
        .map_err(|error| refused(format!("{url} is not valid health JSON: {error}")))
}

/// Queries `GET <base_url>/v1/settings` and returns its `current` object.
pub fn server_settings(base_url: &str, api_key: &str) -> Result<ServerSettings, EngineError> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default)]
        current: ServerSettings,
    }

    let url = format!("{}/v1/settings", base_url.trim_end_matches('/'));
    let refused = |reason: String| EngineError::Refused(format!("neywa: {reason}"));
    let bytes = curl_json("GET", &url, api_key, SERVER_TIMEOUT_SECONDS, None)
        .map_err(|detail| refused(format!("settings check failed at {base_url}: {detail}")))?;
    let envelope: Envelope = serde_json::from_slice(&bytes)
        .map_err(|error| refused(format!("{url} is not valid settings JSON: {error}")))?;
    Ok(envelope.current)
}

/// Preloads or hot-swaps the active text model via `POST <base_url>/v1/models/load`.
pub fn load_model(base_url: &str, api_key: &str, model: &str) -> Result<(), EngineError> {
    let url = format!("{}/v1/models/load", base_url.trim_end_matches('/'));
    let body = serde_json::json!({ "model": model });
    curl_json("POST", &url, api_key, LOAD_TIMEOUT_SECONDS, Some(&body)).map_err(|detail| {
        EngineError::Refused(format!(
            "neywa: failed to load model {model:?} on {base_url}: {detail}"
        ))
    })?;
    Ok(())
}

fn try_auto_start_nativ(base_url: &str, api_key: &str) -> bool {
    if !is_localhost_url(base_url) || !Path::new(NATIV_APP).exists() {
        return false;
    }
    let launched = Command::new("open")
        .args(["-g", "-a", "Nativ"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !launched {
        return false;
    }
    let deadline = Instant::now() + Duration::from_secs(AUTO_START_TIMEOUT_SECONDS);
    while Instant::now() < deadline {
        if server_health(base_url, api_key).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(500));
    }
    false
}

fn non_text_model_kind<'a>(health: &'a ServerHealth, model: &str) -> Option<&'a str> {
    health.loaded_models.iter().find_map(|(slot, entry)| {
        let kind = entry.model_kind.as_deref().unwrap_or(slot.as_str());
        (entry.model == model && kind != "text_generation").then_some(kind)
    })
}

impl LlmEngine for NeywaAdapter {
    fn kind(&self) -> EngineKind {
        KIND
    }

    fn ext_key(&self) -> &'static str {
        EXT_KEY
    }

    fn reports_when_ready(&self) -> bool {
        true
    }

    /// The Claude engine's options plus `base_url` and `thinking`. Resolves `default_model`,
    /// `models` aliases, and per-model `endpoints` from plugin settings.
    fn configure(&self, session: &Agent, options: &Value) -> Result<Value, EngineError> {
        let refused = |reason: String| EngineError::Refused(format!("neywa options: {reason}"));
        let mut options = options.clone();
        let base_url = match options
            .as_object_mut()
            .and_then(|options| options.remove(BASE_URL_KEY))
        {
            None => None,
            Some(Value::String(base_url)) if !base_url.is_empty() => Some(base_url),
            Some(other) => {
                return Err(refused(format!(
                    "base_url must be a non-empty string, got {other}"
                )));
            }
        };
        let thinking = match options
            .as_object_mut()
            .and_then(|options| options.remove(THINKING_KEY))
        {
            None => None,
            Some(Value::Bool(enabled)) => Some(enabled),
            Some(other) => {
                return Err(refused(format!("thinking must be a boolean, got {other}")));
            }
        };

        let mut data = self
            .claude
            .configure(&self.as_claude(session), &options)
            .map_err(|error| EngineError::Refused(format!("neywa: {error}")))?;

        let requested_model = data
            .get(MODEL_KEY)
            .and_then(Value::as_str)
            .map(str::to_owned);
        let target_url = base_url
            .as_deref()
            .or_else(|| data.get(BASE_URL_KEY).and_then(Value::as_str))
            .unwrap_or(&self.settings.base_url)
            .to_owned();
        let (resolved_model, alias) = match self.resolve_model(requested_model.as_deref()).or_else(
            || {
                self.ordered_models_at(&target_url)
                    .into_iter()
                    .next()
                    .map(|model| (model, None))
            },
        ) {
            Some(pair) => pair,
            None => {
                return Err(refused(format!(
                    "a model is required (--model ID, or plugins.engine-neywa.settings.default_model): \
                     one the server lists, see `curl {}/v1/models`",
                    target_url.trim_end_matches('/')
                )));
            }
        };
        data[MODEL_KEY] = resolved_model.clone().into();

        if let Some(base_url) = base_url {
            data[BASE_URL_KEY] = base_url.into();
        } else if data.get(BASE_URL_KEY).is_none() {
            data[BASE_URL_KEY] = self
                .resolve_endpoint(&resolved_model, alias.as_deref())
                .to_owned()
                .into();
        }
        if let Some(enabled) = thinking {
            data[THINKING_KEY] = enabled.into();
        }
        Ok(data)
    }

    /// Claude's own preparation, then the server: reachable (with optional auto-start), lists the
    /// model, rejects non-text models, optionally preloads it, and checks tool-parser + context
    /// readiness.
    fn prepare(&self, session: &Agent) -> Result<(), EngineError> {
        self.claude.prepare(&self.as_claude(session))?;
        let data = engine_data(self, session);
        let (base_url, model) = (recorded(data, BASE_URL_KEY), recorded(data, MODEL_KEY));

        let served = match served_models(base_url, &self.settings.api_key) {
            Ok(list) => list,
            Err(error) => {
                if self.settings.auto_start
                    && try_auto_start_nativ(base_url, &self.settings.api_key)
                {
                    served_models(base_url, &self.settings.api_key)?
                } else {
                    return Err(error);
                }
            }
        };
        if !served.iter().any(|id| id == model) {
            return Err(EngineError::Refused(format!(
                "neywa: the server at {base_url} does not list the model {model:?}; it lists: {}",
                served.join(", ")
            )));
        }

        if let Ok(mut health) = server_health(base_url, &self.settings.api_key) {
            if let Some(kind) = non_text_model_kind(&health, model) {
                return Err(EngineError::Refused(format!(
                    "neywa: {model:?} is a {kind} model, not a text generation model"
                )));
            }
            if self.settings.preload && health.loaded_model.as_deref() != Some(model) {
                load_model(base_url, &self.settings.api_key, model)?;
                if let Ok(updated) = server_health(base_url, &self.settings.api_key) {
                    health = updated;
                }
            }
            if health.loaded_model.as_deref() == Some(model) {
                if health.loaded_tool_parser.is_none() {
                    return Err(EngineError::Refused(format!(
                        "neywa: model {model:?} on {base_url} has no tool parser \
                         (loaded_tool_parser is null); Claude Code requires tool calling"
                    )));
                }
                if let Some(limit) = health.effective_context_limit
                    && limit < MIN_CODING_CONTEXT_TOKENS
                {
                    return Err(EngineError::Refused(format!(
                        "neywa: model {model:?} on {base_url} has effective_context_limit={limit}, \
                         below the {MIN_CODING_CONTEXT_TOKENS} minimum for Claude Code"
                    )));
                }
            }
        }
        Ok(())
    }

    fn start(&self, request: &LaunchRequest<'_>, prompt: &str) -> Result<LaunchPlan, EngineError> {
        let session = self.as_claude(request.session);
        let plan = self.claude.start(
            &LaunchRequest::new(&session, request.profile).hook_command(request.hook_command),
            prompt,
        )?;
        Ok(self.local(request.session, plan))
    }

    fn resume(&self, request: &LaunchRequest<'_>) -> Result<LaunchPlan, EngineError> {
        let session = self.as_claude(request.session);
        let plan = self.claude.resume(
            &LaunchRequest::new(&session, request.profile).hook_command(request.hook_command),
        )?;
        Ok(self.local(request.session, plan))
    }

    fn fork(
        &self,
        request: &LaunchRequest<'_>,
        source: &Agent,
        prompt: &str,
    ) -> Result<LaunchPlan, EngineError> {
        let session = self.as_claude(request.session);
        let plan = self.claude.fork(
            &LaunchRequest::new(&session, request.profile).hook_command(request.hook_command),
            &self.as_claude(source),
            prompt,
        )?;
        Ok(self.local(request.session, plan))
    }

    fn interrupt(&self, session: &Agent) -> Option<(Input, Option<LlmEngineState>)> {
        self.claude.interrupt(session)
    }

    fn on_hook(&self, session: &Agent, hook: &LlmEngineHook) -> LlmEngineChange {
        self.claude.on_hook(&self.as_claude(session), hook)
    }

    fn archive(&self, session: &Agent, archive_directory: &Path) -> Result<(), EngineError> {
        self.claude
            .archive(&self.as_claude(session), archive_directory)
    }

    fn restore(&self, session: &Agent, archive_directory: &Path) -> Result<bool, EngineError> {
        self.claude
            .restore(&self.as_claude(session), archive_directory)
    }

    fn notes(&self) -> Vec<String> {
        [
            "neywa runs Claude Code against a local model server (Nativ, or `mlx_vlm server`): \
             address in plugins.engine-neywa.settings.base_url or --option base_url=URL",
            "neywa sets APC-safe env vars (CLAUDE_CODE_ATTRIBUTION_HEADER=0, \
             CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1, --exclude-dynamic-system-prompt-sections) \
             and bounds max_output_tokens",
            "neywa: pass --model ID or set plugins.engine-neywa.settings.default_model / models \
             aliases; one server holds one text model at a time",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// Queries the live server for text models (bounded to 2s), placing `default_model` or the
    /// currently loaded text model first and filtering out non-text models (e.g. `audio_stt`).
    /// The first entry matches what `configure` resolves when no `--model` option is passed.
    fn models(&self) -> Vec<String> {
        self.ordered_models_at(&self.settings.base_url)
    }

    fn efforts(&self) -> Vec<String> {
        self.claude.efforts()
    }

    /// Claude Code harness validation plus live local server health and APC diagnostics.
    fn check(&self, request: &DefinitionsRequest<'_>) -> Result<EngineCheck, EngineError> {
        let mut report = self.claude.check(request)?;
        report
            .always_present
            .retain(|entry| !entry.contains("userEmail"));
        report.always_present.push(
            "local prefix-cache hygiene (CLAUDE_CODE_ATTRIBUTION_HEADER=0, \
             CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1, --exclude-dynamic-system-prompt-sections)"
                .to_owned(),
        );

        let server_path = PathBuf::from(&self.settings.base_url);
        match server_health(&self.settings.base_url, &self.settings.api_key) {
            Err(error) => {
                report.problems.push(Finding {
                    path: server_path,
                    line: None,
                    message: error.to_string(),
                });
            }
            Ok(health) => {
                if let Some(model) = health.loaded_model.as_deref() {
                    if health.loaded_tool_parser.is_none() {
                        report.problems.push(Finding {
                            path: server_path.clone(),
                            line: None,
                            message: format!(
                                "loaded model {model:?} has no tool parser (loaded_tool_parser is null)"
                            ),
                        });
                    }
                    if let Some(limit) = health.effective_context_limit
                        && limit < MIN_CODING_CONTEXT_TOKENS
                    {
                        report.problems.push(Finding {
                            path: server_path.clone(),
                            line: None,
                            message: format!(
                                "loaded model {model:?} effective_context_limit={limit} is below {MIN_CODING_CONTEXT_TOKENS}"
                            ),
                        });
                    }
                    report.notes.push(Finding {
                        path: server_path.clone(),
                        line: None,
                        message: format!(
                            "loaded {model} (parser={}, ctx={})",
                            health.loaded_tool_parser.as_deref().unwrap_or("none"),
                            health
                                .effective_context_limit
                                .map(|limit| limit.to_string())
                                .unwrap_or_else(|| "unknown".to_owned())
                        ),
                    });
                }
                if health.apc_enabled == Some(false) {
                    report.notes.push(Finding {
                        path: server_path.clone(),
                        line: None,
                        message: "APC prefix caching is disabled on the server; enable it for fast multi-turn coding".to_owned(),
                    });
                }
                if let Ok(runtime_settings) =
                    server_settings(&self.settings.base_url, &self.settings.api_key)
                {
                    if let Some(entries) = runtime_settings.apc_checkpoint_entries
                        && entries < RECOMMENDED_APC_CHECKPOINTS
                    {
                        report.notes.push(Finding {
                            path: server_path.clone(),
                            line: None,
                            message: format!(
                                "apc_checkpoint_entries={entries} is low for hybrid models/multi-agent work; \
                                 recommend >= {RECOMMENDED_APC_CHECKPOINTS} via PATCH /v1/settings"
                            ),
                        });
                    }
                    if runtime_settings
                        .apc_memory_max_gb
                        .is_none_or(|gb| gb < RECOMMENDED_APC_MEMORY_GB)
                    {
                        report.notes.push(Finding {
                            path: server_path,
                            line: None,
                            message: format!(
                                "apc_memory_max_gb is unset (defaults to 8 GiB cap) or < {RECOMMENDED_APC_MEMORY_GB} GiB; \
                                 recommend 24+ GiB on 128 GB machines via PATCH /v1/settings"
                            ),
                        });
                    }
                }
            }
        }
        Ok(report)
    }

    /// Claude Code's tools, under this engine's name: a neywa agent switches the same ones.
    fn tools(&self, request: &ToolsRequest<'_>) -> Result<EngineTools, EngineError> {
        let mut tools = self.claude.tools(request)?;
        tools.heading = tools.heading.replacen("claude", "neywa", 1);
        Ok(tools)
    }
}

/// The plugin wrapper: registers [`NeywaAdapter`] under the plugin id `engine-neywa`, around a
/// Claude engine set up as `engine-claude` sets its own up.
#[derive(Clone, Copy, Debug, Default)]
pub struct NeywaPlugin;

impl tx_core::Plugin for NeywaPlugin {
    fn id(&self) -> &'static str {
        PLUGIN_ID
    }

    fn register(&self, registry: &mut tx_core::Registry) -> Result<(), tx_core::PluginError> {
        // `keys`, the plugin's key table, is the IDE's to read (`tx_core::keys`).
        let mut given = registry.settings().clone();
        if let Some(table) = given.as_object_mut() {
            table.remove(tx_core::keys::KEYS);
        }
        let settings: Settings = match given {
            Value::Null => Settings::default(),
            value => {
                serde_json::from_value(value).map_err(|error| tx_core::PluginError::Register {
                    plugin: PLUGIN_ID.to_owned(),
                    reason: format!("settings: {error}"),
                })?
            }
        };
        let adapter = NeywaAdapter::new(
            ClaudeAdapter::new(tx_engine_claude::claude_home_from_env())
                .trust_file(tx_engine_claude::claude_config_file_from_env()),
            settings,
        );
        registry.verb(models::Neywa::new(adapter.clone()));
        registry.engine(Box::new(adapter));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    use serde_json::json;
    use tx_core::Profile;

    use super::*;

    fn test_session() -> Agent {
        Agent::from_json(
            r#"{"version":2,"id":"a1","name":"worker","engine":"neywa","working_directory":"/tmp","roles":[],"state":"working","created_at":1.0,"last_modified_at":1.0,"tags":[]}"#,
        )
        .unwrap()
    }

    fn adapter_with(settings: Settings) -> NeywaAdapter {
        NeywaAdapter::new(ClaudeAdapter::new("/nowhere"), settings)
    }

    fn env_of<'a>(plan: &'a LaunchPlan, key: &str) -> Option<&'a str> {
        plan.env
            .iter()
            .rev()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn configure_resolves_default_model_aliases_and_endpoints() {
        let mut models = BTreeMap::new();
        models.insert(
            "qwen4".to_owned(),
            "lmstudio-community/Qwen4-35B-A3B-MLX-6bit".to_owned(),
        );
        let mut endpoints = BTreeMap::new();
        endpoints.insert("qwen4".to_owned(), "http://127.0.0.1:8096".to_owned());
        let settings = Settings {
            default_model: Some("qwen4".to_owned()),
            models,
            endpoints,
            ..Default::default()
        };
        let adapter = adapter_with(settings);
        let session = test_session();

        // Inherited Claude cloud default falls back to local default_model + alias + endpoint.
        let data = adapter
            .configure(&session, &json!({"model": "claude-opus-5-5"}))
            .unwrap();
        assert_eq!(data[MODEL_KEY], "lmstudio-community/Qwen4-35B-A3B-MLX-6bit");
        assert_eq!(data[BASE_URL_KEY], "http://127.0.0.1:8096");
    }

    #[test]
    fn launch_injects_apc_hygiene_and_low_effort_thinking_off() {
        let settings = Settings {
            base_url: "http://127.0.0.1:8095".to_owned(),
            autocompact_pct: Some(65),
            ..Default::default()
        };
        let adapter = adapter_with(settings);
        let mut session = test_session();
        let data = adapter
            .configure(
                &session,
                &json!({"model": "lmstudio-community/Qwen4-35B-A3B-MLX-6bit", "effort": "low"}),
            )
            .unwrap();
        session.ext.insert(EXT_KEY.to_owned(), data);

        let profile_path = std::env::temp_dir().join(format!(
            "tx-engine-neywa-test-profile-{}.md",
            std::process::id()
        ));
        let profile = Profile::write(tx_core::ResolvedProfile::default(), &profile_path).unwrap();
        let plan = adapter
            .start(&LaunchRequest::new(&session, &profile), "hello")
            .unwrap();
        let _ = std::fs::remove_file(&profile_path);

        assert!(
            plan.args
                .iter()
                .any(|argument| argument == EXCLUDE_DYNAMIC_PROMPT_FLAG)
        );
        assert_eq!(plan.args.last().map(String::as_str), Some("hello"));
        // The status line is among the settings of the launch, where Claude Code reads it with
        // every other source of settings off.
        let flag = plan
            .args
            .iter()
            .position(|argument| argument == "--settings")
            .unwrap();
        let launch_settings: Value = serde_json::from_str(&plan.args[flag + 1]).unwrap();
        assert_eq!(
            launch_settings["statusLine"],
            json!({
                "type": "command",
                "command": r#""${TX_BIN:-tx}" tune stats --line "$TX_SESSION_ID" 2>/dev/null"#,
                "refreshInterval": 5,
            })
        );
        assert_eq!(env_of(&plan, ATTRIBUTION_HEADER_VARIABLE), Some("0"));
        assert_eq!(
            env_of(&plan, DISABLE_NONESSENTIAL_TRAFFIC_VARIABLE),
            Some("1")
        );
        assert_eq!(env_of(&plan, DISABLE_AUTOUPDATER_VARIABLE), Some("1"));
        assert_eq!(env_of(&plan, DISABLE_TERMINAL_TITLE_VARIABLE), Some("1"));
        assert_eq!(env_of(&plan, MAX_OUTPUT_TOKENS_VARIABLE), Some("16384"));
        assert_eq!(env_of(&plan, AUTOCOMPACT_PCT_VARIABLE), Some("65"));
        assert_eq!(env_of(&plan, MAX_THINKING_TOKENS_VARIABLE), Some("0"));
        assert_eq!(env_of(&plan, DISABLE_THINKING_VARIABLE), Some("1"));
    }

    fn spawn_stub(
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded_paths = Arc::clone(&seen);
        thread::spawn(move || {
            for (expected_prefix, status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 4096];
                let count = stream.read(&mut buffer).unwrap_or(0);
                let first_line = String::from_utf8_lossy(&buffer[..count])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                recorded_paths.lock().unwrap().push(first_line.clone());
                assert!(
                    first_line.starts_with(expected_prefix),
                    "expected {expected_prefix}, got {first_line}"
                );
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (format!("http://{address}"), seen)
    }

    #[test]
    fn prepare_preloads_model_and_verifies_tool_parser() {
        let (base_url, seen) = spawn_stub(vec![
            (
                "GET /v1/models",
                "200 OK",
                r#"{"data":[{"id":"qwen4-6bit"}]}"#,
            ),
            (
                "GET /health",
                "200 OK",
                r#"{"status":"healthy","loaded_model":"other","loaded_tool_parser":"qwen3_coder","effective_context_limit":262144}"#,
            ),
            ("POST /v1/models/load", "200 OK", r#"{"status":"loaded"}"#),
            (
                "GET /health",
                "200 OK",
                r#"{"status":"healthy","loaded_model":"qwen4-6bit","loaded_tool_parser":"qwen3_coder","effective_context_limit":1048576}"#,
            ),
        ]);

        let adapter = adapter_with(Settings {
            base_url: base_url.clone(),
            ..Settings::default()
        });
        let mut session = test_session();
        let data = adapter
            .configure(&session, &json!({"model": "qwen4-6bit"}))
            .unwrap();
        session.ext.insert(EXT_KEY.to_owned(), data);

        adapter.prepare(&session).unwrap();
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    #[test]
    fn prepare_refuses_model_without_tool_parser() {
        let (base_url, _) = spawn_stub(vec![
            (
                "GET /v1/models",
                "200 OK",
                r#"{"data":[{"id":"raw-base-model"}]}"#,
            ),
            (
                "GET /health",
                "200 OK",
                r#"{"status":"healthy","loaded_model":"raw-base-model","loaded_tool_parser":null,"effective_context_limit":262144}"#,
            ),
        ]);

        let adapter = adapter_with(Settings {
            base_url,
            ..Settings::default()
        });
        let mut session = test_session();
        let data = adapter
            .configure(&session, &json!({"model": "raw-base-model"}))
            .unwrap();
        session.ext.insert(EXT_KEY.to_owned(), data);

        let error = adapter.prepare(&session).unwrap_err().to_string();
        assert!(error.contains("loaded_tool_parser is null"), "{error}");
    }

    #[test]
    fn prepare_refuses_audio_stt_model() {
        let (base_url, _) = spawn_stub(vec![
            (
                "GET /v1/models",
                "200 OK",
                r#"{"data":[{"id":"granite-speech"}]}"#,
            ),
            (
                "GET /health",
                "200 OK",
                r#"{"status":"healthy","loaded_models":{"stt":{"model":"granite-speech","model_kind":"audio_stt"}}}"#,
            ),
        ]);

        let adapter = adapter_with(Settings {
            base_url,
            ..Settings::default()
        });
        let mut session = test_session();
        let data = adapter
            .configure(&session, &json!({"model": "granite-speech"}))
            .unwrap();
        session.ext.insert(EXT_KEY.to_owned(), data);

        let error = adapter.prepare(&session).unwrap_err().to_string();
        assert!(error.contains("audio_stt"), "{error}");
    }

    #[test]
    fn models_lists_loaded_text_model_first_and_filters_non_text() {
        let (base_url, _) = spawn_stub(vec![
            (
                "GET /v1/models",
                "200 OK",
                r#"{"data":[{"id":"granite-speech"},{"id":"other-llm"},{"id":"qwen4-6bit"}]}"#,
            ),
            (
                "GET /health",
                "200 OK",
                r#"{"status":"healthy","loaded_model":"qwen4-6bit","loaded_models":{"stt":{"model":"granite-speech","model_kind":"audio_stt"}}}"#,
            ),
        ]);

        let adapter = adapter_with(Settings {
            base_url,
            ..Settings::default()
        });
        assert_eq!(adapter.models(), vec!["qwen4-6bit", "other-llm"]);
    }

    #[test]
    fn configure_without_model_matches_models_first_entry() {
        let (base_url, _) = spawn_stub(vec![
            (
                "GET /v1/models",
                "200 OK",
                r#"{"data":[{"id":"other-llm"},{"id":"qwen4-6bit"}]}"#,
            ),
            (
                "GET /health",
                "200 OK",
                r#"{"status":"healthy","loaded_model":"qwen4-6bit"}"#,
            ),
            (
                "GET /v1/models",
                "200 OK",
                r#"{"data":[{"id":"other-llm"},{"id":"qwen4-6bit"}]}"#,
            ),
            (
                "GET /health",
                "200 OK",
                r#"{"status":"healthy","loaded_model":"qwen4-6bit"}"#,
            ),
        ]);

        let adapter = adapter_with(Settings {
            base_url,
            ..Settings::default()
        });
        let offered = adapter.models();
        let data = adapter.configure(&test_session(), &json!({})).unwrap();
        assert_eq!(data[MODEL_KEY], offered[0]);
    }
}
