//! SSH transport over a shared ControlMaster socket (`Compression=yes`, login-shell `PATH`
//! bootstrap for macOS and Linux hosts).
//!
//! Every RPC and every open remote pane (`tmux -C` stream) is one SSH session multiplexed over the
//! single master connection per host, so sshd's `MaxSessions` (default 10) caps how many can run
//! at once; hosts serving many open remote panes need it raised.

use std::collections::HashMap;
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use serde::{Deserialize, Serialize};
use tx_client::remote::{RemoteAgentArtifacts, RemoteArtifactSummary};
use tx_core::{Agent, LlmEngineState, RemoteHost};

/// macOS's `sun_path` holds 104 bytes including the NUL, and ssh first binds the ControlMaster
/// socket at `<ControlPath>.<16 random chars>` before renaming it into place, so the configured path
/// must leave room for that 17-byte suffix.
const MAX_SOCKET_PATH_BYTES: usize = 103 - 17;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("cannot run ssh: {0}")]
    Spawn(#[source] io::Error),
    #[error("ssh control socket directory {}: {source}", path.display())]
    SocketDirectory { path: PathBuf, source: io::Error },
    #[error("remote {host}: {message}")]
    Remote { host: String, message: String },
    #[error("remote {host}: malformed response: {detail}")]
    Malformed { host: String, detail: String },
}

/// Server-local tmux targets of a running agent on a remote host (`tx where <agent>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteLocation {
    pub socket: String,
    pub session_target: String,
    pub pane_target: String,
}

/// One agent returned by remote `tx ls --json`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct RemoteAgent {
    pub id: String,
    pub name: String,
    pub state: String,
    #[serde(default)]
    pub idle_reason: Option<String>,
    pub working_directory: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// POSIX single-quoting safe for arbitrary arguments (spaces, quotes, `$`, `;`, `=`).
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Wraps `command` so the remote user's login shell loads Homebrew / `~/.local/bin` on `$PATH`.
pub fn login_shell_command(command: &str) -> String {
    format!("exec \"${{SHELL:-/bin/sh}}\" -lc {}", shell_quote(command))
}

/// Builds a shell-quoted remote `tx` invocation (`<host.tx> <args...>`).
pub fn remote_tx_command(host: &RemoteHost, arguments: &[&str]) -> String {
    let mut words = Vec::with_capacity(1 + arguments.len());
    words.push(shell_quote(&host.tx));
    for argument in arguments {
        words.push(shell_quote(argument));
    }
    words.join(" ")
}

/// Per-user directory holding the ControlMaster sockets: `/tmp/tx-<uid>`. Deliberately not tx's run
/// directory or `$TMPDIR`, whose macOS paths are too long for a Unix domain socket.
pub fn control_socket_directory() -> PathBuf {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let user_id = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/tx-{user_id}"))
}

/// Path of the SSH ControlMaster socket for `host_name`, always kept under
/// [`MAX_SOCKET_PATH_BYTES`].
pub fn control_socket_path(host_name: &str) -> PathBuf {
    let directory = control_socket_directory();
    let direct = directory.join(format!("ssh-{host_name}.sock"));
    if direct.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        return direct;
    }
    let hash = fnv1a_64(host_name.as_bytes());
    directory.join(format!("ssh-{hash:016x}.sock"))
}

/// Creates [`control_socket_directory`] with mode 0700, or verifies an existing one is a real
/// directory owned by the current user and closed to group and others (`/tmp` is shared, so
/// another user could have planted it first).
fn prepare_control_socket_directory() -> Result<(), SshError> {
    let path = control_socket_directory();
    let failure = |source: io::Error| SshError::SocketDirectory {
        path: path.clone(),
        source,
    };
    match std::fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(failure(error)),
    }
    let metadata = std::fs::symlink_metadata(&path).map_err(failure)?;
    // SAFETY: `getuid` has no preconditions and cannot fail.
    let user_id = unsafe { libc::getuid() };
    if !metadata.is_dir() || metadata.uid() != user_id || metadata.mode() & 0o077 != 0 {
        return Err(failure(io::Error::other(format!(
            "must be a directory owned by uid {user_id} with mode 0700 (found uid {}, mode {:o})",
            metadata.uid(),
            metadata.mode() & 0o7777,
        ))));
    }
    Ok(())
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Common `ssh -T` flags shared across RPCs and live `tmux -C` streams.
fn base_ssh_command(control_socket: &Path, ssh_target: &str) -> Command {
    let mut command = Command::new("ssh");
    command
        .arg("-T")
        .args(["-o", "BatchMode=yes"])
        .args(["-o", "Compression=yes"])
        .args(["-o", "ControlMaster=auto"])
        .args(["-o", "ControlPersist=10m"])
        .arg("-o")
        .arg(format!("ControlPath={}", control_socket.display()))
        .args(["-o", "ServerAliveInterval=15"])
        .args(["-o", "ServerAliveCountMax=3"])
        .args(["-o", "ConnectTimeout=10"])
        .arg("--")
        .arg(ssh_target);
    command
}

