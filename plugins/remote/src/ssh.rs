//! SSH transport over a shared ControlMaster socket (`Compression=yes`, login-shell `PATH`
//! bootstrap for macOS and Linux hosts).
//!
//! Every RPC and every open remote pane (`tmux -C` stream) is one SSH session multiplexed over the
//! single master connection per host, so sshd's `MaxSessions` (default 10) caps how many can run
//! at once; hosts serving many open remote panes need it raised.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use serde::{Deserialize, Serialize};
use tx_client::remote::{
    MirroredArtifactManifestEntry, RemoteAgentArtifacts, is_safe_mirror_filename,
    is_valid_artifact_id, parse_artifact_summary,
};
use tx_core::config::SHIPPED_PLUGINS_DIR;
use tx_core::host::setup::{APPNAME_ENV, DEFAULT_APPNAME, application_name, process_environment};
use tx_core::{Agent, LlmEngineState, RemoteHost};

/// macOS's `sun_path` holds 104 bytes including the NUL, and ssh first binds the ControlMaster
/// socket at `<ControlPath>.<16 random chars>` before renaming it into place, so the configured path
/// must leave room for that 17-byte suffix.
const MAX_SOCKET_PATH_BYTES: usize = 103 - 17;

const SSH_CONNECTION_FAILED: i32 = 255;

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("cannot run ssh: {0}")]
    Spawn(#[source] io::Error),
    #[error("ssh control socket directory {}: {source}", path.display())]
    SocketDirectory { path: PathBuf, source: io::Error },
    #[error("remote {host}: {message}")]
    Remote { host: String, message: String },
    #[error("remote {host}: {message}")]
    Unreachable { host: String, message: String },
    #[error("remote {host}: malformed response: {detail}")]
    Malformed { host: String, detail: String },
}

/// Server-local tmux targets of a running agent or managed session (`tx where <target>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteLocation {
    pub socket: String,
    pub session_target: String,
    pub pane_target: String,
}

/// Result of running `tx artifact open <id>` on a remote host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenedRemoteArtifact {
    pub view_name: String,
    pub already_open: bool,
}

