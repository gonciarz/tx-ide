//! Talking to `codex app-server`:
//! - `mcpServerStatus/list` for `tx harness ls tools` (the MCP servers' tools under `mcp <server>:`);
//! - `thread/fork` for `tx fork` (forking a Codex thread into a new worktree offline so `codex
//!   resume` opens cleanly in the new directory without hitting the TUI's cross-directory block).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::Value;
use tx_core::EngineError;
use tx_core::engine::ServerTools;
use tx_core::harness::McpServer;

use crate::{APPS_FEATURE, CODEX_BIN, DISABLE_FLAG, server_overrides};

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const FORK_TIMEOUT: Duration = Duration::from_secs(30);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const SHUTDOWN_POLL: Duration = Duration::from_millis(10);
const MAX_STDERR_BYTES: usize = 4096;
const MCP_PREFIX: &str = "mcp__";

/// Everything `codex app-server --stdio` needs to fork an existing Codex thread into a new
/// working directory.
pub struct ForkThreadRequest<'a> {
    pub program: &'a str,
    pub codex_home: &'a Path,
    pub working_directory: &'a Path,
    pub source_thread_id: &'a str,
    pub configured_servers: &'a [String],
    pub model: Option<&'a str>,
}

/// The new thread created on disk by `codex app-server`'s `thread/fork`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkedThread {
    pub id: String,
    pub transcript_path: Option<String>,
}

fn end(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Waits briefly for `child` to exit after its `stdin` closes (so SQLite WAL handles flush
/// cleanly), falling back to a forced kill if it stays alive past [`SHUTDOWN_GRACE`].
fn finish_gracefully(child: &mut Child) {
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(SHUTDOWN_POLL),
            _ => {
                end(child);
                return;
            }
        }
    }
}

/// Forks `request.source_thread_id` into `request.working_directory` synchronously via
/// `codex app-server --stdio` (`thread/fork`). All configured MCP servers and ChatGPT apps are
/// disabled so `app-server` never blocks on or spawns external MCP processes during a fork.
pub fn fork_thread(request: &ForkThreadRequest<'_>) -> Result<ForkedThread, EngineError> {
    let working_directory = request.working_directory.to_str().ok_or_else(|| {
        EngineError::Refused(format!(
            "codex fork: working directory is not valid UTF-8: {}",
            request.working_directory.display()
        ))
    })?;

    let mut command = Command::new(request.program);
    command.args(["app-server", "--stdio", DISABLE_FLAG, APPS_FEATURE]);
    for server in request.configured_servers {
        command.args(["-c", &format!("mcp_servers.{server}.enabled=false")]);
    }
    command
        .current_dir(request.working_directory)
        .env("CODEX_HOME", request.codex_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            EngineError::Refused(format!(
                "engine codex: program {:?} not found on PATH",
                request.program
            ))
        } else {
            EngineError::Refused(format!(
                "codex fork: failed to start {} app-server: {error}",
                request.program
            ))
        }
    })?;

    let stderr_handle = child.stderr.take().map(|mut stderr| {
        std::thread::spawn(move || {
            let mut captured = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read_bytes) => {
                        let remaining = MAX_STDERR_BYTES.saturating_sub(captured.len());
                        if remaining > 0 {
                            captured.extend_from_slice(&chunk[..read_bytes.min(remaining)]);
                        }
                    }
                }
            }
            String::from_utf8_lossy(&captured).trim().to_owned()
        })
    });

    let outcome = run_fork_rpc(&mut child, request, working_directory);
    finish_gracefully(&mut child);
    let stderr = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    outcome.map_err(|message| {
        if stderr.is_empty() {
            EngineError::Refused(message)
        } else {
            EngineError::Refused(format!("{message}: {stderr}"))
        }
    })
}

fn run_fork_rpc(
    child: &mut Child,
    request: &ForkThreadRequest<'_>,
    working_directory: &str,
) -> Result<ForkedThread, String> {
    let mut stdin = child.stdin.take().ok_or("codex fork: no stdin")?;
    let stdout = child.stdout.take().ok_or("codex fork: no stdout")?;
    let (sender, receiver) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && value.get("id").is_some()
                && value.get("method").is_none()
                && sender.send(value).is_err()
            {
                return;
            }
        }
    });

    let send = |stdin: &mut std::process::ChildStdin, message: Value| -> Result<(), String> {
        writeln!(stdin, "{message}")
            .and_then(|()| stdin.flush())
            .map_err(|error| format!("codex fork: app-server write failed: {error}"))
    };

    let answer = |id: u64| -> Result<Value, String> {
        let deadline = Instant::now() + FORK_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = receiver
                .recv_timeout(remaining)
                .map_err(|error| match error {
                    RecvTimeoutError::Timeout => {
                        "codex fork: timed out waiting for app-server".to_owned()
                    }
                    RecvTimeoutError::Disconnected => {
                        "codex fork: app-server exited without answering".to_owned()
                    }
                })?;
            if message["id"] == id {
                return Ok(message);
            }
        }
    };

    send(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "clientInfo": {"name": "tx", "version": env!("CARGO_PKG_VERSION")}
            }
        }),
    )?;
    let initialized = answer(0)?;
    if let Some(detail) = rpc_error(&initialized) {
        return Err(format!("codex fork: initialize failed: {detail}"));
    }

    send(
        &mut stdin,
        serde_json::json!({"jsonrpc": "2.0", "method": "initialized"}),
    )?;

    let mut parameters = serde_json::json!({
        "threadId": request.source_thread_id,
        "cwd": working_directory,
        "sandbox": "danger-full-access",
        "approvalPolicy": "never",
        "excludeTurns": true,
    });
    if let Some(model) = request.model {
        parameters["model"] = Value::String(model.to_owned());
    }
    send(
        &mut stdin,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "thread/fork",
            "params": parameters,
        }),
    )?;

    let response = answer(1)?;
    drop(stdin);

    if let Some(detail) = rpc_error(&response) {
        return Err(format!("codex fork: thread/fork failed: {detail}"));
    }
    let thread = &response["result"]["thread"];
    let id = thread["id"]
        .as_str()
        .filter(|identifier| !identifier.is_empty())
        .ok_or_else(|| "codex fork: app-server returned no thread id".to_owned())?
        .to_owned();
    let transcript_path = thread["path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .map(str::to_owned);
    Ok(ForkedThread {
        id,
        transcript_path,
    })
}

