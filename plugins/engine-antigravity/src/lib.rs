//! The Antigravity engine for tx-core: `agy [--conversation ID] [--model M] [--effort E]
//! [--agent tx] --dangerously-skip-permissions --settings '{"trustedWorkspaces":["<cwd>"]}'
//! [-i prompt]` (agy 1.5.16), with the per-launch files written into the worktree:
//!
//! - [`AGENT_FILE`]: a custom agent carrying the profile text as its system prompt, the full
//!   default tool set (an agent without `tools` loses the shell and the editing tools) and the
//!   definition's MCP servers. Its body replaces Antigravity's persona line; the default prompt
//!   sections stay. `inheritMcp: true` is the only setting under which agy exposes an agent's own
//!   servers, and it brings the operator's global ones along. Written only when there is a
//!   profile text or a server: otherwise the default agent runs.
//! - [`PLUGIN_HOOKS`]: tx's hooks in a workspace plugin, so a repository's own
//!   `.agents/hooks.json` is left alone. Each is `(<hook command> <event>) || true`: agy refuses
//!   a tool whose `PreToolUse` hook fails, and a tx hook must never block the agent.
//! - a copy of each granted skill under [`PLUGIN_SKILLS_DIR`], so agy lists it as `tx:<name>`.
//!   agy skips a skill that is a link to a directory outside the workspace, and a copy inside
//!   tx's own plugin cannot collide with a repository's `.agents/skills`.
//!
//! Trust comes per launch through `--settings` and is never written to agy's settings.
//!
//! Engine data, under `ext.antigravity` of the record, is this adapter's alone to read:
//!
//! ```json
//! {"conversation_id": "c64c…", "transcript_path": "/Users/w/.gemini/antigravity-cli/brain/c64c…/.system_generated/logs/transcript_full.jsonl",
//!  "model": "gemini-4-neon", "effort": "high"}
//! ```
//!
//! agy picks the conversation id itself: every hook payload carries `conversationId`,
//! `rootConversationId`, and `transcriptPath`, so the record learns the root conversation from the
//! first hook and tracks subagents (`rootConversationId == recorded && conversationId != recorded`)
//! plus running `run_command` shells for the `Waiting` state. Unrelated conversations are ignored;
//! a switch inside the TUI (`/new`, `/resume`, `/fork`) is not followed either. agy fires nothing
//! until the first prompt (`SessionStart` comes with it, a resume fires none), so a resume is
//! wrapped in a shell that fires a synthetic [`READY_EVENT`] a second after launch, while agy still
//! runs; it takes the agent out of `Starting` and changes nothing later.
//!
//! A fork copies the source's conversation database under the new session's id using the bundled
//! SQLite online backup API, writes the new ids into `trajectory_meta`, and rewrites the source
//! workspace URI and conversation id inside `trajectory_metadata_blob` so agy binds its workspace
//! and command working directory to the fork's new worktree while keeping the custom agent profile.
//! The copy runs synchronously in `fork`, before agy starts; any failure removes the partial
//! database and refuses the fork loudly instead of leaving an empty agent behind.
//!
//! `archive` keeps the transcript (`<archive>/<id>.jsonl`, by offset) and, once the agent has
//! ended, the conversation database (`<archive>/<id>.db`) as one consistent SQLite backup, its
//! write-ahead log folded in, even while agy is still shutting down. `restore` puts back what is
//! missing before a resume.

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, params};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tx_core::engine::{
    ACTIVE_SHELLS_KEY, AgentSummary, DefinitionsRequest, EngineCheck, Finding,
};
use tx_core::harness::{McpServer, bearer_variable, variable_name};
use tx_core::{
    Agent, ENGINE_ARGS_OPTION, EngineError, EngineKind, IdleReason, Input, Key, LaunchPlan,
    LaunchRequest, LlmEngine, LlmEngineChange, LlmEngineHook, LlmEngineState, WaitingOn,
    WorkspaceAction, engine_data, hook_shell_command, mirror_file, mirror_file_exact,
};

pub const AGY_BIN: &str = "agy";
/// The kind this engine provides.
pub const KIND: EngineKind = EngineKind::ANTIGRAVITY;
/// The `ext` key this engine owns.
pub const EXT_KEY: &str = "antigravity";
pub const CONVERSATION_ID_KEY: &str = "conversation_id";
pub const TRANSCRIPT_PATH_KEY: &str = "transcript_path";
pub const MODEL_KEY: &str = "model";
pub const EFFORT_KEY: &str = "effort";
pub const COMMAND_KEY: &str = "command";
/// Subagent conversation ids currently running under this session's root conversation.
pub const ACTIVE_SUBAGENTS_KEY: &str = "active_subagents";

pub const CONVERSATION_FLAG: &str = "--conversation";
pub const MODEL_FLAG: &str = "--model";
/// The models the new-agent form offers, the one `agy` runs without `--model` first (agy 1.5.16):
/// base ids, whose tier the effort picks. The manifest says the same.
pub const MODELS: [&str; 5] = [
    "gemini-4-neon",
    "gemini-4-carbon",
    "gemini-4-argon",
    "gemini-4-hydrogen",
    "gemini-3.8-flash",
];
pub const EFFORT_FLAG: &str = "--effort";
pub const AGENT_FLAG: &str = "--agent";
pub const SETTINGS_FLAG: &str = "--settings";
pub const PROMPT_FLAG: &str = "-i";
/// Every launch runs every tool without asking.
pub const SKIP_PERMISSIONS_FLAG: &str = "--dangerously-skip-permissions";

pub const AGENT_NAME: &str = "tx";
pub const AGENT_FILE: &str = ".agents/agents/tx.md";
pub const PLUGIN_MANIFEST: &str = ".agents/plugins/tx/plugin.json";
pub const PLUGIN_HOOKS: &str = ".agents/plugins/tx/hooks.json";
pub const PLUGIN_NAME: &str = "tx";
pub const PLUGIN_SKILLS_DIR: &str = ".agents/plugins/tx/skills";
/// The plugin's manifest; a version keeps `agy plugin validate` quiet.
pub const PLUGIN_VERSION: &str = "1.0.0";
/// How long SQLite waits on agy's lock before giving up.
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);
/// Pages copied per online-backup step before briefly yielding to a live agy writer.
const BACKUP_PAGES_PER_STEP: i32 = 100;
const BACKUP_STEP_PAUSE: Duration = Duration::from_millis(25);

/// The tool set of agy's default agent (1.5.16), less `swarm`, which a built-in plugin adds
/// to the default agent only. A custom agent gets only the tools it lists,
/// and without `tools` a small read-only set; naming a tool agy lacks fails the session. The
/// MCP and resource tools come on their own.
pub const DEFAULT_TOOLS: [&str; 14] = [
    "read_file",
    "write_file",
    "edit_file",
    "run_command",
    "manage_task",
    "schedule",
    "search_web",
    "update_steps",
    "ask_question",
    "define_subagent",
    "invoke_subagent",
    "manage_subagents",
    "send_message",
    "run_workflow",
];

/// The hooks wired per launch, each running `<hook command> <event>`. `SessionStart`,
/// `PreInvocation`, `PostInvocation` and `Stop` take their handlers directly; the tool events
/// take them under a matcher.
pub const HOOK_EVENTS: [&str; 6] = [
    "SessionStart",
    "PreInvocation",
    "PreToolUse",
    "PostToolUse",
    "PostInvocation",
    "Stop",
];
const TOOL_EVENTS: [&str; 2] = ["PreToolUse", "PostToolUse"];
/// Not agy's: what the resume wrapper fires once the TUI is starting.
pub const READY_EVENT: &str = "Ready";
/// The tool through which the model asks the operator a question.
pub const QUESTION_TOOL: &str = "ask_question";
/// The shell execution tool whose `PostToolUse` is deferred until background commands exit.
pub const SHELL_TOOL: &str = "run_command";
/// How long the resume wrapper waits before [`READY_EVENT`]: about when agy's TUI takes input
/// (its first status line draws 0.6 s after launch). Core needs no wait: it holds the record's
/// lock until it is saved, and a hook waits on that lock.
pub const READY_DELAY_SECONDS: u32 = 1;

/// What `tx harness ls` prints for every agent of this engine; the manifest says the same.
pub const NOTES: [&str; 2] = [
    "antigravity: name a base model (gemini-4-neon) and let the effort pick its tier; a model id \
     with a tier (gemini-4-neon-low) and a different effort make agy fall back to high, and max \
     is high on gemini 4 neon",
    "antigravity runs the Claude models too (claude-opus-5-5), billed per token through \
     Antigravity: set a Gemini model when agent.model names a Claude one",
];