/// Whether the ControlMaster socket for `host` is currently alive (local check, zero network RTT).
pub fn is_connected(host_name: &str, host: &RemoteHost) -> bool {
    let socket = control_socket_path(host_name);
    if !socket.exists() {
        return false;
    }
    Command::new("ssh")
        .args(["-O", "check", "-S"])
        .arg(&socket)
        .arg("--")
        .arg(&host.ssh)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Closes the ControlMaster connection for `host`, if active. Returns `true` if a live master was
/// closed.
pub fn disconnect(host_name: &str, host: &RemoteHost) -> Result<bool, SshError> {
    let socket = control_socket_path(host_name);
    if !socket.exists() {
        return Ok(false);
    }
    let output = Command::new("ssh")
        .args(["-O", "exit", "-S"])
        .arg(&socket)
        .arg("--")
        .arg(&host.ssh)
        .stdin(Stdio::null())
        .output()
        .map_err(SshError::Spawn)?;
    Ok(output.status.success())
}

/// Runs `<host.tx> <arguments...>` on `host` over the shared ControlMaster connection.
pub fn run_tx(host_name: &str, host: &RemoteHost, arguments: &[&str]) -> Result<Output, SshError> {
    prepare_control_socket_directory()?;
    let socket = control_socket_path(host_name);
    let remote_command = login_shell_command(&remote_tx_command(host, arguments));
    base_ssh_command(&socket, &host.ssh)
        .arg(remote_command)
        .stdin(Stdio::null())
        .output()
        .map_err(SshError::Spawn)
}

/// Runs `<host.tx> <arguments...>` and returns trimmed stdout or a descriptive error.
pub fn run_tx_checked(
    host_name: &str,
    host: &RemoteHost,
    arguments: &[&str],
) -> Result<String, SshError> {
    let output = run_tx(host_name, host, arguments)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let message = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("ssh/remote command exited with {}", output.status)
        };
        return Err(SshError::Remote {
            host: host_name.to_owned(),
            message,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Resolves a running agent's tmux targets on `host` via `tx where <agent>`.
pub fn where_agent(
    host_name: &str,
    host: &RemoteHost,
    agent: &str,
) -> Result<RemoteLocation, SshError> {
    let stdout = run_tx_checked(host_name, host, &["where", agent])?;
    parse_where_output(host_name, &stdout)
}

pub fn parse_where_output(host_name: &str, stdout: &str) -> Result<RemoteLocation, SshError> {
    let line = stdout.lines().next().unwrap_or("").trim();
    let mut fields = line.split('\t');
    let (Some(socket), Some(session_target), Some(pane_target), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("unexpected `tx where` line: {line:?}"),
        });
    };
    Ok(RemoteLocation {
        socket: socket.to_owned(),
        session_target: session_target.to_owned(),
        pane_target: pane_target.to_owned(),
    })
}

/// Lists agents on `host` via `tx ls [--ended] --json`.
pub fn list_agents(
    host_name: &str,
    host: &RemoteHost,
    ended: bool,
) -> Result<Vec<RemoteAgent>, SshError> {
    let arguments: &[&str] = if ended {
        &["ls", "--ended", "--json"]
    } else {
        &["ls", "--json"]
    };
    let stdout = run_tx_checked(host_name, host, arguments)?;
    serde_json::from_str(&stdout).map_err(|error| SshError::Malformed {
        host: host_name.to_owned(),
        detail: format!("`tx ls --json`: {error}"),
    })
}

/// Lists full running [`Agent`] records on `host` in a single SSH round trip (`tx ls` + `tx show`).
pub fn list_full_agents(host_name: &str, host: &RemoteHost) -> Result<Vec<Agent>, SshError> {
    prepare_control_socket_directory()?;
    let socket = control_socket_path(host_name);
    let tx_program = shell_quote(&host.tx);
    let script = format!(
        "for id in $({tx_program} ls | cut -f1); do {tx_program} show \"$id\"; printf '\\n---TX-RECORD---\\n'; done"
    );
    let output = base_ssh_command(&socket, &host.ssh)
        .arg(login_shell_command(&script))
        .stdin(Stdio::null())
        .output()
        .map_err(SshError::Spawn)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(SshError::Remote {
            host: host_name.to_owned(),
            message: if stderr.is_empty() {
                format!("ssh exited with {}", output.status)
            } else {
                stderr
            },
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut agents = Vec::new();
    for chunk in stdout.split("\n---TX-RECORD---\n") {
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            continue;
        }
        let agent: Agent = serde_json::from_str(trimmed).map_err(|error| SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("`tx show`: {error}"),
        })?;
        agents.push(agent);
    }
    Ok(agents)
}

/// Fetches the pre-parsed timeline payload from `host` via `tx _timeline-json --days <days>`.
pub fn fetch_timeline_json(
    host_name: &str,
    host: &RemoteHost,
    days: u32,
) -> Result<serde_json::Value, SshError> {
    let days_text = days.to_string();
    let stdout = run_tx_checked(host_name, host, &["_timeline-json", "--days", &days_text])?;
    serde_json::from_str(&stdout).map_err(|error| SshError::Malformed {
        host: host_name.to_owned(),
        detail: format!("`tx _timeline-json`: {error}"),
    })
}

/// Payload returned by [`fetch_artifact`]: either unchanged relative to the caller's stamp or
/// the full record JSON plus raw content bytes.
#[derive(Clone, Debug, PartialEq)]
pub enum RemoteArtifactTransfer {
    Unchanged {
        stamp: String,
    },
    Changed {
        stamp: String,
        record: serde_json::Value,
        content: Vec<u8>,
    },
}

/// Fetches a remote agent's record, its host's live peers, and every non-archived artifact it
/// touched in one SSH round trip.
pub fn list_agent_artifacts(
    host_name: &str,
    host: &RemoteHost,
    agent: &str,
) -> Result<RemoteAgentArtifacts, SshError> {
    prepare_control_socket_directory()?;
    let socket = control_socket_path(host_name);
    let tx_program = shell_quote(&host.tx);
    let agent_quoted = shell_quote(agent);
    let script = format!(
        "tx_program={tx_program}\n\
         agent={agent_quoted}\n\
         target_json=$(\"$tx_program\" show \"$agent\") || exit 1\n\
         listing=$(\"$tx_program\" artifact ls --session \"$agent\") || exit 1\n\
         printf '%s\\n---TX-SECTION---\\n' \"$target_json\"\n\
         for id in $(\"$tx_program\" ls | cut -f1); do\n\
           \"$tx_program\" show \"$id\"\n\
           printf '\\n---TX-RECORD---\\n'\n\
         done\n\
         printf '\\n---TX-SECTION---\\n'\n\
         \"$tx_program\" ls --ended --json 2>/dev/null || printf '[]'\n\
         printf '\\n---TX-SECTION---\\n'\n\
         printf '%s\\n' \"$listing\" | sed '1d' | awk '$1 != \"(none)\" {{print $1}}' | while IFS= read -r short_id; do\n\
           [ -n \"$short_id\" ] || continue\n\
           dir=$(\"$tx_program\" artifact path \"$short_id\" 2>/dev/null) || continue\n\
           if [ -f \"${{dir}}.json\" ]; then\n\
             cat \"${{dir}}.json\"\n\
             printf '\\n---TX-RECORD---\\n'\n\
           fi\n\
         done"
    );
    let output = base_ssh_command(&socket, &host.ssh)
        .arg(login_shell_command(&script))
        .stdin(Stdio::null())
        .output()
        .map_err(SshError::Spawn)?;
    if !output.status.success() {
        return Err(remote_command_error(host_name, &output));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let remote_tag = host.effective_tag(host_name);
    parse_agent_artifacts_output(host_name, &remote_tag, &stdout)
}

pub fn parse_agent_artifacts_output(
    host_name: &str,
    remote_tag: &str,
    stdout: &str,
) -> Result<RemoteAgentArtifacts, SshError> {
    let sections: Vec<&str> = stdout.split("\n---TX-SECTION---\n").collect();
    if sections.len() < 4 {
        return Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!(
                "expected 4 artifact listing sections, got {}",
                sections.len()
            ),
        });
    }
    let agent: Agent =
        serde_json::from_str(sections[0].trim()).map_err(|error| SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("target `tx show`: {error}"),
        })?;

    let mut live_agents = Vec::new();
    for chunk in sections[1].split("\n---TX-RECORD---\n") {
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            continue;
        }
        let record: Agent =
            serde_json::from_str(trimmed).map_err(|error| SshError::Malformed {
                host: host_name.to_owned(),
                detail: format!("live `tx show`: {error}"),
            })?;
        if record.state != LlmEngineState::Ended {
            live_agents.push(record);
        }
    }

    let mut names: HashMap<String, String> = HashMap::new();
    if let Ok(ended) = serde_json::from_str::<Vec<RemoteAgent>>(sections[2].trim()) {
        for entry in ended {
            names.insert(entry.id, entry.name);
        }
    }
    for live in &live_agents {
        names.insert(live.id.to_string(), live.name.clone());
    }
    names.insert(agent.id.to_string(), agent.name.clone());

    let mut artifacts = Vec::new();
    for chunk in sections[3].split("\n---TX-RECORD---\n") {
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|error| SshError::Malformed {
                host: host_name.to_owned(),
                detail: format!("artifact record: {error}"),
            })?;
        let Some(summary) = parse_artifact_summary(&value, &names) else {
            continue;
        };
        if !summary.archived {
            artifacts.push(summary);
        }
    }
    artifacts.sort_by(|left, right| right.updated_at.total_cmp(&left.updated_at));

    Ok(RemoteAgentArtifacts {
        host: host_name.to_owned(),
        remote_tag: remote_tag.to_owned(),
        agent,
        artifacts,
        live_agents,
    })
}