fn rpc_error(message: &Value) -> Option<String> {
    let error = message.get("error")?;
    Some(
        error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string()),
    )
}

/// Asks `codex app-server` for each server's tools (`mcp__<server>__<tool>` with their
/// descriptions, or why there are none: not logged in, a start failure): one app-server with every server defined
/// through `-c`, one `mcpServerStatus/list` per server name.
pub fn mcp_tools(
    servers: &BTreeMap<String, McpServer>,
) -> Result<BTreeMap<String, ServerTools>, String> {
    let mut results = BTreeMap::new();
    let mut command = Command::new(CODEX_BIN);
    command.arg("app-server");
    for (name, server) in servers {
        let unset: Vec<&str> = server
            .variables()
            .into_iter()
            .filter(|variable| std::env::var_os(variable).is_none())
            .collect();
        if !unset.is_empty() {
            results.insert(
                name.clone(),
                Err(format!("needs ${} to be set", unset.join(", $"))),
            );
            continue;
        }
        match server_overrides(name, server) {
            Ok(overrides) => {
                for override_ in overrides {
                    command.args(["-c", &override_]);
                }
            }
            Err(error) => {
                results.insert(name.clone(), Err(error.to_string()));
            }
        }
    }
    let queried: Vec<&String> = servers
        .keys()
        .filter(|name| !results.contains_key(*name))
        .collect();
    if queried.is_empty() {
        return Ok(results);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("{CODEX_BIN} app-server: {error}"))?;
    let outcome = query_app_server(&mut child, &queried);
    end(&mut child);
    results.extend(outcome?);
    Ok(results)
}

fn query_app_server(
    child: &mut Child,
    servers: &[&String],
) -> Result<BTreeMap<String, ServerTools>, String> {
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (sender, receiver) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && value.get("id").is_some()
                && sender.send(value).is_err()
            {
                return;
            }
        }
    });
    let mut send = |message: Value| {
        writeln!(stdin, "{message}").map_err(|error| format!("codex app-server: {error}"))
    };
    let answer = |id: u64| -> Result<Value, String> {
        loop {
            let message = receiver
                .recv_timeout(PROBE_TIMEOUT)
                .map_err(|_| "codex app-server: no answer".to_owned())?;
            if message["id"] == id {
                return Ok(message);
            }
        }
    };
    send(
        serde_json::json!({"jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"clientInfo": {"name": "tx", "version": env!("CARGO_PKG_VERSION")}}}),
    )?;
    answer(0)?;
    send(serde_json::json!({"jsonrpc": "2.0", "method": "initialized"}))?;
    let mut results = BTreeMap::new();
    for (index, name) in servers.iter().enumerate() {
        let id = index as u64 + 1;
        send(
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "mcpServerStatus/list",
            "params": {"serverName": name, "detail": "toolsAndAuthOnly"}}),
        )?;
        let message = answer(id)?;
        results.insert((*name).clone(), server_tools(name, &message));
    }
    Ok(results)
}

fn server_tools(name: &str, message: &Value) -> ServerTools {
    if let Some(error) = message.get("error") {
        return Err(error["message"].as_str().unwrap_or("error").to_owned());
    }
    let entry = message["result"]["data"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["name"] == name)
        .ok_or_else(|| "not started".to_owned())?;
    if let Some(error) = entry["toolsError"].as_str() {
        // Codex's message carries the whole transport type; its last clause is the reason.
        if error.contains("Auth required") {
            return Err("auth required: log codex in to this server (`codex mcp login`)".into());
        }
        return Err(error.rsplit(" error: ").next().unwrap_or(error).to_owned());
    }
    let mut tools: Vec<(String, String)> = entry["tools"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(tool, definition)| {
            (
                format!("{MCP_PREFIX}{name}__{tool}"),
                definition["description"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    tools.sort();
    Ok(tools)
}