/// What every launch carries that no tx option removes (agy 1.5.16).
pub const FORCED: [&str; 10] = [
    "Antigravity's default prompt sections and tools: the profile replaces only its persona line, \
     and every agent gets the default agent's tools but swarm, which agy gives the default agent \
     only",
    "the user's ~/.gemini/config MCP servers, hooks, skills and plugins, and agy's built-in \
     plugins: an agent's own MCP servers are exposed only alongside the global ones",
    "the user's ~/.gemini/GEMINI.md and the cross-tool skills of ~/.agents/skills",
    "the workspace's AGENTS.md, GEMINI.md, .agents/rules and .agents/hooks.json",
    "MCP tools reached lazily through call_mcp_tool after reading their schema files: the model \
     may say a server is missing until told to try it",
    "agy's own ${VAR} handling: none. A stdio server's env passes a variable only under its own \
     name, and a header naming one is refused",
    "a command the model moves to the background ends its turn; the agent works again on its own \
     when the command finishes",
    "after tx interrupt, an empty input: the interrupted prompt is not put back; an open \
     dropdown or banner (\"esc to dismiss\") takes the Escape instead",
    "the conversation tx launched, kept: one switched to inside the TUI (/new, /resume, /fork) \
     is not followed, since a subagent's hooks look the same",
    "granted skills as tx:<name>, copies in tx's plugin; a skill no longer granted stays until \
     the worktree's .agents/plugins/tx/skills is cleared",
];

/// agy's directory, `$HOME/.gemini/antigravity-cli`: conversation databases under
/// `conversations/`, transcripts and artifacts under `brain/<id>/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AntigravityAdapter {
    pub antigravity_home: PathBuf,
}

/// The launch options `configure` accepts. Every key is optional; an unknown key is refused.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AntigravityOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The program started in place of [`AGY_BIN`], given tx's whole argument list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Appended after tx's own flags, before the prompt: `tx create … --engine-args ARGS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
}

/// agy's `--effort` levels. A model offers a subset: Gemini 4 Neon has no `max`, and agy then
/// warns and uses High.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "String")]
pub enum Effort {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 5] = [
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::XHigh,
        Effort::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl FromStr for Effort {
    type Err = String;

    /// A word, or a level `1`–`5` on the tx scale (`tx_core::effort_word`).
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let word = tx_core::effort_word(text).unwrap_or(text);
        Self::ALL
            .into_iter()
            .find(|effort| effort.as_str() == word)
            .ok_or_else(|| {
                format!(
                    "unknown effort {text:?} (antigravity expects 1-5 or low, medium, high, xhigh or max)"
                )
            })
    }
}

impl TryFrom<String> for Effort {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

/// `{"tx":{"<event>":[…]}}`: every event of [`HOOK_EVENTS`] runs `(<hook command> <event>) ||
/// true`, the tool events under a `*` matcher.
pub fn hooks_file(hook_command: &[String]) -> String {
    let events: serde_json::Map<String, Value> = HOOK_EVENTS
        .iter()
        .map(|event| {
            let handler = serde_json::json!([{
                "type": "command",
                "command": format!("({}) || true", hook_shell_command(hook_command, event)),
            }]);
            let handlers = if TOOL_EVENTS.contains(event) {
                serde_json::json!([{ "matcher": "*", "hooks": handler }])
            } else {
                handler
            };
            ((*event).to_owned(), handlers)
        })
        .collect();
    serde_json::json!({ PLUGIN_NAME: events }).to_string()
}

/// One entry of the agent's `mcpServers` list. agy expands no `${VAR}`, and a stdio server
/// inherits agy's environment: an `env` entry that passes a variable under its own name is
/// dropped, a literal one kept, and anything else naming a variable is refused, since resolving
/// it would write the secret into the worktree.
pub fn mcp_entry(name: &str, server: &McpServer) -> Result<Value, EngineError> {
    let refuse = |what: String| {
        EngineError::Refused(format!(
            "antigravity: MCP server {name}: {what}: agy expands no variables, and tx does not \
             write secrets into the worktree"
        ))
    };
    match server {
        McpServer::Stdio { command, args, env } => {
            let mut literal = serde_json::Map::new();
            for (variable, value) in env {
                match variable_name(value) {
                    Some(source) if source == variable => {}
                    Some(source) => {
                        return Err(refuse(format!("env {variable}=${{{source}}}")));
                    }
                    None => {
                        literal.insert(variable.clone(), value.clone().into());
                    }
                }
            }
            let mut entry = serde_json::json!({ "name": name, "command": command });
            if !args.is_empty() {
                entry["args"] = serde_json::json!(args);
            }
            if !literal.is_empty() {
                entry["env"] = Value::Object(literal);
            }
            Ok(entry)
        }
        McpServer::Http { url, headers } => {
            for (header, value) in headers {
                if variable_name(value)
                    .or_else(|| bearer_variable(value))
                    .is_some()
                {
                    return Err(refuse(format!("header {header}")));
                }
            }
            let mut entry = serde_json::json!({ "name": name, "url": url });
            if !headers.is_empty() {
                entry["headers"] = serde_json::json!(headers);
            }
            Ok(entry)
        }
    }
}

/// The custom agent: YAML frontmatter (each value a JSON flow scalar, which YAML reads as is)
/// and the profile text as its system prompt.
pub fn agent_file(text: &str, mcp_servers: &[Value]) -> String {
    let mut frontmatter = vec![
        format!("name: {}", Value::from(AGENT_NAME)),
        format!("description: {}", Value::from("tx agent")),
        "mainAgent: true".to_owned(),
        "subagent: false".to_owned(),
        format!("tools: {}", serde_json::json!(DEFAULT_TOOLS)),
    ];
    if !mcp_servers.is_empty() {
        frontmatter.push("inheritMcp: true".to_owned());
        frontmatter.push(format!("mcpServers: {}", Value::from(mcp_servers.to_vec())));
    }
    format!("---\n{}\n---\n{text}\n", frontmatter.join("\n"))
}

/// A copy of every file of each granted skill dir under `<plugin skills dir>/<skill name>/`.
/// A skill file that is not UTF-8 text is refused: a workspace write carries text.
pub fn skill_files(skill_dirs: &[PathBuf]) -> Result<Vec<WorkspaceAction>, EngineError> {
    let mut actions = Vec::new();
    for dir in skill_dirs {
        let Some(name) = dir.file_name() else {
            continue;
        };
        copy_tree(
            dir,
            &PathBuf::from(PLUGIN_SKILLS_DIR).join(name),
            &mut actions,
        )?;
    }
    Ok(actions)
}

fn copy_tree(
    source: &Path,
    destination: &Path,
    actions: &mut Vec<WorkspaceAction>,
) -> Result<(), EngineError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| EngineError::Io { path, source }
    };
    for entry in std::fs::read_dir(source).map_err(io(source))? {
        let path = entry.map_err(io(source))?.path();
        let target = destination.join(path.file_name().unwrap_or_default());
        if path.is_dir() {
            copy_tree(&path, &target, actions)?;
        } else {
            let content = std::fs::read_to_string(&path).map_err(io(&path))?;
            actions.push(WorkspaceAction::Write {
                path: target,
                content,
            });
        }
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<(), EngineError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(EngineError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn remove_wal_sidecars(database: &Path) -> Result<(), EngineError> {
    for suffix in ["-wal", "-shm"] {
        let sidecar = PathBuf::from(format!("{}{suffix}", database.to_string_lossy()));
        remove_if_present(&sidecar)?;
    }
    Ok(())
}

fn remove_sqlite_files(database: &Path) -> Result<(), EngineError> {
    remove_wal_sidecars(database)?;
    remove_if_present(database)
}

fn sqlite_error(path: &Path, context: &str, error: rusqlite::Error) -> EngineError {
    EngineError::Io {
        path: path.to_path_buf(),
        source: std::io::Error::other(format!("{context}: {error}")),
    }
}

/// Copies `source` to `destination` through SQLite's online backup API via a `.partial` staging
/// file, runs `after_backup` on the staged copy, checkpoints any WAL frames into the single file,
/// and atomically renames it into place. Any failure removes the staged files.
fn copy_database(
    source: &Path,
    destination: &Path,
    after_backup: impl FnOnce(&Connection) -> Result<(), EngineError>,
) -> Result<(), EngineError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| EngineError::Io { path, source }
    };
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(io(parent))?;
    }
    let partial = PathBuf::from(format!("{}.partial", destination.to_string_lossy()));
    remove_sqlite_files(&partial)?;

    let outcome = (|| -> Result<(), EngineError> {
        // Open without SQLITE_OPEN_CREATE so a missing database is never created empty.
        // Read-write is required because closed WAL databases lack `-shm` until opened read-write.
        let source_connection = Connection::open_with_flags(
            source,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| sqlite_error(source, "open source database", error))?;
        source_connection
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .map_err(|error| sqlite_error(source, "set source busy timeout", error))?;

        let mut destination_connection = Connection::open_with_flags(
            &partial,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| sqlite_error(&partial, "open destination database", error))?;
        destination_connection
            .busy_timeout(SQLITE_BUSY_TIMEOUT)
            .map_err(|error| sqlite_error(&partial, "set destination busy timeout", error))?;

        {
            let backup = Backup::new(&source_connection, &mut destination_connection)
                .map_err(|error| sqlite_error(source, "initialize SQLite backup", error))?;
            backup
                .run_to_completion(BACKUP_PAGES_PER_STEP, BACKUP_STEP_PAUSE, None)
                .map_err(|error| sqlite_error(source, "SQLite backup failed", error))?;
        }
        drop(source_connection);

        after_backup(&destination_connection)?;
        destination_connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|error| sqlite_error(&partial, "checkpoint destination database", error))?;
        destination_connection
            .close()
            .map_err(|(_, error)| sqlite_error(&partial, "close destination database", error))?;

        remove_wal_sidecars(&partial)?;
        remove_wal_sidecars(destination)?;
        std::fs::rename(&partial, destination).map_err(io(destination))
    })();

    if outcome.is_err() {
        let _ = remove_sqlite_files(&partial);
    }
    outcome
}