fn parse_artifact_summary(
    value: &serde_json::Value,
    names: &HashMap<String, String>,
) -> Option<RemoteArtifactSummary> {
    let id = value.get("id")?.as_str()?.to_owned();
    let filename = value.get("filename")?.as_str()?.to_owned();
    let title = value
        .get("title")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let kind = value
        .get("kind")
        .and_then(|kind| kind.get("kind"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("document")
        .to_owned();
    let archived = value
        .get("archived")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let history = value.get("history")?.as_array()?;
    let updated_at = history
        .last()
        .and_then(|touch| touch.get("at"))
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    let mut authors = Vec::new();
    for touch in history {
        let Some(session_id) = touch.get("session_id").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let label = if session_id == "user" {
            "user".to_owned()
        } else {
            names
                .get(session_id)
                .filter(|name| !name.is_empty())
                .cloned()
                .unwrap_or_else(|| session_id.chars().take(8).collect())
        };
        if !authors.contains(&label) {
            authors.push(label);
        }
    }
    Some(RemoteArtifactSummary {
        id,
        kind,
        title,
        filename,
        updated_at,
        archived,
        authors,
    })
}

/// Fetches a remote artifact's record and current working copy bytes, skipping the body transfer
/// when `held_stamp` matches the remote content checksum.
pub fn fetch_artifact(
    host_name: &str,
    host: &RemoteHost,
    artifact_id: &str,
    held_stamp: Option<&str>,
) -> Result<RemoteArtifactTransfer, SshError> {
    prepare_control_socket_directory()?;
    let socket = control_socket_path(host_name);
    let tx_program = shell_quote(&host.tx);
    let id_quoted = shell_quote(artifact_id);
    let held_quoted = shell_quote(held_stamp.unwrap_or(""));
    let script = format!(
        "tx_program={tx_program}\n\
         artifact_id={id_quoted}\n\
         held_stamp={held_quoted}\n\
         dir=$(\"$tx_program\" artifact path \"$artifact_id\") || exit 1\n\
         record=\"${{dir}}.json\"\n\
         [ -f \"$record\" ] || {{ printf 'artifact record not found: %s\\n' \"$record\" >&2; exit 1; }}\n\
         current=\"\"\n\
         for candidate in \"$dir\"/current*; do\n\
           if [ -f \"$candidate\" ]; then\n\
             current=\"$candidate\"\n\
             break\n\
           fi\n\
         done\n\
         [ -n \"$current\" ] || {{ printf 'artifact content not found in %s\\n' \"$dir\" >&2; exit 1; }}\n\
         stamp=$(cksum \"$current\" | awk '{{print $1 \":\" $2}}')\n\
         if [ -n \"$held_stamp\" ] && [ \"$stamp\" = \"$held_stamp\" ]; then\n\
           printf 'UNCHANGED\\t%s\\n' \"$stamp\"\n\
           exit 0\n\
         fi\n\
         record_bytes=$(wc -c < \"$record\" | tr -d ' \\t\\r\\n')\n\
         printf 'CHANGED\\t%s\\t%s\\n' \"$stamp\" \"$record_bytes\"\n\
         cat \"$record\"\n\
         cat \"$current\""
    );
    let output = base_ssh_command(&socket, &host.ssh)
        .arg(login_shell_command(&script))
        .stdin(Stdio::null())
        .output()
        .map_err(SshError::Spawn)?;
    if !output.status.success() {
        return Err(remote_command_error(host_name, &output));
    }
    parse_fetch_artifact_output(host_name, &output.stdout)
}

pub fn parse_fetch_artifact_output(
    host_name: &str,
    stdout: &[u8],
) -> Result<RemoteArtifactTransfer, SshError> {
    let Some(newline) = stdout.iter().position(|&byte| byte == b'\n') else {
        return Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: "missing fetch header line".to_owned(),
        });
    };
    let header = std::str::from_utf8(&stdout[..newline])
        .map_err(|error| SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("non-utf8 fetch header: {error}"),
        })?
        .trim_end_matches('\r');
    let body = &stdout[newline + 1..];
    let fields: Vec<&str> = header.split('\t').collect();
    match fields.as_slice() {
        ["UNCHANGED", stamp] => Ok(RemoteArtifactTransfer::Unchanged {
            stamp: (*stamp).to_owned(),
        }),
        ["CHANGED", stamp, length_text] => {
            let record_length: usize =
                length_text.parse().map_err(|error| SshError::Malformed {
                    host: host_name.to_owned(),
                    detail: format!("invalid record length {length_text:?}: {error}"),
                })?;
            if body.len() < record_length {
                return Err(SshError::Malformed {
                    host: host_name.to_owned(),
                    detail: format!(
                        "truncated artifact record ({} < {record_length} bytes)",
                        body.len()
                    ),
                });
            }
            let record: serde_json::Value = serde_json::from_slice(&body[..record_length])
                .map_err(|error| SshError::Malformed {
                    host: host_name.to_owned(),
                    detail: format!("artifact record json: {error}"),
                })?;
            let content = body[record_length..].to_vec();
            Ok(RemoteArtifactTransfer::Changed {
                stamp: (*stamp).to_owned(),
                record,
                content,
            })
        }
        _ => Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("unexpected fetch header: {header:?}"),
        }),
    }
}