/// One agent returned by remote `tx ls --json`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "RemoteAgentWire")]
pub struct RemoteAgent {
    pub id: String,
    pub name: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_on: Option<tx_core::WaitingOn>,
    pub working_directory: String,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// Wire shape for [`RemoteAgent`] that normalizes retired `state: "idle", idle_reason: "waiting"`
/// payloads from older remote hosts into `state: "waiting", waiting_on: { operator: true }`.
#[derive(Deserialize)]
struct RemoteAgentWire {
    id: String,
    name: String,
    state: String,
    #[serde(default)]
    idle_reason: Option<String>,
    #[serde(default)]
    waiting_on: Option<tx_core::WaitingOn>,
    working_directory: String,
    #[serde(default)]
    tags: Vec<String>,
}

impl From<RemoteAgentWire> for RemoteAgent {
    fn from(wire: RemoteAgentWire) -> Self {
        let (state, waiting_on) = if wire.state == "idle"
            && wire.idle_reason.as_deref() == Some("waiting")
        {
            ("waiting".to_owned(), Some(tx_core::WaitingOn::operator()))
        } else {
            let waiting_on = (wire.state == "waiting")
                .then_some(wire.waiting_on)
                .flatten()
                .filter(|waiting_on| !waiting_on.is_empty());
            (wire.state, waiting_on)
        };
        Self {
            id: wire.id,
            name: wire.name,
            state,
            waiting_on,
            working_directory: wire.working_directory,
            tags: wire.tags,
        }
    }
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

/// Path of the SSH ControlMaster socket of this tx instance for `host_name`.
pub fn control_socket_path(host_name: &str) -> PathBuf {
    let application = application_name(&process_environment)
        .expect("opening the core validated the application name");
    instance_socket_path(&application, host_name)
}

/// The socket of the instance `application` for `host_name`: `ssh-<entry>.sock` for the everyday
/// instance, `ssh-<application>@<entry>.sock` for another, with a hash for the name when the path
/// would exceed [`MAX_SOCKET_PATH_BYTES`]. Instances never share one: closing a connection in a test
/// instance must not cut the panes of the everyday one. No application or entry name can hold `@`,
/// so a path that has it, hashed or not, is never the everyday instance's.
fn instance_socket_path(application: &str, host_name: &str) -> PathBuf {
    let (mark, label) = if application == DEFAULT_APPNAME {
        ("", host_name.to_owned())
    } else {
        ("@", format!("{application}@{host_name}"))
    };
    let directory = control_socket_directory();
    let direct = directory.join(format!("ssh-{label}.sock"));
    if direct.as_os_str().len() <= MAX_SOCKET_PATH_BYTES {
        return direct;
    }
    let hash = fnv1a_64(label.as_bytes());
    directory.join(format!("ssh-{mark}{hash:016x}.sock"))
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

/// `command` as `host` runs it: in the instance its entry names, else unchanged. The instance is
/// chosen inside the login shell, after the user's profile, and drops every `TX_*` variable the
/// profile exports, so nothing there can lead back to the everyday instance. `tx` itself would
/// quietly start an empty instance under an unknown name; this refuses instead, looking for the data
/// directory where `tx_core::host::setup::directories` puts it.
fn instance_command(host: &RemoteHost, command: &str) -> String {
    let Some(appname) = &host.appname else {
        return command.to_owned();
    };
    let script = format!(
        r#"for variable in $(env | sed -n 's/^\(TX_[A-Za-z0-9_]*\)=.*/\1/p'); do unset "$variable"; done
export {APPNAME_ENV}={appname}
instance="${{XDG_DATA_HOME:-$HOME/.local/share}}/${APPNAME_ENV}"
[ -d "$instance/{SHIPPED_PLUGINS_DIR}" ] || {{ echo "no tx instance '${APPNAME_ENV}' on this host (nothing installed in $instance)" >&2; exit 1; }}
{command}"#,
        appname = shell_quote(appname),
    );
    format!("exec sh -c {}", shell_quote(&script))
}

/// The one way to run anything on `host`: an ssh session over the shared ControlMaster connection
/// that runs the shell text `command` in the remote user's login shell, in the entry's instance.
fn remote_session(
    host_name: &str,
    host: &RemoteHost,
    command: &str,
) -> Result<Command, SshError> {
    prepare_control_socket_directory()?;
    let mut session = base_ssh_command(&control_socket_path(host_name), &host.ssh);
    session.arg(login_shell_command(&instance_command(host, command)));
    Ok(session)
}

/// Runs `<host.tx> <arguments...>` on `host` over the shared ControlMaster connection.
pub fn run_tx(host_name: &str, host: &RemoteHost, arguments: &[&str]) -> Result<Output, SshError> {
    remote_session(host_name, host, &remote_tx_command(host, arguments))?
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
        let host = host_name.to_owned();
        return Err(match output.status.code() {
            Some(SSH_CONNECTION_FAILED) => SshError::Unreachable { host, message },
            _ => SshError::Remote { host, message },
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The agent's record on `host`, running or ended, via `tx show <agent>`.
pub fn show_agent(host_name: &str, host: &RemoteHost, agent: &str) -> Result<Agent, SshError> {
    let stdout = run_tx_checked(host_name, host, &["show", agent])?;
    serde_json::from_str(&stdout).map_err(|error| SshError::Malformed {
        host: host_name.to_owned(),
        detail: format!("`tx show`: {error}"),
    })
}

/// Resolves a running agent or managed session's tmux targets on `host` via `tx where <target>`.
pub fn where_session(
    host_name: &str,
    host: &RemoteHost,
    target: &str,
) -> Result<RemoteLocation, SshError> {
    let stdout = run_tx_checked(host_name, host, &["where", target])?;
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
    let tx_program = shell_quote(&host.tx);
    let script = format!(
        "for id in $({tx_program} ls | cut -f1); do {tx_program} show \"$id\"; printf '\\n---TX-RECORD---\\n'; done"
    );
    let output = remote_session(host_name, host, &script)?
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

/// Fetches the pre-parsed timeline payload from `host` via `tx _timeline-json --days <days> --extended`,
/// falling back to plain `tx _timeline-json --days <days>` for older remote hosts.
pub fn fetch_timeline_json(
    host_name: &str,
    host: &RemoteHost,
    days: u32,
) -> Result<serde_json::Value, SshError> {
    let days_text = days.to_string();
    let stdout = match run_tx_checked(
        host_name,
        host,
        &["_timeline-json", "--days", &days_text, "--extended"],
    ) {
        Ok(stdout) => stdout,
        Err(_) => run_tx_checked(host_name, host, &["_timeline-json", "--days", &days_text])?,
    };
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
    let output = remote_session(host_name, host, &script)?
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

    let mut names: BTreeMap<String, String> = BTreeMap::new();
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

/// Binary-safe incremental host sync event streamed by both one-shot [`sync_artifacts`] and
/// persistent [`spawn_artifact_watcher`] (artifacts + live agent state/lifecycle events).
#[derive(Clone, Debug, PartialEq)]
pub enum ArtifactSyncEvent {
    LiveAgents(Vec<RemoteAgent>),
    EndedAgents(Vec<RemoteAgent>),
    AgentRecord(Box<Agent>),
    Record {
        id: String,
        stamp: String,
        raw_json: Vec<u8>,
    },
    Revision {
        id: String,
        revision: u64,
        filename: String,
        bytes: Vec<u8>,
    },
    Current {
        id: String,
        filename: String,
        stamp: String,
        bytes: Vec<u8>,
    },
    CurrentFromRevision {
        id: String,
        revision: u64,
        filename: String,
        stamp: String,
    },
    Removed {
        id: String,
    },
    Synced,
    End,
}

/// Encodes the local mirror manifest streamed to remote sync/watch scripts on stdin.
pub fn encode_manifest(entries: &[MirroredArtifactManifestEntry]) -> Vec<u8> {
    let mut encoded = String::new();
    for entry in entries {
        let revisions = entry
            .held_revisions
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        encoded.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            entry.id, entry.record_stamp, entry.current_stamp, revisions
        ));
    }
    encoded.push_str("END_MANIFEST\n");
    encoded.into_bytes()
}

/// Builds the POSIX `sh` script executed over SSH for both one-shot incremental sync
/// (`watch_mode = false`) and persistent real-time `.log.jsonl` streaming (`watch_mode = true`).
pub fn build_artifact_sync_script(
    host: &RemoteHost,
    agent_filter: Option<&str>,
    watch_mode: bool,
) -> String {
    let tx_program = shell_quote(&host.tx);
    let agent_quoted = shell_quote(agent_filter.unwrap_or(""));
    let watch_flag = if watch_mode { "1" } else { "0" };
    format!(
        r#"tx_program={tx_program}
agent_filter={agent_quoted}
watch_mode={watch_flag}
manifest=$(mktemp "${{TMPDIR:-/tmp}}/tx-art-manifest.XXXXXX") || exit 1
fifo=""
art_tail_pid=""
core_tail_pid=""
watchdog_pid=""
cleanup() {{
  [ -n "$art_tail_pid" ] && kill "$art_tail_pid" 2>/dev/null
  [ -n "$core_tail_pid" ] && kill "$core_tail_pid" 2>/dev/null
  [ -n "$watchdog_pid" ] && kill "$watchdog_pid" 2>/dev/null
  [ -n "$fifo" ] && rm -f "$fifo"
  rm -f "$manifest" "${{manifest}}.new"
}}
trap cleanup EXIT HUP INT TERM

while IFS= read -r line; do
  [ "$line" = "END_MANIFEST" ] && break
  [ -n "$line" ] && printf '%s\n' "$line" >> "$manifest"
done

discover_store_dir() {{
  found=$("$tx_program" artifact path 2>/dev/null || true)
  if [ -n "$found" ]; then
    printf '%s' "$found"
    return 0
  fi
  first_id=$("$tx_program" artifact ls --archived 2>/dev/null | sed '1d' | awk '$1 != "(none)" && $1 != "" {{print $1; exit}}')
  if [ -n "$first_id" ]; then
    first_path=$("$tx_program" artifact path "$first_id" 2>/dev/null || true)
    if [ -n "$first_path" ]; then
      dirname "$first_path"
      return 0
    fi
  fi
  return 1
}}

store_dir=$(discover_store_dir || true)

log_file=""
start_lines=0
core_log=""
core_start_lines=0
if [ -n "$store_dir" ]; then
  log_file="$store_dir/.log.jsonl"
  if [ -f "$log_file" ]; then
    start_lines=$(wc -l < "$log_file" | tr -d ' \t\r\n')
  fi
  core_log="$(dirname "$(dirname "$store_dir")")/log.jsonl"
  if [ -f "$core_log" ]; then
    core_start_lines=$(wc -l < "$core_log" | tr -d ' \t\r\n')
  fi
fi

emit_blob() {{
  blob_tag="$1"
  blob_body="$2"
  blob_len=$(printf '%s' "$blob_body" | wc -c | tr -d ' \t\r\n')
  printf '%s\t%s\n' "$blob_tag" "$blob_len"
  printf '%s' "$blob_body"
}}

emit_agent_record() {{
  agent_json=$("$tx_program" show "$1" 2>/dev/null || true)
  [ -n "$agent_json" ] && emit_blob AGENT "$agent_json"
}}

update_manifest() {{
  uid="$1"; urec="$2"; ucur="$3"; urevs="$4"
  awk -F '\t' -v id="$uid" -v r="$urec" -v c="$ucur" -v v="$urevs" '
    BEGIN {{ OFS="\t"; found=0 }}
    $1 == id {{ print id, r, c, v; found=1; next }}
    {{ print }}
    END {{ if (!found) print id, r, c, v }}
  ' "$manifest" > "${{manifest}}.new" && mv "${{manifest}}.new" "$manifest"
}}

remove_manifest() {{
  uid="$1"
  awk -F '\t' -v id="$uid" '$1 != id {{ print }}' "$manifest" > "${{manifest}}.new" && mv "${{manifest}}.new" "$manifest"
}}

sync_one_artifact() {{
  aid="$1"
  include_content="$2"
  [ -n "$aid" ] || return 0
  held_rec=$(awk -F '\t' -v id="$aid" '$1 == id {{ print $2; exit }}' "$manifest")
  held_cur=$(awk -F '\t' -v id="$aid" '$1 == id {{ print $3; exit }}' "$manifest")
  held_revs=$(awk -F '\t' -v id="$aid" '$1 == id {{ print $4; exit }}' "$manifest")

  record="$store_dir/${{aid}}.json"
  if [ ! -f "$record" ]; then
    printf 'REMOVED\t%s\n' "$aid"
    remove_manifest "$aid"
    return 0
  fi

  rec_stamp=$(cksum "$record" | awk '{{print $1 ":" $2}}')
  cur_stamp="$held_cur"

  if [ "$include_content" = "1" ]; then
    current=""
    for candidate in "$store_dir/$aid"/current*; do
      if [ -f "$candidate" ]; then
        current="$candidate"
        break
      fi
    done
    if [ -n "$current" ]; then
      cur_stamp=$(cksum "$current" | awk '{{print $1 ":" $2}}')
    fi

    matched_rev=""
    if [ -d "$store_dir/$aid/revs" ]; then
      for rev_file in "$store_dir/$aid/revs"/*; do
        [ -f "$rev_file" ] || continue
        base=$(basename "$rev_file")
        rev_num=$(printf '%s' "$base" | sed -n 's/^\([0-9][0-9]*\).*/\1/p')
        [ -n "$rev_num" ] || continue
        if [ -n "$current" ] && [ "$cur_stamp" != "$held_cur" ]; then
          case "$base" in
            *.gz) ;;
            *)
              rev_stamp=$(cksum "$rev_file" | awk '{{print $1 ":" $2}}')
              if [ "$rev_stamp" = "$cur_stamp" ]; then
                matched_rev="$rev_num"
              fi
              ;;
          esac
        fi
        case ",$held_revs," in
          *,"$rev_num",*) ;;
          *)
            rev_len=$(wc -c < "$rev_file" | tr -d ' \t\r\n')
            printf 'REV\t%s\t%s\t%s\t%s\n' "$aid" "$rev_num" "$base" "$rev_len"
            cat "$rev_file"
            if [ -n "$held_revs" ]; then
              held_revs="${{held_revs}},${{rev_num}}"
            else
              held_revs="$rev_num"
            fi
            ;;
        esac
      done
    fi

    if [ -n "$current" ] && [ "$cur_stamp" != "$held_cur" ]; then
      cur_base=$(basename "$current")
      if [ -n "$matched_rev" ]; then
        printf 'CURRENT_FROM_REV\t%s\t%s\t%s\t%s\n' "$aid" "$matched_rev" "$cur_base" "$cur_stamp"
      else
        cur_len=$(wc -c < "$current" | tr -d ' \t\r\n')
        printf 'CURRENT\t%s\t%s\t%s\t%s\n' "$aid" "$cur_base" "$cur_stamp" "$cur_len"
        cat "$current"
      fi
    fi
  fi

  if [ "$rec_stamp" != "$held_rec" ]; then
    rec_len=$(wc -c < "$record" | tr -d ' \t\r\n')
    printf 'RECORD\t%s\t%s\t%s\n' "$aid" "$rec_stamp" "$rec_len"
    cat "$record"
  fi

  update_manifest "$aid" "$rec_stamp" "$cur_stamp" "$held_revs"
}}

live_json=$("$tx_program" ls --json 2>/dev/null || printf '[]')
ended_json=$("$tx_program" ls --ended --json 2>/dev/null || printf '[]')
emit_blob LIVE_AGENTS "$live_json"
emit_blob ENDED_AGENTS "$ended_json"

seen_actors=","
live_ids=$("$tx_program" ls 2>/dev/null | cut -f1)
for lid in $live_ids; do
  [ -n "$lid" ] || continue
  seen_actors="${{seen_actors}}${{lid}},"
  [ "$watch_mode" = "1" ] && emit_agent_record "$lid"
done

active_short_ids=""
if [ -n "$agent_filter" ]; then
  active_short_ids=$("$tx_program" artifact ls --session "$agent_filter" 2>/dev/null | sed '1d' | awk '$1 != "(none)" && $1 != "" {{print $1}}')
else
  for lid in $live_ids; do
    [ -n "$lid" ] || continue
    ids=$("$tx_program" artifact ls --session "$lid" 2>/dev/null | sed '1d' | awk '$1 != "(none)" && $1 != "" {{print $1}}')
    if [ -n "$ids" ]; then
      active_short_ids=$(printf '%s\n%s\n' "$active_short_ids" "$ids")
    fi
  done
fi

seen_active=","
if [ -n "$store_dir" ]; then
  for short_id in $(printf '%s\n' "$active_short_ids" | awk 'NF && !seen[$0]++'); do
    for rec_path in "$store_dir"/"$short_id"*.json; do
      [ -f "$rec_path" ] || continue
      full_id=$(basename "$rec_path" .json)
      case "$seen_active" in
        *,"$full_id",*) continue ;;
      esac
      seen_active="${{seen_active}}${{full_id}},"
      sync_one_artifact "$full_id" 1
    done
  done

  manifest_ids=$(awk -F '\t' 'NF >= 1 {{ print $1 }}' "$manifest")
  for mid in $manifest_ids; do
    case "$seen_active" in
      *,"$mid",*) continue ;;
    esac
    sync_one_artifact "$mid" 0
  done
fi

printf 'SYNCED\n'

if [ "$watch_mode" != "1" ]; then
  printf 'END\n'
  exit 0
fi

parent_pid=$$
exec 3<&0

fifo=$(mktemp -u "${{TMPDIR:-/tmp}}/tx-art-fifo.XXXXXX") || exit 1
mkfifo "$fifo" || exit 1
exec 4<>"$fifo"

tail_when_ready() {{
  target_path="$1"
  initial_lines="$2"
  kind="$3"
  while [ -z "$target_path" ] || [ ! -f "$target_path" ]; do
    if [ -z "$target_path" ]; then
      found=$(discover_store_dir || true)
      if [ -n "$found" ]; then
        if [ "$kind" = "core" ]; then
          target_path="$(dirname "$(dirname "$found")")/log.jsonl"
        else
          target_path="$found/.log.jsonl"
        fi
        initial_lines=0
      fi
    fi
    [ -f "$target_path" ] && break
    sleep 0.25
  done
  exec tail -F -n "+$((initial_lines + 1))" "$target_path" 2>/dev/null
}}

tail_when_ready "$core_log" "$core_start_lines" core >&4 &
core_tail_pid=$!
tail_when_ready "$log_file" "$start_lines" art >&4 &
art_tail_pid=$!

(cat <&3 >/dev/null 2>&1; kill -TERM "$core_tail_pid" "$art_tail_pid" "$parent_pid" 2>/dev/null) &
watchdog_pid=$!
exec 3<&-

while IFS= read -r log_line; do
  meta_part=${{log_line%%,\"msg\":*}}
  event_type=$(printf '%s\n' "$meta_part" | sed -n 's/.*"type":"\([^"]*\)".*/\1/p')
  case "$event_type" in
    state-changed|created|forked|respawned|renamed|tagged|engine-data-changed|exited|stopped)
      event_agent_id=$(printf '%s\n' "$meta_part" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
      if [ -n "$event_agent_id" ]; then
        emit_agent_record "$event_agent_id"
        seen_actors="${{seen_actors}}${{event_agent_id}},"
      fi
      ;;
    artifact-create|artifact-modify|artifact-unarchive|artifact-group)
      event_actor=$(printf '%s\n' "$meta_part" | sed -n 's/.*"actor":"\([^"]*\)".*/\1/p')
      event_id=$(printf '%s\n' "$log_line" | sed -n 's/.*"msg":"\([A-Za-z0-9_-]*\).*/\1/p')
      [ -n "$event_id" ] || continue
      [ -z "$store_dir" ] && store_dir=$(discover_store_dir || true)
      [ -n "$store_dir" ] || continue
      if [ -n "$event_actor" ] && [ "$event_actor" != "user" ]; then
        case "$seen_actors" in
          *,"$event_actor",*) ;;
          *)
            emit_agent_record "$event_actor"
            seen_actors="${{seen_actors}}${{event_actor}},"
            ;;
        esac
      fi
      sync_one_artifact "$event_id" 1
      ;;
    artifact-archive|artifact-purge)
      event_id=$(printf '%s\n' "$log_line" | sed -n 's/.*"msg":"\([A-Za-z0-9_-]*\).*/\1/p')
      [ -n "$event_id" ] || continue
      [ -z "$store_dir" ] && store_dir=$(discover_store_dir || true)
      [ -n "$store_dir" ] || continue
      sync_one_artifact "$event_id" 0
      ;;
  esac