/// A consistent copy of the live database at `destination` through SQLite's online backup,
/// written beside it and renamed into place.
fn backup_database(live: &Path, destination: &Path) -> Result<(), EngineError> {
    copy_database(live, destination, |_| Ok(()))
}

/// Parameters for rewriting a copied conversation database for a fork.
struct ForkDatabaseContext<'a> {
    source_conversation: &'a str,
    conversation: &'a str,
    trajectory: &'a str,
    source_directory: &'a Path,
    working_directory: &'a Path,
}

fn read_protobuf_varint(data: &[u8], offset: &mut usize) -> Option<u64> {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    while *offset < data.len() {
        let byte = data[*offset];
        *offset += 1;
        value |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn write_protobuf_varint(mut value: u64, output: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            output.push(byte);
            return;
        }
        output.push(byte | 0x80);
    }
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn replace_path_prefix(text: &str, old: &str, new: &str) -> Option<String> {
    if text == old {
        return Some(new.to_owned());
    }
    let suffix = text.strip_prefix(old)?;
    if suffix.starts_with('/') {
        return Some(format!("{new}{suffix}"));
    }
    None
}

fn rewrite_leaf_string(
    chunk: &[u8],
    path_replacements: &[(String, String)],
    source_conversation: &str,
    conversation: &str,
) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(chunk).ok()?;
    if text == source_conversation {
        return Some(conversation.as_bytes().to_vec());
    }
    for (old, new) in path_replacements {
        if let Some(updated) = replace_path_prefix(text, old, new) {
            return Some(updated.into_bytes());
        }
    }
    None
}

/// Walks a proto3 wire-format message and rewrites exact conversation-id strings and workspace
/// path/URI prefix strings inside length-delimited fields, updating enclosing message lengths.
/// Returns `None` if `data` is not a valid proto3 wire message.
fn rewrite_protobuf_message(
    data: &[u8],
    path_replacements: &[(String, String)],
    source_conversation: &str,
    conversation: &str,
) -> Option<Vec<u8>> {
    let mut offset = 0;
    let mut output = Vec::with_capacity(data.len());
    while offset < data.len() {
        let field_start = offset;
        let key = read_protobuf_varint(data, &mut offset)?;
        let field_number = key >> 3;
        let wire_type = key & 0x07;
        if field_number == 0 || field_number > 536_870_911 {
            return None;
        }
        match wire_type {
            0 => {
                read_protobuf_varint(data, &mut offset)?;
                output.extend_from_slice(&data[field_start..offset]);
            }
            1 => {
                let end = offset.checked_add(8)?;
                if end > data.len() {
                    return None;
                }
                offset = end;
                output.extend_from_slice(&data[field_start..offset]);
            }
            5 => {
                let end = offset.checked_add(4)?;
                if end > data.len() {
                    return None;
                }
                offset = end;
                output.extend_from_slice(&data[field_start..offset]);
            }
            2 => {
                let length = usize::try_from(read_protobuf_varint(data, &mut offset)?).ok()?;
                let end = offset.checked_add(length)?;
                if end > data.len() {
                    return None;
                }
                let chunk = &data[offset..end];
                offset = end;

                let has_target = contains_bytes(chunk, source_conversation.as_bytes())
                    || path_replacements
                        .iter()
                        .any(|(old, _)| contains_bytes(chunk, old.as_bytes()));
                if !has_target {
                    output.extend_from_slice(&data[field_start..offset]);
                    continue;
                }

                let rewritten = rewrite_leaf_string(
                    chunk,
                    path_replacements,
                    source_conversation,
                    conversation,
                )
                .or_else(|| {
                    rewrite_protobuf_message(
                        chunk,
                        path_replacements,
                        source_conversation,
                        conversation,
                    )
                });
                match rewritten {
                    Some(new_chunk) => {
                        write_protobuf_varint(key, &mut output);
                        write_protobuf_varint(new_chunk.len() as u64, &mut output);
                        output.extend_from_slice(&new_chunk);
                    }
                    None => output.extend_from_slice(&data[field_start..offset]),
                }
            }
            _ => return None,
        }
    }
    Some(output)
}

fn percent_encode_uri_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        let keep = byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~');
        if keep {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn workspace_replacements(
    source_directory: &Path,
    working_directory: &Path,
) -> Vec<(String, String)> {
    let source_path = source_directory.to_string_lossy();
    let target_path = working_directory.to_string_lossy();
    let mut replacements = Vec::new();
    if source_path != target_path && !source_path.is_empty() {
        let source_encoded_uri = format!("file://{}", percent_encode_uri_path(&source_path));
        let target_encoded_uri = format!("file://{}", percent_encode_uri_path(&target_path));
        replacements.push((source_encoded_uri.clone(), target_encoded_uri));
        let source_raw_uri = format!("file://{source_path}");
        let target_raw_uri = format!("file://{target_path}");
        if source_raw_uri != source_encoded_uri {
            replacements.push((source_raw_uri, target_raw_uri));
        }
        replacements.push((source_path.into_owned(), target_path.into_owned()));
    }
    replacements
}

/// Rewrites workspace URIs and the conversation id inside `trajectory_metadata_blob` so agy
/// binds its active workspace and command working directory to the fork's new worktree while
/// keeping the custom agent profile intact.
fn rewrite_trajectory_metadata_blob(
    connection: &Connection,
    destination: &Path,
    context: &ForkDatabaseContext<'_>,
) -> Result<(), EngineError> {
    let table_exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'trajectory_metadata_blob')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| sqlite_error(destination, "check trajectory_metadata_blob table", error))?;
    if !table_exists {
        return Ok(());
    }
    let path_replacements =
        workspace_replacements(context.source_directory, context.working_directory);
    let rows: Vec<(String, Vec<u8>)> = {
        let mut statement = connection
            .prepare("SELECT id, data FROM trajectory_metadata_blob WHERE data IS NOT NULL")
            .map_err(|error| {
                sqlite_error(destination, "prepare trajectory_metadata_blob query", error)
            })?;
        let mapped = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(|error| sqlite_error(destination, "query trajectory_metadata_blob", error))?;
        let mut collected = Vec::new();
        for row in mapped {
            collected.push(row.map_err(|error| {
                sqlite_error(destination, "read trajectory_metadata_blob", error)
            })?);
        }
        collected
    };
    for (identifier, blob) in rows {
        if let Some(rewritten) = rewrite_protobuf_message(
            &blob,
            &path_replacements,
            context.source_conversation,
            context.conversation,
        ) && rewritten != blob
        {
            connection
                .execute(
                    "UPDATE trajectory_metadata_blob SET data = ?1 WHERE id = ?2",
                    params![rewritten, identifier],
                )
                .map_err(|error| {
                    sqlite_error(destination, "update trajectory_metadata_blob", error)
                })?;
        }
    }
    Ok(())
}

/// Copies `source` into `destination`, rewrites `trajectory_meta` with the fork's new
/// `conversation` and `trajectory` identifiers, and updates workspace URIs inside
/// `trajectory_metadata_blob` to the fork's working directory.
fn fork_database(
    source: &Path,
    destination: &Path,
    context: &ForkDatabaseContext<'_>,
) -> Result<(), EngineError> {
    if !source.is_file() {
        return Err(EngineError::Refused(format!(
            "antigravity cannot fork: conversation database {} not found",
            source.display()
        )));
    }
    copy_database(source, destination, |connection| {
        let updated_rows = connection
            .execute(
                "UPDATE trajectory_meta SET cascade_id = ?1, trajectory_id = ?2",
                params![context.conversation, context.trajectory],
            )
            .map_err(|error| sqlite_error(destination, "update trajectory_meta", error))?;
        if updated_rows == 0 {
            return Err(EngineError::Refused(format!(
                "antigravity cannot fork: conversation database {} has no trajectory_meta row",
                source.display()
            )));
        }
        rewrite_trajectory_metadata_blob(connection, destination, context)?;
        Ok(())
    })
}