fn remote_command_error(host_name: &str, output: &Output) -> SshError {
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let message = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("ssh exited with {}", output.status)
    };
    SshError::Remote {
        host: host_name.to_owned(),
        message,
    }
}

/// Spawns one persistent `ssh -T` process attached to the remote agent's tmux session in control
/// mode (`tmux -C`), starting with `-f no-output` so the proxy can hydrate cleanly first.
pub fn spawn_tmux_control(
    host_name: &str,
    host: &RemoteHost,
    location: &RemoteLocation,
) -> Result<Child, SshError> {
    prepare_control_socket_directory()?;
    let socket = control_socket_path(host_name);
    let tmux_command = format!(
        "exec tmux -S {} -C attach-session -f no-output -t {}",
        shell_quote(&location.socket),
        shell_quote(&location.session_target),
    );
    base_ssh_command(&socket, &host.ssh)
        .arg(login_shell_command(&tmux_command))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(SshError::Spawn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_handles_metacharacters_and_single_quotes() {
        assert_eq!(shell_quote("studio:tx-assistant"), "'studio:tx-assistant'");
        assert_eq!(shell_quote("it's $HOME; =a"), "'it'\\''s $HOME; =a'");
    }

    #[test]
    fn control_socket_stays_under_sun_path_limit() {
        // SAFETY: `getuid` has no preconditions and cannot fail.
    let user_id = unsafe { libc::getuid() };
        assert_eq!(
            control_socket_path("studio"),
            PathBuf::from(format!("/tmp/tx-{user_id}/ssh-studio.sock"))
        );
        let path = control_socket_path(&"a".repeat(64));
        assert!(path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES);
    }

    #[test]
    fn parses_tx_where_output() {
        let location = parse_where_output("studio", "/tmp/tx/tmux.sock\t$4\t%11\n").unwrap();
        assert_eq!(
            location,
            RemoteLocation {
                socket: "/tmp/tx/tmux.sock".to_owned(),
                session_target: "$4".to_owned(),
                pane_target: "%11".to_owned(),
            }
        );
        assert!(parse_where_output("studio", "garbage").is_err());
    }

    #[test]
    fn parses_agent_artifacts_sections_and_resolves_author_names() {
        let target = serde_json::json!({
            "version": 2,
            "id": "agent-1",
            "name": "worker",
            "engine": "claude",
            "working_directory": "/srv/repo",
            "roles": [],
            "state": "idle",
            "created_at": 100.0,
            "last_modified_at": 100.0,
            "tags": ["feat"]
        });
        let ended = serde_json::json!([
            {
                "id": "agent-old",
                "name": "planner",
                "state": "ended",
                "working_directory": "/srv/repo",
                "tags": []
            }
        ]);
        let artifact_doc = serde_json::json!({
            "artifact_schema_version": 2,
            "id": "art-doc",
            "title": "Design",
            "filename": "design.md",
            "created_at": 10.0,
            "group": null,
            "kind": { "kind": "document", "file": "design.md" },
            "archived": false,
            "history": [
                { "session_id": "agent-old", "at": 10.0, "rev": 0, "changes": null },
                { "session_id": "agent-1", "at": 20.0, "rev": 1, "changes": "revise" }
            ]
        });
        let artifact_diff = serde_json::json!({
            "artifact_schema_version": 2,
            "id": "art-diff",
            "title": "Patch",
            "filename": "diff.patch",
            "created_at": 15.0,
            "group": null,
            "kind": { "kind": "diff", "worktree": "/srv/repo", "base": "abc1234" },
            "archived": false,
            "history": [
                { "session_id": "agent-1", "at": 30.0, "rev": 0, "changes": null },
                { "session_id": "user", "at": 35.0, "rev": 1, "changes": null }
            ]
        });
        let stdout = format!(
            "{target}\n---TX-SECTION---\n{target}\n---TX-RECORD---\n\n---TX-SECTION---\n{ended}\n---TX-SECTION---\n{artifact_doc}\n---TX-RECORD---\n{artifact_diff}\n---TX-RECORD---\n"
        );
        let parsed = parse_agent_artifacts_output("vps", "remote:vps", &stdout).unwrap();
        assert_eq!(parsed.host, "vps");
        assert_eq!(parsed.remote_tag, "remote:vps");
        assert_eq!(parsed.agent.name, "worker");
        assert_eq!(parsed.live_agents.len(), 1);
        assert_eq!(parsed.artifacts.len(), 2);
        // Newest first.
        assert_eq!(parsed.artifacts[0].id, "art-diff");
        assert_eq!(parsed.artifacts[0].kind, "diff");
        assert_eq!(parsed.artifacts[0].authors, vec!["worker", "user"]);
        assert_eq!(parsed.artifacts[1].id, "art-doc");
        assert_eq!(parsed.artifacts[1].kind, "document");
        assert_eq!(parsed.artifacts[1].authors, vec!["planner", "worker"]);
    }

    #[test]
    fn parses_fetch_artifact_unchanged_and_binary_safe_changed() {
        let unchanged = parse_fetch_artifact_output("vps", b"UNCHANGED\t12345:10\n").unwrap();
        assert_eq!(
            unchanged,
            RemoteArtifactTransfer::Unchanged {
                stamp: "12345:10".to_owned(),
            }
        );

        let record = br#"{"id":"a1","filename":"doc.md","title":"Doc"}"#;
        let content = b"hello\0world\n---TX-RECORD---\n";
        let mut payload = format!("CHANGED\t999:28\t{}\n", record.len()).into_bytes();
        payload.extend_from_slice(record);
        payload.extend_from_slice(content);
        let changed = parse_fetch_artifact_output("vps", &payload).unwrap();
        match changed {
            RemoteArtifactTransfer::Changed {
                stamp,
                record: parsed_record,
                content: parsed_content,
            } => {
                assert_eq!(stamp, "999:28");
                assert_eq!(parsed_record["id"], "a1");
                assert_eq!(parsed_content, content);
            }
            other => panic!("expected Changed, got {other:?}"),
        }
    }
}