done <&4
"#
    )
}

/// Reads the next binary-safe [`ArtifactSyncEvent`] frame from a sync or watch stream.
/// Returns `Ok(None)` on clean EOF.
pub fn read_next_sync_event<R: BufRead>(
    host_name: &str,
    reader: &mut R,
) -> Result<Option<ArtifactSyncEvent>, SshError> {
    let mut header = String::new();
    loop {
        header.clear();
        let read = reader.read_line(&mut header).map_err(SshError::Spawn)?;
        if read == 0 {
            return Ok(None);
        }
        let trimmed = header.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            continue;
        }
        let fields: Vec<&str> = trimmed.split('\t').collect();
        return match fields.as_slice() {
            ["LIVE_AGENTS", length_text] => {
                let bytes = read_exact_bytes(host_name, reader, length_text, "LIVE_AGENTS")?;
                let agents: Vec<RemoteAgent> =
                    serde_json::from_slice(&bytes).map_err(|error| SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("LIVE_AGENTS json: {error}"),
                    })?;
                Ok(Some(ArtifactSyncEvent::LiveAgents(agents)))
            }
            ["ENDED_AGENTS", length_text] => {
                let bytes = read_exact_bytes(host_name, reader, length_text, "ENDED_AGENTS")?;
                let agents: Vec<RemoteAgent> =
                    serde_json::from_slice(&bytes).map_err(|error| SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("ENDED_AGENTS json: {error}"),
                    })?;
                Ok(Some(ArtifactSyncEvent::EndedAgents(agents)))
            }
            ["AGENT", length_text] => {
                let bytes = read_exact_bytes(host_name, reader, length_text, "AGENT")?;
                let agent: Agent =
                    serde_json::from_slice(&bytes).map_err(|error| SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("AGENT json: {error}"),
                    })?;
                Ok(Some(ArtifactSyncEvent::AgentRecord(Box::new(agent))))
            }
            ["RECORD", id, stamp, length_text] => {
                if !is_valid_artifact_id(id) {
                    return Err(SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("invalid RECORD artifact id {id:?}"),
                    });
                }
                let raw_json = read_exact_bytes(host_name, reader, length_text, "RECORD")?;
                Ok(Some(ArtifactSyncEvent::Record {
                    id: (*id).to_owned(),
                    stamp: (*stamp).to_owned(),
                    raw_json,
                }))
            }
            ["REV", id, rev_text, filename, length_text] => {
                if !is_valid_artifact_id(id) || !is_safe_mirror_filename(filename) {
                    return Err(SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("invalid REV target {id:?}/{filename:?}"),
                    });
                }
                let revision: u64 = rev_text.parse().map_err(|error| SshError::Malformed {
                    host: host_name.to_owned(),
                    detail: format!("invalid REV number {rev_text:?}: {error}"),
                })?;
                let bytes = read_exact_bytes(host_name, reader, length_text, "REV")?;
                Ok(Some(ArtifactSyncEvent::Revision {
                    id: (*id).to_owned(),
                    revision,
                    filename: (*filename).to_owned(),
                    bytes,
                }))
            }
            ["CURRENT", id, filename, stamp, length_text] => {
                if !is_valid_artifact_id(id)
                    || !is_safe_mirror_filename(filename)
                    || !filename.starts_with("current")
                {
                    return Err(SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("invalid CURRENT target {id:?}/{filename:?}"),
                    });
                }
                let bytes = read_exact_bytes(host_name, reader, length_text, "CURRENT")?;
                Ok(Some(ArtifactSyncEvent::Current {
                    id: (*id).to_owned(),
                    filename: (*filename).to_owned(),
                    stamp: (*stamp).to_owned(),
                    bytes,
                }))
            }
            ["CURRENT_FROM_REV", id, rev_text, filename, stamp] => {
                if !is_valid_artifact_id(id)
                    || !is_safe_mirror_filename(filename)
                    || !filename.starts_with("current")
                {
                    return Err(SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("invalid CURRENT_FROM_REV target {id:?}/{filename:?}"),
                    });
                }
                let revision: u64 = rev_text.parse().map_err(|error| SshError::Malformed {
                    host: host_name.to_owned(),
                    detail: format!("invalid CURRENT_FROM_REV number {rev_text:?}: {error}"),
                })?;
                Ok(Some(ArtifactSyncEvent::CurrentFromRevision {
                    id: (*id).to_owned(),
                    revision,
                    filename: (*filename).to_owned(),
                    stamp: (*stamp).to_owned(),
                }))
            }
            ["REMOVED", id] => {
                if !is_valid_artifact_id(id) {
                    return Err(SshError::Malformed {
                        host: host_name.to_owned(),
                        detail: format!("invalid REMOVED artifact id {id:?}"),
                    });
                }
                Ok(Some(ArtifactSyncEvent::Removed {
                    id: (*id).to_owned(),
                }))
            }
            ["SYNCED"] => Ok(Some(ArtifactSyncEvent::Synced)),
            ["END"] => Ok(Some(ArtifactSyncEvent::End)),
            _ => Err(SshError::Malformed {
                host: host_name.to_owned(),
                detail: format!("unexpected artifact sync header: {trimmed:?}"),
            }),
        };
    }
}