/// `--settings` for one launch: trust the worktree, without the dialog and without writing it.
pub fn launch_settings(working_directory: &Path) -> String {
    serde_json::json!({ "trustedWorkspaces": [working_directory] }).to_string()
}

impl AntigravityAdapter {
    pub fn new(antigravity_home: impl Into<PathBuf>) -> Self {
        Self {
            antigravity_home: antigravity_home.into(),
        }
    }

    /// `<home>/conversations/<id>.db`: what a resume reads.
    pub fn database_path(&self, conversation: &str) -> PathBuf {
        self.antigravity_home
            .join("conversations")
            .join(format!("{conversation}.db"))
    }

    /// `<home>/brain/<id>/.system_generated/logs/transcript_full.jsonl`, what hooks report as
    /// `transcriptPath`.
    pub fn transcript_path(&self, conversation: &str) -> PathBuf {
        self.antigravity_home
            .join("brain")
            .join(conversation)
            .join(".system_generated/logs/transcript_full.jsonl")
    }

    /// `current` with `conversation` and its transcript path, `None` when both are already
    /// recorded.
    fn with_conversation(
        &self,
        current: &Value,
        conversation: &str,
        transcript: Option<&str>,
    ) -> Option<Value> {
        let transcript = transcript.map_or_else(
            || {
                self.transcript_path(conversation)
                    .to_string_lossy()
                    .into_owned()
            },
            str::to_owned,
        );
        if current.get(CONVERSATION_ID_KEY).and_then(Value::as_str) == Some(conversation)
            && current.get(TRANSCRIPT_PATH_KEY).and_then(Value::as_str) == Some(&transcript)
        {
            return None;
        }
        let mut data = current.as_object().cloned().unwrap_or_default();
        data.insert(CONVERSATION_ID_KEY.into(), conversation.into());
        data.insert(TRANSCRIPT_PATH_KEY.into(), transcript.into());
        Some(Value::Object(data))
    }

    /// The command line every launch shares after the `args` that name the conversation, and
    /// the program that runs it (`agy`, or the `command` option).
    fn command_line(
        &self,
        request: &LaunchRequest<'_>,
        mut args: Vec<String>,
        prompt: &str,
    ) -> Result<(String, Vec<String>, Vec<WorkspaceAction>), EngineError> {
        if let Some((name, provider)) = request.profile.provided_skills().first() {
            return Err(EngineError::Refused(format!(
                "antigravity: skill {name:?} is provided by {} and does not exist on antigravity",
                provider.as_str()
            )));
        }
        let mcp_servers = request
            .profile
            .mcp_servers()
            .iter()
            .map(|(name, server)| mcp_entry(name, server))
            .collect::<Result<Vec<_>, _>>()?;
        let data = engine_data(self, request.session);
        let option = |key: &str| data.get(key).and_then(Value::as_str);
        if let Some(model) = option(MODEL_KEY) {
            args.extend([MODEL_FLAG.to_owned(), model.to_owned()]);
        }
        if let Some(effort) = option(EFFORT_KEY) {
            args.extend([EFFORT_FLAG.to_owned(), effort.to_owned()]);
        }
        let mut workspace = Vec::new();
        let text = request.profile.text();
        if !text.is_empty() || !mcp_servers.is_empty() {
            args.extend([AGENT_FLAG.to_owned(), AGENT_NAME.to_owned()]);
            workspace.push(WorkspaceAction::Write {
                path: AGENT_FILE.into(),
                content: agent_file(text, &mcp_servers),
            });
        }
        args.extend([
            SKIP_PERMISSIONS_FLAG.to_owned(),
            SETTINGS_FLAG.to_owned(),
            launch_settings(&request.session.working_directory),
        ]);
        args.extend(
            data.get(ENGINE_ARGS_OPTION)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
        if !prompt.is_empty() {
            args.extend([PROMPT_FLAG.to_owned(), prompt.to_owned()]);
        }
        let skills = skill_files(request.profile.skill_dirs())?;
        if !request.hook_command.is_empty() || !skills.is_empty() {
            workspace.push(WorkspaceAction::Write {
                path: PLUGIN_MANIFEST.into(),
                content: serde_json::json!({ "name": PLUGIN_NAME, "version": PLUGIN_VERSION })
                    .to_string(),
            });
        }
        if !request.hook_command.is_empty() {
            workspace.push(WorkspaceAction::Write {
                path: PLUGIN_HOOKS.into(),
                content: hooks_file(request.hook_command),
            });
        }
        workspace.extend(skills);
        let program = option(COMMAND_KEY).unwrap_or(AGY_BIN).to_owned();
        Ok((program, args, workspace))
    }

    /// The conversation recorded for `session`.
    fn recorded_conversation<'a>(&self, session: &'a Agent) -> Option<&'a str> {
        engine_data(self, session)
            .get(CONVERSATION_ID_KEY)?
            .as_str()
            .filter(|conversation| !conversation.is_empty())
    }

    /// The transcript recorded for `session`, else where agy keeps `conversation`'s.
    fn recorded_transcript(&self, session: &Agent, conversation: &str) -> PathBuf {
        engine_data(self, session)
            .get(TRANSCRIPT_PATH_KEY)
            .and_then(Value::as_str)
            .filter(|transcript| !transcript.is_empty())
            .map_or_else(|| self.transcript_path(conversation), PathBuf::from)
    }

    /// A subagent of the recorded root conversation fired a hook (`rootConversationId == recorded`,
    /// `conversationId != recorded`). Tracks the subagent in `active_subagents` and refreshes
    /// `waiting_on` if the parent is already in [`LlmEngineState::Waiting`].
    fn on_subagent_hook(
        &self,
        session: &Agent,
        current_data: &Value,
        subagent_conversation: &str,
        hook: &LlmEngineHook,
    ) -> LlmEngineChange {
        let mut data = current_data.as_object().cloned().unwrap_or_default();
        let active_shells = string_list(&data, ACTIVE_SHELLS_KEY);
        let mut active_subagents = string_list(&data, ACTIVE_SUBAGENTS_KEY);
        let before = active_subagents.clone();

        match hook.name.as_str() {
            "SessionStart" | "PreInvocation" | "PreToolUse" | "PostToolUse" | "PostInvocation" => {
                push_unique(&mut active_subagents, subagent_conversation.to_owned());
            }
            "Stop" => {
                let fully_idle = hook.payload.get("fullyIdle").and_then(Value::as_bool);
                if fully_idle != Some(false) {
                    active_subagents.retain(|existing| existing != subagent_conversation);
                }
            }
            _ => {}
        }

        if active_subagents == before {
            return LlmEngineChange::NONE;
        }
        set_string_list(&mut data, ACTIVE_SUBAGENTS_KEY, active_subagents.clone());
        let updated_data = Value::Object(data);
        if session.state == LlmEngineState::Waiting {
            let waiting_on = WaitingOn::new(
                active_shells.len() as u32,
                active_subagents.len() as u32,
            );
            if waiting_on.is_empty() {
                LlmEngineChange::idle(IdleReason::Finished).engine_data(updated_data)
            } else {
                LlmEngineChange::waiting(Some(waiting_on)).engine_data(updated_data)
            }
        } else {
            LlmEngineChange::NONE.engine_data(updated_data)
        }
    }
}