fn read_exact_bytes<R: BufRead>(
    host_name: &str,
    reader: &mut R,
    length_text: &str,
    tag: &str,
) -> Result<Vec<u8>, SshError> {
    let length: usize = length_text.parse().map_err(|error| SshError::Malformed {
        host: host_name.to_owned(),
        detail: format!("invalid {tag} length {length_text:?}: {error}"),
    })?;
    let mut buffer = vec![0u8; length];
    reader
        .read_exact(&mut buffer)
        .map_err(|error| SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("truncated {tag} payload ({length} bytes): {error}"),
        })?;
    Ok(buffer)
}

/// Runs a one-shot incremental artifact sync over the host's ControlMaster connection and returns
/// all streamed delta events.
pub fn sync_artifacts(
    host_name: &str,
    host: &RemoteHost,
    agent_filter: Option<&str>,
    manifest: &[MirroredArtifactManifestEntry],
) -> Result<Vec<ArtifactSyncEvent>, SshError> {
    let script = build_artifact_sync_script(host, agent_filter, false);
    let mut child = remote_session(host_name, host, &format!("sh -c {}", shell_quote(&script)))?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(SshError::Spawn)?;
    if let Some(mut stdin) = child.stdin.take() {
        let encoded = encode_manifest(manifest);
        let _ = stdin.write_all(&encoded);
    }
    let output = child.wait_with_output().map_err(SshError::Spawn)?;
    if !output.status.success() {
        return Err(remote_command_error(host_name, &output));
    }
    let mut cursor = io::Cursor::new(output.stdout);
    let mut events = Vec::new();
    let mut saw_end = false;
    while let Some(event) = read_next_sync_event(host_name, &mut cursor)? {
        if event == ArtifactSyncEvent::End {
            saw_end = true;
            break;
        }
        events.push(event);
    }
    if !saw_end {
        return Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: "artifact sync stream ended without END marker".to_owned(),
        });
    }
    Ok(events)
}