fn string_list(data: &serde_json::Map<String, Value>, key: &str) -> Vec<String> {
    data.get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn set_string_list(data: &mut serde_json::Map<String, Value>, key: &str, values: Vec<String>) {
    if values.is_empty() {
        data.remove(key);
    } else {
        data.insert(
            key.to_owned(),
            Value::Array(values.into_iter().map(Value::String).collect()),
        );
    }
}

fn push_unique(values: &mut Vec<String>, item: String) {
    if !values.iter().any(|existing| existing == &item) {
        values.push(item);
    }
}

fn shell_call_id(payload: &Value) -> Option<String> {
    if let Some(id) = payload
        .pointer("/toolCall/id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        return Some(id.to_owned());
    }
    payload
        .get("stepIdx")
        .and_then(Value::as_i64)
        .map(|step| format!("step-{step}"))
}

/// `program args…` run by `sh -c script sh <arguments> program args…`: the script ends in
/// `exec "$@"` after shifting its own arguments away.
fn wrapped(
    script: String,
    arguments: Vec<String>,
    program: String,
    args: Vec<String>,
) -> LaunchPlan {
    let mut wrapper_args = vec!["-c".to_owned(), script, "sh".to_owned()];
    wrapper_args.extend(arguments);
    wrapper_args.push(program);
    wrapper_args.extend(args);
    LaunchPlan::new("sh").args(wrapper_args)
}

fn plan_with(workspace: Vec<WorkspaceAction>, mut plan: LaunchPlan) -> LaunchPlan {
    for action in workspace {
        plan = plan.workspace(action);
    }
    plan
}

impl LlmEngine for AntigravityAdapter {
    fn kind(&self) -> EngineKind {
        KIND
    }

    fn ext_key(&self) -> &'static str {
        EXT_KEY
    }

    fn configure(&self, session: &Agent, options: &Value) -> Result<Value, EngineError> {
        if !options.is_object() {
            return Err(EngineError::Refused(format!(
                "antigravity options: expected a JSON object, got {options}"
            )));
        }
        let options: AntigravityOptions = serde_json::from_value(options.clone())
            .map_err(|error| EngineError::Refused(format!("antigravity options: {error}")))?;
        for (key, value) in [(MODEL_KEY, &options.model), (COMMAND_KEY, &options.command)] {
            if value.as_deref() == Some("") {
                return Err(EngineError::Refused(format!(
                    "antigravity options: {key} must not be empty"
                )));
            }
        }
        let mut data = engine_data(self, session)
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let Some(model) = options.model {
            data.insert(MODEL_KEY.into(), model.into());
        }
        if let Some(effort) = options.effort {
            data.insert(EFFORT_KEY.into(), effort.as_str().into());
        }
        if let Some(command) = options.command {
            data.insert(COMMAND_KEY.into(), command.into());
        }
        if let Some(args) = options.args {
            data.insert(ENGINE_ARGS_OPTION.into(), args.into());
        }
        Ok(Value::Object(data))
    }

    /// agy names the conversation; the first hook (`SessionStart`, with the prompt) records it.
    fn start(&self, request: &LaunchRequest<'_>, prompt: &str) -> Result<LaunchPlan, EngineError> {
        let (program, args, workspace) = self.command_line(request, Vec::new(), prompt)?;
        Ok(plan_with(workspace, LaunchPlan::new(program).args(args)))
    }

    /// `--conversation <id>`, wrapped to fire [`READY_EVENT`]: a resume fires no hook until the
    /// operator types.
    fn resume(&self, request: &LaunchRequest<'_>) -> Result<LaunchPlan, EngineError> {
        let Some(conversation) = self.recorded_conversation(request.session) else {
            return Err(EngineError::Refused(format!(
                "antigravity cannot resume {}: no conversation recorded (ext.{EXT_KEY}.{CONVERSATION_ID_KEY})",
                request.session.name
            )));
        };
        let args = vec![CONVERSATION_FLAG.to_owned(), conversation.to_owned()];
        let (program, args, workspace) = self.command_line(request, args, "")?;
        if request.hook_command.is_empty() {
            return Ok(plan_with(workspace, LaunchPlan::new(program).args(args)));
        }
        // `$$` is the shell that execs agy, so `kill -0` says agy still runs.
        let script = format!(
            "(sleep {READY_DELAY_SECONDS}; kill -0 $$ && {}) </dev/null >/dev/null 2>&1 & \
             exec \"$@\"",
            hook_shell_command(request.hook_command, READY_EVENT)
        );
        Ok(plan_with(
            workspace,
            wrapped(script, Vec::new(), program, args),
        ))
    }

    /// Copies the source's conversation database under the new session's id using bundled SQLite,
    /// rewrites `trajectory_meta`, then launches `--conversation <id> -i <prompt>` directly. The
    /// plan records the new conversation up front.
    fn fork(
        &self,
        request: &LaunchRequest<'_>,
        source: &Agent,
        prompt: &str,
    ) -> Result<LaunchPlan, EngineError> {
        let Some(source_conversation) = self.recorded_conversation(source) else {
            return Err(EngineError::Refused(format!(
                "antigravity cannot fork {}: no conversation recorded (ext.{EXT_KEY}.{CONVERSATION_ID_KEY})",
                source.name
            )));
        };
        let conversation = request.session.id.to_string();
        let trajectory = uuid::Uuid::new_v4().to_string();
        let args = vec![CONVERSATION_FLAG.to_owned(), conversation.clone()];
        let (program, args, workspace) = self.command_line(request, args, prompt)?;
        let source_database = self.database_path(source_conversation);
        let destination_database = self.database_path(&conversation);
        fork_database(
            &source_database,
            &destination_database,
            &ForkDatabaseContext {
                source_conversation,
                conversation: &conversation,
                trajectory: &trajectory,
                source_directory: &source.working_directory,
                working_directory: &request.session.working_directory,
            },
        )?;
        let data = self
            .with_conversation(engine_data(self, request.session), &conversation, None)
            .unwrap_or_else(|| engine_data(self, request.session).clone());
        let mut plan = plan_with(workspace, LaunchPlan::new(program).args(args));
        plan.engine_data = Some(data);
        Ok(plan)
    }

    /// Escape, as the status line says ("esc to cancel"); agy fires no hook for it and lands at
    /// an empty prompt.
    fn interrupt(&self, _: &Agent) -> Option<(Input, Option<LlmEngineState>)> {
        Some((Input::Key(Key::Escape), Some(LlmEngineState::Idle)))
    }

    /// A turn is `PreInvocation → [PreToolUse → PostToolUse]… → PostInvocation → … → Stop`;
    /// `SessionStart` fires with the first prompt, right before its `PreInvocation`, so it says
    /// nothing of the state. The model's question (`PreToolUse` of [`QUESTION_TOOL`]) waits on
    /// the operator until its `PostToolUse`. [`READY_EVENT`] only ends `Starting`.
    ///
    /// Every payload names `conversationId` and `rootConversationId` (agy 1.6.1):
    /// - The first root hook records `conversation_id` and `transcript_path`.
    /// - Subagent hooks carry `rootConversationId == recorded` with their own `conversationId`;
    ///   they update `active_subagents` without hijacking the parent's turn state.
    /// - Hooks from unrelated conversations (`/new`, `/resume` inside the TUI) are ignored.
    /// - `run_command` tracks in-flight `active_shells` from `PreToolUse` to `PostToolUse`
    ///   (which agy defers until a backgrounded command exits).
    /// - Root `Stop` carries `fullyIdle`: `false` transitions to `Waiting` with the tracked
    ///   shell/subagent counts; `true` clears any stale tracked work and moves to `Idle(Finished)`.
    fn on_hook(&self, session: &Agent, hook: &LlmEngineHook) -> LlmEngineChange {
        let field = |key: &str| {
            hook.payload
                .get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
        };
        let conversation = field("conversationId");
        let root_conversation = field("rootConversationId");
        let recorded = self.recorded_conversation(session);
        let current_data = engine_data(self, session);

        if let (Some(conversation), Some(recorded)) = (conversation, recorded)
            && conversation != recorded
        {
            if root_conversation == Some(recorded) {
                return self.on_subagent_hook(session, current_data, conversation, hook);
            }
            return LlmEngineChange::NONE;
        }
        // Before the root conversation is recorded, ignore a hook that already identifies itself
        // as a subagent of some other root.
        if recorded.is_none()
            && let (Some(conversation), Some(root)) = (conversation, root_conversation)
            && conversation != root
        {
            return LlmEngineChange::NONE;
        }

        let mut data = current_data.as_object().cloned().unwrap_or_default();
        if let Some(conversation) = conversation
            && let Some(Value::Object(updated)) =
                self.with_conversation(current_data, conversation, field("transcriptPath"))
        {
            data = updated;
        }

        let mut active_shells = string_list(&data, ACTIVE_SHELLS_KEY);
        let mut active_subagents = string_list(&data, ACTIVE_SUBAGENTS_KEY);
        let tool = hook
            .payload
            .pointer("/toolCall/name")
            .and_then(Value::as_str);

        let change = match hook.name.as_str() {
            "PreInvocation" | "PostInvocation" => LlmEngineChange::to(LlmEngineState::Working),
            "PreToolUse" => {
                if tool == Some(QUESTION_TOOL) {
                    LlmEngineChange::idle(IdleReason::Waiting)
                } else {
                    if tool == Some(SHELL_TOOL)
                        && let Some(call_id) = shell_call_id(&hook.payload)
                    {
                        push_unique(&mut active_shells, call_id);
                    }
                    LlmEngineChange::to(LlmEngineState::Working)
                }
            }
            "PostToolUse" => {
                if tool == Some(SHELL_TOOL)
                    && let Some(call_id) = shell_call_id(&hook.payload)
                {
                    active_shells.retain(|existing| existing != &call_id);
                }
                LlmEngineChange::to(LlmEngineState::Working)
            }
            "Stop" => {
                let fully_idle = hook.payload.get("fullyIdle").and_then(Value::as_bool);
                let has_background = !active_shells.is_empty() || !active_subagents.is_empty();
                let still_waiting =
                    fully_idle == Some(false) || (fully_idle.is_none() && has_background);
                if still_waiting {
                    let waiting_on = WaitingOn::new(
                        active_shells.len() as u32,
                        active_subagents.len() as u32,
                    );
                    LlmEngineChange::waiting((!waiting_on.is_empty()).then_some(waiting_on))
                } else {
                    active_shells.clear();
                    active_subagents.clear();
                    LlmEngineChange::idle(IdleReason::Finished)
                }
            }
            READY_EVENT if session.state == LlmEngineState::Starting => {
                LlmEngineChange::idle(IdleReason::Finished)
            }
            _ => LlmEngineChange::NONE,
        };

        set_string_list(&mut data, ACTIVE_SHELLS_KEY, active_shells);
        set_string_list(&mut data, ACTIVE_SUBAGENTS_KEY, active_subagents);
        let updated_data = Value::Object(data);
        let engine_data = (updated_data != *current_data).then_some(updated_data);
        LlmEngineChange {
            engine_data,
            ..change
        }
    }

    /// The transcript by offset while the process lives, compared whole once it is gone; the
    /// conversation database, as one SQLite backup, only then.
    fn archive(&self, session: &Agent, archive_directory: &Path) -> Result<(), EngineError> {
        let Some(conversation) = self.recorded_conversation(session) else {
            return Ok(());
        };
        let transcript = self.recorded_transcript(session, conversation);
        let ended = session.state == LlmEngineState::Ended;
        if transcript.is_file() {
            let archived = archive_directory.join(format!("{conversation}.jsonl"));
            if ended {
                mirror_file_exact(&transcript, &archived)?;
            } else {
                mirror_file(&transcript, &archived)?;
            }
        }
        let database = self.database_path(conversation);
        if ended && database.is_file() {
            backup_database(
                &database,
                &archive_directory.join(format!("{conversation}.db")),
            )?;
        }
        Ok(())
    }

    /// The database when it is gone (and any write-ahead files left beside it), and the
    /// transcript when it is gone, from the archive; a live conversation is never touched.
    fn restore(&self, session: &Agent, archive_directory: &Path) -> Result<bool, EngineError> {
        let Some(conversation) = self.recorded_conversation(session) else {
            return Ok(false);
        };
        let database = self.database_path(conversation);
        let archived_database = archive_directory.join(format!("{conversation}.db"));
        let mut restored = false;
        if !database.exists() && archived_database.is_file() {
            remove_wal_sidecars(&database)?;
            mirror_file_exact(&archived_database, &database)?;
            restored = true;
        }
        let transcript = self.recorded_transcript(session, conversation);
        let archived_transcript = archive_directory.join(format!("{conversation}.jsonl"));
        if archived_transcript.is_file() && !transcript.exists() {
            mirror_file_exact(&archived_transcript, &transcript)?;
            restored = true;
        }
        Ok(restored)
    }

    fn notes(&self) -> Vec<String> {
        NOTES.iter().map(|note| (*note).to_owned()).collect()
    }

    fn models(&self) -> Vec<String> {
        MODELS.map(str::to_owned).to_vec()
    }

    fn efforts(&self) -> Vec<String> {
        Effort::ALL
            .map(|effort| effort.as_str().to_owned())
            .to_vec()
    }

    fn check(&self, request: &DefinitionsRequest<'_>) -> Result<EngineCheck, EngineError> {
        Ok(check_report(request))
    }
}

/// What one agent definition gets on Antigravity that its file does not say.
pub fn definition_notes(agent: &AgentSummary) -> Vec<String> {
    let mut notes = Vec::new();
    if !agent.tools.is_empty() || !agent.disallowed_tools.is_empty() {
        notes.push(
            "antigravity grants agy's full default tool set: `tools` and `disallowedTools` change \
             nothing"
                .into(),
        );
    }
    notes
}

/// What `tx harness check --engine antigravity` reports: [`FORCED`]; per agent each skill an
/// engine provides, which Antigravity has not got, at the line of its `skills`; per agent
/// [`definition_notes`].
pub fn check_report(request: &DefinitionsRequest<'_>) -> EngineCheck {
    let mut problems = Vec::new();
    let mut notes = Vec::new();
    for agent in request.agents {
        for name in &agent.skills {
            if let Some(provider) = request.provided_skills.get(name) {
                problems.push(Finding {
                    path: agent.path.clone(),
                    line: Some(agent.lines.get("skills").copied().unwrap_or(1)),
                    message: format!(
                        "skill {name:?} is provided by {}: not on antigravity",
                        provider.as_str()
                    ),
                });
            }
        }
        notes.extend(definition_notes(agent).into_iter().map(|message| Finding {
            path: agent.path.clone(),
            line: None,
            message,
        }));
    }
    EngineCheck {
        always_present: FORCED.iter().map(|item| (*item).to_owned()).collect(),
        problems,
        notes,
    }
}

/// The plugin wrapper: registers [`AntigravityAdapter`] under the plugin id
/// `engine-antigravity`, with agy's directory resolved once from the environment.
#[derive(Clone, Copy, Debug, Default)]
pub struct AntigravityPlugin;

/// `$HOME/.gemini/antigravity-cli`: nothing documented relocates it.
pub fn antigravity_home_from_env() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".gemini")
        .join("antigravity-cli")
}