/// Spawns the persistent real-time artifact watcher over the host's ControlMaster connection,
/// writing the initial manifest on stdin and keeping stdin open so local disconnect triggers the
/// remote EOF watchdog immediately.
pub fn spawn_artifact_watcher(
    host_name: &str,
    host: &RemoteHost,
    manifest: &[MirroredArtifactManifestEntry],
) -> Result<Child, SshError> {
    let script = build_artifact_sync_script(host, None, true);
    let mut child = remote_session(host_name, host, &format!("sh -c {}", shell_quote(&script)))?
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(SshError::Spawn)?;
    if let Some(stdin) = child.stdin.as_mut() {
        let encoded = encode_manifest(manifest);
        stdin.write_all(&encoded).map_err(SshError::Spawn)?;
        stdin.flush().map_err(SshError::Spawn)?;
    }
    Ok(child)
}

/// Fetches a remote artifact's record and current working copy bytes, skipping the body transfer
/// when `held_stamp` matches the remote content checksum.
pub fn fetch_artifact(
    host_name: &str,
    host: &RemoteHost,
    artifact_id: &str,
    held_stamp: Option<&str>,
) -> Result<RemoteArtifactTransfer, SshError> {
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
    let output = remote_session(host_name, host, &script)?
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
    let host = host_name.to_owned();
    match output.status.code() {
        Some(SSH_CONNECTION_FAILED) => SshError::Unreachable { host, message },
        _ => SshError::Remote { host, message },
    }
}