impl tx_core::Plugin for AntigravityPlugin {
    fn id(&self) -> &'static str {
        "engine-antigravity"
    }

    fn register(&self, registry: &mut tx_core::Registry) -> Result<(), tx_core::PluginError> {
        registry.engine(Box::new(AntigravityAdapter::new(
            antigravity_home_from_env(),
        )));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::TempDir;
    use tx_core::{Profile, ResolvedProfile};

    fn create_conversation_database(
        path: &Path,
        conversation: &str,
        trajectory: &str,
    ) -> Connection {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 CREATE TABLE trajectory_meta (
                     trajectory_id TEXT PRIMARY KEY,
                     cascade_id TEXT,
                     trajectory_type INTEGER,
                     source INTEGER
                 );
                 CREATE TABLE steps (
                     idx INTEGER PRIMARY KEY,
                     payload TEXT NOT NULL
                 );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO trajectory_meta (trajectory_id, cascade_id, trajectory_type, source)
                 VALUES (?1, ?2, 4, 17)",
                params![trajectory, conversation],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO steps (idx, payload) VALUES (0, 'initial-turn')",
                [],
            )
            .unwrap();
        connection
    }

    fn agent_record(identifier: &str, name: &str, engine_data: Value) -> Agent {
        let mut record = Agent::from_json(&format!(
            r#"{{"version":2,"id":"{identifier}","name":"{name}","engine":"antigravity","working_directory":"/worktree","roles":[],"state":"working","created_at":1.0,"last_modified_at":1.0,"tags":[]}}"#
        ))
        .unwrap();
        if !engine_data.is_null() {
            record.ext.insert(EXT_KEY.to_owned(), engine_data);
        }
        record
    }

    fn empty_profile() -> (TempDir, Profile) {
        let directory = tempfile::tempdir().unwrap();
        let profile = Profile::write(
            ResolvedProfile::default(),
            &directory.path().join("profile.md"),
        )
        .unwrap();
        (directory, profile)
    }

    #[test]
    fn fork_copies_live_wal_database_and_rewrites_trajectory_meta() {
        let home = tempfile::tempdir().unwrap();
        let adapter = AntigravityAdapter::new(home.path());
        let source_conversation = "11111111-1111-4111-8111-111111111111";
        let source_trajectory = "22222222-2222-4222-8222-222222222222";
        let source_database = adapter.database_path(source_conversation);

        // Keep the writer connection open with uncheckpointed WAL writes, as a live agy does.
        let live_writer =
            create_conversation_database(&source_database, source_conversation, source_trajectory);
        live_writer
            .execute(
                "INSERT INTO steps (idx, payload) VALUES (1, 'uncheckpointed-wal-turn')",
                [],
            )
            .unwrap();

        let source = agent_record(
            "source-agent-id",
            "source",
            json!({ CONVERSATION_ID_KEY: source_conversation }),
        );
        let fork_identifier = "33333333-3333-4333-8333-333333333333";
        let fork_session = agent_record(fork_identifier, "source-fork", Value::Null);
        let (_profile_directory, profile) = empty_profile();

        let plan = adapter
            .fork(
                &LaunchRequest::new(&fork_session, &profile),
                &source,
                "next",
            )
            .unwrap();

        assert_eq!(plan.program, AGY_BIN);
        assert_eq!(plan.args[0], CONVERSATION_FLAG);
        assert_eq!(plan.args[1], fork_identifier);
        assert_eq!(plan.args.last().map(String::as_str), Some("next"));
        assert_eq!(
            plan.engine_data.as_ref().unwrap()[CONVERSATION_ID_KEY],
            fork_identifier
        );

        let forked_database = adapter.database_path(fork_identifier);
        assert!(forked_database.is_file());
        assert!(!PathBuf::from(format!("{}.partial", forked_database.to_string_lossy())).exists());
        assert!(!PathBuf::from(format!("{}-wal", forked_database.to_string_lossy())).exists());
        assert!(!PathBuf::from(format!("{}-shm", forked_database.to_string_lossy())).exists());

        let forked_connection = Connection::open(&forked_database).unwrap();
        let (cascade_identifier, trajectory_identifier): (String, String) = forked_connection
            .query_row(
                "SELECT cascade_id, trajectory_id FROM trajectory_meta",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(cascade_identifier, fork_identifier);
        assert_ne!(trajectory_identifier, source_trajectory);
        assert!(uuid::Uuid::parse_str(&trajectory_identifier).is_ok());

        let payloads: Vec<String> = forked_connection
            .prepare("SELECT payload FROM steps ORDER BY idx")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(payloads, ["initial-turn", "uncheckpointed-wal-turn"]);

        // Source metadata remains untouched.
        let source_cascade: String = live_writer
            .query_row("SELECT cascade_id FROM trajectory_meta", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(source_cascade, source_conversation);
    }

    #[test]
    fn fork_fails_loudly_when_source_database_is_missing_or_corrupt() {
        let home = tempfile::tempdir().unwrap();
        let adapter = AntigravityAdapter::new(home.path());
        let (_profile_directory, profile) = empty_profile();

        let source_conversation = "44444444-4444-4444-8444-444444444444";
        let source = agent_record(
            "source-agent-id",
            "source",
            json!({ CONVERSATION_ID_KEY: source_conversation }),
        );
        let fork_identifier = "55555555-5555-4555-8555-555555555555";
        let fork_session = agent_record(fork_identifier, "source-fork", Value::Null);
        let forked_database = adapter.database_path(fork_identifier);

        // Missing source database.
        let missing_error = adapter
            .fork(
                &LaunchRequest::new(&fork_session, &profile),
                &source,
                "next",
            )
            .unwrap_err();
        assert!(
            matches!(&missing_error, EngineError::Refused(message) if message.contains("not found")),
            "{missing_error:?}"
        );
        assert!(!forked_database.exists());

        // Corrupt source database (not SQLite).
        let source_database = adapter.database_path(source_conversation);
        std::fs::create_dir_all(source_database.parent().unwrap()).unwrap();
        std::fs::write(&source_database, b"not a sqlite database").unwrap();
        let corrupt_error = adapter
            .fork(
                &LaunchRequest::new(&fork_session, &profile),
                &source,
                "next",
            )
            .unwrap_err();
        assert!(
            matches!(&corrupt_error, EngineError::Io { .. }),
            "{corrupt_error:?}"
        );
        assert!(!forked_database.exists());
        assert!(!PathBuf::from(format!("{}.partial", forked_database.to_string_lossy())).exists());

        // Empty trajectory_meta table.
        std::fs::remove_file(&source_database).unwrap();
        let connection = Connection::open(&source_database).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE trajectory_meta (
                     trajectory_id TEXT PRIMARY KEY,
                     cascade_id TEXT
                 );",
            )
            .unwrap();
        drop(connection);
        let empty_meta_error = adapter
            .fork(
                &LaunchRequest::new(&fork_session, &profile),
                &source,
                "next",
            )
            .unwrap_err();
        assert!(
            matches!(&empty_meta_error, EngineError::Refused(message) if message.contains("no trajectory_meta row")),
            "{empty_meta_error:?}"
        );
        assert!(!forked_database.exists());
        assert!(!PathBuf::from(format!("{}.partial", forked_database.to_string_lossy())).exists());
    }

    #[test]
    fn archive_and_restore_copy_closed_wal_database_without_sqlite3_cli() {
        let home = tempfile::tempdir().unwrap();
        let archive_directory = tempfile::tempdir().unwrap();
        let adapter = AntigravityAdapter::new(home.path());
        let conversation = "66666666-6666-4666-8666-666666666666";
        let source_database = adapter.database_path(conversation);

        let connection =
            create_conversation_database(&source_database, conversation, "traj-archive");
        connection.close().unwrap();
        // Closed WAL DB with no sidecars on disk.
        remove_wal_sidecars(&source_database).unwrap();

        let mut ended_session = agent_record(
            "ended-agent",
            "ended",
            json!({ CONVERSATION_ID_KEY: conversation }),
        );
        ended_session.state = LlmEngineState::Ended;

        adapter
            .archive(&ended_session, archive_directory.path())
            .unwrap();
        let archived_database = archive_directory.path().join(format!("{conversation}.db"));
        assert!(archived_database.is_file());

        // Remove live DB, leave stale sidecar, and verify restore puts the DB back cleanly.
        remove_sqlite_files(&source_database).unwrap();
        std::fs::write(
            format!("{}-wal", source_database.to_string_lossy()),
            b"stale",
        )
        .unwrap();
        assert!(
            adapter
                .restore(&ended_session, archive_directory.path())
                .unwrap()
        );
        assert!(source_database.is_file());
        assert!(!PathBuf::from(format!("{}-wal", source_database.to_string_lossy())).exists());

        let restored = Connection::open(&source_database).unwrap();
        let restored_cascade: String = restored
            .query_row("SELECT cascade_id FROM trajectory_meta", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(restored_cascade, conversation);
    }

    fn encode_protobuf_bytes(field_number: u64, payload: &[u8]) -> Vec<u8> {
        let mut encoded = Vec::new();
        write_protobuf_varint((field_number << 3) | 2, &mut encoded);
        write_protobuf_varint(payload.len() as u64, &mut encoded);
        encoded.extend_from_slice(payload);
        encoded
    }

    fn decode_protobuf_fields(data: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let mut offset = 0;
        let mut fields = Vec::new();
        while offset < data.len() {
            let key = read_protobuf_varint(data, &mut offset).unwrap();
            assert_eq!(key & 0x07, 2);
            let length = usize::try_from(read_protobuf_varint(data, &mut offset).unwrap()).unwrap();
            fields.push((key >> 3, data[offset..offset + length].to_vec()));
            offset += length;
        }
        fields
    }

    #[test]
    fn fork_rewrites_workspace_uris_and_conversation_id_in_trajectory_metadata_blob() {
        let home = tempfile::tempdir().unwrap();
        let adapter = AntigravityAdapter::new(home.path());
        let source_conversation = "77777777-7777-4777-8777-777777777777";
        let fork_conversation = "88888888-8888-4888-8888-888888888888";
        let source_database = adapter.database_path(source_conversation);
        let source_directory = PathBuf::from("/worktrees/repo--src");
        let fork_directory = PathBuf::from("/worktrees/repo--src-fork");

        // Build a trajectory_metadata_blob shaped like agy's:
        // - field 1 (WorkspaceMetadata): field 1 = workspace URI, field 2 = git root URI
        // - field 4 (custom agent config): field 8 = agent file URI (intentionally printable ASCII submessage!)
        // - field 6: source conversation id
        // - field 7: primary workspace URI
        // - field 9: unrelated sibling path that shares the source prefix (must not be rewritten)
        // - field 11: system prompt text (must stay intact)
        let mut workspace_message = Vec::new();
        workspace_message.extend(encode_protobuf_bytes(1, b"file:///worktrees/repo--src"));
        workspace_message.extend(encode_protobuf_bytes(2, b"file:///worktrees/repo--src"));
        let agent_config =
            encode_protobuf_bytes(8, b"file:///worktrees/repo--src/.agents/agents/tx.md");
        // Confirm the nested message itself is valid UTF-8 so we explicitly exercise nested-vs-leaf safety.
        assert!(std::str::from_utf8(&agent_config).is_ok());

        let mut metadata_blob = Vec::new();
        metadata_blob.extend(encode_protobuf_bytes(1, &workspace_message));
        metadata_blob.extend(encode_protobuf_bytes(4, &agent_config));
        metadata_blob.extend(encode_protobuf_bytes(6, source_conversation.as_bytes()));
        metadata_blob.extend(encode_protobuf_bytes(7, b"file:///worktrees/repo--src"));
        metadata_blob.extend(encode_protobuf_bytes(
            9,
            b"file:///worktrees/repo--src-other",
        ));
        metadata_blob.extend(encode_protobuf_bytes(11, b"custom persona prompt"));

        let connection =
            create_conversation_database(&source_database, source_conversation, "source-traj");
        connection
            .execute_batch(
                "CREATE TABLE trajectory_metadata_blob (
                     id TEXT PRIMARY KEY,
                     data BLOB
                 );",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
                params![metadata_blob],
            )
            .unwrap();
        connection.close().unwrap();

        let mut source = agent_record(
            "source-agent-id",
            "source",
            json!({ CONVERSATION_ID_KEY: source_conversation }),
        );
        source.working_directory = source_directory;
        let mut fork_session = agent_record(fork_conversation, "source-fork", Value::Null);
        fork_session.working_directory = fork_directory;
        let (_profile_directory, profile) = empty_profile();

        adapter
            .fork(
                &LaunchRequest::new(&fork_session, &profile),
                &source,
                "next",
            )
            .unwrap();

        let forked_connection = Connection::open(adapter.database_path(fork_conversation)).unwrap();
        let rewritten_blob: Vec<u8> = forked_connection
            .query_row(
                "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
                [],
                |row| row.get(0),
            )
            .unwrap();

        let top_fields = decode_protobuf_fields(&rewritten_blob);
        assert_eq!(top_fields.len(), 6);

        let workspace_fields = decode_protobuf_fields(&top_fields[0].1);
        assert_eq!(
            workspace_fields[0],
            (1, b"file:///worktrees/repo--src-fork".to_vec())
        );
        assert_eq!(
            workspace_fields[1],
            (2, b"file:///worktrees/repo--src-fork".to_vec())
        );

        let agent_fields = decode_protobuf_fields(&top_fields[1].1);
        assert_eq!(
            agent_fields[0],
            (
                8,
                b"file:///worktrees/repo--src-fork/.agents/agents/tx.md".to_vec()
            )
        );

        assert_eq!(top_fields[2], (6, fork_conversation.as_bytes().to_vec()));
        assert_eq!(
            top_fields[3],
            (7, b"file:///worktrees/repo--src-fork".to_vec())
        );
        assert_eq!(
            top_fields[4],
            (9, b"file:///worktrees/repo--src-other".to_vec())
        );
        assert_eq!(top_fields[5], (11, b"custom persona prompt".to_vec()));
    }

    fn adapter() -> AntigravityAdapter {
        AntigravityAdapter::new("/agy-home")
    }

    fn session(state: LlmEngineState, data: Value) -> Agent {
        let mut ext = std::collections::BTreeMap::new();
        if !data.is_null() {
            ext.insert(EXT_KEY.to_owned(), data);
        }
        Agent {
            id: "a1".parse().unwrap(),
            name: "neon".into(),
            engine: KIND,
            working_directory: PathBuf::from("/work"),
            roles: Vec::new(),
            definition: None,
            state,
            idle_reason: None,
            waiting_on: None,
            created_at: 1.0,
            last_modified_at: 1.0,
            last_activity_at: None,
            tags: Vec::new(),
            env: Vec::new(),
            parent_id: None,
            ext,
            other: serde_json::Map::new(),
        }
    }

    fn hook(name: &str, payload: Value) -> LlmEngineHook {
        LlmEngineHook {
            name: name.to_owned(),
            payload,
            at: 10.0,
        }
    }

    fn apply(agent: &mut Agent, change: LlmEngineChange) {
        if let Some(state) = change.state {
            agent.state = state;
            agent.idle_reason = change.idle_reason.filter(|_| state == LlmEngineState::Idle);
            agent.waiting_on = change
                .waiting_on
                .filter(|_| state == LlmEngineState::Waiting);
        }
        if let Some(data) = change.engine_data {
            agent.ext.insert(EXT_KEY.to_owned(), data);
        }
    }

    #[test]
    fn background_shell_transitions_through_waiting_and_back_to_idle() {
        let adapter = adapter();
        let mut agent = session(LlmEngineState::Starting, Value::Null);

        let change = adapter.on_hook(
            &agent,
            &hook(
                "SessionStart",
                json!({
                    "conversationId": "root-1",
                    "rootConversationId": "root-1",
                    "transcriptPath": "/t/root-1.jsonl"
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.ext[EXT_KEY][CONVERSATION_ID_KEY], "root-1");

        let change = adapter.on_hook(
            &agent,
            &hook(
                "PreToolUse",
                json!({
                    "conversationId": "root-1",
                    "rootConversationId": "root-1",
                    "stepIdx": 2,
                    "toolCall": {"id": "call-1", "name": "run_command"}
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Working);
        assert!(agent.has_running_shell());

        // Backgrounded: Stop fires with fullyIdle=false before PostToolUse.
        let change = adapter.on_hook(
            &agent,
            &hook(
                "Stop",
                json!({
                    "conversationId": "root-1",
                    "rootConversationId": "root-1",
                    "fullyIdle": false
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Waiting);
        assert_eq!(agent.waiting_on, Some(WaitingOn::new(1, 0)));
        assert!(agent.has_running_shell());

        // Background shell finishes: deferred PostToolUse removes call-1 and wakes to Working.
        let change = adapter.on_hook(
            &agent,
            &hook(
                "PostToolUse",
                json!({
                    "conversationId": "root-1",
                    "rootConversationId": "root-1",
                    "stepIdx": 2,
                    "toolCall": {"id": "call-1", "name": "run_command"}
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Working);
        assert!(!agent.has_running_shell());

        // Final Stop with fullyIdle=true moves to Idle(Finished).
        let change = adapter.on_hook(
            &agent,
            &hook(
                "Stop",
                json!({
                    "conversationId": "root-1",
                    "rootConversationId": "root-1",
                    "fullyIdle": true
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Idle);
        assert_eq!(agent.idle_reason, Some(IdleReason::Finished));
        assert_eq!(agent.waiting_on, None);
    }

    #[test]
    fn subagents_are_tracked_via_root_conversation_id_while_unrelated_conversations_are_ignored() {
        let adapter = adapter();
        let mut agent = session(
            LlmEngineState::Working,
            json!({"conversation_id": "root-1", "transcript_path": "/t/root-1.jsonl"}),
        );

        // Subagent starts: recorded under active_subagents, parent stays Working.
        let change = adapter.on_hook(
            &agent,
            &hook(
                "SessionStart",
                json!({"conversationId": "sub-1", "rootConversationId": "root-1"}),
            ),
        );
        assert_eq!(change.state, None);
        apply(&mut agent, change);
        assert_eq!(agent.ext[EXT_KEY][ACTIVE_SUBAGENTS_KEY], json!(["sub-1"]));

        // Unrelated conversation (e.g. /new) is completely ignored.
        let ignored = adapter.on_hook(
            &agent,
            &hook(
                "SessionStart",
                json!({"conversationId": "other-9", "rootConversationId": "other-9"}),
            ),
        );
        assert_eq!(ignored, LlmEngineChange::NONE);

        // Parent ends turn while subagent runs -> Waiting · 1 subagent.
        let change = adapter.on_hook(
            &agent,
            &hook(
                "Stop",
                json!({
                    "conversationId": "root-1",
                    "rootConversationId": "root-1",
                    "fullyIdle": false
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Waiting);
        assert_eq!(agent.waiting_on, Some(WaitingOn::new(0, 1)));
        assert!(!agent.has_running_shell());

        // Second subagent starts while parent is Waiting -> waiting_on updates to 2 subagents.
        let change = adapter.on_hook(
            &agent,
            &hook(
                "SessionStart",
                json!({"conversationId": "sub-2", "rootConversationId": "root-1"}),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Waiting);
        assert_eq!(agent.waiting_on, Some(WaitingOn::new(0, 2)));

        // First subagent stops -> waiting_on drops to 1 subagent.
        let change = adapter.on_hook(
            &agent,
            &hook(
                "Stop",
                json!({
                    "conversationId": "sub-1",
                    "rootConversationId": "root-1",
                    "fullyIdle": true
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Waiting);
        assert_eq!(agent.waiting_on, Some(WaitingOn::new(0, 1)));

        // Last subagent stops while parent is Waiting (and parent already finished its turn)
        // -> parent settles directly to Idle(Finished) instead of staying stuck in Waiting.
        let change = adapter.on_hook(
            &agent,
            &hook(
                "Stop",
                json!({
                    "conversationId": "sub-2",
                    "rootConversationId": "root-1",
                    "fullyIdle": true
                }),
            ),
        );
        apply(&mut agent, change);
        assert_eq!(agent.state, LlmEngineState::Idle);
        assert_eq!(agent.idle_reason, Some(IdleReason::Finished));
        assert!(agent.ext[EXT_KEY].get(ACTIVE_SUBAGENTS_KEY).is_none());
    }

    #[test]
    fn ask_question_still_reports_needs_you_distinct_from_waiting() {
        let adapter = adapter();
        let agent = session(
            LlmEngineState::Working,
            json!({"conversation_id": "root-1", "transcript_path": "/t/root-1.jsonl"}),
        );
        let change = adapter.on_hook(
            &agent,
            &hook(
                "PreToolUse",
                json!({
                    "conversationId": "root-1",
                    "rootConversationId": "root-1",
                    "toolCall": {"id": "call-q", "name": QUESTION_TOOL}
                }),
            ),
        );
        assert_eq!(change.state, Some(LlmEngineState::Idle));
        assert_eq!(change.idle_reason, Some(IdleReason::Waiting));
        assert_eq!(change.waiting_on, None);
    }
}