/// Opens (or reuses) a remote artifact view on `host` via `tx artifact open <id>`.
pub fn open_artifact(
    host_name: &str,
    host: &RemoteHost,
    artifact_id: &str,
) -> Result<OpenedRemoteArtifact, SshError> {
    let stdout = run_tx_checked(host_name, host, &["artifact", "open", artifact_id])?;
    parse_artifact_open_output(host_name, &stdout)
}

pub fn parse_artifact_open_output(
    host_name: &str,
    stdout: &str,
) -> Result<OpenedRemoteArtifact, SshError> {
    let line = stdout.lines().next().unwrap_or("").trim();
    let Some((_, after_prefix)) = line.split_once("process '") else {
        return Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("unexpected `tx artifact open` line: {line:?}"),
        });
    };
    let Some((view_name, _)) = after_prefix.split_once('\'') else {
        return Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("unterminated process name in `tx artifact open` line: {line:?}"),
        });
    };
    if view_name.is_empty() {
        return Err(SshError::Malformed {
            host: host_name.to_owned(),
            detail: format!("empty process name in `tx artifact open` line: {line:?}"),
        });
    }
    Ok(OpenedRemoteArtifact {
        view_name: view_name.to_owned(),
        already_open: line.contains("is already open in"),
    })
}

/// Spawns one persistent `ssh -T` process attached to the remote agent's tmux session in control
/// mode (`tmux -C`), starting with `-f no-output` so the proxy can hydrate cleanly first.
pub fn spawn_tmux_control(
    host_name: &str,
    host: &RemoteHost,
    location: &RemoteLocation,
) -> Result<Child, SshError> {
    let tmux_command = format!(
        "exec tmux -S {} -C attach-session -f no-output -t {}",
        shell_quote(&location.socket),
        shell_quote(&location.session_target),
    );
    remote_session(host_name, host, &tmux_command)?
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
        assert_eq!(
            instance_socket_path(DEFAULT_APPNAME, "studio"),
            control_socket_directory().join("ssh-studio.sock")
        );
        for application in [DEFAULT_APPNAME, "os-285", &"b".repeat(200)] {
            let path = instance_socket_path(application, &"a".repeat(64));
            assert!(path.as_os_str().len() <= MAX_SOCKET_PATH_BYTES, "{path:?}");
        }
    }

    #[test]
    fn instances_never_share_a_control_socket() {
        let (long, longer) = (&*"a".repeat(80), &*"a".repeat(81));
        let hash = &*format!("{:016x}", fnv1a_64(format!("{long}@studio").as_bytes()));
        let sockets = [
            (DEFAULT_APPNAME, "studio"),
            ("x", "studio"),
            ("a.b", "c"),
            ("a", "b-c"),
            ("a-b", "c"),
            ("ssh-studio.sock", "studio"),
            (long, "studio"),
            (long, "studio-test"),
            (longer, "studio"),
            // An everyday entry named like the hash of a long name.
            (DEFAULT_APPNAME, hash),
        ]
        .map(|(application, host_name)| instance_socket_path(application, host_name));
        let distinct: std::collections::BTreeSet<_> = sockets.iter().collect();
        assert_eq!(distinct.len(), sockets.len(), "{sockets:?}");
        assert_eq!(
            sockets[1],
            control_socket_directory().join("ssh-x@studio.sock")
        );
    }

    #[test]
    fn an_entry_without_an_appname_runs_its_command_unchanged() {
        let host = RemoteHost::new("example.host");
        assert_eq!(instance_command(&host, "'tx' 'ls'"), "'tx' 'ls'");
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
    fn parses_tx_artifact_open_output() {
        assert_eq!(
            parse_artifact_open_output(
                "vps",
                "Opened diff artifact abc123 in nvim process 'review-diff' (base 1234567 in /srv/repo)\n",
            )
            .unwrap(),
            OpenedRemoteArtifact {
                view_name: "review-diff".to_owned(),
                already_open: false,
            }
        );
        assert_eq!(
            parse_artifact_open_output(
                "vps",
                "Artifact abc123 is already open in nvim process 'review-diff'\n",
            )
            .unwrap(),
            OpenedRemoteArtifact {
                view_name: "review-diff".to_owned(),
                already_open: true,
            }
        );
        assert!(parse_artifact_open_output("vps", "garbage").is_err());
        assert!(parse_artifact_open_output("vps", "Opened in process ''").is_err());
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

    #[test]
    fn parses_incremental_artifact_sync_stream_with_binary_payloads() {
        let manifest = encode_manifest(&[MirroredArtifactManifestEntry {
            id: "art-1".to_owned(),
            record_stamp: "11:22".to_owned(),
            current_stamp: "33:44".to_owned(),
            held_revisions: vec![0, 1],
        }]);
        assert_eq!(
            String::from_utf8(manifest).unwrap(),
            "art-1\t11:22\t33:44\t0,1\nEND_MANIFEST\n"
        );

        let live = br#"[{"id":"a1","name":"worker","state":"idle","working_directory":"/r","tags":[]}]"#;
        let ended = br#"[]"#;
        let rev_bytes = b"\x00binary\nREV\tfake\ncontent";
        let record_bytes = br#"{"id":"art-1","filename":"doc.md","archived":false,"history":[]}"#;

        let mut stream = Vec::new();
        stream.extend_from_slice(format!("LIVE_AGENTS\t{}\n", live.len()).as_bytes());
        stream.extend_from_slice(live);
        stream.extend_from_slice(format!("ENDED_AGENTS\t{}\n", ended.len()).as_bytes());
        stream.extend_from_slice(ended);
        stream.extend_from_slice(
            format!("REV\tart-1\t2\t2.md\t{}\n", rev_bytes.len()).as_bytes(),
        );
        stream.extend_from_slice(rev_bytes);
        stream.extend_from_slice(b"CURRENT_FROM_REV\tart-1\t2\tcurrent.md\t999:23\n");
        stream.extend_from_slice(
            format!("RECORD\tart-1\t777:64\t{}\n", record_bytes.len()).as_bytes(),
        );
        stream.extend_from_slice(record_bytes);
        stream.extend_from_slice(b"REMOVED\tart-old\nSYNCED\nEND\n");

        let mut cursor = io::Cursor::new(stream);
        let mut events = Vec::new();
        while let Some(event) = read_next_sync_event("vps", &mut cursor).unwrap() {
            events.push(event);
        }
        assert_eq!(events.len(), 8);
        assert!(matches!(events[0], ArtifactSyncEvent::LiveAgents(ref items) if items.len() == 1));
        assert!(matches!(events[1], ArtifactSyncEvent::EndedAgents(ref items) if items.is_empty()));
        assert_eq!(
            events[2],
            ArtifactSyncEvent::Revision {
                id: "art-1".to_owned(),
                revision: 2,
                filename: "2.md".to_owned(),
                bytes: rev_bytes.to_vec(),
            }
        );
        assert_eq!(
            events[3],
            ArtifactSyncEvent::CurrentFromRevision {
                id: "art-1".to_owned(),
                revision: 2,
                filename: "current.md".to_owned(),
                stamp: "999:23".to_owned(),
            }
        );
        assert_eq!(
            events[4],
            ArtifactSyncEvent::Record {
                id: "art-1".to_owned(),
                stamp: "777:64".to_owned(),
                raw_json: record_bytes.to_vec(),
            }
        );
        assert_eq!(
            events[5],
            ArtifactSyncEvent::Removed {
                id: "art-old".to_owned()
            }
        );
        assert_eq!(events[6], ArtifactSyncEvent::Synced);
        assert_eq!(events[7], ArtifactSyncEvent::End);

        // Path traversal in filename or artifact id is rejected.
        let mut bad = io::Cursor::new(b"REV\tart-1\t0\t../evil\t1\nx".as_slice());
        assert!(read_next_sync_event("vps", &mut bad).is_err());
    }

    /// A stand-in `tx` whose data directory has a core log but no artifact store yet.
    fn write_stub_tx(directory: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let program = directory.join("tx");
        let record = serde_json::json!({
            "version": 2, "id": "a1", "name": "worker", "engine": "claude",
            "working_directory": "/remote/repo", "roles": [], "state": "ended",
            "created_at": 100.0, "last_modified_at": 100.0, "tags": []
        });
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  'artifact path') echo '{}/plugins/artifacts' ;;\n  *--json) echo '[]' ;;\n  'show a1') echo '{record}' ;;\nesac\n",
                directory.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn watcher_streams_agent_events_before_the_host_has_any_artifact() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("log.jsonl");
        std::fs::write(&log, "").unwrap();
        let mut host = RemoteHost::new("example.host");
        host.tx = write_stub_tx(directory.path()).display().to_string();
        let mut watcher = Command::new("sh")
            .args(["-c", &build_artifact_sync_script(&host, None, true)])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = watcher.stdin.take().unwrap();
        stdin.write_all(&encode_manifest(&[])).unwrap();
        let mut stdout = io::BufReader::new(watcher.stdout.take().unwrap());
        let (sender, events) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(Some(event)) = read_next_sync_event("vps", &mut stdout) {
                let _ = sender.send(event);
            }
        });
        let next_event = || events.recv_timeout(std::time::Duration::from_secs(5));
        while next_event().unwrap() != ArtifactSyncEvent::Synced {}

        std::fs::write(&log, "{\"type\":\"stopped\",\"id\":\"a1\",\"msg\":\"\"}\n").unwrap();
        let event = next_event();
        drop(stdin);
        let _ = watcher.kill();
        let _ = watcher.wait();

        assert!(
            matches!(&event, Ok(ArtifactSyncEvent::AgentRecord(agent)) if agent.name == "worker"),
            "{event:?}"
        );
    }
}
